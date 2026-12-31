//! Daemon-side LSP integration hosted by the file [`super::hub::Hub`].
//!
//! Wraps [`stencil_lsp::LspManager`] so one language server per workspace root
//! is shared across every window (desktop, remote, web, mobile) attached to
//! this host. When [`LspConfig::enabled`] is `false` (the default), zero
//! language servers spawn and all hooks are instant no-ops.

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, Instant},
};

use flume::{Receiver, Sender};
use parking_lot::Mutex;
use serde::Serializer;
use serde_json::{Value, json, value::Serializer as ValueSerializer};
use stencil_hash::HashMap;
use stencil_lsp::{
	LspConfig, LspError, LspManager, ManagerEvent,
	client::{Queries, REQUEST_TIMEOUT},
	manager::{DocumentStatus, HostEnvironment},
	position::{
		byte_range_to_lsp, byte_to_position, lsp_range_to_byte, position_to_byte,
		text_edits_to_changeset,
	},
	types::{
		CodeAction, CompletionContext, CompletionItem, Diagnostic, FormattingOptions,
		GotoDefinitionResponse, Hover, HoverContents, MarkupKind, Position, Range, ServerStatus,
		WorkspaceEdit,
	},
	uri::{path_to_uri, uri_to_path},
};
use stencil_textbuf::{ChangeSet, Rope};
use stencil_thread::Qos;

use super::{
	disk,
	hub::Sink,
	wire::{LspDiagnostic, LspInlay, LspSemantic, Reply},
};

/// In-flight cancellable LSP request keyed by `(conn, request_id)`.
type InFlightMap = Arc<Mutex<HashMap<(u64, u64), Sender<()>>>>;

/// File-hub wrapper around [`LspManager`].
pub(crate) struct HubLsp {
	manager:   Arc<LspManager>,
	in_flight: InFlightMap,
}

/// Use the same host environment as programs in a terminal pane. Unix login
/// capture runs in the user's home, not the project. Evaluated off the hub.
fn host_env(program: &str) -> HostEnvironment {
	let Some(vars) = stencil_login::env::pane(program, &[]) else {
		return HostEnvironment::default();
	};
	#[cfg(unix)]
	return HostEnvironment::LoginPath(vars, stencil_login::env::wait_for_path);
	#[cfg(not(unix))]
	HostEnvironment::Login(vars)
}

pub(super) fn status_reply(handle: u64, info: DocumentStatus) -> Reply {
	Reply::LspStatus {
		handle,
		server: info.server,
		language: info.language,
		workspace: info.workspace.to_string_lossy().into_owned(),
		status: info.status,
		capabilities: info.capabilities,
	}
}

impl HubLsp {
	/// Creates a new manager with LSP disabled by default (`enabled = false`).
	pub(crate) fn new() -> Self {
		Self {
			manager:   LspManager::with_host_env(LspConfig::default(), host_env),
			in_flight: Arc::new(Mutex::new(HashMap::default())),
		}
	}

	/// Event stream from the manager (diagnostics and server status updates).
	pub(crate) fn events(&self) -> &Receiver<ManagerEvent> {
		self.manager.events()
	}

	/// Updates LSP configuration.
	pub(crate) fn set_config(&self, config: LspConfig) {
		self.manager.set_config(config);
	}

	/// Records an open text buffer.
	pub(crate) fn did_open(&self, path: PathBuf, version: u64, rope: Rope) {
		self.manager.did_open(path, version as i32, rope);
	}

	/// Forwards an incremental edit.
	pub(crate) fn did_change(
		&self,
		path: &Path,
		version: u64,
		before: &Rope,
		changes: &ChangeSet,
		after: Rope,
	) {
		self
			.manager
			.did_change(path, version as i32, before, changes, after);
	}

	/// Forwards a save notification.
	pub(crate) fn did_save(&self, path: &Path, rope: Option<&Rope>) {
		self.manager.did_save(path, rope);
	}

	/// Forwards a buffer close.
	pub(crate) fn did_close(&self, path: &Path) {
		self.manager.did_close(path);
	}

	/// Returns cached status and capabilities for `path`, if
	/// running/starting/errored.
	pub(crate) fn status_for(&self, handle: u64, path: &Path) -> Option<Reply> {
		self
			.manager
			.status_for(path)
			.map(|info| status_reply(handle, info))
	}

	/// Returns cached diagnostics for `path`, converted to byte ranges on
	/// `rope`.
	pub(crate) fn diagnostics_for(&self, path: &Path, rope: &Rope) -> Vec<LspDiagnostic> {
		convert_diagnostics(rope, self.manager.diagnostics_for(path))
	}

	/// Cancels an in-flight request `(conn, id)`.
	pub(crate) fn cancel(&self, conn: u64, id: u64) {
		self.in_flight.lock().remove(&(conn, id));
	}

	/// Stops queries whose requesting connection is gone.
	pub(crate) fn disconnected(&self, conn: u64) {
		self.in_flight.lock().retain(|(owner, _), _| *owner != conn);
	}

	/// Shuts down all running servers when the hub stops.
	pub(crate) fn shutdown(&self) {
		self.in_flight.lock().clear();
		self.manager.shutdown_all();
	}

	/// Runs an interactive LSP request off the hub thread and replies on `sink`.
	pub(crate) fn dispatch_request(
		&self,
		conn: u64,
		id: u64,
		path: PathBuf,
		rope: Rope,
		method: String,
		params_json: String,
		sink: Sink,
	) {
		if !self.manager.is_enabled() {
			sink.send(Reply::LspResponse {
				id,
				ok: false,
				payload_json: serde_json::to_string(&LspError::Disabled.to_string())
					.unwrap_or_else(|_| "\"disabled\"".to_owned()),
			});
			return;
		}
		if method == "restart" {
			let mgr = Arc::clone(&self.manager);
			let replies = sink.clone();
			let worker =
				stencil_thread::Builder::new("tern-lsp-restart", Qos::User).spawn(move || {
					let target = (!path.as_os_str().is_empty()).then_some(path.as_path());
					let ok = mgr.restart(target);
					let payload = if ok {
						Value::Null
					} else {
						Value::String("No server to restart".to_owned())
					};
					replies.send(Reply::LspResponse { id, ok, payload_json: payload.to_string() });
				});
			if let Err(err) = worker {
				sink.send(Reply::LspResponse {
					id,
					ok: false,
					payload_json: Value::String(err.to_string()).to_string(),
				});
			}
			return;
		}
		let Some(client) = self.manager.client_for(&path) else {
			let detail = match self.manager.status_for(&path) {
				Some(info) => match info.status {
					ServerStatus::Error(msg) => msg,
					ServerStatus::Starting => format!("{} is starting", info.server),
					_ => LspError::NoServer(path.display().to_string()).to_string(),
				},
				None => LspError::NoServer(path.display().to_string()).to_string(),
			};
			sink.send(Reply::LspResponse {
				id,
				ok: false,
				payload_json: Value::String(detail).to_string(),
			});
			return;
		};
		self.worker(conn, id, sink, move |mgr, stop| {
			run_method(mgr, &client.queries(Some(stop)), &path, &rope, &method, &params_json)
				.map_err(|err| err.to_string())
		});
	}

	/// Queries a file without adding an editor or a file-hub replica.
	pub(super) fn dispatch_query(
		&self,
		conn: u64,
		id: u64,
		input: impl FnOnce() -> super::hub::QueryInput,
		method: String,
		params_json: String,
		sink: Sink,
	) {
		let error = if !self.manager.is_enabled() {
			Some(LspError::Disabled)
		} else if !matches!(method.as_str(), "definition" | "references" | "hover") {
			Some(LspError::Unsupported("this query method"))
		} else {
			None
		};
		if let Some(err) = error {
			sink.send(Reply::LspResponse {
				id,
				ok: false,
				payload_json: Value::String(query_error(&err)).to_string(),
			});
			return;
		}
		let input = input();
		self.worker(conn, id, sink, move |mgr, stop| {
			let params: QueryParams =
				serde_json::from_str(&params_json).map_err(|err| query_error(&LspError::Json(err)))?;
			let (path, open) = input.resolve(stop)?;
			let rope = match open.or_else(|| mgr.doc_text(&path)) {
				Some(text) => text,
				None => query_text(&path)?,
			};
			query(mgr, stop, &path, rope, &method, params)
		});
	}

	fn worker(
		&self,
		conn: u64,
		id: u64,
		sink: Sink,
		run: impl FnOnce(&Arc<LspManager>, &Receiver<()>) -> Result<Value, String> + Send + 'static,
	) {
		let mgr = Arc::clone(&self.manager);
		let in_flight = Arc::clone(&self.in_flight);
		let (alive, stop) = flume::bounded(0);
		in_flight.lock().insert((conn, id), alive);
		let reply_sink = sink.clone();
		let worker = stencil_thread::Builder::new("tern-lsp-req", Qos::User).spawn(move || {
			let res = run(&mgr, &stop);
			in_flight.lock().remove(&(conn, id));
			reply_sink.send(Reply::LspResponse {
				id,
				ok: res.is_ok(),
				payload_json: res.unwrap_or_else(Value::String).to_string(),
			});
		});
		if let Err(err) = worker {
			self.in_flight.lock().remove(&(conn, id));
			sink.send(Reply::LspResponse {
				id,
				ok: false,
				payload_json: Value::String(format!("io: {err}")).to_string(),
			});
		}
	}
}

#[derive(serde::Deserialize)]
struct QueryParams {
	line:                usize,
	col:                 usize,
	include_declaration: Option<bool>,
}

fn query_error(err: &LspError) -> String {
	let code = match err {
		LspError::Disabled => "disabled",
		LspError::NoServer(_) => "no_server",
		LspError::Spawn { .. } | LspError::Initialize { .. } => "server_failed",
		LspError::Timeout => "timeout",
		LspError::Canceled => "canceled",
		LspError::Closed => "closed",
		LspError::Rpc { .. } => "rpc_error",
		LspError::Unsupported(_) => "unsupported",
		LspError::Io(_) | LspError::Json(_) | LspError::InvalidUri(_) => "io",
	};
	format!("{code}: {err}")
}

pub(super) fn query_file_error(path: &Path, err: super::wire::Error) -> String {
	use super::wire::Error;
	let code = match err {
		Error::NotFound | Error::MissingParent => "not_found",
		Error::Binary(_) | Error::Directory | Error::NotFile => "not_text",
		_ => "io",
	};
	format!("{code}: {}: {err}", path.display())
}

fn query_text(path: &Path) -> Result<Rope, String> {
	match super::hub::read_text(path, stencil_textbuf::encoding::UTF_8) {
		Ok((text, _, false, _)) => Ok(text),
		Ok(_) => Err(format!("not_text: {}", path.display())),
		Err(err) => Err(query_file_error(path, err)),
	}
}

fn scalar_to_byte(rope: &Rope, line: usize, col: usize) -> Option<usize> {
	let line = line.checked_sub(1)?;
	if line >= rope.len_lines() {
		return None;
	}
	let range = rope.line_range(line);
	let at = rope
		.byte_to_char(range.start)
		.checked_add(col.checked_sub(1)?)?;
	(at <= rope.byte_to_char(range.end)).then(|| rope.char_to_byte(at))
}

fn byte_to_scalar(rope: &Rope, byte: usize) -> (usize, usize) {
	let line = rope.byte_to_line(byte);
	(line + 1, rope.byte_to_char(byte) - rope.byte_to_char(rope.line_to_byte(line)) + 1)
}

fn query_range(out: &mut Value, range: Range, text: Option<&Rope>) {
	out["line"] = (u64::from(range.start.line) + 1).into();
	out["end_line"] = (u64::from(range.end.line) + 1).into();
	if let Some(rope) = text {
		let col = |p| byte_to_scalar(rope, position_to_byte(rope, p)).1;
		out["col"] = col(range.start).into();
		out["end_col"] = col(range.end).into();
	}
}

fn query(
	mgr: &Arc<LspManager>,
	stop: &Receiver<()>,
	path: &Path,
	text: Rope,
	method: &str,
	params: QueryParams,
) -> Result<Value, String> {
	let QueryParams { line, col, include_declaration } = params;
	let _lease = mgr
		.transient_open(path.to_owned(), text)
		.map_err(|e| query_error(&e))?;
	let mut request = json!({"textDocument": {"uri": path_to_uri(path)}});
	let rpc = match method {
		"definition" => "textDocument/definition",
		"references" => {
			request["context"] = json!({"includeDeclaration": include_declaration.unwrap_or(true)});
			"textDocument/references"
		},
		"hover" => "textDocument/hover",
		_ => unreachable!("query method was validated before dispatch"),
	};
	let deadline = Instant::now() + Duration::from_secs(25);
	let (client, source, (id, rx)) = mgr
		.wait_client(path, deadline, stop, |client, rope| {
			let byte = scalar_to_byte(rope, line, col).ok_or_else(|| {
				format!("bad_position: line {line} col {col} is outside {}", path.display())
			})?;
			request["position"] = json!(byte_to_position(rope, byte));
			let pending = client
				.send_request(rpc, Some(request))
				.map_err(|e| query_error(&e))?;
			Ok::<_, String>((Arc::clone(client), rope.snapshot(), pending))
		})
		.map_err(|e| query_error(&e))??;
	let rope = &source;
	if method == "hover" {
		let Some(hover) = client
			.wait_response::<Option<Hover>>(id, rx, REQUEST_TIMEOUT, Some(stop))
			.map_err(|e| query_error(&e))?
		else {
			return Ok(Value::Null);
		};
		let (contents, kind) = match hover.contents {
			HoverContents::Markup(m) => (m.value, m.kind),
			HoverContents::Scalar(s) => (s.to_markdown(), MarkupKind::Markdown),
			HoverContents::Array(items) => (
				items
					.iter()
					.map(stencil_lsp::types::MarkedString::to_markdown)
					.filter(|s| !s.is_empty())
					.collect::<Vec<_>>()
					.join("\n\n"),
				MarkupKind::Markdown,
			),
		};
		if contents.is_empty() {
			return Ok(Value::Null);
		}
		let mut result = json!({"contents": contents, "kind": kind});
		if let Some(range) = hover.range {
			query_range(&mut result, range, Some(rope));
		}
		return Ok(result);
	}
	let locations = client
		.wait_response::<Option<GotoDefinitionResponse>>(id, rx, REQUEST_TIMEOUT, Some(stop))
		.map_err(|e| query_error(&e))?
		.map_or_default(GotoDefinitionResponse::into_locations);
	let mut results = Vec::with_capacity(locations.len());
	let mut targets = HashMap::default();
	for loc in locations {
		let target = resolve_uri_path(&loc.uri).map_err(|e| format!("io: {e}"))?;
		let mut result = json!({"path": target});
		let text = if target == path {
			Some(rope)
		} else {
			targets
				.entry(target)
				.or_insert_with_key(|p| mgr.doc_text(p).or_else(|| query_text(p).ok()))
				.as_ref()
		};
		query_range(&mut result, loc.range, text);
		results.push(result);
	}
	Ok(Value::Array(results))
}

#[cfg(test)]
#[test]
fn scalar_positions_count_non_bmp_text_once_and_reject_missing_columns() {
	let text = "x\n\u{1f642} two\n";
	let rope = Rope::from(text);
	let byte = text.find('t').unwrap();
	assert_eq!(scalar_to_byte(&rope, 2, 3), Some(byte));
	assert_eq!(byte_to_scalar(&rope, byte), (2, 3));
	assert_eq!(scalar_to_byte(&rope, 2, 7), None);
	assert_eq!(scalar_to_byte(&rope, 4, 1), None);
	assert_eq!(scalar_to_byte(&rope, 3, 2), None);
}

/// Converts raw LSP diagnostics into [`LspDiagnostic`] with UTF-8 byte ranges.
pub(crate) fn convert_diagnostics(rope: &Rope, diags: Vec<Diagnostic>) -> Vec<LspDiagnostic> {
	diags
		.into_iter()
		.map(|diagnostic| {
			let byte_range = lsp_range_to_byte(rope, diagnostic.range);
			LspDiagnostic { start: byte_range.start, end: byte_range.end, diagnostic }
		})
		.collect()
}

/// Applies text edits to a closed file on disk atomically.
pub(crate) fn apply_edits_to_disk(
	path: &Path,
	edits: &[stencil_lsp::types::TextEdit],
) -> Result<(), String> {
	let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
	let text =
		String::from_utf8(bytes).map_err(|e| format!("{}: invalid UTF-8: {e}", path.display()))?;
	let mut rope = Rope::from(text.as_str());
	let cs = text_edits_to_changeset(&rope, edits);
	cs.apply(&mut rope);
	let meta = stencil_textbuf::encoding::Meta::default();
	disk::save(path, stencil_textbuf::encoding::encode(&rope, &meta))
		.map_err(|e| format!("{}: {e}", path.display()))?;
	Ok(())
}

/// Resolves a `file://` URI into a canonical path if it exists on disk, else the decoded path.
pub(crate) fn resolve_uri_path(uri: &str) -> Result<PathBuf, String> {
	let path = uri_to_path(uri).map_err(|e| e.to_string())?;
	Ok(dunce::canonicalize(&path).unwrap_or(path))
}

/// Parses a `position` (either `byte` offset or LSP `position`) from `params`.
fn parse_position(rope: &Rope, params: &Value) -> Position {
	if let Some(byte) = params.get("byte").and_then(Value::as_u64) {
		return byte_to_position(rope, byte as usize);
	}
	params
		.get("position")
		.and_then(|v| serde_json::from_value::<Position>(v.clone()).ok())
		.unwrap_or_default()
}

/// Parses a `range` (either `startByte`/`endByte` or LSP `range`) from
/// `params`.
fn parse_range(rope: &Rope, params: &Value) -> Range {
	if let (Some(start), Some(end)) = (
		params.get("startByte").and_then(Value::as_u64),
		params.get("endByte").and_then(Value::as_u64),
	) {
		return byte_range_to_lsp(rope, (start as usize)..(end as usize));
	}
	params
		.get("range")
		.and_then(|v| serde_json::from_value::<Range>(v.clone()).ok())
		.unwrap_or_else(|| byte_range_to_lsp(rope, 0..rope.len()))
}

/// Executes one hub-side LSP request method against `client`.
fn run_method(
	mgr: &LspManager,
	client: &Queries<'_>,
	path: &Path,
	rope: &Rope,
	method: &str,
	params_json: &str,
) -> Result<Value, LspError> {
	let params: Value = if params_json.trim().is_empty() {
		Value::Null
	} else {
		serde_json::from_str(params_json)?
	};
	match method {
		"completion" => {
			let pos = parse_position(rope, &params);
			let ctx = params
				.get("context")
				.and_then(|v| serde_json::from_value::<CompletionContext>(v.clone()).ok());
			let list = client.completion(path, pos, ctx)?;
			Ok(serde_json::to_value(list)?)
		},
		"completionResolve" => {
			let item: CompletionItem = serde_json::from_value(params)?;
			let resolved = client.completion_resolve(&item)?;
			Ok(serde_json::to_value(resolved)?)
		},
		"hover" => {
			let pos = parse_position(rope, &params);
			let hover = client.hover(path, pos)?;
			Ok(serde_json::to_value(hover)?)
		},
		"signatureHelp" => {
			let pos = parse_position(rope, &params);
			let sig = client.signature_help(path, pos)?;
			Ok(serde_json::to_value(sig)?)
		},
		"definition" => {
			let pos = parse_position(rope, &params);
			let locs = client.definition(path, pos)?;
			Ok(serde_json::to_value(locs)?)
		},
		"declaration" => {
			let pos = parse_position(rope, &params);
			let locs = client.declaration(path, pos)?;
			Ok(serde_json::to_value(locs)?)
		},
		"typeDefinition" => {
			let pos = parse_position(rope, &params);
			let locs = client.type_definition(path, pos)?;
			Ok(serde_json::to_value(locs)?)
		},
		"implementation" => {
			let pos = parse_position(rope, &params);
			let locs = client.implementation(path, pos)?;
			Ok(serde_json::to_value(locs)?)
		},
		"references" => {
			let pos = parse_position(rope, &params);
			let include_decl = params
				.get("includeDeclaration")
				.and_then(Value::as_bool)
				.unwrap_or(true);
			let locs = client.references(path, pos, include_decl)?;
			Ok(serde_json::to_value(locs)?)
		},
		"documentHighlight" => {
			let pos = parse_position(rope, &params);
			let highlights = client.document_highlight(path, pos)?;
			Ok(serde_json::to_value(highlights)?)
		},
		"codeAction" => {
			let range = parse_range(rope, &params);
			let diags = mgr.diagnostics_for(path);
			let actions = client.code_action(path, range, &diags)?;
			Ok(serde_json::to_value(actions)?)
		},
		"codeActionResolve" => {
			let action: CodeAction = serde_json::from_value(params)?;
			let resolved = client.code_action_resolve(&action)?;
			Ok(serde_json::to_value(resolved)?)
		},
		"prepareRename" => {
			let pos = parse_position(rope, &params);
			let prep = client.prepare_rename(path, pos)?;
			Ok(serde_json::to_value(prep)?)
		},
		"rename" => {
			let pos = parse_position(rope, &params);
			let new_name = params
				.get("newName")
				.and_then(Value::as_str)
				.unwrap_or_default();
			let edit = client.rename(path, pos, new_name)?;
			Ok(serde_json::to_value(edit)?)
		},
		"documentSymbol" => {
			let syms = client.document_symbol(path)?;
			Ok(serde_json::to_value(syms)?)
		},
		"workspaceSymbol" => {
			let query = params
				.get("query")
				.and_then(Value::as_str)
				.unwrap_or_default();
			let syms = client.workspace_symbol(query)?;
			Ok(serde_json::to_value(syms)?)
		},
		"formatting" => {
			let opts = params
				.get("options")
				.and_then(|v| serde_json::from_value::<FormattingOptions>(v.clone()).ok())
				.unwrap_or(FormattingOptions {
					tab_size:                 4,
					insert_spaces:            false,
					trim_trailing_whitespace: Some(true),
					insert_final_newline:     Some(true),
				});
			let edits = client.formatting(path, &opts)?;
			Ok(serde_json::to_value(edits)?)
		},
		"rangeFormatting" => {
			let range = parse_range(rope, &params);
			let opts = params
				.get("options")
				.and_then(|v| serde_json::from_value::<FormattingOptions>(v.clone()).ok())
				.unwrap_or(FormattingOptions {
					tab_size:                 4,
					insert_spaces:            false,
					trim_trailing_whitespace: Some(true),
					insert_final_newline:     Some(true),
				});
			let edits = client.range_formatting(path, range, &opts)?;
			Ok(serde_json::to_value(edits)?)
		},
		"inlayHint" => {
			let range = parse_range(rope, &params);
			let hints = client.inlay_hint(path, range)?;
			let resolved = hints.into_iter().map(|hint| LspInlay {
				byte:          stencil_lsp::position::position_to_byte(rope, hint.position),
				label:         hint.label,
				kind:          hint.kind,
				padding_left:  hint.padding_left.unwrap_or(false),
				padding_right: hint.padding_right.unwrap_or(false),
				tooltip:       hint.tooltip,
			});
			Ok(ValueSerializer.collect_seq(resolved)?)
		},
		"semanticTokens" => {
			let byte = |key: &str| params.get(key).and_then(Value::as_u64).map(|b| b as usize);
			let bytes = byte("startByte").unwrap_or(0)..byte("endByte").unwrap_or(rope.len());
			let answer = client.semantic_tokens(path, rope, bytes)?;
			Ok(serde_json::to_value(LspSemantic {
				types:  answer.types.to_vec(),
				tokens: answer
					.tokens
					.into_iter()
					.map(|t| (t.bytes.start, t.bytes.end, t.ty))
					.collect(),
			})?)
		},
		_ => Err(LspError::Unsupported("method")),
	}
}

/// Parses a `WorkspaceEdit` JSON payload sent via `applyWorkspaceEdit`.
pub(crate) fn parse_workspace_edit(params_json: &str) -> Result<WorkspaceEdit, String> {
	serde_json::from_str::<WorkspaceEdit>(params_json).map_err(|e| e.to_string())
}

/// Spawns a helper applying disk-only edits for closed files and reporting
/// back.
pub(crate) fn apply_closed_edits_async(
	id: u64,
	open_applied: usize,
	closed: Vec<(PathBuf, Vec<stencil_lsp::types::TextEdit>)>,
	sink: Sink,
) {
	if closed.is_empty() {
		sink.send(Reply::LspResponse {
			id,
			ok: true,
			payload_json: json!({ "files": open_applied }).to_string(),
		});
		return;
	}
	let _ = stencil_thread::Builder::new("tern-lsp-edit", Qos::User).spawn(move || {
		let mut count = open_applied;
		for (path, edits) in closed {
			if let Err(err) = apply_edits_to_disk(&path, &edits) {
				sink.send(Reply::LspResponse {
					id,
					ok: false,
					payload_json: serde_json::to_string(&err).unwrap_or_else(|_| "\"error\"".to_owned()),
				});
				return;
			}
			count += 1;
		}
		sink.send(Reply::LspResponse {
			id,
			ok: true,
			payload_json: json!({ "files": count }).to_string(),
		});
	});
}

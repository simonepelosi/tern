//! Inline AI Assistant backend for file blocks (`⌘I` / `Ctrl+I`, Command
//! Palette `Inline AI Edit…`, and editor context menu).
//!
//! Streams code-transform responses off the UI thread (`stencil_thread`) from
//! whichever provider is configured (custom OpenAI-compatible/Ollama endpoint,
//! Tern's built-in `omp auth-gateway stdio`, `OPENAI_API_KEY`, or
//! `ANTHROPIC_API_KEY`) and feeds live chunks into
//! [`stencil_code::CodeView::push_inline_ai_chunk`] so inline diff hunks update
//! as tokens arrive.

use std::{
	path::Path,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use serde_json::{Value, json};
use stencil_code::InlineAiRequest;

#[cfg(native)]
use super::predict::Omp;
use super::predict::is_sensitive_path;
use crate::{session::Pane, settings::Settings, view::Tern};

/// Events streamed from a background Inline AI worker back to the UI thread.
enum StreamEvent {
	/// Incremental text chunk.
	Chunk(String),
	/// Stream finished cleanly.
	Done,
	/// Provider or transport error.
	Error(String),
}

/// Tagged envelope identifying which block/slot/stream owns an event.
struct StreamEnvelope {
	/// Target file block id.
	block_id: u64,
	/// Code view slot.
	slot:     u32,
	/// Stream id for discarding stale events after cancel/resubmit.
	stream:   u64,
	/// Event payload.
	event:    StreamEvent,
}

/// Active stream handle for cancellation.
struct ActiveStream {
	/// Stream id.
	id:     u64,
	/// Cancellation flag checked by the worker thread.
	cancel: Arc<AtomicBool>,
}

/// Window-owned coordinator for in-flight Inline AI streams.
pub struct InlineAiEngine {
	/// Monotonic stream id generator.
	next_id: AtomicU64,
	/// Active streams keyed by `(block_id, slot)`.
	active:  stencil_hash::HashMap<(u64, u32), ActiveStream>,
	/// Sender cloned into background workers.
	tx:      flume::Sender<StreamEnvelope>,
	/// Receiver drained in [`tick`].
	rx:      flume::Receiver<StreamEnvelope>,
	/// Shared native `omp auth-gateway stdio` handle.
	#[cfg(native)]
	omp:     Option<Omp>,
}

impl Default for InlineAiEngine {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self {
			next_id: AtomicU64::new(1),
			active: stencil_hash::HashMap::default(),
			tx,
			rx,
			#[cfg(native)]
			omp: None,
		}
	}
}

/// Returns a short display label for the currently resolved AI provider.
pub fn provider_label(settings: &Settings) -> String {
	#[cfg(native)]
	{
		let ep = settings.files.edit_prediction_endpoint.trim();
		if !ep.is_empty() || std::env::var("TERN_FIM_ENDPOINT").is_ok_and(|v| !v.trim().is_empty()) {
			let model = settings.files.edit_prediction_model.trim();
			return if model.is_empty() {
				stencil_i18n::tr!("files_carly.editor.custom_ai").into_owned()
			} else {
				model.to_owned()
			};
		}
		#[cfg(desktop)]
		if crate::omp::command().is_some() {
			return format!("Carly ({})", settings.carly.model());
		}
		if std::env::var("ANTHROPIC_API_KEY").is_ok_and(|k| !k.trim().is_empty()) {
			return String::from("Anthropic");
		}
		if std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.trim().is_empty()) {
			return String::from("OpenAI");
		}
		stencil_i18n::tr!("files_carly.editor.no_provider").into_owned()
	}
	#[cfg(wasm)]
	{
		let _ = settings;
		stencil_i18n::tr!("files_carly.editor.unavailable_on_web").into_owned()
	}
}

/// Opens the Inline AI Assistant bar in the focused editable file block.
pub fn open(app: &mut Tern) {
	let Some(id) = super::focused(app) else {
		return;
	};
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return;
	};
	if !block.mode.is_code() {
		return;
	}
	let path = block.file.path.clone();
	if is_sensitive_path(&path) {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Warning,
			&stencil_i18n::tr!("files_carly.editor.inline_blocked"),
			&stencil_i18n::tr!("files_carly.editor.sensitive"),
		);
		return;
	}
	let label = provider_label(&app.session.settings);
	let doc_rc = app.files.doc_of_block(id).and_then(|d| d.text.clone());
	let (Some(doc_rc), Some(code)) = (doc_rc, super::views::code_handle(app, id)) else {
		return;
	};
	let doc = doc_rc.borrow();
	if doc.read_only() {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&stencil_i18n::tr!("files_carly.editor.read_only"),
			&stencil_i18n::tr!("files_carly.editor.inline_read_only"),
		);
		return;
	}
	app.files.predict.cancel();
	code.with_view(&mut app.ui, |ui, code| code.open_inline_ai(ui, &doc, &label));
	// Rendering re-syncs the block, which borrows the buffer mutably.
	drop(doc);
	// The selection gave way to a caret at the range's start.
	super::code_host::selection_changed(app, id);
	app.render();
}

/// Whether the focused block supports Inline AI Edit.
pub fn available(app: &Tern) -> bool {
	let Some(id) = super::focused(app) else {
		return false;
	};
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return false;
	};
	if !block.mode.is_code() {
		return false;
	}
	super::views::code_handle(app, id).is_some()
}

/// Cancels any active Inline AI stream for `(id, slot)`.
pub fn cancel(app: &mut Tern, id: u64, slot: u32) {
	if let Some(prev) = app.files.inline_ai.active.remove(&(id, slot)) {
		prev.cancel.store(true, Ordering::Relaxed);
	}
}

/// Dispatches an [`InlineAiRequest`] from `(id, slot)` on a background worker.
pub fn submit(app: &mut Tern, id: u64, slot: u32, request: InlineAiRequest) {
	cancel(app, id, slot);
	let path = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.path.clone());
	if path.as_deref().is_some_and(is_sensitive_path) {
		if let Some(doc_rc) = app.files.doc_of_block(id).and_then(|d| d.text.clone())
			&& let Some(code) = super::views::code_handle(app, id)
		{
			code.with_view(&mut app.ui, |ui, code| {
				code.fail_inline_ai(
					ui,
					&doc_rc.borrow(),
					&stencil_i18n::tr!("files_carly.editor.sensitive"),
				);
			});
		}
		return;
	}

	let stream_id = app.files.inline_ai.next_id.fetch_add(1, Ordering::Relaxed);
	let cancel_flag = Arc::new(AtomicBool::new(false));
	app.files
		.inline_ai
		.active
		.insert((id, slot), ActiveStream { id: stream_id, cancel: Arc::clone(&cancel_flag) });

	let tx = app.files.inline_ai.tx.clone();
	let wake = app.files.waker.clone();

	#[cfg(native)]
	{
		let settings = app.session.settings.clone();
		#[cfg(desktop)]
		let omp = if crate::omp::command().is_some() {
			Some(
				app.files
					.inline_ai
					.omp
					.get_or_insert_with(|| Omp::new(crate::omp::command))
					.clone(),
			)
		} else {
			None
		};
		#[cfg(not(desktop))]
		let omp: Option<Omp> = None;
		let spawned = stencil_thread::Builder::new("tern-inline-ai", stencil_thread::Qos::User)
			.spawn(move || {
				let emit = |event: StreamEvent| {
					let _ = tx.send(StreamEnvelope { block_id: id, slot, stream: stream_id, event });
					wake.wake();
				};
				match native_stream::run(
					&settings,
					omp.as_ref(),
					path.as_deref(),
					&request,
					&cancel_flag,
					&mut |chunk| emit(StreamEvent::Chunk(chunk)),
				) {
					Ok(()) => {
						if !cancel_flag.load(Ordering::Relaxed) {
							emit(StreamEvent::Done);
						}
					},
					Err(err) => {
						if !cancel_flag.load(Ordering::Relaxed) {
							emit(StreamEvent::Error(err));
						}
					},
				}
			});
		if let Err(error) = spawned {
			tracing::warn!(%error, "could not start inline AI worker");
			let _ = app.files.inline_ai.tx.send(StreamEnvelope {
				block_id: id,
				slot,
				stream: stream_id,
				event: StreamEvent::Error(error.to_string()),
			});
			app.files.waker.wake();
		}
	}

	#[cfg(wasm)]
	{
		let _ = (request, cancel_flag, path);
		let _ = tx.send(StreamEnvelope {
			block_id: id,
			slot,
			stream: stream_id,
			event: StreamEvent::Error(
				stencil_i18n::tr!("files_carly.editor.inline_ai_requires_a_native_tern_host")
					.into_owned(),
			),
		});
		wake.wake();
	}
}

/// Drains streamed Inline AI chunks and applies them live to their code views.
pub fn tick(app: &mut Tern) -> bool {
	let events: Vec<StreamEnvelope> = app.files.inline_ai.rx.try_iter().collect();
	if events.is_empty() {
		return false;
	}
	let mut changed = false;
	for env in events {
		let is_current = app
			.files
			.inline_ai
			.active
			.get(&(env.block_id, env.slot))
			.is_some_and(|s| s.id == env.stream);
		if !is_current {
			continue;
		}
		let finished = matches!(env.event, StreamEvent::Done | StreamEvent::Error(_));
		if finished {
			app.files.inline_ai.active.remove(&(env.block_id, env.slot));
		}
		let doc_rc = app
			.files
			.doc_of_block(env.block_id)
			.and_then(|d| d.text.clone());
		let (Some(doc_rc), Some(code)) = (doc_rc, super::views::code_handle(app, env.block_id))
		else {
			continue;
		};
		let doc = doc_rc.borrow();
		code.with_view(&mut app.ui, |ui, code| match env.event {
			StreamEvent::Chunk(chunk) => code.push_inline_ai_chunk(ui, &doc, &chunk),
			StreamEvent::Done => code.finish_inline_ai(ui, &doc),
			StreamEvent::Error(err) => code.fail_inline_ai(ui, &doc, &err),
		});
		changed = true;
	}
	changed
}

/// Builds chat messages `(system, messages)` for an [`InlineAiRequest`],
/// including follow-up refinement turns in `request.history`.
pub fn build_messages(path: Option<&Path>, req: &InlineAiRequest) -> (&'static str, Vec<Value>) {
	let system = "You are an expert code-editing assistant embedded inside a native editor. \
	              Transform ONLY the targeted code range according to the user's instruction. \
	              Return ONLY the replacement code for that exact range with no explanation and no \
	              surrounding markdown fences, preserving existing indentation style.";
	let lang = req.language.as_deref().unwrap_or("text");
	let file = path.map_or_else(|| String::from("<buffer>"), |p| p.to_string_lossy().into_owned());
	let base_context = format!(
		"File: {file} ({lang})\nLines: {}-{}\n\nPrefix \
		 context:\n{}\n\n<TARGET>\n{}\n</TARGET>\n\nSuffix context:\n{}",
		req.anchor_lines.start + 1,
		req.anchor_lines.end,
		req.prefix_context,
		req.selected_text,
		req.suffix_context,
	);
	let mut messages = Vec::with_capacity(2 + req.history.len() * 2);
	if req.history.is_empty() {
		messages.push(json!({
			"role": "user",
			"content": format!("{base_context}\n\nInstruction: {}", req.prompt),
		}));
	} else {
		for (i, (prev_prompt, prev_code)) in req.history.iter().enumerate() {
			let user_msg = if i == 0 {
				format!("{base_context}\n\nInstruction: {prev_prompt}")
			} else {
				format!("Follow-up instruction: {prev_prompt}")
			};
			messages.push(json!({ "role": "user", "content": user_msg }));
			messages.push(json!({ "role": "assistant", "content": prev_code }));
		}
		messages.push(json!({
			"role": "user",
			"content": format!("Follow-up instruction: {}", req.prompt),
		}));
	}
	(system, messages)
}

/// Parses one Server-Sent Event (`data: ...`) line from OpenAI-compatible or
/// Anthropic streaming APIs, returning any incremental text delta.
pub fn parse_sse_delta(line: &str) -> Option<String> {
	let data = line.trim().strip_prefix("data:")?.trim();
	if data.is_empty() || data == "[DONE]" {
		return None;
	}
	let parsed: Value = serde_json::from_str(data).ok()?;
	// OpenAI chat completions SSE: choices[0].delta.content
	if let Some(text) = parsed
		.pointer("/choices/0/delta/content")
		.and_then(Value::as_str)
		&& !text.is_empty()
	{
		return Some(text.to_owned());
	}
	// Anthropic Messages SSE: content_block_delta -> delta.text
	if parsed.get("type").and_then(Value::as_str) == Some("content_block_delta")
		&& let Some(text) = parsed.pointer("/delta/text").and_then(Value::as_str)
		&& !text.is_empty()
	{
		return Some(text.to_owned());
	}
	None
}

/// Parses one Ollama NDJSON streaming line (`/api/chat` or `/api/generate`).
pub fn parse_ollama_ndjson(line: &str) -> Option<String> {
	let parsed: Value = serde_json::from_str(line.trim()).ok()?;
	parsed
		.pointer("/message/content")
		.or_else(|| parsed.get("response"))
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
}

#[cfg(native)]
mod native_stream {
	use std::{
		io::{BufRead as _, BufReader},
		path::Path,
		sync::atomic::{AtomicBool, Ordering},
		time::Duration,
	};

	use serde_json::{Value, json};
	use stencil_code::InlineAiRequest;

	use super::{Omp, build_messages, parse_ollama_ndjson, parse_sse_delta};
	use crate::{settings::Settings, view::file::predict::http_agent};

	/// Global timeout for one streaming inline edit request.
	const STREAM_TIMEOUT: Duration = Duration::from_secs(90);

	pub(super) fn run(
		settings: &Settings,
		omp: Option<&Omp>,
		path: Option<&Path>,
		req: &InlineAiRequest,
		cancel: &AtomicBool,
		on_chunk: &mut dyn FnMut(String),
	) -> Result<(), String> {
		let (system, messages) = build_messages(path, req);

		// 1. Custom endpoint (OpenAI-compatible or Ollama).
		let custom_url = {
			let s = settings.files.edit_prediction_endpoint.trim();
			if !s.is_empty() {
				Some(s.to_owned())
			} else {
				std::env::var("TERN_FIM_ENDPOINT")
					.ok()
					.filter(|v| !v.trim().is_empty())
			}
		};
		if let Some(url) = custom_url {
			let api_key = std::env::var("TERN_FIM_API_KEY")
				.ok()
				.or_else(|| std::env::var("OPENAI_API_KEY").ok())
				.filter(|k| !k.trim().is_empty());
			let model = {
				let m = settings.files.edit_prediction_model.trim();
				if m.is_empty() { "qwen2.5-coder" } else { m }
			};
			return stream_openai_or_ollama(
				&url,
				model,
				api_key.as_deref(),
				system,
				&messages,
				cancel,
				on_chunk,
			);
		}

		// 2. Direct Anthropic SSE streaming if ANTHROPIC_API_KEY is set and omp
		//    is absent.
		// Prefer omp first when installed so Carly's user sign-ins & model roles
		// apply seamlessly.
		#[cfg(not(desktop))]
		let _ = omp;
		#[cfg(desktop)]
		if let Some(omp) = omp {
			let model = settings.carly.model();
			let mut all_msgs = Vec::with_capacity(messages.len() + 1);
			all_msgs.push(json!({ "role": "system", "content": system }));
			all_msgs.extend(messages);
			let body = json!({
				"model": model,
				"stream": false,
				"messages": all_msgs,
			});
			let reply = omp
				.post("/v1/chat/completions", &body, STREAM_TIMEOUT)
				.map_err(|e| e.to_string())?;
			if cancel.load(Ordering::Relaxed) {
				return Ok(());
			}
			let text = reply
				.pointer("/choices/0/message/content")
				.and_then(Value::as_str)
				.ok_or_else(|| {
					stencil_i18n::tr!("files_carly.editor.ai_returned_an_empty_response").into_owned()
				})?;
			on_chunk(text.to_owned());
			return Ok(());
		}

		if let Ok(api_key) = std::env::var("ANTHROPIC_API_KEY")
			&& !api_key.trim().is_empty()
		{
			return stream_anthropic(
				&api_key,
				"claude-sonnet-4-20250514",
				system,
				&messages,
				cancel,
				on_chunk,
			);
		}

		if let Ok(api_key) = std::env::var("OPENAI_API_KEY")
			&& !api_key.trim().is_empty()
		{
			let base = std::env::var("OPENAI_BASE_URL")
				.ok()
				.filter(|s| !s.trim().is_empty())
				.unwrap_or_else(|| String::from("https://api.openai.com/v1"));
			let url = format!("{}/chat/completions", base.trim_end_matches('/'));
			return stream_openai_or_ollama(
				&url,
				"gpt-4o-mini",
				Some(&api_key),
				system,
				&messages,
				cancel,
				on_chunk,
			);
		}

		Err(stencil_i18n::tr!("files_carly.editor.ai_configure_provider").into_owned())
	}

	fn stream_openai_or_ollama(
		url: &str,
		model: &str,
		api_key: Option<&str>,
		system: &str,
		messages: &[Value],
		cancel: &AtomicBool,
		on_chunk: &mut dyn FnMut(String),
	) -> Result<(), String> {
		let is_ollama = url.ends_with("/api/chat") || url.ends_with("/api/generate");
		let target_url = if url.ends_with("/api/generate") {
			url.replace("/api/generate", "/api/chat")
		} else if url.ends_with("/completions") && !url.ends_with("/chat/completions") {
			url.replace("/completions", "/chat/completions")
		} else {
			url.to_owned()
		};
		let mut all_msgs = Vec::with_capacity(messages.len() + 1);
		all_msgs.push(json!({ "role": "system", "content": system }));
		all_msgs.extend(messages.iter().cloned());
		let body = json!({
			"model": model,
			"stream": true,
			"messages": all_msgs,
		});
		let agent = http_agent(STREAM_TIMEOUT);
		let mut builder = agent
			.post(&target_url)
			.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
			.header(
				"Accept",
				if is_ollama {
					stencil_filetype::mime::APPLICATION_X_NDJSON
				} else {
					stencil_filetype::mime::TEXT_EVENT_STREAM
				},
			);
		if let Some(key) = api_key {
			builder = builder.header("Authorization", &format!("Bearer {key}"));
		}
		let payload = body.to_string();
		let mut response = builder.send(payload).map_err(|e| e.to_string())?;
		let status = response.status().as_u16();
		if !(200..300).contains(&status) {
			let msg = response.body_mut().read_to_string().unwrap_or_default();
			return Err(format!("HTTP {status}: {msg}"));
		}
		let reader = BufReader::new(response.body_mut().as_reader());
		for line in reader.lines() {
			if cancel.load(Ordering::Relaxed) {
				return Ok(());
			}
			let line = line.map_err(|e| e.to_string())?;
			let delta = if is_ollama {
				parse_ollama_ndjson(&line)
			} else {
				parse_sse_delta(&line)
			};
			if let Some(chunk) = delta {
				on_chunk(chunk);
			}
		}
		Ok(())
	}

	fn stream_anthropic(
		api_key: &str,
		model: &str,
		system: &str,
		messages: &[Value],
		cancel: &AtomicBool,
		on_chunk: &mut dyn FnMut(String),
	) -> Result<(), String> {
		let body = json!({
			"model": model,
			"max_tokens": 4096,
			"stream": true,
			"system": system,
			"messages": messages,
		});
		let agent = http_agent(STREAM_TIMEOUT);
		let payload = body.to_string();
		let mut response = agent
			.post("https://api.anthropic.com/v1/messages")
			.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
			.header("Accept", stencil_filetype::mime::TEXT_EVENT_STREAM)
			.header("x-api-key", api_key)
			.header("anthropic-version", "2023-06-01")
			.send(payload)
			.map_err(|e| e.to_string())?;
		let status = response.status().as_u16();
		if !(200..300).contains(&status) {
			let msg = response.body_mut().read_to_string().unwrap_or_default();
			return Err(format!("HTTP {status}: {msg}"));
		}
		let reader = BufReader::new(response.body_mut().as_reader());
		for line in reader.lines() {
			if cancel.load(Ordering::Relaxed) {
				return Ok(());
			}
			let line = line.map_err(|e| e.to_string())?;
			if let Some(chunk) = parse_sse_delta(&line) {
				on_chunk(chunk);
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sse_and_ollama_stream_parsers_extract_deltas() {
		assert_eq!(
			parse_sse_delta(r#"data: {"choices":[{"delta":{"content":"fn main()"}}]}"#),
			Some(String::from("fn main()"))
		);
		assert_eq!(parse_sse_delta("data: [DONE]"), None);
		assert_eq!(
			parse_sse_delta(
				r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"let x = 1;"}}"#
			),
			Some(String::from("let x = 1;"))
		);
		assert_eq!(
			parse_ollama_ndjson(r#"{"message":{"role":"assistant","content":"return x;"}}"#),
			Some(String::from("return x;"))
		);
	}
}

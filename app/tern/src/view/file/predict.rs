//! Debounced, cancellable Fill-in-the-Middle (FIM) edit prediction engine.
//!
//! Runs off the UI thread (`stencil_thread`) after a 250 ms typing pause and
//! delivers one or more ghost-text completion candidates to the focused
//! [`stencil_code::CodeView`]. Any new keystroke, caret move, or buffer switch
//! cancels the in-flight request immediately.
//!
//! Supports:
//! - Custom FIM / Ollama endpoints (`files.edit_prediction_endpoint` or
//!   `TERN_FIM_ENDPOINT`: `/api/generate`, `/v1/completions`, or
//!   `/v1/chat/completions`)
//! - Tern's built-in `omp auth-gateway stdio` (Carly's configured providers &
//!   model roles, defaulting to `@smol`)
//! - OpenAI-compatible APIs (`OPENAI_API_KEY`)
//! - Anthropic Messages API (`ANTHROPIC_API_KEY`)
//! - Clean mockable [`PredictProvider`] trait for deterministic unit tests.

use std::{
	collections::VecDeque,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use stencil_code::{CodeView, Document};
// The `omp auth-gateway stdio` handle edit predictions and inline edits
// prefer over other providers.
#[cfg(desktop)]
pub(super) use stencil_git::omp::Omp;
use stencil_textbuf::Rope;

use crate::{session::Pane, settings::Settings, view::Tern};

/// Phones run no omp ([`crate::omp`] is desktop-only): no gateway handle
/// exists there.
#[cfg(all(native, not(desktop)))]
pub(super) enum Omp {}

/// Debounce delay after the last keystroke before requesting a prediction (ms).
pub const DEBOUNCE_MS: f64 = 250.0;
/// Maximum prefix bytes gathered before the caret.
const PREFIX_BYTES: usize = 4_096;
/// Maximum suffix bytes gathered after the caret.
const SUFFIX_BYTES: usize = 2_048;
/// Maximum recent cross-file edit snippets kept for context.
const MAX_RECENT_EDITS: usize = 4;
/// Maximum bytes per recent edit snippet.
const RECENT_SNIPPET_BYTES: usize = 768;

/// Errors returned by a [`PredictProvider`].
#[derive(Debug, thiserror::Error)]
pub enum PredictError {
	/// Request was cancelled by a newer keystroke or caret movement.
	#[error("prediction cancelled")]
	Cancelled,
	/// No prediction provider or API key is configured.
	#[error("no edit prediction provider configured")]
	NoProvider,
	/// HTTP or transport error.
	#[error("prediction request failed: {0}")]
	Http(String),
	/// Unexpected provider response format.
	#[error("unexpected prediction response: {0}")]
	Protocol(String),
	/// `omp` gateway error.
	#[error("omp prediction failed: {0}")]
	Omp(String),
}

/// A recent edit snippet from another open buffer for cross-file awareness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentEdit {
	/// Path of the edited file.
	pub path:     PathBuf,
	/// Language display name.
	pub language: String,
	/// Snippet around the recent edit.
	pub snippet:  String,
}

/// Context gathered around the primary caret for one FIM prediction request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictRequest {
	/// Current file path.
	pub path:         PathBuf,
	/// Language name (e.g. `"Rust"`, `"TypeScript"`, `"Plain Text"`).
	pub language:     String,
	/// Code immediately before the caret.
	pub prefix:       String,
	/// Code immediately after the caret.
	pub suffix:       String,
	/// Caret byte offset when gathered.
	pub caret_byte:   usize,
	/// Document version when gathered.
	pub version:      u64,
	/// Recent edit snippets from other open non-sensitive buffers.
	pub recent_edits: Vec<RecentEdit>,
}

/// Result delivered from a background prediction worker back to the UI thread.
struct PredictOutcome {
	/// File block id that requested the prediction.
	block_id:   u64,
	/// Generation counter to discard stale responses.
	generation: u64,
	/// Document version when requested.
	version:    u64,
	/// Caret byte offset when requested.
	caret_byte: usize,
	/// Completion candidates or error.
	result:     Result<Vec<String>, PredictError>,
}

/// Pending debounced prediction waiting for [`DEBOUNCE_MS`] to elapse.
#[derive(Clone, Copy, Debug)]
struct Pending {
	/// Target file block id.
	block_id:   u64,
	/// Document clock deadline (ms).
	due_ms:     f64,
	/// Generation at schedule time.
	generation: u64,
}

/// Abstraction over FIM / edit-prediction backends (mockable in tests).
pub trait PredictProvider: Send + Sync {
	/// Human-readable provider name (for diagnostics/UI).
	fn name(&self) -> &str;

	/// Generates one or more completion suffix candidates for `req`.
	/// Implementations should check `cancel.load(Ordering::Relaxed)` and bail
	/// early with [`PredictError::Cancelled`] when set.
	///
	/// # Errors
	/// Returns a [`PredictError`] when cancelled, unreachable, or malformed.
	fn predict(
		&self,
		req: &PredictRequest,
		cancel: &AtomicBool,
	) -> Result<Vec<String>, PredictError>;
}

/// Returns `true` when `path` appears to be a secret, key, credential, or
/// environment file that must never be sent to an AI provider.
pub fn is_sensitive_path(path: &Path) -> bool {
	const SENSITIVE_DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", "secrets", "credentials"];
	const SENSITIVE_NAMES: &[&str] = &[
		".env",
		".netrc",
		".npmrc",
		".pypirc",
		".htpasswd",
		"htpasswd",
		"shadow",
		"master.key",
		"credentials",
		"credentials.json",
		"credentials.yaml",
		"credentials.yml",
		"secrets.json",
		"secrets.yaml",
		"secrets.yml",
		"service-account.json",
		"id_rsa",
		"id_ed25519",
		"id_ecdsa",
		"id_dsa",
	];
	const SENSITIVE_EXTS: &[&str] =
		&["pem", "key", "p12", "pfx", "jks", "keystore", "crt", "der", "kdbx", "age", "gpg"];
	const SENSITIVE_SUBSTRS: &[&str] = &[
		"secret",
		"credential",
		"password",
		"passwd",
		"private_key",
		"private-key",
		"privkey",
		"apikey",
		"api_key",
		"api-key",
		"auth_token",
		"access_token",
	];

	for component in path.components() {
		let comp = component.as_os_str().to_string_lossy().to_ascii_lowercase();
		if SENSITIVE_DIRS.contains(&comp.as_str()) {
			return true;
		}
	}

	let Some(name) = path
		.file_name()
		.map(|n| n.to_string_lossy().to_ascii_lowercase())
	else {
		return false;
	};
	if SENSITIVE_NAMES.contains(&name.as_str())
		|| name.starts_with(".env.")
		|| name.ends_with(".env")
	{
		return true;
	}
	if let Some(ext) = path
		.extension()
		.map(|e| e.to_string_lossy().to_ascii_lowercase())
		&& SENSITIVE_EXTS.contains(&ext.as_str())
	{
		return true;
	}
	SENSITIVE_SUBSTRS.iter().any(|needle| name.contains(needle))
}

/// Gathers FIM context around `caret` in `rope`, returning `None` if `path` is
/// sensitive or `rope` is empty.
pub fn gather_context(
	path: &Path,
	language: &str,
	rope: &Rope,
	caret: usize,
	version: u64,
	recent: &[RecentEdit],
) -> Option<PredictRequest> {
	if is_sensitive_path(path) {
		return None;
	}
	let len = rope.len();
	let caret = rope.floor_char(caret.min(len));
	let pre_start = rope.floor_char(caret.saturating_sub(PREFIX_BYTES));
	let suf_end = rope.ceil_char((caret + SUFFIX_BYTES).min(len));
	let prefix = rope.text(pre_start..caret).into_owned();
	let suffix = rope.text(caret..suf_end).into_owned();
	let recent_edits = recent
		.iter()
		.filter(|e| e.path != path && !is_sensitive_path(&e.path))
		.take(MAX_RECENT_EDITS)
		.cloned()
		.collect();
	Some(PredictRequest {
		path: path.to_path_buf(),
		language: language.to_owned(),
		prefix,
		suffix,
		caret_byte: caret,
		version,
		recent_edits,
	})
}

/// Cleans a raw model prediction: strips surrounding code fences or FIM markers
/// and trims any trailing overlap already present at the start of `suffix`.
pub fn clean_prediction(raw: &str, suffix: &str) -> Option<String> {
	let mut s = raw.trim_matches('\0');
	// Strip surrounding markdown code fences if a chat model wrapped its reply.
	let trimmed_nl = s.trim_start_matches(['\r', '\n']);
	if let Some(after_open) = trimmed_nl.strip_prefix("```")
		&& let Some((_, body)) = after_open.split_once('\n')
	{
		s = body;
		if let Some(before) = s.trim_end().strip_suffix("```") {
			s = before
				.strip_suffix("\r\n")
				.or_else(|| before.strip_suffix('\n'))
				.unwrap_or(before);
		}
	}
	let cleaned = strip_markers(s);
	let cleaned = trim_suffix_overlap(&cleaned, suffix);
	if cleaned.is_empty() {
		None
	} else {
		Some(cleaned)
	}
}

fn strip_markers(s: &str) -> String {
	let mut out = s.to_owned();
	for marker in [
		"<|fim_middle|>",
		"<|fim_suffix|>",
		"<|fim_prefix|>",
		"<|endoftext|>",
		"<|file_sep|>",
		"<COMPLETION>",
		"</COMPLETION>",
	] {
		if out.contains(marker) {
			out = out.replace(marker, "");
		}
	}
	out
}

/// Removes trailing text from `completion` that duplicates the immediate
/// non-whitespace prefix of `suffix` (e.g. closing `);` already after caret).
fn trim_suffix_overlap(completion: &str, suffix: &str) -> String {
	let first_suffix_line = suffix
		.split_once('\n')
		.map_or(suffix, |(head, _)| head)
		.trim_end_matches('\r');
	if first_suffix_line.is_empty() || completion.is_empty() {
		return completion.to_owned();
	}
	// Only trim overlap if the completion is single-line or ends on the same
	// line.
	let max_overlap = completion.len().min(first_suffix_line.len()).min(64);
	for overlap in (1..=max_overlap).rev() {
		let comp_start = completion.len() - overlap;
		if completion.is_char_boundary(comp_start)
			&& first_suffix_line.is_char_boundary(overlap)
			&& completion[comp_start..] == first_suffix_line[..overlap]
		{
			return completion[..comp_start].to_owned();
		}
	}
	completion.to_owned()
}

/// Builds the system + user prompt pair for chat-based FIM models.
pub fn build_fim_prompt(req: &PredictRequest) -> (&'static str, String) {
	let system = "You are a fast code edit-prediction engine. Complete the code immediately at \
	              <CURSOR> using the prefix and suffix. Output ONLY the exact text to insert at \
	              <CURSOR> with no explanation, no surrounding markdown fences, and no repetition \
	              of text already before or after <CURSOR>.";
	let mut user = String::with_capacity(req.prefix.len() + req.suffix.len() + 512);
	if !req.recent_edits.is_empty() {
		user.push_str("Recent edits in other open files:\n");
		for edit in &req.recent_edits {
			user.push_str("--- ");
			user.push_str(&edit.path.to_string_lossy());
			user.push_str(" (");
			user.push_str(&edit.language);
			user.push_str(") ---\n");
			user.push_str(&edit.snippet);
			if !edit.snippet.ends_with('\n') {
				user.push('\n');
			}
		}
		user.push('\n');
	}
	user.push_str("File: ");
	user.push_str(&req.path.to_string_lossy());
	user.push_str(" (");
	user.push_str(&req.language);
	user.push_str(")\n\n");
	user.push_str(&req.prefix);
	user.push_str("<CURSOR>");
	user.push_str(&req.suffix);
	(system, user)
}

/// Window-owned edit prediction coordinator stored in [`super::Files`].
pub struct PredictEngine {
	/// Monotonic generation counter; bumped on every schedule/cancel.
	generation:        Arc<AtomicU64>,
	/// Pending debounced trigger, if any.
	pending:           Option<Pending>,
	/// Cancel flag for the currently running background worker, if any.
	active_cancel:     Option<Arc<AtomicBool>>,
	/// File block id the currently running background worker serves, if any.
	active_block:      Option<u64>,
	/// Recent edit snippets from open buffers (newest first).
	recent_edits:      VecDeque<RecentEdit>,
	/// Sender handed to background workers.
	tx:                flume::Sender<PredictOutcome>,
	/// Receiver drained on the UI thread in [`tick`].
	rx:                flume::Receiver<PredictOutcome>,
	/// Optional injected provider (used by tests or custom plugins).
	provider_override: Option<Arc<dyn PredictProvider>>,
	/// Shared native `omp auth-gateway stdio` handle (lazy-initialized).
	#[cfg(native)]
	omp:               Option<Omp>,
}

impl Default for PredictEngine {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self {
			generation: Arc::new(AtomicU64::new(0)),
			pending: None,
			active_cancel: None,
			active_block: None,
			recent_edits: VecDeque::with_capacity(MAX_RECENT_EDITS + 1),
			tx,
			rx,
			provider_override: None,
			#[cfg(native)]
			omp: None,
		}
	}
}

impl PredictEngine {
	/// Installs a custom/mock provider (for deterministic testing).
	pub fn set_provider(&mut self, provider: Option<Arc<dyn PredictProvider>>) {
		self.provider_override = provider;
	}

	/// Records a recent edit snippet around `caret` for cross-file context.
	/// Sensitive files and empty buffers are skipped and drop any stale entry.
	pub fn note_edit(&mut self, path: &Path, language: &str, rope: &Rope, caret: usize) {
		if is_sensitive_path(path) || rope.is_empty() {
			self.recent_edits.retain(|e| e.path != path);
			return;
		}
		let half = RECENT_SNIPPET_BYTES / 2;
		let start = rope.floor_char(caret.saturating_sub(half));
		let end = rope.ceil_char((caret + half).min(rope.len()));
		let snippet = rope.text(start..end).into_owned();
		self.recent_edits.retain(|e| e.path != path);
		self.recent_edits.push_front(RecentEdit {
			path: path.to_path_buf(),
			language: language.to_owned(),
			snippet,
		});
		while self.recent_edits.len() > MAX_RECENT_EDITS {
			self.recent_edits.pop_back();
		}
	}

	/// Drops recent-edit snippets whose path no longer matches `keep`.
	pub fn retain_recent_edits(&mut self, keep: impl Fn(&Path) -> bool) {
		self.recent_edits.retain(|edit| keep(&edit.path));
	}

	/// Forgets all recent-edit snippets.
	pub fn clear_recent_edits(&mut self) {
		self.recent_edits.clear();
	}

	/// Cancels any pending debounce timer and in-flight worker request.
	pub fn cancel(&mut self) -> u64 {
		self.pending = None;
		self.active_block = None;
		if let Some(flag) = self.active_cancel.take() {
			flag.store(true, Ordering::Relaxed);
		}
		self.generation.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// Cancels a pending or in-flight prediction only when it belongs to
	/// `block_id`.
	pub fn cancel_block(&mut self, block_id: u64) {
		if self
			.pending
			.is_some_and(|pending| pending.block_id == block_id)
			|| self.active_block == Some(block_id)
		{
			self.cancel();
		}
	}

	/// Schedules a debounced prediction for `block_id` [`DEBOUNCE_MS`] after
	/// `now`, cancelling any prior pending or in-flight request.
	pub fn schedule(&mut self, block_id: u64, now: f64) {
		let generation = self.cancel();
		self.pending = Some(Pending { block_id, due_ms: now + DEBOUNCE_MS, generation });
	}

	/// Whether a debounced prediction is waiting for its pause to elapse.
	#[cfg(all(test, unix))]
	pub(super) const fn has_pending(&self) -> bool {
		self.pending.is_some()
	}

	/// Whether a background prediction worker is running.
	#[cfg(all(test, unix))]
	pub(super) const fn has_active(&self) -> bool {
		self.active_block.is_some()
	}

	/// Whether a worker outcome is waiting to be drained.
	#[cfg(all(test, unix))]
	pub(super) fn has_queued(&self) -> bool {
		!self.rx.is_empty()
	}

	/// Returns the recent edit snippets as a sliceable Vec.
	pub fn recent_edits(&self) -> Vec<RecentEdit> {
		self.recent_edits.iter().cloned().collect()
	}

	/// Resolves the active provider from `provider_override` or `settings`.
	fn resolve_provider(&mut self, settings: &Settings) -> Option<Arc<dyn PredictProvider>> {
		if let Some(p) = &self.provider_override {
			return Some(Arc::clone(p));
		}
		#[cfg(native)]
		{
			resolve_native_provider(settings, &mut self.omp)
		}
		#[cfg(wasm)]
		{
			let _ = settings;
			None
		}
	}

	/// Spawns a cancellable worker thread for `req` under `(block_id,
	/// generation)`.
	fn dispatch(
		&mut self,
		provider: Arc<dyn PredictProvider>,
		block_id: u64,
		generation: u64,
		req: PredictRequest,
		wake: stencil_thread::Wake,
	) {
		let cancel = Arc::new(AtomicBool::new(false));
		if let Some(prev) = self.active_cancel.replace(Arc::clone(&cancel)) {
			prev.store(true, Ordering::Relaxed);
		}
		self.active_block = Some(block_id);
		let tx = self.tx.clone();
		let version = req.version;
		let caret_byte = req.caret_byte;
		#[cfg(native)]
		{
			let spawned = stencil_thread::Builder::new("tern-predict", stencil_thread::Qos::User)
				.spawn(move || {
					let result = run_provider(&*provider, &req, &cancel);
					let _ =
						tx.send(PredictOutcome { block_id, generation, version, caret_byte, result });
					wake.wake();
				});
			if let Err(error) = spawned {
				self.active_cancel = None;
				self.active_block = None;
				tracing::warn!(%error, "could not start edit prediction worker");
			}
		}
		#[cfg(wasm)]
		{
			let result = run_provider(&*provider, &req, &cancel);
			let _ = tx.send(PredictOutcome { block_id, generation, version, caret_byte, result });
			wake.wake();
		}
	}
}

/// Runs `provider` and cleans/deduplicates its completion candidates.
fn run_provider(
	provider: &dyn PredictProvider,
	req: &PredictRequest,
	cancel: &AtomicBool,
) -> Result<Vec<String>, PredictError> {
	if cancel.load(Ordering::Relaxed) {
		return Err(PredictError::Cancelled);
	}
	let raw = provider.predict(req, cancel)?;
	if cancel.load(Ordering::Relaxed) {
		return Err(PredictError::Cancelled);
	}
	let mut cleaned = Vec::with_capacity(raw.len());
	for candidate in raw {
		if let Some(text) = clean_prediction(&candidate, &req.suffix)
			&& !cleaned.contains(&text)
		{
			cleaned.push(text);
		}
	}
	Ok(cleaned)
}

/// Whether block `id` is the focused code view in a focused window.
fn active_for_prediction(app: &Tern, id: u64) -> bool {
	app.session.window_focused
		&& app
			.session
			.pane(id)
			.and_then(Pane::file)
			.is_some_and(|block| block.mode.is_code())
		&& super::focused(app) == Some(id)
		&& super::views::code_handle(app, id)
			.and_then(|code| code.view(&app.ui))
			.is_some_and(|view| view.focused(&app.ui))
}

/// Schedules a debounced edit prediction after a local edit on file block `id`.
pub fn on_edited(app: &mut Tern, id: u64) {
	let snapshot = snapshot_for_block(app, id);
	if snapshot
		.as_ref()
		.is_some_and(|(path, ..)| is_sensitive_path(path))
	{
		app.files.predict.cancel_block(id);
		return;
	}
	// Record cross-file context only while predictions are enabled.
	if app.session.settings.files.edit_predictions
		&& let Some((path, lang, rope, caret)) = &snapshot
	{
		app.files.predict.note_edit(path, lang, rope, *caret);
	}
	// An edit outside the focused code view does not disturb that view's
	// pending prediction.
	if !active_for_prediction(app, id) {
		app.files.predict.cancel_block(id);
		return;
	}
	// An edit that keeps a suggestion on screen (accepting one word, typing
	// through a ghost) leaves the remainder alone instead of replacing it
	// after the pause.
	let has_ghost = super::views::code_handle(app, id)
		.and_then(|code| code.view(&app.ui))
		.is_some_and(CodeView::has_ghost);
	if !app.session.settings.files.edit_predictions || has_ghost || snapshot.is_none() {
		app.files.predict.cancel_block(id);
		return;
	}
	let now = app.ui.now;
	app.files.predict.schedule(id, now);
	app.ui.wake_at(now + DEBOUNCE_MS);
}

/// Cancels any pending or in-flight prediction when the selection moves.
///
/// An edit's own selection echo is emitted as
/// [`stencil_code::CodeAction::SelectionSynced`] and does not reach this hook;
/// real caret moves, folds, clicks, and other selection changes cancel the
/// pending request.
pub fn on_selection_changed(app: &mut Tern, id: u64) {
	app.files.predict.cancel_block(id);
}

/// Cancels any pending or in-flight prediction.
pub fn cancel(app: &mut Tern) {
	app.files.predict.cancel();
}

/// Cancels any pending or in-flight prediction when block `id` loses focus.
pub fn on_blur(app: &mut Tern, id: u64) {
	app.files.predict.cancel_block(id);
}

/// Drops recent-edit snippets for files that are no longer open.
pub(in crate::view) fn prune_recent_edits(app: &mut Tern) {
	let open: Vec<PathBuf> = app
		.session
		.panes
		.iter()
		.filter_map(|pane| pane.file().map(|block| block.file.path.clone()))
		.collect();
	app.files
		.predict
		.retain_recent_edits(|path| open.iter().any(|p| p == path));
}

/// Cancels any pending or in-flight prediction when IME composition starts.
pub fn on_preedit(app: &mut Tern, id: u64) {
	app.files.predict.cancel_block(id);
}

/// Cancels predictions and drops ghost text when the window loses focus. An
/// open IME composition stays with the input method, like text fields.
pub fn on_window_blur(app: &mut Tern) {
	cancel(app);
	let Some(id) = super::focused(app) else {
		return;
	};
	let Some(code) = super::views::code_handle(app, id) else {
		return;
	};
	let doc_rc = app.files.doc_of_block(id).and_then(|d| d.text.clone());
	if let Some(doc_rc) = doc_rc {
		let doc = doc_rc.borrow();
		code.with_view(&mut app.ui, |ui, code| {
			let _ = code.clear_ghost_text(ui, &doc);
		});
	}
}

/// The caret byte of `view` when it has one empty selection.
fn single_caret(view: &CodeView) -> Option<usize> {
	let sels = view.selections();
	(sels.len() == 1 && sels.primary().is_empty()).then_some(sels.primary().head)
}

/// Immediately triggers an edit prediction for the focused code view (`⌥\` or
/// Command Palette `Trigger Edit Prediction`).
pub fn trigger_now(app: &mut Tern) {
	let Some(id) = super::focused(app) else {
		return;
	};
	if !app.session.window_focused {
		return;
	}
	if !app
		.session
		.pane(id)
		.and_then(Pane::file)
		.is_some_and(|block| block.mode.is_code())
	{
		return;
	}
	if let Some(code) = super::views::code_handle(app, id) {
		code.focus(&mut app.ui);
	}
	let generation = app.files.predict.cancel();
	dispatch_for_block(app, id, generation, true);
}

/// Toggles `files.edit_predictions`, saves settings, and clears ghost text when
/// turned off.
pub fn toggle(app: &mut Tern) {
	let enabled = {
		let files = &mut app.session.settings.files;
		files.edit_predictions = !files.edit_predictions;
		files.edit_predictions
	};
	app.session.save_settings();
	settings_changed(app);
	let title = if enabled {
		stencil_i18n::tr!("files_carly.editor.prediction_enabled")
	} else {
		stencil_i18n::tr!("files_carly.editor.prediction_disabled")
	};
	stencil_kit::toast(&mut app.ui, &title, "");
}

/// Clears all visible ghost text after prediction settings change.
fn clear_ghosts(app: &mut Tern) {
	let ids: Vec<u64> = app
		.stage
		.registered_entries::<stencil_editor::FileHandle>()
		.map(|(id, _)| id)
		.collect();
	for id in ids {
		let text = app.files.doc_of_block(id).and_then(|d| d.text.clone());
		if let (Some(code), Some(doc)) = (super::views::code_handle(app, id), text) {
			code.with_view(&mut app.ui, |ui, code| code.clear_ghost_text(ui, &doc.borrow()));
		}
	}
}

/// Cancels prediction work after the feature or its provider settings change.
pub fn settings_changed(app: &mut Tern) {
	app.files.predict.cancel();
	if !app.session.settings.files.edit_predictions {
		app.files.predict.clear_recent_edits();
	}
	clear_ghosts(app);
}

/// Advances the prediction engine each frame: fires due debounced requests and
/// applies landed predictions to their code views.
pub fn tick(app: &mut Tern) -> bool {
	let now = app.ui.now;
	// 1. Check debounced pending trigger.
	if let Some(pending) = app.files.predict.pending {
		if now >= pending.due_ms {
			app.files.predict.pending = None;
			if app.session.settings.files.edit_predictions
				&& active_for_prediction(app, pending.block_id)
			{
				dispatch_for_block(app, pending.block_id, pending.generation, false);
			}
		} else {
			app.ui.wake_at(pending.due_ms);
		}
	}

	// 2. Drain finished predictions.
	let current_gen = app.files.predict.generation.load(Ordering::Relaxed);
	let landed: Vec<PredictOutcome> = app.files.predict.rx.try_iter().collect();
	let mut changed = false;
	for outcome in landed {
		if outcome.generation != current_gen {
			continue;
		}
		app.files.predict.active_cancel = None;
		app.files.predict.active_block = None;
		match outcome.result {
			Ok(candidates) if !candidates.is_empty() => {
				let doc_rc = app
					.files
					.doc_of_block(outcome.block_id)
					.and_then(|d| d.text.clone());
				let (Some(doc_rc), Some(code)) =
					(doc_rc, super::views::code_handle(app, outcome.block_id))
				else {
					continue;
				};
				let doc = doc_rc.borrow();
				let focused = app.session.window_focused
					&& app.session.settings.files.edit_predictions
					&& app
						.session
						.pane(outcome.block_id)
						.and_then(Pane::file)
						.is_some_and(|block| block.mode.is_code())
					&& super::focused(app) == Some(outcome.block_id);
				let applied = code
					.with_view(&mut app.ui, |ui, code| {
						if !focused
							|| !code.focused(ui)
							|| doc.version != outcome.version
							|| code.has_inline_ai()
							|| code.snippet_active()
							|| code.has_preedit()
							|| code.selections().len() != 1
							|| !code.selections().primary().is_empty()
							|| code.selections().primary().head != outcome.caret_byte
						{
							return false;
						}
						code.set_ghost_candidates(ui, &doc, candidates);
						true
					})
					.unwrap_or(false);
				changed |= applied;
			},
			Ok(_) => {},
			Err(PredictError::Cancelled) => {},
			Err(error) => {
				tracing::debug!(%error, "edit prediction skipped");
			},
		}
	}
	changed
}

/// Gathers context and dispatches a prediction for file block `id`.
fn dispatch_for_block(app: &mut Tern, id: u64, generation: u64, interactive: bool) {
	let Some((path, lang, rope, caret, version)) = snapshot_with_version(app, id) else {
		return;
	};
	if is_sensitive_path(&path) {
		if interactive {
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Info,
				&stencil_i18n::tr!("files_carly.editor.prediction_blocked"),
				&stencil_i18n::tr!("files_carly.editor.sensitive"),
			);
		}
		return;
	}
	prune_recent_edits(app);
	let recent = app.files.predict.recent_edits();
	let Some(req) = gather_context(&path, &lang, &rope, caret, version, &recent) else {
		return;
	};
	let settings = app.session.settings.clone();
	let Some(provider) = app.files.predict.resolve_provider(&settings) else {
		if interactive {
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Info,
				&stencil_i18n::tr!("files_carly.editor.prediction_no_provider"),
				&stencil_i18n::tr!("files_carly.editor.prediction_configure"),
			);
		}
		return;
	};
	let wake = app.files.waker.clone();
	tracing::debug!(block = id, provider = provider.name(), "dispatching edit prediction");
	app.files
		.predict
		.dispatch(provider, id, generation, req, wake);
}

fn snapshot_for_block(app: &Tern, id: u64) -> Option<(PathBuf, String, Rope, usize)> {
	let (path, lang, rope, caret, _) = snapshot_with_version(app, id)?;
	Some((path, lang, rope, caret))
}

fn snapshot_with_version(app: &Tern, id: u64) -> Option<(PathBuf, String, Rope, usize, u64)> {
	let block = app.session.pane(id).and_then(Pane::file)?;
	if !block.mode.is_code() {
		return None;
	}
	let doc_rc = app.files.doc_of_block(id)?.text.clone()?;
	let code = super::views::code_handle(app, id)?;
	let view = code.view(&app.ui)?;
	if view.has_inline_ai() || view.snippet_active() || view.has_preedit() {
		return None;
	}
	let caret = single_caret(view)?;
	let doc = doc_rc.borrow();
	if doc.read_only() {
		return None;
	}
	let lang = language_of(&doc);
	Some((block.file.path.clone(), lang, doc.text.snapshot(), caret, doc.version))
}

fn language_of(doc: &Document) -> String {
	Path::new(&doc.meta.path)
		.extension()
		.and_then(|e| e.to_str())
		.map_or_else(|| String::from("text"), str::to_owned)
}

// ---------- Native providers (omp gateway, OpenAI-compatible/Ollama,
// Anthropic)

#[cfg(native)]
mod native_providers {
	use std::{
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
		time::Duration,
	};

	use serde_json::{Value, json};

	use super::{Omp, PredictError, PredictProvider, PredictRequest, build_fim_prompt};
	use crate::settings::Settings;

	/// Timeout for a single edit-prediction request.
	const PREDICT_TIMEOUT: Duration = Duration::from_secs(12);

	/// Builds a shared `ureq` HTTP agent on Tern's thread-managed resolver.
	pub(crate) fn http_agent(timeout: Duration) -> ureq::Agent {
		let config = stencil_thread::ureq::config()
			.timeout_global(Some(timeout))
			.timeout_connect(Some(Duration::from_secs(5)))
			.http_status_as_error(false)
			.build();
		stencil_thread::ureq::agent(config)
	}

	/// Resolves the best available native provider from settings + environment.
	pub(super) fn resolve_native_provider(
		settings: &Settings,
		omp_slot: &mut Option<Omp>,
	) -> Option<Arc<dyn PredictProvider>> {
		let endpoint = settings.files.edit_prediction_endpoint.trim();
		let env_endpoint = std::env::var("TERN_FIM_ENDPOINT").unwrap_or_default();
		let custom_url = if !endpoint.is_empty() {
			Some(endpoint.to_owned())
		} else if !env_endpoint.trim().is_empty() {
			Some(env_endpoint.trim().to_owned())
		} else {
			None
		};
		let configured_model = settings.files.edit_prediction_model.trim().to_owned();

		if let Some(url) = custom_url {
			let api_key = std::env::var("TERN_FIM_API_KEY")
				.ok()
				.or_else(|| std::env::var("OPENAI_API_KEY").ok())
				.filter(|k| !k.trim().is_empty());
			let model = if configured_model.is_empty() {
				String::from("qwen2.5-coder")
			} else {
				configured_model
			};
			return Some(Arc::new(OpenAiCompatProvider { url, model, api_key }));
		}

		// Prefer Tern's built-in `omp auth-gateway stdio` (Carly's sign-ins &
		// model roles).
		#[cfg(not(desktop))]
		let _ = omp_slot;
		#[cfg(desktop)]
		if crate::omp::command().is_some() {
			let omp = omp_slot
				.get_or_insert_with(|| Omp::new(crate::omp::command))
				.clone();
			let model = if configured_model.is_empty() {
				settings.carly.model().to_owned()
			} else {
				configured_model
			};
			return Some(Arc::new(OmpProvider { omp, model }));
		}

		if let Ok(api_key) = std::env::var("OPENAI_API_KEY")
			&& !api_key.trim().is_empty()
		{
			let base = std::env::var("OPENAI_BASE_URL")
				.ok()
				.filter(|s| !s.trim().is_empty())
				.unwrap_or_else(|| String::from("https://api.openai.com/v1"));
			let url = format!("{}/chat/completions", base.trim_end_matches('/'));
			let model = if configured_model.is_empty() {
				String::from("gpt-4o-mini")
			} else {
				configured_model
			};
			return Some(Arc::new(OpenAiCompatProvider { url, model, api_key: Some(api_key) }));
		}

		if let Ok(api_key) = std::env::var("ANTHROPIC_API_KEY")
			&& !api_key.trim().is_empty()
		{
			let model = if configured_model.is_empty() {
				String::from("claude-3-5-haiku-latest")
			} else {
				configured_model
			};
			return Some(Arc::new(AnthropicProvider { api_key, model }));
		}

		None
	}

	/// Prediction provider backed by Tern's `omp auth-gateway stdio`.
	#[cfg(desktop)]
	struct OmpProvider {
		omp:   Omp,
		model: String,
	}

	#[cfg(desktop)]
	impl PredictProvider for OmpProvider {
		fn name(&self) -> &str {
			"omp"
		}

		fn predict(
			&self,
			req: &PredictRequest,
			cancel: &AtomicBool,
		) -> Result<Vec<String>, PredictError> {
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			let (system, user) = build_fim_prompt(req);
			let body = json!({
				"model": self.model,
				"stream": false,
				"max_tokens": 256,
				"temperature": 0.1,
				"messages": [
					{ "role": "system", "content": system },
					{ "role": "user", "content": user },
				],
			});
			let reply = self
				.omp
				.post("/v1/chat/completions", &body, PREDICT_TIMEOUT)
				.map_err(|e| PredictError::Omp(e.to_string()))?;
			extract_openai_choices(&reply)
		}
	}

	/// OpenAI-compatible / Ollama FIM provider.
	///
	/// Supports:
	/// - Ollama native FIM (`/api/generate` with `prompt` + `suffix`)
	/// - OpenAI legacy FIM (`/v1/completions` with `prompt` + `suffix`)
	/// - OpenAI chat completions (`/v1/chat/completions`)
	struct OpenAiCompatProvider {
		url:     String,
		model:   String,
		api_key: Option<String>,
	}

	impl PredictProvider for OpenAiCompatProvider {
		fn name(&self) -> &str {
			"openai-fim"
		}

		fn predict(
			&self,
			req: &PredictRequest,
			cancel: &AtomicBool,
		) -> Result<Vec<String>, PredictError> {
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			let is_ollama_generate = self.url.ends_with("/api/generate");
			let is_completions =
				self.url.ends_with("/completions") && !self.url.ends_with("/chat/completions");
			let body = if is_ollama_generate {
				json!({
					"model": self.model,
					"prompt": req.prefix,
					"suffix": req.suffix,
					"stream": false,
					"options": { "temperature": 0.1, "num_predict": 256 },
				})
			} else if is_completions {
				json!({
					"model": self.model,
					"prompt": req.prefix,
					"suffix": req.suffix,
					"max_tokens": 256,
					"temperature": 0.1,
					"stream": false,
				})
			} else {
				let (system, user) = build_fim_prompt(req);
				json!({
					"model": self.model,
					"stream": false,
					"max_tokens": 256,
					"temperature": 0.1,
					"messages": [
						{ "role": "system", "content": system },
						{ "role": "user", "content": user },
					],
				})
			};

			let agent = http_agent(PREDICT_TIMEOUT);
			let mut builder = agent
				.post(&self.url)
				.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
				.header("Accept", stencil_filetype::mime::APPLICATION_JSON);
			if let Some(key) = &self.api_key {
				builder = builder.header("Authorization", &format!("Bearer {key}"));
			}
			let payload = body.to_string();
			let mut response = builder
				.send(payload)
				.map_err(|e| PredictError::Http(e.to_string()))?;
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			let status = response.status().as_u16();
			let text = response
				.body_mut()
				.read_to_string()
				.map_err(|e| PredictError::Http(e.to_string()))?;
			if !(200..300).contains(&status) {
				return Err(PredictError::Http(format!("HTTP {status}: {text}")));
			}
			let parsed: Value =
				serde_json::from_str(&text).map_err(|e| PredictError::Protocol(e.to_string()))?;
			if is_ollama_generate {
				let resp = parsed
					.get("response")
					.and_then(Value::as_str)
					.map(str::to_owned)
					.into_iter()
					.collect();
				Ok(resp)
			} else {
				extract_openai_choices(&parsed)
			}
		}
	}

	/// Anthropic Messages API prediction provider.
	struct AnthropicProvider {
		api_key: String,
		model:   String,
	}

	impl PredictProvider for AnthropicProvider {
		fn name(&self) -> &str {
			"anthropic"
		}

		fn predict(
			&self,
			req: &PredictRequest,
			cancel: &AtomicBool,
		) -> Result<Vec<String>, PredictError> {
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			let (system, user) = build_fim_prompt(req);
			let body = json!({
				"model": self.model,
				"max_tokens": 256,
				"temperature": 0.1,
				"system": system,
				"messages": [
					{ "role": "user", "content": user },
				],
			});
			let agent = http_agent(PREDICT_TIMEOUT);
			let payload = body.to_string();
			let mut response = agent
				.post("https://api.anthropic.com/v1/messages")
				.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
				.header("x-api-key", &self.api_key)
				.header("anthropic-version", "2023-06-01")
				.send(payload)
				.map_err(|e| PredictError::Http(e.to_string()))?;
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			let status = response.status().as_u16();
			let text = response
				.body_mut()
				.read_to_string()
				.map_err(|e| PredictError::Http(e.to_string()))?;
			if !(200..300).contains(&status) {
				return Err(PredictError::Http(format!("HTTP {status}: {text}")));
			}
			let parsed: Value =
				serde_json::from_str(&text).map_err(|e| PredictError::Protocol(e.to_string()))?;
			let out = parsed
				.get("content")
				.and_then(Value::as_array)
				.map(|items| {
					items
						.iter()
						.filter_map(|item| item.get("text").and_then(Value::as_str))
						.collect::<String>()
				})
				.filter(|s| !s.is_empty())
				.into_iter()
				.collect();
			Ok(out)
		}
	}

	/// Extracts completion text candidates from OpenAI chat or text completion
	/// JSON responses.
	fn extract_openai_choices(reply: &Value) -> Result<Vec<String>, PredictError> {
		let Some(choices) = reply.get("choices").and_then(Value::as_array) else {
			return Err(PredictError::Protocol(String::from("missing choices array")));
		};
		let mut out = Vec::with_capacity(choices.len());
		for choice in choices {
			let text = choice
				.pointer("/message/content")
				.or_else(|| choice.get("text"))
				.and_then(Value::as_str);
			if let Some(s) = text
				&& !s.is_empty()
			{
				out.push(s.to_owned());
			}
		}
		Ok(out)
	}
}

#[cfg(native)]
pub(crate) use native_providers::http_agent;
#[cfg(native)]
use native_providers::resolve_native_provider;

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;

	#[test]
	fn privacy_guard_blocks_sensitive_files_and_allows_source_code() {
		assert!(is_sensitive_path(Path::new("/repo/.env")));
		assert!(is_sensitive_path(Path::new("/repo/.env.local")));
		assert!(is_sensitive_path(Path::new("/repo/.env.production")));
		assert!(is_sensitive_path(Path::new("/home/u/server.pem")));
		assert!(is_sensitive_path(Path::new("/home/u/tls/private.key")));
		assert!(is_sensitive_path(Path::new("/repo/config/db_secret.toml")));
		assert!(is_sensitive_path(Path::new("/repo/aws_credentials.json")));
		assert!(is_sensitive_path(Path::new("/home/u/.ssh/id_ed25519")));
		assert!(is_sensitive_path(Path::new("/home/u/.aws/config")));
		assert!(is_sensitive_path(Path::new("/repo/secrets/app.yaml")));

		// Normal source files — including files named `tokens.rs` — must be
		// allowed.
		assert!(!is_sensitive_path(Path::new("/repo/src/main.rs")));
		assert!(!is_sensitive_path(Path::new("/repo/src/lexer/tokens.rs")));
		assert!(!is_sensitive_path(Path::new("/repo/src/env_config.rs")));
		assert!(!is_sensitive_path(Path::new("/repo/Cargo.toml")));
	}

	#[test]
	fn clean_prediction_strips_fences_markers_and_suffix_overlap() {
		assert_eq!(
			clean_prediction("```rust\nlet x = 42;\n```", ""),
			Some(String::from("let x = 42;"))
		);
		assert_eq!(clean_prediction("<|fim_middle|>foo(bar)", ")"), Some(String::from("foo(bar")));
		assert_eq!(clean_prediction("x + 1);", ");\nnext();"), Some(String::from("x + 1")));
		assert_eq!(clean_prediction(");", ");"), None);
	}

	#[test]
	fn gather_context_filters_sensitive_current_and_recent_files() {
		let rope = Rope::from("fn add(a: i32, b: i32) -> i32 {\n\ta + \n}\n");
		let caret = rope.line_to_byte(1) + 5;
		let recent = vec![
			RecentEdit {
				path:     PathBuf::from("/repo/.env"),
				language: String::from("env"),
				snippet:  String::from("API_KEY=supersecret"),
			},
			RecentEdit {
				path:     PathBuf::from("/repo/src/math.rs"),
				language: String::from("rs"),
				snippet:  String::from("pub fn mul(a: i32, b: i32) -> i32 { a * b }"),
			},
		];
		assert!(gather_context(Path::new("/repo/.env"), "env", &rope, caret, 1, &recent).is_none());
		let req = gather_context(Path::new("/repo/src/lib.rs"), "rs", &rope, caret, 1, &recent)
			.expect("non-sensitive file gathers context");
		assert_eq!(req.prefix, "fn add(a: i32, b: i32) -> i32 {\n\ta + ");
		assert_eq!(req.suffix, "\n}\n");
		assert_eq!(req.recent_edits.len(), 1);
		assert_eq!(req.recent_edits[0].path, PathBuf::from("/repo/src/math.rs"));
	}

	struct MockProvider {
		reply: Vec<String>,
	}

	impl PredictProvider for MockProvider {
		fn name(&self) -> &str {
			"mock"
		}

		fn predict(
			&self,
			_req: &PredictRequest,
			cancel: &AtomicBool,
		) -> Result<Vec<String>, PredictError> {
			if cancel.load(Ordering::Relaxed) {
				return Err(PredictError::Cancelled);
			}
			Ok(self.reply.clone())
		}
	}

	#[test]
	fn mock_provider_respects_cancellation_and_deduplicates() {
		let provider = MockProvider {
			reply: vec![String::from("b);"), String::from("b);"), String::from("b + 1);")],
		};
		let rope = Rope::from("let x = add(a, );");
		let req = gather_context(Path::new("/repo/a.rs"), "rs", &rope, 15, 1, &[]).unwrap();
		let cancel = AtomicBool::new(false);
		let res = run_provider(&provider, &req, &cancel).unwrap();
		assert_eq!(res, vec![String::from("b"), String::from("b + 1")]);
		cancel.store(true, Ordering::Relaxed);
		assert!(matches!(run_provider(&provider, &req, &cancel), Err(PredictError::Cancelled)));
	}
}

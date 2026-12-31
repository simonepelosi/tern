//! Window-side Language Server Protocol (LSP) UX:
//! - Host configuration and server lifecycle for installed language servers
//! - Diagnostics feeding `CodeView::set_diagnostics`
//! - Inlay hints feeding `CodeView::set_inlay_hints`
//! - Semantic tokens feeding `CodeView::set_semantic_tokens`
//! - Fuzzy-filtered autocomplete popup (`Ctrl+Space` or trigger characters)
//! - Hover documentation popover (350ms dwell or `LspHover`)
//! - Signature help bar while typing inside `(...)`
//! - `⌘`-click & `F12` Go to Definition / Type Definition / Implementation
//! - Find References peek list (`⇧F12`)
//! - Code Actions quick-fix popup (`⌘.`)
//! - Rename Symbol inline input (`F2`) applying multi-file `WorkspaceEdit` via
//!   hub
//! - Document Formatting (`⌥⇧F`)
//! - The widget bar's focused language server status

pub(super) mod hover;
pub(super) mod words;

use serde_json::{Value, json};
use stencil_code::{
	Diagnostic as CodeDiag, InlayHint as CodeInlay, InlayKind, InlayTooltip, Severity,
};
use stencil_hash::HashMap;
use stencil_highlight::Token;
use stencil_i18n::tr;
use stencil_kit::{
	Completion as CompletionView, ListboxAction, ListboxReveal, ListboxRow, MenuItem, ToastLevel,
	toast_level,
};
use stencil_lsp::{
	LspConfig, ServerStatus,
	position::{lsp_range_to_byte, text_edits_to_changeset},
	registry::{ServerPreference, language_id, preferred_server},
	types::{
		CodeActionOrCommand, CompletionContext, CompletionItem, CompletionList,
		CompletionTriggerKind, DiagnosticSeverity, Documentation, InlayHintLabel, Location,
		PrepareRenameResponse, ServerCapabilities, SignatureHelp, TextEdit, WorkspaceEdit,
		completion_kind_tag,
	},
	uri::uri_to_path,
};
use stencil_textbuf::{EditKind, fuzzy, segment::identifier_at};
use stencil_ui::{
	Document, Key, KeyPress, Modifiers, NodeId, RetainedComponent, Tag, css::Property as P, gfx, ui,
};

use super::*;
use crate::{
	files::wire::{LspDiagnostic, LspInlay, LspSemantic},
	view::commands::Command,
};

const LSP: Sheet = sheet!("../../../styles/lsp.css");
const POPUP_SHEET: Option<(&str, &Sheet)> = Some(("tn-lsp", &LSP));

/// Maximum completion candidates rendered in the autocomplete list.
const MAX_COMPLETIONS: usize = 40;

/// What a pending `Files::lsp_request` ticket is waiting for.
#[derive(Clone, Debug)]
enum Pending {
	/// The active completion query, synchronized with the hub before sending.
	Completion,
	/// Resolving an item (documentation, detail and possibly import edits).
	CompletionResolve { index: usize },
	/// The current hover target's documentation.
	Hover,
	/// Signature help bar anchored at caret.
	SignatureHelp { block: u64, doc: u64 },
	/// Jump to definition / type definition / implementation.
	Goto(Navigation),
	/// Find references list. An automatic fallback carries the definition
	/// query's text version and byte offset.
	References {
		block:           u64,
		doc:             u64,
		host:            HostId,
		definition_site: Option<(u64, usize)>,
	},
	/// Code actions quick-fix popup.
	CodeActions { block: u64, host: HostId },
	/// `prepareRename` before opening the inline rename input.
	PrepareRename { block: u64, doc: u64, byte: usize },
	/// `rename` returning a `WorkspaceEdit`.
	Rename { host: HostId },
	/// Document formatting returning `Vec<TextEdit>`.
	Format { block: u64, doc: u64, version: u64 },
	/// Applying a `WorkspaceEdit` through the hub.
	ApplyWorkspaceEdit { label: String },
	/// Inlay hints for `(block, doc, doc_version)`.
	InlayHints { block: u64, doc: u64, version: u64 },
	/// Semantic tokens around `block`'s viewport at `(doc, doc_version)`.
	SemanticTokens { block: u64, doc: u64, version: u64 },
	/// Manual server restart.
	Restart,
}

/// Coordinates and disposition of the latest definition gesture.
#[derive(Clone, Debug)]
struct Navigation {
	block:    u64,
	doc:      u64,
	version:  u64,
	byte:     usize,
	method:   &'static str,
	beside:   bool,
	fallback: Option<(OpenTarget, Modifiers)>,
}

impl Navigation {
	fn is_self_definition(&self, doc: &Doc, loc: &Location) -> bool {
		if self.method != "definition" || self.beside {
			return false;
		}
		let Some(text) = &doc.text else { return false };
		let text = text.borrow();
		// The host's path is also the one given to the server, even if the
		// window opened the file by a different path (e.g. remote `~`).
		if !uri_to_path(&loc.uri).is_ok_and(|path| path == Path::new(&text.meta.path)) {
			return false;
		}
		// A plain `Location` may span the whole item, recursive uses included:
		// only the name the range starts with is the definition. A name can hold
		// more than an identifier does (`--a-b`, `$x`).
		let range = lsp_range_to_byte(&text.text, loc.range);
		let into_name: usize = text
			.text
			.chars_before(self.byte)
			.take_while(|&c| c.is_alphanumeric() || matches!(c, '_' | '-' | '$' | '@' | '#' | '\''))
			.map(char::len_utf8)
			.sum();
		range.contains(&self.byte) && self.byte - into_name <= range.start
	}

	fn current(&self, app: &Tern) -> bool {
		current_source(app, self.block, self.doc) && current_text_version(app, self.doc, self.version)
	}
}

/// Active status of one language server reported by a host.
#[derive(Clone, Debug)]
struct RunningServer {
	server:       String,
	language:     String,
	workspace:    String,
	status:       ServerStatus,
	capabilities: Option<ServerCapabilities>,
}

#[derive(Clone, Copy)]
struct CompletionSite {
	block:        u64,
	doc:          u64,
	version:      u64,
	head:         usize,
	prefix_start: usize,
	/// Suggests the file's own words ([`words`]), not a server's items.
	words:        bool,
}

impl CompletionSite {
	fn current(self, app: &Tern) -> bool {
		app.session.settings.lsp.enabled
			&& app.session.settings.lsp.completion
			&& (self.words
				|| app
					.files
					.lsp
					.capabilities(self.doc)
					.is_some_and(|c| c.completion))
			&& app.files.doc_of_block(self.block).is_some_and(|d| {
				d.id == self.doc
					&& d.text.as_ref().is_some_and(|t| {
						let doc = t.borrow();
						!doc.read_only() && doc.version == self.version
					})
			})
			&& views::code_handle(app, self.block)
				.and_then(|c| c.view(&app.ui))
				.is_some_and(|v| {
					v.focused(&app.ui)
						&& v.selections().len() == 1
						&& v.selections().primary().is_empty()
						&& v.primary_head() == self.head
				})
	}
}

struct CompletionQuery {
	site:    CompletionSite,
	context: CompletionContext,
	ticket:  Option<u64>,
}

/// Open autocomplete popup state.
struct CompletionPopup {
	site:      CompletionSite,
	resolving: Option<(u64, usize)>,
	accepting: bool,
	items:     Vec<CompletionCandidate>,
	view:      CompletionView,
}

struct CompletionCandidate {
	item:     CompletionItem,
	resolved: bool,
}

/// All window-side LSP state stored in [`Files`].
#[derive(Default)]
pub(super) struct LspState {
	/// Last preferences translated into a hub configuration.
	config:           Option<crate::settings::lsp::LspSettings>,
	/// Navigation waits for pending edits to reach the host before sending byte
	/// positions.
	navigation:       Option<Navigation>,
	/// Exact target to reveal once a definition's source text has loaded.
	landing:          Option<(u64, u64, stencil_lsp::types::Position)>,
	/// Pending hub LSP requests keyed by ticket.
	pending:          HashMap<u64, Pending>,
	/// Last server snapshot for each client document (resolved from its host and
	/// hub handle).
	servers:          HashMap<u64, RunningServer>,
	/// Cached LSP diagnostics per open document id.
	diagnostics:      HashMap<u64, Vec<LspDiagnostic>>,
	/// Newest autocomplete query (may be waiting for the hub to catch up).
	completion_query: Option<CompletionQuery>,
	/// Active autocomplete popup.
	completion:       Option<CompletionPopup>,
	/// Completion from the file's words where no server completes.
	words:            words::State,
	/// Pointer dwell, outstanding request and interactive documentation card.
	hover:            hover::State,
}

/// Sends changed preferences to file hosts before binding their documents.
pub(super) fn sync_config(app: &mut Tern) {
	let desired = &app.session.settings.lsp;
	if app.files.lsp.config.as_ref() != Some(desired) {
		let previous = app.files.lsp.config.replace(desired.clone());
		let turning_off = !desired.enabled && previous.as_ref().is_some_and(|p| p.enabled);
		let inlays_off = !desired.inlay_hints && previous.as_ref().is_some_and(|p| p.inlay_hints);
		let semantic_off =
			!desired.semantic_tokens && previous.as_ref().is_some_and(|p| p.semantic_tokens);
		let hover_off = !desired.hover && previous.as_ref().is_some_and(|p| p.hover);
		let signatures_off =
			!desired.signature_help && previous.as_ref().is_some_and(|p| p.signature_help);
		let config = desired.to_lsp_config();
		let rebind = app
			.files
			.client
			.lsp_config()
			.is_some_and(|sent| sent.servers != config.servers);
		app.files.client.set_lsp_config(config);
		if turning_off || rebind {
			clear_all(app);
			return;
		}
		if inlays_off {
			clear_annotations(app, false);
		}
		if semantic_off {
			clear_semantic(app);
		}
		if hover_off || inlays_off {
			hover::close(app);
		}
		if signatures_off {
			close_signature(app);
		}
	}
}

/// Applies pending editor updates after file views are bound and laid out.
pub(super) fn sync(app: &mut Tern) {
	if !app.session.settings.lsp.enabled {
		return;
	}
	finish_landing(app);
	sync_queries(app);
}

/// Releases position queries only after the daemon has the editor's snapshot.
pub(super) fn sync_queries(app: &mut Tern) {
	sync_completion(app);
	if app.session.settings.lsp.enabled && app.session.settings.lsp.inlay_hints {
		request_visible_inlays(app);
	}
	if app.session.settings.lsp.enabled && app.session.settings.lsp.semantic_tokens {
		request_visible_semantic(app);
	}
	if let Some(nav) = &app.files.lsp.navigation {
		if !nav.current(app) {
			app.files.lsp.navigation = None;
		} else if app.files.client.lsp_synced(nav.doc) {
			let state = focused_server(app).map(|s| s.state);
			if matches!(state, Some(Status::Waiting | Status::Starting)) {
				return;
			}
			let nav = app.files.lsp.navigation.take().expect("checked above");
			let supported = app
				.files
				.lsp
				.capabilities(nav.doc)
				.is_some_and(|c| match nav.method {
					"typeDefinition" => c.type_definition,
					"implementation" => c.implementation,
					_ => c.definition,
				});
			if !supported {
				missing_target(
					app,
					nav.block,
					nav.doc,
					nav.fallback,
					tr!("files_carly.editor.navigation_unavailable"),
				);
				return;
			}
			let params = json!({ "byte": nav.byte }).to_string();
			if let Some(ticket) = app.files.client.lsp_request(nav.doc, nav.method, params) {
				app.files.lsp.pending.insert(ticket, Pending::Goto(nav));
			}
		}
	}
}

/// Clears all LSP overlays, diagnostics, inlay hints, and cached statuses when
/// LSP is toggled OFF.
fn clear_all(app: &mut Tern) {
	close_all_popups(app);
	app.files.lsp.pending.clear();
	app.files.lsp.navigation = None;
	app.files.lsp.landing = None;
	app.files.lsp.servers.clear();
	app.files.lsp.diagnostics.clear();
	clear_annotations(app, true);
	clear_semantic(app);
}

/// Drops every code renderer's semantic tokens, back to the grammar's
/// colors alone.
fn clear_semantic(app: &mut Tern) {
	for block in &app.files.blocks {
		let Some(code) = views::code_handle(app, block.id) else {
			continue;
		};
		let _ = app.ui.take_state::<SemanticRange>(code.root());
		if let Some(text) = app.files.doc(block.doc).and_then(|d| d.text.as_ref()) {
			code.with_view(&mut app.ui, |ui, view| {
				view.set_semantic_tokens(ui, &text.borrow(), Vec::new());
			});
		}
	}
}

fn clear_annotations(app: &mut Tern, diagnostics: bool) {
	for block in &app.files.blocks {
		let Some(code) = views::code_handle(app, block.id) else {
			continue;
		};
		let _ = app.ui.take_state::<InlayRange>(code.root());
		if let Some(text) = app.files.doc(block.doc).and_then(|d| d.text.as_ref()) {
			code.with_view(&mut app.ui, |ui, view| {
				let doc = text.borrow();
				if diagnostics {
					view.set_diagnostics(ui, &doc, Vec::new());
				}
				view.set_inlay_hints(ui, &doc, Vec::new());
			});
		}
	}
}

/// Closes every floating LSP overlay.
pub(super) fn close_all_popups(app: &mut Tern) {
	close_completion(app);
	hover::close(app);
	close_signature(app);
	close_list(app);
	close_rename(app);
}

impl LspState {
	/// Capabilities negotiated by this document's own ready server.
	pub(super) fn capabilities(&self, doc: u64) -> Option<&ServerCapabilities> {
		let server = self.servers.get(&doc)?;
		if server.status != ServerStatus::Ready {
			return None;
		}
		server.capabilities.as_ref()
	}

	pub(super) fn forget_doc(&mut self, doc: u64) {
		self.servers.remove(&doc);
		self.diagnostics.remove(&doc);
	}
}

/// Lifecycle of the focused file's server. Waiting means the host has not
/// reported for this document, not that another project has a server running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::view) enum Status {
	Off,
	Waiting,
	Stopped,
	Starting,
	Ready,
	Error,
}

impl Status {
	pub(in crate::view) fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Off => tr!("widgets.cards_lsp.status_off"),
			Self::Waiting => tr!("widgets.cards_lsp.status_waiting"),
			Self::Stopped => tr!("widgets.cards_lsp.status_stopped"),
			Self::Starting => tr!("widgets.cards_lsp.status_starting"),
			Self::Ready => tr!("widgets.cards_lsp.status_ready"),
			Self::Error => tr!("widgets.cards_lsp.status_error"),
		}
	}
}

/// Borrowed facts about the focused source, including while its host is
/// offline.
pub(in crate::view) struct FocusedServer<'a> {
	pub(in crate::view) block:     u64,
	pub(in crate::view) host:      HostId,
	pub(in crate::view) language:  &'a str,
	pub(in crate::view) server:    Option<&'a str>,
	pub(in crate::view) workspace: Option<&'a str>,
	pub(in crate::view) error:     Option<&'a str>,
	pub(in crate::view) state:     Status,
	pub(in crate::view) enabled:   bool,
	pub(in crate::view) online:    bool,
}

fn doc_language<'a>(doc: &Doc, config: Option<&'a LspConfig>) -> Option<&'a str> {
	let text = doc.text.as_ref().map(|text| text.borrow());
	language_id(&doc.file.path, text.as_ref().map(|text| &text.text), config)
}

/// Whether the editor should try language-server navigation before opening a
/// link.
pub(super) fn navigation_available(doc: &Doc, config: Option<&LspConfig>) -> bool {
	config
		.and_then(|config| preferred_server(doc_language(doc, Some(config))?, config))
		.is_some_and(|pref| !matches!(pref, ServerPreference::Disabled))
}

/// Reads only the focused source's host report; unsupported views have no
/// widget face.
pub(in crate::view) fn focused_server(app: &Tern) -> Option<FocusedServer<'_>> {
	let block = app.session.focus_id()?;
	let pane = app.session.pane(block)?.file()?;
	if !pane.mode.is_code() || pane.is_note() {
		return None;
	}
	let host = pane.file.host;
	let online = app.files.client.reaches(host);
	// A retargeted block may still be bound to the previous document until
	// the next stage sync. Never show that file's server in the meantime.
	let doc = app
		.files
		.doc_of_block(block)
		.filter(|doc| online && doc.file == pane.file);
	let config = app.files.client.lsp_config()?;
	let language = doc.map_or_else(
		|| language_id(&pane.file.path, None, Some(config)),
		|doc| doc_language(doc, Some(config)),
	)?;
	let preference = preferred_server(language, config)?;
	let report = doc
		.and_then(|doc| app.files.lsp.servers.get(&doc.id))
		.filter(|s| s.language == language);
	let enabled = app.session.settings.lsp.enabled;
	let off = !enabled || matches!(preference, ServerPreference::Disabled);
	let report = report.filter(|_| !off);
	let (state, error) = match report.map(|s| &s.status) {
		None if off => (Status::Off, None),
		None => (Status::Waiting, None),
		Some(ServerStatus::Stopped) => (Status::Stopped, None),
		Some(ServerStatus::Starting) => (Status::Starting, None),
		Some(ServerStatus::Ready) => (Status::Ready, None),
		Some(ServerStatus::Error(message)) => (Status::Error, Some(message.as_str())),
	};
	Some(FocusedServer {
		block,
		host,
		language,
		server: report.map(|s| s.server.as_str()),
		workspace: report.map(|s| s.workspace.as_str()),
		error,
		state,
		enabled,
		online,
	})
}

/// Handles `FileEvent::LspDiagnostics`.
pub(super) fn on_diagnostics(app: &mut Tern, doc_id: u64, diagnostics: Vec<LspDiagnostic>) -> bool {
	if !app.session.settings.lsp.enabled
		|| (!app.session.settings.lsp.diagnostics && !diagnostics.is_empty())
	{
		return false;
	}
	let code_diags: Vec<CodeDiag> = diagnostics
		.iter()
		.map(|d| CodeDiag {
			range:    d.start..d.end,
			severity: match d.diagnostic.severity.unwrap_or(DiagnosticSeverity::Error) {
				DiagnosticSeverity::Error => Severity::Error,
				DiagnosticSeverity::Warning => Severity::Warning,
				DiagnosticSeverity::Information => Severity::Info,
				DiagnosticSeverity::Hint => Severity::Hint,
			},
			message:  match &d.diagnostic.source {
				Some(src) if !src.is_empty() => format!("[{src}] {}", d.diagnostic.message),
				_ => d.diagnostic.message.clone(),
			},
		})
		.collect();
	if diagnostics.is_empty() {
		app.files.lsp.diagnostics.remove(&doc_id);
	} else {
		app.files.lsp.diagnostics.insert(doc_id, diagnostics);
	}
	if let Some(text) = app.files.doc(doc_id).and_then(|d| d.text.as_ref()) {
		let borrowed = text.borrow();
		let mut views = app
			.files
			.blocks
			.iter()
			.filter(|s| s.doc == doc_id)
			.filter_map(|s| app.stage.registered::<FileHandle>(s.id))
			.filter_map(|h| h.view(&app.ui).and_then(FileView::code));
		if let Some(first) = views.next() {
			let rest: Vec<_> = views.collect();
			for code in rest {
				code.with_view(&mut app.ui, |ui, view| {
					view.set_diagnostics(ui, &borrowed, code_diags.clone());
				});
			}
			first.with_view(&mut app.ui, |ui, view| view.set_diagnostics(ui, &borrowed, code_diags));
		}
	}
	// A server publishes after analyzing, which can name more types than its
	// last tokens did (one that was still loading the workspace).
	refresh_semantic(app, doc_id);
	true
}

/// Handles `FileEvent::LspStatus`.
pub(super) fn on_status(
	app: &mut Tern,
	doc: u64,
	server: String,
	language: String,
	workspace: String,
	status: ServerStatus,
	capabilities: Option<ServerCapabilities>,
) -> bool {
	if !app.session.settings.lsp.enabled || app.files.doc(doc).is_none() {
		return false;
	}
	let ready = matches!(status, ServerStatus::Ready);
	app.files.lsp.servers.insert(doc, RunningServer {
		server,
		language,
		workspace,
		status,
		capabilities,
	});
	if ready && app.session.settings.lsp.inlay_hints {
		for block in app.files.blocks.iter().filter(|b| b.doc == doc) {
			if let Some(code) = views::code_handle(app, block.id) {
				let _ = app.ui.take_state::<InlayRange>(code.root());
			}
		}
		request_visible_inlays(app);
	}
	if ready {
		refresh_semantic(app, doc);
	}
	true
}

/// Handles `FileEvent::LspResponse`.
pub(super) fn on_response(app: &mut Tern, ticket: u64, ok: bool, payload_json: String) -> bool {
	let Some(pending) = app.files.lsp.pending.remove(&ticket) else {
		return false;
	};
	match &pending {
		Pending::Goto(nav) if !nav.current(app) => return false,
		Pending::References { block, doc, definition_site: Some((version, byte)), .. }
			if !current_source(app, *block, *doc)
				|| !current_text_version(app, *doc, *version)
				|| !caret_rests_at(app, *block, *byte) =>
		{
			return false;
		},
		_ => {},
	}
	if !ok {
		let msg = serde_json::from_str::<String>(&payload_json).unwrap_or(payload_json);
		match pending {
			Pending::Completion => {
				app.files.lsp.completion_query = None;
				publish_requests(app);
			},
			Pending::Hover => {
				hover::failed(app);
			},
			Pending::CompletionResolve { .. } => {
				if let Some(cmp) = &mut app.files.lsp.completion {
					cmp.resolving = None;
					if cmp.accepting {
						close_completion(app);
						toast_level(
							&mut app.ui,
							ToastLevel::Warning,
							&stencil_i18n::tr!("files_carly.editor.completion"),
							&msg,
						);
					}
				}
			},
			Pending::Goto(_)
			| Pending::References { .. }
			| Pending::CodeActions { .. }
			| Pending::PrepareRename { .. }
			| Pending::Rename { .. }
			| Pending::Format { .. }
			| Pending::ApplyWorkspaceEdit { .. } => {
				toast_level(
					&mut app.ui,
					ToastLevel::Warning,
					&stencil_i18n::tr!("widgets.cards_lsp.title"),
					&msg,
				);
			},
			_ => tracing::debug!(ticket, error = %msg, "LSP background request failed"),
		}
		return false;
	}
	match pending {
		Pending::Completion => {
			let query = app.files.lsp.completion_query.take();
			publish_requests(app);
			if let Some(query) = query
				&& query.site.current(app)
				&& let Ok(list) = serde_json::from_str::<CompletionList>(&payload_json)
			{
				show_completion(app, query.site, list.items);
				return true;
			}
		},
		Pending::CompletionResolve { index } => {
			if let Some(cmp) = app.files.lsp.completion.as_mut() {
				cmp.resolving = None;
				if let Ok(item) = serde_json::from_str::<CompletionItem>(&payload_json) {
					if let Some(detail) = &item.detail
						&& let Some(node) = cmp.view.row(&app.ui, index).and_then(|r| r.detail)
					{
						app.ui.set_text(node, detail);
					}
					cmp.items[index] = CompletionCandidate { item, resolved: true };
					if cmp.accepting {
						accept_completion(app);
					} else {
						update_completion_doc(app);
					}
				} else {
					close_completion(app);
				}
				return true;
			}
		},
		Pending::Hover => return hover::response(app, &payload_json),
		Pending::SignatureHelp { block, doc } => {
			if !current_source(app, block, doc) {
				return false;
			}
			if let Ok(Some(sig)) = serde_json::from_str::<Option<SignatureHelp>>(&payload_json)
				&& !sig.signatures.is_empty()
			{
				show_signature(app, block, &sig);
				return true;
			}
			close_signature(app);
		},
		Pending::Goto(nav) => {
			let Navigation { block, doc, byte, version, beside, .. } = nav;
			let source = app.files.doc(doc).expect("current navigation document");
			let host = source.file.host;
			if let Ok(locs) = serde_json::from_str::<Vec<Location>>(&payload_json) {
				match locs.as_slice() {
					[] => missing_target(
						app,
						block,
						doc,
						nav.fallback,
						tr!("files_carly.editor.no_definition"),
					),
					[loc] => {
						if nav.is_self_definition(source, loc)
							&& app
								.files
								.lsp
								.capabilities(doc)
								.is_some_and(|caps| caps.references)
							&& app.files.client.lsp_synced(doc)
							&& find_references(app, block, doc, host, byte, Some(version))
						{
							return true;
						}
						jump_to_location(app, block, host, loc, beside);
					},
					_ => show_references(
						app,
						block,
						host,
						locs,
						&stencil_i18n::tr!("files_carly.editor.definitions"),
						beside,
					),
				}
				return true;
			}
		},
		Pending::References { block, doc, host, .. } => {
			if !current_source(app, block, doc) {
				return false;
			}
			if let Ok(locs) = serde_json::from_str::<Vec<Location>>(&payload_json) {
				if locs.is_empty() {
					toast_level(
						&mut app.ui,
						ToastLevel::Info,
						&stencil_i18n::tr!("widgets.cards_lsp.title"),
						&stencil_i18n::tr!("files_carly.editor.no_references"),
					);
				} else {
					show_references(
						app,
						block,
						host,
						locs,
						&stencil_i18n::tr!("files_carly.editor.references"),
						false,
					);
				}
				return true;
			}
		},
		Pending::CodeActions { block, host } => {
			if let Ok(actions) = serde_json::from_str::<Vec<CodeActionOrCommand>>(&payload_json) {
				if actions.is_empty() {
					toast_level(
						&mut app.ui,
						ToastLevel::Info,
						&stencil_i18n::tr!("core.commands.lsp_code_actions"),
						&stencil_i18n::tr!("files_carly.editor.no_quick_fixes"),
					);
				} else {
					show_code_actions(app, block, host, actions);
				}
				return true;
			}
		},
		Pending::PrepareRename { block, doc, byte } => {
			let placeholder = serde_json::from_str::<Option<PrepareRenameResponse>>(&payload_json)
				.ok()
				.flatten()
				.and_then(|resp| match resp {
					PrepareRenameResponse::RangeWithPlaceholder { placeholder, .. } => Some(placeholder),
					_ => current_word(app, doc, byte),
				});
			if let Some(word) = placeholder {
				show_rename(app, block, doc, byte, &word);
				return true;
			}
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&stencil_i18n::tr!("core.commands.lsp_rename_symbol"),
				&stencil_i18n::tr!("files_carly.editor.cannot_rename"),
			);
		},
		Pending::Rename { host } => {
			if let Ok(Some(edit)) = serde_json::from_str::<Option<WorkspaceEdit>>(&payload_json) {
				apply_workspace_edit(
					app,
					host,
					&edit,
					&stencil_i18n::tr!("files_carly.editor.renamed"),
				);
				return true;
			}
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&stencil_i18n::tr!("core.commands.lsp_rename_symbol"),
				&stencil_i18n::tr!("files_carly.editor.no_edits"),
			);
		},
		Pending::Format { block, doc, version } => {
			if let Some(text) = app
				.files
				.doc_of_block(block)
				.filter(|d| d.id == doc)
				.and_then(|d| d.text.as_ref())
				&& text.borrow().version == version
				&& let Ok(edits) = serde_json::from_str::<Vec<TextEdit>>(&payload_json)
				&& !edits.is_empty()
				&& let Some(code) = views::code_handle(app, block)
			{
				let changes = text_edits_to_changeset(&text.borrow().text, &edits);
				code.apply_changes(&mut app.ui, changes, EditKind::Replace);
				return true;
			}
		},
		Pending::ApplyWorkspaceEdit { label } => {
			let files = serde_json::from_str::<Value>(&payload_json)
				.ok()
				.and_then(|v| v.get("files").and_then(Value::as_u64))
				.unwrap_or(1);
			let detail = stencil_i18n::tr!("files_carly.editor.updated_files", files = files);
			toast_level(&mut app.ui, ToastLevel::Success, &label, &detail);
			return true;
		},
		Pending::InlayHints { block, doc, version } => {
			if !app.session.settings.lsp.enabled
				|| !app.session.settings.lsp.inlay_hints
				|| !app.files.doc_of_block(block).is_some_and(|d| d.id == doc)
			{
				return false;
			}
			if let Ok(items) = serde_json::from_str::<Vec<LspInlay>>(&payload_json) {
				let text = app.files.doc(doc).and_then(|d| d.text.clone());
				if let (Some(text), Some(code)) = (text, views::code_handle(app, block)) {
					let borrowed = text.borrow();
					if borrowed.version != version {
						return false;
					}
					let hints = items.into_iter().map(code_inlay).collect();
					code.with_view(&mut app.ui, |ui, view| {
						view.set_inlay_hints(ui, &borrowed, hints);
					});
					return true;
				}
			}
		},
		Pending::SemanticTokens { block, doc, version } => {
			if !app.session.settings.lsp.enabled
				|| !app.session.settings.lsp.semantic_tokens
				|| !app.files.doc_of_block(block).is_some_and(|d| d.id == doc)
			{
				return false;
			}
			let text = app.files.doc(doc).and_then(|d| d.text.clone());
			if let (Some(text), Some(code), Ok(answer)) = (
				text,
				views::code_handle(app, block),
				serde_json::from_str::<LspSemantic>(&payload_json),
			) {
				let borrowed = text.borrow();
				if borrowed.version != version {
					drop(borrowed);
					// Typed past the answer: ask again for the text as it is now
					// (the tokens shown follow the edits meanwhile).
					request_visible_semantic(app);
					return false;
				}
				let kinds: Vec<Option<Token>> = answer
					.types
					.iter()
					.map(String::as_str)
					.map(Token::semantic)
					.collect();
				let list = answer
					.tokens
					.into_iter()
					.filter_map(|(a, b, ty)| Some((kinds.get(ty as usize).copied().flatten()?, a..b)))
					.collect();
				code.with_view(&mut app.ui, |ui, view| {
					view.set_semantic_tokens(ui, &borrowed, list);
				});
				return true;
			}
		},
		Pending::Restart => {
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&stencil_i18n::tr!("widgets.cards_lsp.title"),
				&stencil_i18n::tr!("files_carly.editor.restarting"),
			);
			return true;
		},
	}
	false
}

// ---- Commands ----

/// Whether this file's ready server offers `cmd` and the editor can use it.
pub(in crate::view) fn supports(app: &Tern, block: u64, cmd: Command) -> bool {
	let settings = &app.session.settings.lsp;
	let code = views::file_handle(app, block)
		.and_then(|h| h.view(&app.ui))
		.is_some_and(|view| view.mode().is_code());
	// A plugin's `editor_hover` handlers answer Hover without a server.
	if code && matches!(cmd, Command::LspHover) && app.plugins.editor_hover() {
		return true;
	}
	if !settings.enabled || !code {
		return false;
	}
	let Some(doc) = app.files.doc_of_block(block) else {
		return false;
	};
	let caps = app.files.lsp.capabilities(doc.id);
	if matches!(cmd, Command::LspTriggerCompletion) && !caps.is_some_and(|c| c.completion) {
		// Without a server's completion, the file's own words complete.
		return settings.completion
			&& !doc.file.is_note()
			&& doc.text.as_ref().is_some_and(|t| !t.borrow().read_only());
	}
	let Some(caps) = caps else {
		return false;
	};
	match cmd {
		Command::LspGoToDefinition => caps.definition,
		Command::LspGoToTypeDefinition => caps.type_definition,
		Command::LspGoToImplementation => caps.implementation,
		Command::LspFindReferences => caps.references,
		Command::LspCodeActions => caps.code_action,
		Command::LspRenameSymbol => {
			caps.rename && doc.text.as_ref().is_some_and(|t| !t.borrow().read_only())
		},
		Command::LspHover => caps.hover && settings.hover,
		Command::LspTriggerCompletion => caps.completion && settings.completion,
		Command::LspNextDiagnostic | Command::LspPrevDiagnostic => settings.diagnostics,
		_ => false,
	}
}

/// The actions for the symbol under a secondary click at (`x`, `y`) in
/// block `block` (none without a language server); selecting one, not
/// opening the menu, moves the caret to the clicked byte.
pub(super) fn symbol_actions(app: &mut Tern, block: u64, x: f32, y: f32) -> Vec<MenuItem> {
	let mut items = Vec::new();
	let Some(id) = app.files.doc_of_block(block).map(|d| d.id) else {
		return items;
	};
	if app.files.lsp.capabilities(id).is_none() {
		return items;
	}
	let Some(text) = app.files.doc(id).and_then(|d| d.text.as_ref()) else {
		return items;
	};
	let Some(code) = views::code_handle(app, block) else {
		return items;
	};
	let Some((at, symbol, version)) = code
		.with_view(&mut app.ui, |ui, view| {
			let doc = text.borrow();
			let byte = view.offset_at(ui, &doc, x, y)?;
			Some((byte, identifier_at(&doc.text, byte).is_some(), doc.version))
		})
		.flatten()
	else {
		return items;
	};
	for (cmd, beside) in [
		(Command::LspGoToDefinition, false),
		(Command::LspGoToDefinition, true),
		(Command::LspGoToTypeDefinition, false),
		(Command::LspGoToImplementation, false),
		(Command::LspFindReferences, false),
		(Command::LspRenameSymbol, false),
		(Command::LspCodeActions, false),
	] {
		if (!symbol && cmd != Command::LspCodeActions) || !supports(app, block, cmd) {
			continue;
		}
		let row = if beside {
			MenuItem::new(stencil_i18n::tr!("files_carly.editor.open_definition_beside"))
				.lead(cmd.icon())
		} else {
			crate::view::menus::item(cmd)
		};
		items.push(row.on_click(move |doc| {
			crate::view::defer(doc, move |app| {
				if !current_source(app, block, id) {
					return;
				}
				let Some(text) = app.files.doc(id).and_then(|d| d.text.clone()) else {
					return;
				};
				let Some(code) = views::code_handle(app, block) else {
					return;
				};
				let matched = code
					.with_view(&mut app.ui, |ui, view| {
						let text = text.borrow();
						if text.version != version {
							return false;
						}
						view.set_caret(ui, &text, at);
						true
					})
					.unwrap_or(false);
				if !matched {
					return;
				}
				super::code_host::selection_changed(app, block);
				if beside {
					request_goto(app, "definition", true);
				} else {
					run_command(app, cmd);
				}
			});
		}));
	}
	items
}

/// Runs an LSP command from the Command Palette or keyboard shortcut.
pub(super) fn run_command(app: &mut Tern, cmd: Command) {
	match cmd {
		Command::ToggleLsp => toggle_lsp(app),
		Command::RestartLsp => restart(app, focused(app)),
		Command::LspNextDiagnostic => step_diagnostic(app, false),
		Command::LspPrevDiagnostic => step_diagnostic(app, true),
		Command::LspGoToDefinition => request_goto(app, "definition", false),
		Command::LspGoToTypeDefinition => request_goto(app, "typeDefinition", false),
		Command::LspGoToImplementation => request_goto(app, "implementation", false),
		Command::LspFindReferences => request_references(app),
		Command::LspRenameSymbol => request_rename(app),
		Command::LspCodeActions => request_code_actions(app),
		Command::LspHover => hover::at_caret(app),
		Command::LspTriggerCompletion => {
			if let Some(id) = focused(app)
				&& let Some(code) = views::code_handle(app, id)
			{
				code.focus(&mut app.ui);
				if server_completes(app, id) {
					trigger_completion(app, id, CompletionTriggerKind::Invoked, None);
				} else {
					words::trigger(app, id, true);
				}
			}
		},
		_ => {},
	}
}

/// Toggles `settings.lsp.enabled` on/off, persists settings, and immediately
/// starts or stops daemon language servers.
pub(super) fn toggle_lsp(app: &mut Tern) {
	let next = !app.session.settings.lsp.enabled;
	app.session.settings.lsp.enabled = next;
	app.session.save_settings();
	sync_config(app);
	toast_level(
		&mut app.ui,
		ToastLevel::Info,
		&stencil_i18n::tr!("files_carly.editor.language_servers"),
		&tr!(if next {
			"files_carly.editor.enabled"
		} else {
			"files_carly.editor.disabled"
		}),
	);
	app.render();
}

/// Restarts the active language server for `block` (or all servers if `None`).
pub(in crate::view) fn restart(app: &mut Tern, block: Option<u64>) {
	if !app.session.settings.lsp.enabled {
		toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&stencil_i18n::tr!("widgets.cards_lsp.title"),
			&stencil_i18n::tr!("files_carly.editor.lsp_disabled"),
		);
		return;
	}
	if let Some(id) = block {
		if let Some(doc) = app.files.doc_of_block(id).map(|d| d.id)
			&& let Some(ticket) = app.files.client.lsp_request(doc, "restart", "null")
		{
			app.files.lsp.pending.insert(ticket, Pending::Restart);
		} else {
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&stencil_i18n::tr!("widgets.cards_lsp.title"),
				&stencil_i18n::tr!("files_carly.editor.waiting_for_file"),
			);
		}
		return;
	}
	let ticket = app
		.files
		.client
		.lsp_host_request(crate::session::hosts::LOCAL, "restart", "null");
	app.files.lsp.pending.insert(ticket, Pending::Restart);
}

fn step_diagnostic(app: &mut Tern, backward: bool) {
	let Some(id) = focused(app) else {
		return;
	};
	let text = app.files.doc_of_block(id).and_then(|d| d.text.clone());
	let Some(text) = text else {
		return;
	};
	if let Some(code) = views::code_handle(app, id) {
		match code
			.with_view(&mut app.ui, |ui, view| view.step_diagnostic(ui, &text.borrow(), backward))
		{
			Some(true) => super::code_host::selection_changed(app, id),
			Some(false) => {
				toast_level(
					&mut app.ui,
					ToastLevel::Info,
					&stencil_i18n::tr!("files_carly.editor.diagnostics"),
					&stencil_i18n::tr!("files_carly.editor.no_diagnostics"),
				);
			},
			None => {},
		}
	}
}

fn focused_code_context(app: &Tern) -> Option<(u64, u64, HostId, usize)> {
	let block = focused(app)?;
	let doc = app.files.doc_of_block(block)?;
	let head = views::code_handle(app, block)?
		.view(&app.ui)?
		.primary_head();
	Some((block, doc.id, doc.file.host, head))
}

fn current_source(app: &Tern, block: u64, doc: u64) -> bool {
	focused(app) == Some(block) && app.files.doc_of_block(block).is_some_and(|d| d.id == doc)
}

fn current_text_version(app: &Tern, doc: u64, version: u64) -> bool {
	app.files
		.doc(doc)
		.and_then(|d| d.text.as_ref())
		.is_some_and(|t| t.borrow().version == version)
}

/// Whether `block`'s caret is still at `byte` and nothing else (its find bar,
/// a dialog) took the keyboard. A touch client reads with nothing focused.
fn caret_rests_at(app: &Tern, block: u64, byte: usize) -> bool {
	views::code_handle(app, block).is_some_and(|code| {
		app.ui.focused().is_none_or(|node| node == code.root())
			&& code
				.view(&app.ui)
				.is_some_and(|view| view.primary_head() == byte)
	})
}

/// A dotted expression can also be a filename. Only follow the latter if the
/// host confirms it exists; `open` alone would create an empty `value.member`
/// buffer.
fn missing_target(
	app: &mut Tern,
	block: u64,
	doc: u64,
	fallback: Option<(OpenTarget, Modifiers)>,
	reason: std::borrow::Cow<'static, str>,
) {
	if let Some((target, mods)) = fallback
		&& let OpenTarget::Path { path, .. } = &target
		&& let Some(file) = linked_file(app, block, path)
	{
		stat(app, &file, move |app, result| {
			if current_source(app, block, doc) {
				if result.is_ok_and(|entry| entry.kind == wire::EntryKind::File) {
					super::code_host::open(app, block, &target, mods);
				} else {
					toast_level(
						&mut app.ui,
						ToastLevel::Info,
						&stencil_i18n::tr!("widgets.cards_lsp.title"),
						&reason,
					);
				}
			}
		});
	} else {
		toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&stencil_i18n::tr!("widgets.cards_lsp.title"),
			&reason,
		);
	}
}

fn request_goto(app: &mut Tern, method: &'static str, beside: bool) {
	if let Some((block, _, _, byte)) = focused_code_context(app) {
		navigate(app, block, byte, method, beside, None);
	}
}

fn navigate(
	app: &mut Tern,
	block: u64,
	byte: usize,
	method: &'static str,
	beside: bool,
	fallback: Option<(OpenTarget, Modifiers)>,
) -> bool {
	let Some(doc) = app.files.doc_of_block(block) else {
		return false;
	};
	let Some(text) = &doc.text else { return false };
	let nav = Navigation {
		block,
		doc: doc.id,
		version: text.borrow().version,
		byte,
		method,
		beside,
		fallback,
	};
	drop_lookups(app);
	app.files.lsp.navigation = Some(nav);
	sync_queries(app);
	true
}

/// Forgets every definition and references query under way: a late answer to
/// one would replace what the newest gesture shows.
fn drop_lookups(app: &mut Tern) {
	app.files.lsp.navigation = None;
	app.files
		.lsp
		.pending
		.retain(|_, req| !matches!(req, Pending::Goto(_) | Pending::References { .. }));
}

/// Whether the uses of a definition were asked for and not answered yet.
#[cfg(test)]
pub(super) fn awaits_uses(app: &Tern) -> bool {
	app.files
		.lsp
		.pending
		.values()
		.any(|req| matches!(req, Pending::References { definition_site: Some(_), .. }))
}

fn request_references(app: &mut Tern) {
	if !app.session.settings.lsp.enabled {
		return;
	}
	let Some((block, doc, host, byte)) = focused_code_context(app) else {
		return;
	};
	drop_lookups(app);
	find_references(app, block, doc, host, byte, None);
}

fn find_references(
	app: &mut Tern,
	block: u64,
	doc: u64,
	host: HostId,
	byte: usize,
	definition_version: Option<u64>,
) -> bool {
	let params =
		json!({ "byte": byte, "includeDeclaration": definition_version.is_none() }).to_string();
	let Some(ticket) = app.files.client.lsp_request(doc, "references", params) else {
		return false;
	};
	app.files.lsp.pending.insert(ticket, Pending::References {
		block,
		doc,
		host,
		definition_site: definition_version.map(|version| (version, byte)),
	});
	true
}

fn request_code_actions(app: &mut Tern) {
	if !app.session.settings.lsp.enabled {
		return;
	}
	let Some((block, doc, host, byte)) = focused_code_context(app) else {
		return;
	};
	let params = json!({ "startByte": byte, "endByte": byte }).to_string();
	if let Some(ticket) = app.files.client.lsp_request(doc, "codeAction", params) {
		app.files
			.lsp
			.pending
			.insert(ticket, Pending::CodeActions { block, host });
	}
}

fn request_rename(app: &mut Tern) {
	if !app.session.settings.lsp.enabled {
		return;
	}
	let Some((block, doc, _host, byte)) = focused_code_context(app) else {
		return;
	};
	if !app
		.files
		.lsp
		.capabilities(doc)
		.is_some_and(|caps| caps.prepare_rename)
	{
		if let Some(word) = current_word(app, doc, byte) {
			show_rename(app, block, doc, byte, &word);
		}
		return;
	}
	let params = json!({ "byte": byte }).to_string();
	if let Some(ticket) = app.files.client.lsp_request(doc, "prepareRename", params) {
		app.files
			.lsp
			.pending
			.insert(ticket, Pending::PrepareRename { block, doc, byte });
	}
}

/// Requests LSP document formatting for the focused code block, returning
/// whether a request started (LSP disabled or no context: `false`, so the
/// caller can fall back to the external formatter).
pub(crate) fn request_format(app: &mut Tern) -> bool {
	if !app.session.settings.lsp.enabled {
		return false;
	}
	let Some((block, doc, _host, _byte)) = focused_code_context(app) else {
		return false;
	};
	if !app
		.files
		.lsp
		.capabilities(doc)
		.is_some_and(|caps| caps.formatting)
	{
		return false;
	}
	if !app.files.client.lsp_synced(doc) {
		return false;
	}
	let Some((version, tab_size, insert_spaces)) =
		app.files.doc(doc).and_then(|d| d.text.as_ref()).map(|t| {
			let t = t.borrow();
			match t.meta.indent {
				stencil_textbuf::encoding::Indent::Tabs => (t.version, 4, false),
				stencil_textbuf::encoding::Indent::Spaces(n) => (t.version, u32::from(n.max(1)), true),
			}
		})
	else {
		return false;
	};
	let params = json!({
		"options": {
			"tabSize": tab_size,
			"insertSpaces": insert_spaces,
			"trimTrailingWhitespace": true,
			"insertFinalNewline": true
		}
	})
	.to_string();
	if let Some(ticket) = app.files.client.lsp_request(doc, "formatting", params) {
		app.files
			.lsp
			.pending
			.insert(ticket, Pending::Format { block, doc, version });
		true
	} else {
		false
	}
}

fn code_inlay(hint: LspInlay) -> CodeInlay {
	let mut tooltips = Vec::new();
	let mut add = |range, doc: Documentation| {
		let markdown = match doc {
			Documentation::String(text) => text,
			Documentation::Markup(m) => m.value,
		};
		if !markdown.trim().is_empty() {
			tooltips.push(InlayTooltip { range, markdown });
		}
	};
	let label = match hint.label {
		InlayHintLabel::String(label) => label,
		InlayHintLabel::Parts(parts) => {
			let mut label = String::with_capacity(parts.iter().map(|p| p.value.len()).sum());
			for part in parts {
				let start = label.len();
				label.push_str(&part.value);
				if start < label.len()
					&& let Some(doc) = part.tooltip
				{
					add(start..label.len(), doc);
				}
			}
			label
		},
	};
	if let Some(doc) = hint.tooltip {
		add(0..label.len(), doc);
	}
	CodeInlay {
		byte: hint.byte,
		label,
		kind: match hint.kind {
			Some(1) => InlayKind::Type,
			Some(2) => InlayKind::Parameter,
			_ => InlayKind::Other,
		},
		padding_left: hint.padding_left,
		padding_right: hint.padding_right,
		tooltips,
	}
}

/// A query covers one code renderer's viewport, not every document or
/// replacement renderer that ever occupied its pane.
#[derive(PartialEq, Eq)]
struct InlayRange {
	version: u64,
	bytes:   std::ops::Range<usize>,
}

fn request_visible_inlays(app: &mut Tern) {
	for block in &app.files.blocks {
		let (block_id, doc_id) = (block.id, block.doc);
		let Some(doc) = app.files.doc(doc_id) else {
			continue;
		};
		if doc.load != Load::Ready || doc.file.is_note() || !app.files.client.lsp_synced(doc_id) {
			continue;
		}
		let Some(text) = &doc.text else {
			continue;
		};
		if !app
			.files
			.lsp
			.capabilities(doc_id)
			.is_some_and(|caps| caps.inlay_hint)
		{
			continue;
		}
		let Some(code) = views::code_handle(app, block_id) else {
			continue;
		};
		let Some(view) = code.view(&app.ui) else {
			continue;
		};
		let borrowed = text.borrow();
		let version = borrowed.version;
		let key = InlayRange { version, bytes: view.visible_byte_range(&borrowed) };
		drop(borrowed);
		if app.ui.state::<InlayRange>(code.root()) == Some(&key) {
			continue;
		}
		let params = json!({ "startByte": key.bytes.start, "endByte": key.bytes.end }).to_string();
		if let Some(ticket) = app.files.client.lsp_request(doc_id, "inlayHint", params) {
			// A slow reply for a previous viewport must not erase the hints
			// already shown for the current one, even at the same version.
			for (stale, _) in
				app.files.lsp.pending.extract_if(
					|_, p| matches!(p, Pending::InlayHints { block, .. } if *block == block_id),
				) {
				app.files.client.lsp_cancel(stale);
			}
			app.ui.set_state(code.root(), key);
			app.files.lsp.pending.insert(ticket, Pending::InlayHints {
				block: block_id,
				doc: doc_id,
				version,
			});
		}
	}
}

/// The bytes a code renderer's semantic tokens cover: its viewport and a
/// screen above and below it, at one text version.
#[derive(PartialEq, Eq)]
struct SemanticRange {
	version: u64,
	bytes:   std::ops::Range<usize>,
}

/// Asks the servers for the semantic tokens around each code renderer's
/// viewport once its text changed or its viewport left the range it has,
/// one request per renderer at a time: one typing faster than its server
/// answers asks again, for the text as it is then, when the answer lands.
fn request_visible_semantic(app: &mut Tern) {
	for block in &app.files.blocks {
		let (block_id, doc_id) = (block.id, block.doc);
		let Some(doc) = app.files.doc(doc_id) else {
			continue;
		};
		if doc.load != Load::Ready || doc.file.is_note() || !app.files.client.lsp_synced(doc_id) {
			continue;
		}
		let Some(text) = &doc.text else {
			continue;
		};
		if !app
			.files
			.lsp
			.capabilities(doc_id)
			.is_some_and(|caps| caps.semantic_tokens)
			|| app
				.files
				.lsp
				.pending
				.values()
				.any(|p| matches!(p, Pending::SemanticTokens { block, .. } if *block == block_id))
		{
			continue;
		}
		let Some(code) = views::code_handle(app, block_id) else {
			continue;
		};
		let Some(view) = code.view(&app.ui) else {
			continue;
		};
		let borrowed = text.borrow();
		let version = borrowed.version;
		let shown = view.visible_byte_range(&borrowed);
		if app.ui.state::<SemanticRange>(code.root()).is_some_and(|r| {
			r.version == version && r.bytes.start <= shown.start && shown.end <= r.bytes.end
		}) {
			continue;
		}
		// A screen above and below, so scrolling a little keeps its colors.
		let rope = &borrowed.text;
		let (first, last) = (rope.byte_to_line(shown.start), rope.byte_to_line(shown.end));
		let screen = last - first + 1;
		let bytes = rope.line_to_byte(first.saturating_sub(screen))
			..rope
				.line_range((last + screen).min(rope.len_lines() - 1))
				.end;
		drop(borrowed);
		let params = json!({ "startByte": bytes.start, "endByte": bytes.end }).to_string();
		if let Some(ticket) = app
			.files
			.client
			.lsp_request(doc_id, "semanticTokens", params)
		{
			app.ui
				.set_state(code.root(), SemanticRange { version, bytes });
			app.files
				.lsp
				.pending
				.insert(ticket, Pending::SemanticTokens { block: block_id, doc: doc_id, version });
		}
	}
}

/// Whether block `block`'s code renderer shows a language server's semantic
/// tokens.
pub(in crate::view) fn semantic_shown(app: &Tern, block: u64) -> bool {
	views::code_handle(app, block)
		.and_then(|code| code.view(&app.ui))
		.is_some_and(|view| view.has_semantic_tokens())
}

/// Asks again for the semantic tokens of `doc`'s renderers, at the same text.
fn refresh_semantic(app: &mut Tern, doc: u64) {
	if !app.session.settings.lsp.semantic_tokens {
		return;
	}
	for block in app.files.blocks.iter().filter(|b| b.doc == doc) {
		if let Some(code) = views::code_handle(app, block.id) {
			let _ = app.ui.take_state::<SemanticRange>(code.root());
		}
	}
	request_visible_semantic(app);
}

// ---- CodePolicy / CodeAction interactive hooks ----

/// The synchronous code policy needs the service's pending keyboard
/// targets as well as the mounted popups. Publish once for the stage;
/// new and reparented editors inherit the same request ownership.
#[derive(PartialEq, Eq)]
struct Requests {
	query:      Option<u64>,
	completion: Option<u64>,
	hover:      bool,
}

fn publish_requests(app: &mut Tern) {
	let lsp = &app.files.lsp;
	app.ui.provide(app.stage.root(), Requests {
		query:      lsp.completion_query.as_ref().map(|q| q.site.block),
		completion: lsp.completion.as_ref().map(|c| c.site.block),
		hover:      lsp.hover.has_active(),
	});
}

pub(super) fn takes_key(doc: &Document, root: NodeId, block: u64, press: &KeyPress) -> bool {
	if !matches!(press.key, Key::Escape | Key::Down | Key::Up | Key::Enter | Key::Tab) {
		return false;
	}
	let requests = doc.context::<Requests>(root);
	let completion = requests.is_some_and(|r| r.completion == Some(block));
	let list = doc
		.get_element_by_id("tn-lsp-list")
		.and_then(|node| doc.component_state::<LspListPopup>(node))
		.is_some_and(|s| s.block == block);
	if press.key == Key::Escape {
		return completion
			|| list
			|| requests.is_some_and(|r| r.hover || r.query == Some(block))
			|| doc.get_element_by_id("tn-lsp-signature").is_some()
			|| doc.get_element_by_id("tn-lsp-rename").is_some();
	}
	(completion && press.mods == Modifiers::default()) || (list && press.key != Key::Tab)
}

/// Intercepts keys when an LSP overlay is open on `block`.
pub(super) fn on_key(app: &mut Tern, block: u64, press: &KeyPress) -> bool {
	if press.key == Key::Escape
		&& app
			.files
			.lsp
			.completion_query
			.as_ref()
			.is_some_and(|q| q.site.block == block)
	{
		close_completion(app);
		return true;
	}
	if let Some(cmp) = app.files.lsp.completion.as_mut()
		&& cmp.site.block == block
		&& press.mods == Modifiers::default()
	{
		match &press.key {
			Key::Down | Key::Up => {
				let next = cmp
					.view
					.step_to(&app.ui, if press.key == Key::Down { 1 } else { -1 });
				select_completion(app, next, ListboxReveal::Nearest);
				return true;
			},
			Key::Enter | Key::Tab => {
				accept_completion(app);
				return true;
			},
			Key::Escape => {
				close_completion(app);
				return true;
			},
			_ => {},
		}
	}
	if let Some(root) = app.ui.get_element_by_id("tn-lsp-list")
		&& let Some(list) = app.ui.component_state::<LspListPopup>(root)
		&& list.block == block
	{
		match &press.key {
			Key::Down | Key::Up => {
				app.ui.update_component::<LspListPopup, _>(root, |_, list| {
					let len = list.rows.len();
					list.selected = if press.key == Key::Down {
						(list.selected + 1) % len
					} else {
						list.selected.checked_sub(1).unwrap_or(len - 1)
					};
				});
				return true;
			},
			Key::Enter => {
				let selected = list.selected;
				accept_list_item(app, root, selected);
				return true;
			},
			Key::Escape => {
				close_list(app);
				return true;
			},
			_ => {},
		}
	}
	if press.key == Key::Escape {
		let had_any = hover::close(app)
			|| app.ui.get_element_by_id("tn-lsp-signature").is_some()
			|| app.ui.get_element_by_id("tn-lsp-rename").is_some();
		if had_any {
			close_signature(app);
			close_rename(app);
			return true;
		}
	}
	false
}

/// Handles `⌘`-click at `byte`: if LSP is enabled and `byte` sits on an
/// identifier, sends `textDocument/definition` and returns `true`; otherwise
/// returns `false` so URL/path links work untouched.
pub(super) fn on_cmd_click(
	app: &mut Tern,
	block: u64,
	byte: usize,
	mods: Modifiers,
	fallback: Option<&OpenTarget>,
) -> bool {
	if !app.session.settings.lsp.enabled {
		return false;
	}
	let Some(doc) = app.files.doc_of_block(block) else {
		return false;
	};
	if !navigation_available(doc, app.files.client.lsp_config()) {
		return false;
	}
	let method = if mods.shift {
		"typeDefinition"
	} else {
		"definition"
	};
	let has_ident = doc
		.text
		.as_ref()
		.is_some_and(|t| identifier_at(&t.borrow().text, byte).is_some());
	if !has_ident {
		return false;
	}
	// Jump history returns to the clicked symbol, not the caret the pointer left
	// behind.
	if let Some(text) = &doc.text
		&& let Some(code) = views::code_handle(app, block)
	{
		code.with_view(&mut app.ui, |ui, view| {
			view.set_caret(ui, &text.borrow(), byte);
		});
	}
	if focused(app) != Some(block) {
		app.session.focus(block);
	}
	super::code_host::selection_changed(app, block);
	navigate(app, block, byte, method, mods.alt, fallback.cloned().map(|t| (t, mods)))
}

/// Requests completion for the new prefix and updates signature help.
pub(super) fn on_typed(app: &mut Tern, block: u64, inserted: &str) {
	if !app.session.settings.lsp.enabled {
		return;
	}
	hover::close(app);
	if inserted.is_empty() {
		return;
	}
	let last_ch = inserted.chars().last().unwrap_or(' ');

	// Signature help triggers.
	if app.session.settings.lsp.signature_help {
		let mut buf = [0; char::MAX_LEN_UTF8];
		let ch = last_ch.encode_utf8(&mut buf);
		let retrigger = app
			.ui
			.get_element_by_id("tn-lsp-signature")
			.and_then(|root| app.ui.component_state::<SignaturePopup>(root))
			.is_some_and(|(id, _)| *id == block);
		let trigger = app
			.files
			.doc_of_block(block)
			.and_then(|d| app.files.lsp.capabilities(d.id))
			.is_some_and(|c| {
				c.signature_help
					&& (c.signature_triggers.iter().any(|t| t == ch)
						|| (retrigger && c.signature_retriggers.iter().any(|t| t == ch)))
			});
		if trigger {
			trigger_signature_help(app, block);
		} else if last_ch == ')' || last_ch == '\n' {
			close_signature(app);
		}
	}

	if !app.session.settings.lsp.completion {
		return;
	}
	let Some(caps) = app
		.files
		.doc_of_block(block)
		.and_then(|d| app.files.lsp.capabilities(d.id))
		.filter(|c| c.completion)
	else {
		if last_ch.is_alphanumeric() || last_ch == '_' {
			words::trigger(app, block, false);
		}
		return;
	};
	let mut buf = [0; char::MAX_LEN_UTF8];
	let ch: &str = last_ch.encode_utf8(&mut buf);
	if caps.completion_triggers.iter().any(|trigger| trigger == ch) {
		trigger_completion(app, block, CompletionTriggerKind::TriggerCharacter, Some(ch.to_owned()));
	} else if last_ch.is_alphanumeric() || last_ch == '_' {
		// Request against the new snapshot: a previous item's textEdit and
		// additionalTextEdits are coordinates in the *previous* document.
		trigger_completion(app, block, CompletionTriggerKind::Invoked, None);
	}
}

/// Whether a ready server completes `block`'s file.
fn server_completes(app: &Tern, block: u64) -> bool {
	app.files
		.doc_of_block(block)
		.and_then(|d| app.files.lsp.capabilities(d.id))
		.is_some_and(|c| c.completion)
}

fn trigger_completion(
	app: &mut Tern,
	block: u64,
	kind: CompletionTriggerKind,
	trigger_char: Option<String>,
) {
	close_completion(app);
	let Some(d) = app.files.doc_of_block(block) else {
		return;
	};
	let Some(head) = views::code_handle(app, block)
		.and_then(|c| c.view(&app.ui))
		.map(|v| v.primary_head())
	else {
		return;
	};
	let Some(text) = &d.text else { return };
	let doc = text.borrow();
	let site = CompletionSite {
		block,
		doc: d.id,
		version: doc.version,
		head,
		prefix_start: identifier_at(&doc.text, head).map_or(head, |w| w.start),
		words: false,
	};
	drop(doc);
	app.files.lsp.completion_query = Some(CompletionQuery {
		site,
		context: CompletionContext { trigger_kind: kind, trigger_character: trigger_char },
		ticket: None,
	});
	sync_completion(app);
	publish_requests(app);
}

/// Wait for local OT edits to reach the hub before sending byte positions.
pub(super) fn sync_completion(app: &mut Tern) {
	if let Some(site) = app
		.files
		.lsp
		.completion_query
		.as_ref()
		.map(|q| q.site)
		.or_else(|| app.files.lsp.completion.as_ref().map(|c| c.site))
		&& !site.current(app)
	{
		close_completion(app);
		return;
	}
	if let Some(query) = &mut app.files.lsp.completion_query
		&& query.ticket.is_none()
		&& app.files.client.lsp_synced(query.site.doc)
	{
		let params = json!({ "byte": query.site.head, "context": query.context }).to_string();
		if let Some(ticket) = app
			.files
			.client
			.lsp_request(query.site.doc, "completion", params)
		{
			query.ticket = Some(ticket);
			app.files.lsp.pending.insert(ticket, Pending::Completion);
		}
	}
}

fn trigger_signature_help(app: &mut Tern, block: u64) {
	let Some(doc) = app.files.doc_of_block(block) else {
		return;
	};
	let doc_id = doc.id;
	let Some(head) = views::code_handle(app, block)
		.and_then(|c| c.view(&app.ui))
		.map(|c| c.primary_head())
	else {
		return;
	};
	let params = json!({ "byte": head }).to_string();
	if let Some(ticket) = app
		.files
		.client
		.lsp_request(doc_id, "signatureHelp", params)
	{
		app.files
			.lsp
			.pending
			.retain(|_, req| !matches!(req, Pending::SignatureHelp { .. }));
		app.files
			.lsp
			.pending
			.insert(ticket, Pending::SignatureHelp { block, doc: doc_id });
	}
}

// ---- Autocomplete Popup ----

fn show_completion(app: &mut Tern, site: CompletionSite, items: Vec<CompletionItem>) {
	let Some(text) = app.files.doc(site.doc).and_then(|d| d.text.as_ref()) else {
		return;
	};
	let doc = text.borrow();
	let prefix = doc.text.text(site.prefix_start..site.head);
	let matches = completion_matches(items, &prefix);
	drop(doc);
	if matches.is_empty() {
		return;
	}
	let Some(anchor) = caret_rect_of(app, site.block, site.doc) else {
		return;
	};
	let (items, rows): (Vec<_>, Vec<_>) = matches
		.into_iter()
		.map(|(item, hits)| {
			let row = ListboxRow {
				label: item.label.clone(),
				detail: item
					.detail
					.clone()
					.unwrap_or_else(|| completion_kind_tag(item.kind).to_owned()),
				marks: Some(hits),
				..Default::default()
			};
			(CompletionCandidate { item, resolved: false }, row)
		})
		.unzip();
	let view = CompletionView::mount_capped(
		&mut app.ui,
		"lsp-cmp",
		&stencil_i18n::tr!("files_carly.editor.autocomplete"),
		&rows,
		anchor,
		MAX_COMPLETIONS,
	);
	app.ui
		.on_action(view.root(), |doc, action: &ListboxAction| {
			let action = *action;
			crate::view::defer(doc, move |app| match action {
				ListboxAction::Select(_) => completion_selected(app),
				ListboxAction::Activate(index, _) => {
					select_completion(app, index, ListboxReveal::None);
					accept_completion(app);
				},
			});
			true
		});
	app.files.lsp.completion =
		Some(CompletionPopup { site, items, view, resolving: None, accepting: false });
	update_completion_doc(app);
	resolve_selected_completion(app);
	publish_requests(app);
}

fn completion_matches(
	items: Vec<CompletionItem>,
	query: &str,
) -> Vec<(CompletionItem, Vec<usize>)> {
	let mut matches: Vec<_> = items
		.into_iter()
		.enumerate()
		.filter_map(|(i, item)| {
			let key = item.filter_text.as_deref().unwrap_or(&item.label);
			let m = fuzzy::fuzzy(query, key)?;
			let hits = if key == item.label {
				m.hits
			} else {
				Vec::new()
			};
			Some((item, m.score, hits, i))
		})
		.collect();
	let rank = |a: &(CompletionItem, f64, Vec<usize>, usize),
	            b: &(CompletionItem, f64, Vec<usize>, usize)| {
		(b.0.preselect == Some(true))
			.cmp(&(a.0.preselect == Some(true)))
			.then_with(|| b.1.total_cmp(&a.1))
			.then_with(|| {
				a.0.sort_text
					.as_deref()
					.unwrap_or(&a.0.label)
					.cmp(b.0.sort_text.as_deref().unwrap_or(&b.0.label))
			})
			.then_with(|| a.3.cmp(&b.3))
	};
	if matches.len() > MAX_COMPLETIONS {
		matches.select_nth_unstable_by(MAX_COMPLETIONS, rank);
		matches.truncate(MAX_COMPLETIONS);
	}
	matches.sort_unstable_by(rank);
	matches
		.into_iter()
		.map(|(item, _, hits, _)| (item, hits))
		.collect()
}

#[cfg(test)]
mod completion_tests {
	use super::*;

	#[test]
	fn typed_prefix_uses_server_filter_and_sort_keys_before_capping() {
		let mut items: Vec<_> = (0..MAX_COMPLETIONS + 4)
			.map(|i| CompletionItem { label: format!("print{i:02}"), ..Default::default() })
			.collect();
		items.push(CompletionItem { label: "unrelated".to_owned(), ..Default::default() });
		items.push(CompletionItem {
			label: "format!".to_owned(),
			filter_text: Some("print".to_owned()),
			sort_text: Some("000".to_owned()),
			..Default::default()
		});
		let shown = completion_matches(items, "pri");
		assert_eq!(shown[0].0.label, "format!");
		assert!(shown[0].1.is_empty(), "filterText positions aren't positions in the label");
		assert_eq!(shown[1].1, [0, 1, 2]);
		assert_eq!(shown.last().unwrap().0.label, format!("print{:02}", MAX_COMPLETIONS - 2));
	}
}

/// Highlights row `index`; the list's Select brings its documentation and
/// resolve ([`completion_selected`]).
fn select_completion(app: &mut Tern, index: usize, reveal: ListboxReveal) {
	if let Some(cmp) = &app.files.lsp.completion {
		cmp.view.select(&mut app.ui, index, reveal);
	}
}

/// The highlight moved (keys or pointer): a pending accept is off, and the
/// row's documentation shows and resolves.
fn completion_selected(app: &mut Tern) {
	let Some(cmp) = &mut app.files.lsp.completion else {
		return;
	};
	cmp.accepting = false;
	update_completion_doc(app);
	resolve_selected_completion(app);
}

fn update_completion_doc(app: &mut Tern) {
	if let Some(cmp) = &app.files.lsp.completion {
		let item = &cmp.items[cmp.view.sel(&app.ui)].item;
		cmp.view
			.set_doc(&mut app.ui, item.documentation.as_ref().map(|d| d.as_str()));
	}
}

fn resolve_selected_completion(app: &mut Tern) {
	let Some(cmp) = &mut app.files.lsp.completion else {
		return;
	};
	let index = cmp.view.sel(&app.ui);
	if let Some((ticket, prev)) = cmp.resolving {
		if prev == index {
			return;
		}
		app.files.client.lsp_cancel(ticket);
		app.files.lsp.pending.remove(&ticket);
		cmp.resolving = None;
	}
	let doc = cmp.site.doc;
	if cmp.items[index].resolved
		|| cmp.site.words
		|| !app
			.files
			.lsp
			.capabilities(doc)
			.is_some_and(|c| c.completion_resolve)
	{
		return;
	}
	let cmp = app.files.lsp.completion.as_mut().expect("open completion");
	if let Ok(json) = serde_json::to_string(&cmp.items[index].item)
		&& let Some(ticket) = app.files.client.lsp_request(doc, "completionResolve", json)
	{
		cmp.resolving = Some((ticket, index));
		app.files
			.lsp
			.pending
			.insert(ticket, Pending::CompletionResolve { index });
	}
}

fn accept_completion(app: &mut Tern) {
	let Some(site) = app.files.lsp.completion.as_ref().map(|c| c.site) else {
		return;
	};
	if !site.current(app) {
		close_completion(app);
		return;
	}
	resolve_selected_completion(app);
	if let Some(cmp) = &mut app.files.lsp.completion
		&& cmp.resolving.is_some()
	{
		// The server may add import edits during resolve. Accept the whole
		// item when that reply arrives, unless typing/motion dismisses it.
		cmp.accepting = true;
		return;
	}
	let Some(mut cmp) = app.files.lsp.completion.take() else {
		return;
	};
	let item = cmp.items.swap_remove(cmp.view.sel(&app.ui)).item;
	cmp.view.remove(&mut app.ui);
	publish_requests(app);
	let Some(d) = app.files.doc(site.doc) else {
		return;
	};
	let Some(text) = d.text.clone() else { return };
	let mut doc = text.borrow_mut();
	let bytes = |r| {
		let range = lsp_range_to_byte(&doc.text, r);
		(stencil_lsp::position::byte_range_to_lsp(&doc.text, range.clone()) == r).then_some(range)
	};
	let (range, body) = if let Some(edit) = item.text_edit {
		let edit = edit.into_text_edit();
		let Some(range) = bytes(edit.range) else {
			return;
		};
		if edit.range.start.line != edit.range.end.line
			|| !(range.start..=range.end).contains(&site.head)
		{
			return;
		}
		(range, edit.new_text)
	} else {
		(site.prefix_start..site.head, item.insert_text.unwrap_or(item.label))
	};
	let Some(other) = item
		.additional_text_edits
		.into_iter()
		.flatten()
		.map(|edit| Some((bytes(edit.range)?, edit.new_text.into())))
		.collect::<Option<Vec<_>>>()
	else {
		return;
	};
	let env = (item.insert_text_format == Some(2)).then(|| {
		stencil_code::SnippetEnv::from_path(
			Some(&d.file.path),
			doc.text.byte_to_line(range.start),
			String::new(),
			String::new(),
		)
	});
	let Some(code) = views::code_handle(app, site.block) else {
		return;
	};
	let tx = code
		.with_view(&mut app.ui, |ui, view| {
			view.replace_completion(ui, &mut doc, range, &body, env.as_ref(), other)
		})
		.flatten();
	drop(doc);
	if let Some(tx) = tx {
		super::code_host::edited(app, site.block, &tx);
		super::code_host::selection_synced(app, site.block);
	} else {
		toast_level(
			&mut app.ui,
			ToastLevel::Warning,
			&stencil_i18n::tr!("files_carly.editor.completion"),
			&stencil_i18n::tr!("files_carly.editor.unsupported_snippet"),
		);
	}
}

pub(super) fn dismiss_completion_for(app: &mut Tern, block: u64) {
	if app
		.files
		.lsp
		.completion_query
		.as_ref()
		.is_some_and(|q| q.site.block == block)
		|| app
			.files
			.lsp
			.completion
			.as_ref()
			.is_some_and(|c| c.site.block == block)
	{
		close_completion(app);
	}
}

fn close_completion(app: &mut Tern) {
	app.files.lsp.words.cancel();
	let ticket = app.files.lsp.completion_query.take().and_then(|q| q.ticket);
	let resolve = app.files.lsp.completion.take().and_then(|cmp| {
		cmp.view.remove(&mut app.ui);
		cmp.resolving.map(|(ticket, _)| ticket)
	});
	for ticket in ticket.into_iter().chain(resolve) {
		app.files.client.lsp_cancel(ticket);
		app.files.lsp.pending.remove(&ticket);
	}
	publish_requests(app);
}

// ---- Signature Help Bar ----

/// Rendered content of [`SignaturePopup`].
enum SignatureContent {
	Highlighted { before: String, active: String, after: String },
	Plain(String),
}

/// Retained LSP signature help bar anchored near the caret.
struct SignaturePopup;

impl RetainedComponent for SignaturePopup {
	type Action = std::convert::Infallible;
	type Props<'a> = (u64, SignatureContent);
	type State = (u64, SignatureContent);

	const SHEET: Option<(&'static str, &'static Sheet)> = POPUP_SHEET;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::State) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_: &mut Document, _: NodeId, state: &mut Self::State, props: Self::State) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, (_, content): &mut Self::State) {
		ui!(patch doc, root =>
			<div id="tn-lsp-signature" class="lsp-pop lsp-sig">
				match content {
					SignatureContent::Highlighted { before, active, after } => {
						<span class="lsp-sig-row">
							<span>{before.as_str()}</span>
							<span class="lsp-sig-active">{active.as_str()}</span>
							<span>{after.as_str()}</span>
						</span>
					},
					SignatureContent::Plain(label) => {
						<span>{label.as_str()}</span>
					},
				}
			</div>
		);
	}
}

fn show_signature(app: &mut Tern, block: u64, sig: &SignatureHelp) {
	let doc = app.files.doc_of_block(block).map(|d| d.id);
	let Some(anchor) = doc.and_then(|doc| caret_rect_of(app, block, doc)) else {
		close_signature(app);
		return;
	};
	let active_sig = sig.active_signature.unwrap_or(0) as usize;
	let Some(info) = sig
		.signatures
		.get(active_sig)
		.or_else(|| sig.signatures.first())
	else {
		return;
	};
	let active_param = info.active_parameter.or(sig.active_parameter).unwrap_or(0) as usize;
	let span_range = info
		.parameters
		.get(active_param)
		.and_then(|param| match &param.label {
			stencil_lsp::types::ParameterLabel::Simple(s) => info
				.label
				.find(s.as_str())
				.map(|start| start..start + s.len()),
			stencil_lsp::types::ParameterLabel::Offsets([a, b]) => {
				let a = (*a as usize).min(info.label.len());
				let b = (*b as usize).clamp(a, info.label.len());
				(info.label.is_char_boundary(a) && info.label.is_char_boundary(b)).then_some(a..b)
			},
		});
	let content = match span_range {
		Some(range) => SignatureContent::Highlighted {
			before: info.label[..range.start].to_owned(),
			active: info.label[range.clone()].to_owned(),
			after:  info.label[range.end..].to_owned(),
		},
		None => SignatureContent::Plain(info.label.clone()),
	};
	let root = if let Some(root) = app.ui.get_element_by_id("tn-lsp-signature") {
		app.ui
			.patch_component::<SignaturePopup>(root, (block, content));
		root
	} else {
		let parent = app.ui.root();
		app.ui
			.mount_component::<SignaturePopup>(parent, (block, content))
	};
	place_popup(&mut app.ui, root, anchor, 440.0, 36.0, true);
}

fn close_signature(app: &mut Tern) {
	app.files
		.lsp
		.pending
		.retain(|_, req| !matches!(req, Pending::SignatureHelp { .. }));
	if let Some(node) = app.ui.get_element_by_id("tn-lsp-signature") {
		app.ui.remove(node);
	}
}

// ---- References & Code Actions Popups ----

/// A result owns both its presentation and the operation it represents.
enum ListTarget {
	Reference { location: Location, beside: bool },
	Fix(Option<WorkspaceEdit>),
}

struct ListRowData {
	title:  String,
	/// Dim parent path shown after a reference's file name: just enough
	/// directories to tell same-named files apart (empty otherwise).
	dir:    String,
	meta:   String,
	target: ListTarget,
}

/// Inputs and state for [`LspListPopup`].
struct ListProps {
	block:    u64,
	host:     HostId,
	heading:  String,
	hint:     std::borrow::Cow<'static, str>,
	rows:     Vec<ListRowData>,
	selected: usize,
}

/// Actions emitted by [`LspListPopup`] rows.
#[derive(Clone, Copy)]
enum ListAction {
	Pick(usize),
}

/// Retained references / code-actions popup list.
struct LspListPopup;

impl RetainedComponent for LspListPopup {
	type Action = std::convert::Infallible;
	type Props<'a> = ListProps;
	type State = ListProps;

	const SHEET: Option<(&'static str, &'static Sheet)> = POPUP_SHEET;

	fn mount(doc: &mut Document, parent: NodeId, props: ListProps) -> (NodeId, ListProps) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut ListProps, props: ListProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut ListProps) {
		let selected = state.selected;
		ui!(patch doc, root =>
			<div id="tn-lsp-list" class="lsp-pop lsp-list-pop">
				<div class="lsp-list-head">
					<span>{state.heading.as_str()}</span>
					<span class="lsp-list-meta">{state.hint.as_ref()}</span>
				</div>
				<div class="lsp-list-body">
					for (idx, row) in state.rows.iter().enumerate(), key = idx {
						<button class="lsp-list-row" class:sel={idx == selected}
							on:pointerdown={|_, ev| ev.stop()}
							on:click={ListAction::Pick(idx)}>
							<span class="lsp-list-title" class:file={!row.dir.is_empty()}>{row.title.as_str()}</span>
							if !row.dir.is_empty() {
								<span class="lsp-list-dir">{row.dir.as_str()}</span>
							}
							<span class="lsp-list-meta">{row.meta.as_str()}</span>
						</button>
					}
				</div>
			</div>
		);
	}
}

fn open_list(app: &mut Tern, props: ListProps, anchor: gfx::Rect, est_w: f32, est_h: f32) {
	let parent = app.ui.root();
	let root = app.ui.mount_component::<LspListPopup>(parent, props);
	app.ui
		.on_action::<ListAction>(root, move |doc, &ListAction::Pick(idx)| {
			crate::view::defer(doc, move |app| accept_list_item(app, root, idx));
			true
		});
	place_popup(&mut app.ui, root, anchor, est_w, est_h, false);
}

fn show_references(
	app: &mut Tern,
	block: u64,
	host: HostId,
	items: Vec<Location>,
	title: &str,
	beside: bool,
) {
	close_list(app);
	let Some(doc_id) = app.files.doc_of_block(block).map(|d| d.id) else {
		return;
	};
	let anchor =
		caret_rect_of(app, block, doc_id).unwrap_or_else(|| gfx::Rect::new(100.0, 100.0, 8.0, 16.0));
	let heading = format!("{title} ({})", items.len());
	let rows = reference_rows(items, beside);
	let hint = format!("↑↓ · {} · Esc", stencil_kit::named_chord(&["enter"])).into();
	let props = ListProps { block, host, heading, rows, hint, selected: 0 };
	open_list(app, props, anchor, 420.0, 280.0);
}

/// Keep the server's order, but show enough parent directories to tell
/// same-named files apart. Several hits in one file share a label.
fn reference_rows(items: Vec<Location>, beside: bool) -> Vec<ListRowData> {
	// Keyed by server-supplied URIs: randomized maps, order comes from the
	// sort below and from `items`.
	let mut files = std::collections::HashMap::new();
	for item in &items {
		files.entry(item.uri.as_str()).or_insert_with(|| {
			uri_to_path(&item.uri)
				.ok()
				.filter(|p| p.file_name().is_some())
		});
	}
	let mut paths: Vec<_> = files.values().filter_map(Option::as_deref).collect();
	// Paths with a common suffix are adjacent in this order. Only the two
	// neighbours can require a longer title.
	paths.sort_unstable_by(|a, b| a.components().rev().cmp(b.components().rev()));
	paths.dedup();
	let mut dirs = std::collections::HashMap::new();
	let mut previous = 0;
	for (i, &path) in paths.iter().enumerate() {
		let next = paths.get(i + 1).map_or(0, |other| {
			path
				.components()
				.rev()
				.zip(other.components().rev())
				.take_while(|(a, b)| a == b)
				.count()
		});
		let depth = previous.max(next) + 1;
		let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
		let dir = path
			.ancestors()
			.nth(depth)
			.and_then(|ancestor| parent.strip_prefix(ancestor).ok())
			.unwrap_or(parent);
		dirs.insert(path, dir.to_string_lossy());
		previous = next;
	}
	let labels: Vec<_> = items
		.iter()
		.map(|item| match files[item.uri.as_str()].as_deref() {
			Some(path) => (
				path
					.file_name()
					.unwrap_or_default()
					.to_string_lossy()
					.into_owned(),
				dirs[path].to_string(),
			),
			None => (item.uri.clone(), String::new()),
		})
		.collect();
	items
		.into_iter()
		.zip(labels)
		.map(|(location, (title, dir))| {
			let start = location.range.start;
			let meta = stencil_i18n::tr!(
				"files_carly.editor.location",
				line = start.line + 1,
				column = start.character + 1
			);
			ListRowData { title, dir, meta, target: ListTarget::Reference { location, beside } }
		})
		.collect()
}

#[test]
fn references_distinguish_files_not_hits_in_the_same_file() {
	let items = [
		"file:///work/red/src/lib.rs",
		"file:///work/docs/lib.rs",
		"file:///work/red/src/lib.rs",
		"file:///work/blue%20app/src/lib.rs",
		"file:///work/red/src/main.rs",
		"untitled:buffer",
	]
	.map(|uri| Location { uri: uri.into(), range: Default::default() });
	let rows = reference_rows(items.to_vec(), true);
	for (row, expected) in rows.iter().zip(&items) {
		assert!(
			matches!(&row.target, ListTarget::Reference { location, beside: true } if location == expected)
		);
	}
	let mut ui = Document::new();
	let root = ui.root();
	ui.mount_component::<LspListPopup>(root, ListProps {
		block: 1,
		host: crate::session::hosts::LOCAL,
		heading: "References".into(),
		hint: "".into(),
		rows,
		selected: 0,
	});
	ui.update(0.0);
	// Each row's file name and its dim parent path, as rendered.
	let labels: Vec<_> = ui
		.query_all(".lsp-list-row")
		.expect("selector")
		.into_iter()
		.map(|row| match ui.node(row).children.as_slice() {
			&[title, dir, _meta] => (ui.text_content(title), ui.text_content(dir)),
			&[title, _meta] => (ui.text_content(title), String::new()),
			other => panic!("{other:?}"),
		})
		.collect();
	assert_eq!(labels, [
		("lib.rs".into(), "red/src".into()),
		("lib.rs".into(), "docs".into()),
		("lib.rs".into(), "red/src".into()),
		("lib.rs".into(), "blue app/src".into()),
		("main.rs".into(), String::new()),
		("untitled:buffer".into(), String::new()),
	]);
}

#[test]
fn same_named_references_stay_apart_in_a_narrow_list() {
	let long = "w".repeat(160);
	let items = ["red", "blue"].map(|end| Location {
		uri:   format!("file:///work/{long}-{end}/src/lib.rs"),
		range: Default::default(),
	});
	let mut ui = Document::new();
	ui.set_viewport(400.0, 300.0, 1.0);
	let root = ui.root();
	ui.mount_component::<LspListPopup>(root, ListProps {
		block:    1,
		host:     crate::session::hosts::LOCAL,
		heading:  "References".into(),
		hint:     "".into(),
		rows:     reference_rows(items.to_vec(), false),
		selected: 0,
	});
	ui.update(0.0);
	// What each row draws, its ellipsis as `…`.
	let shown: Vec<String> = ui
		.query_all(".lsp-list-row")
		.expect("selector")
		.into_iter()
		.map(|row| {
			assert!(ui.rect(row).raw().w <= 400.0);
			let glyphs = ui.capture_glyphs(row);
			glyphs
				.clusters
				.iter()
				.map(|c| {
					if c.text.is_empty() {
						"…"
					} else {
						c.text.as_str()
					}
				})
				.collect()
		})
		.collect();
	assert_eq!(shown.len(), 2);
	for (row, end) in shown.iter().zip(["-red/src", "-blue/src"]) {
		assert!(row.starts_with("lib.rs") && row.contains(end), "{row}");
	}
}

fn show_code_actions(app: &mut Tern, block: u64, host: HostId, items: Vec<CodeActionOrCommand>) {
	close_list(app);
	let Some(doc_id) = app.files.doc_of_block(block).map(|d| d.id) else {
		return;
	};
	let anchor =
		caret_rect_of(app, block, doc_id).unwrap_or_else(|| gfx::Rect::new(100.0, 100.0, 8.0, 16.0));
	let heading = stencil_i18n::tr!("files_carly.editor.code_action_count", count = items.len());
	let rows = items
		.into_iter()
		.map(|item| match item {
			CodeActionOrCommand::CodeAction(a) => ListRowData {
				title:  a.title,
				dir:    String::new(),
				meta:   if a.is_preferred == Some(true) {
					stencil_i18n::tr!("files_carly.editor.quick_fix").into_owned()
				} else {
					a.kind.unwrap_or_default()
				},
				target: ListTarget::Fix(a.edit),
			},
			CodeActionOrCommand::Command(c) => ListRowData {
				title:  c.title,
				dir:    String::new(),
				meta:   String::from("cmd"),
				target: ListTarget::Fix(None),
			},
		})
		.collect();
	let props = ListProps {
		block,
		host,
		heading,
		rows,
		hint: stencil_i18n::tr!(
			"files_carly.editor.apply_hint",
			shortcut = stencil_kit::named_chord(&["enter"])
		)
		.into(),
		selected: 0,
	};
	open_list(app, props, anchor, 380.0, 240.0);
}

fn accept_list_item(app: &mut Tern, root: NodeId, index: usize) {
	let Some((block, host, row)) = app.ui.update_component::<LspListPopup, _>(root, |_, list| {
		(list.block, list.host, list.rows.swap_remove(index))
	}) else {
		return;
	};
	app.ui.remove(root);
	match row.target {
		ListTarget::Reference { location, beside } => {
			jump_to_location(app, block, host, &location, beside);
		},
		ListTarget::Fix(Some(edit)) => apply_workspace_edit(app, host, &edit, &row.title),
		ListTarget::Fix(None) => {
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&row.title,
				&stencil_i18n::tr!("files_carly.editor.no_workspace_edit"),
			);
		},
	}
}

fn close_list(app: &mut Tern) {
	if let Some(root) = app.ui.get_element_by_id("tn-lsp-list") {
		app.ui.remove(root);
	}
}

// ---- Inline Rename Input ----

#[derive(Clone, Copy)]
struct RenameTarget {
	block: u64,
	doc:   u64,
	host:  HostId,
	byte:  usize,
}

/// Actions emitted by [`RenameBox`].
#[derive(Clone)]
enum RenameAction {
	Submit(String),
	Cancel,
}

/// Retained inline symbol rename popover.
struct RenameBox;

impl RetainedComponent for RenameBox {
	type Action = std::convert::Infallible;
	type Props<'a> = (RenameTarget, &'a str);
	type State = RenameTarget;

	const SHEET: Option<(&'static str, &'static Sheet)> = POPUP_SHEET;

	fn mount(
		doc: &mut Document,
		parent: NodeId,
		(target, current): Self::Props<'_>,
	) -> (NodeId, RenameTarget) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		Self::present(doc, root, current);
		(root, target)
	}

	fn patch(
		doc: &mut Document,
		root: NodeId,
		state: &mut RenameTarget,
		(target, current): Self::Props<'_>,
	) {
		*state = target;
		Self::present(doc, root, current);
	}
}

impl RenameBox {
	fn present(doc: &mut Document, root: NodeId, current: &str) {
		let mut input = NodeId::default();
		ui!(patch doc, root =>
			<div id="tn-lsp-rename" class="lsp-pop lsp-rename">
				<div class="lsp-rename-head">{stencil_i18n::tr!("files_carly.editor.rename_hint", shortcut = stencil_kit::named_chord(&["enter"]))}</div>
				<input ref={&mut input} class="lsp-rename-in" type="text"
					on:keydown={|doc, ev| {
						let Some(press) = ev.key_press() else { return };
						match press.key {
							Key::Enter => {
								ev.prevent();
								ev.stop();
								let new_name = doc.input_value(ev.target).trim().to_owned();
								doc.emit(ev.current, RenameAction::Submit(new_name));
							},
							Key::Escape => {
								ev.prevent();
								ev.stop();
								doc.emit(ev.current, RenameAction::Cancel);
							},
							_ => {},
						}
					}}/>
			</div>
		);
		doc.set_input_value(input, current);
		doc.focus(input);
		doc.select_input(input);
	}
}

fn show_rename(app: &mut Tern, block: u64, doc: u64, byte: usize, current: &str) {
	close_rename(app);
	let Some(host) = app.files.doc(doc).map(|d| d.file.host) else {
		return;
	};
	let anchor =
		caret_rect_of(app, block, doc).unwrap_or_else(|| gfx::Rect::new(120.0, 120.0, 8.0, 16.0));
	let parent = app.ui.root();
	let target = RenameTarget { block, doc, host, byte };
	let root = app
		.ui
		.mount_component::<RenameBox>(parent, (target, current));
	app.ui.on_action::<RenameAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			let Some(target) = app.ui.component_state::<RenameBox>(root).copied() else {
				return;
			};
			close_rename(app);
			if let RenameAction::Submit(new_name) = action
				&& !new_name.is_empty()
			{
				let params = json!({ "byte": target.byte, "newName": new_name }).to_string();
				if let Some(ticket) = app.files.client.lsp_request(target.doc, "rename", params) {
					app.files
						.lsp
						.pending
						.insert(ticket, Pending::Rename { host: target.host });
				}
			}
		});
		true
	});
	place_popup(&mut app.ui, root, anchor, 280.0, 68.0, false);
}

fn close_rename(app: &mut Tern) {
	if let Some(root) = app.ui.get_element_by_id("tn-lsp-rename")
		&& let Some(target) = app.ui.component_state::<RenameBox>(root).copied()
	{
		app.ui.remove(root);
		if let Some(code) = views::code_handle(app, target.block) {
			code.focus(&mut app.ui);
		}
	}
}

// ---- Navigation & Edit Application Helpers ----

/// Follows a server location without converting its UTF-16 column to a display
/// column.
pub(super) fn jump_to_location(
	app: &mut Tern,
	block: u64,
	host: HostId,
	loc: &Location,
	beside: bool,
) {
	let Ok(path) = uri_to_path(&loc.uri) else {
		toast_level(
			&mut app.ui,
			ToastLevel::Warning,
			&stencil_i18n::tr!("core.commands.lsp_go_to_definition"),
			&stencil_i18n::tr!("files_carly.editor.outside_fs"),
		);
		return;
	};
	let mut file = FileRef { host, path };
	file.path = resolve(app, &file);
	nav::record_current(app);
	let same_file = app
		.files
		.doc_of_block(block)
		.is_some_and(|d| d.file == file);
	let id = if same_file && !beside {
		block
	} else {
		let how = if beside {
			Where::Beside
		} else {
			Where::Replace(block)
		};
		let Some(id) = open_source(app, Open::new(file, how)) else {
			return;
		};
		id
	};
	if let Some(doc) = app.files.block(id).map(|binding| binding.doc) {
		if let Some(handle) = views::file_handle(app, id) {
			app.ui.set_state(handle.root(), FirstChange::Off);
		}
		app.files.lsp.landing = Some((id, doc, loc.range.start));
		finish_landing(app);
	}
}

fn finish_landing(app: &mut Tern) {
	let Some((block, doc, position)) = app.files.lsp.landing else {
		return;
	};
	if !current_source(app, block, doc) {
		app.files.lsp.landing = None;
		return;
	}
	let Some(target) = app.files.doc(doc) else {
		return;
	};
	if matches!(target.load, Load::Opening | Load::Loading { .. }) {
		return;
	}
	if let Some(text) = &target.text
		&& let Some(code) = views::code_handle(app, block)
	{
		let doc = text.borrow();
		let byte = stencil_lsp::position::position_to_byte(&doc.text, position);
		code.with_view(&mut app.ui, |ui, view| {
			view.goto_byte(ui, &doc, byte);
			view.focus(ui);
		});
		drop(doc);
		super::code_host::selection_changed(app, block);
	}
	app.files.lsp.landing = None;
}

fn apply_workspace_edit(app: &mut Tern, host: HostId, edit: &WorkspaceEdit, label: &str) {
	let Ok(params_json) = serde_json::to_string(edit) else {
		return;
	};
	let ticket = app
		.files
		.client
		.lsp_host_request(host, "applyWorkspaceEdit", params_json);
	app.files
		.lsp
		.pending
		.insert(ticket, Pending::ApplyWorkspaceEdit { label: label.to_owned() });
}

fn current_word(app: &Tern, doc_id: u64, byte: usize) -> Option<String> {
	let text = app.files.doc(doc_id)?.text.as_ref()?;
	let rope = &text.borrow().text;
	let r = identifier_at(rope, byte)?;
	Some(rope.text(r).into_owned())
}

fn caret_rect_of(app: &mut Tern, block: u64, doc_id: u64) -> Option<gfx::Rect> {
	let text = app.files.doc(doc_id)?.text.clone()?;
	let code = views::code_handle(app, block)?;
	code.with_view(&mut app.ui, |ui, view| view.caret_rect(ui, &text.borrow()))?
}

/// Positions a fixed glass popup near `anchor`, flipping above or below to stay
/// inside the window viewport.
fn place_popup(
	ui: &mut Document,
	node: NodeId,
	anchor: gfx::Rect,
	est_w: f32,
	est_h: f32,
	prefer_above: bool,
) {
	let root = ui.root();
	let vp = ui.rect(root).raw();
	let vw = if vp.w > 0.0 { vp.w } else { 1280.0 };
	let vh = if vp.h > 0.0 { vp.h } else { 800.0 };
	let below = anchor.y + anchor.h + 4.0;
	let above = (anchor.y - est_h - 4.0).max(8.0);
	let y = if prefer_above {
		if anchor.y - est_h - 4.0 >= 8.0 {
			above
		} else {
			below
		}
	} else if below + est_h > vh - 8.0 && anchor.y > est_h + 12.0 {
		above
	} else {
		below
	};
	let x = anchor.x.min((vw - est_w - 8.0).max(8.0)).max(8.0);
	ui.style(node).set(P::Left, x).set(P::Top, y);
}

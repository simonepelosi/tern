//! LSP 3.17 protocol types and configuration models.
//!
//! All types here are pure data and compile on every target (including
//! `wasm32`) so remote hosts, browser clients, and mobile apps share the exact
//! same vocabulary.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Runtime configuration for language servers.
///
/// [`LspConfig::enabled`] defaults to `false`: when off, zero servers are
/// spawned and zero overhead is incurred.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspConfig {
	/// Master switch. Default: `false` (off).
	pub enabled:           bool,
	/// Show inline inlay hints when LSP is enabled.
	pub inlay_hints:       bool,
	/// Show hover documentation popovers when LSP is enabled.
	pub hover:             bool,
	/// Show autocomplete popups when LSP is enabled.
	pub completion:        bool,
	/// Show LSP diagnostics when LSP is enabled.
	pub diagnostics:       bool,
	/// Show signature help bar when LSP is enabled.
	pub signature_help:    bool,
	/// Seconds to keep an unused server running; zero shuts it down immediately.
	pub idle_timeout_secs: u64,
	/// Per-language or per-server command overrides keyed by language ID
	/// (e.g. `"rust"`, `"typescript"`, `"python"`) or server name.
	pub servers:           BTreeMap<String, ServerOverride>,
}

impl Default for LspConfig {
	fn default() -> Self {
		Self {
			enabled:           false,
			inlay_hints:       true,
			hover:             true,
			completion:        true,
			diagnostics:       true,
			signature_help:    true,
			idle_timeout_secs: 60,
			servers:           BTreeMap::new(),
		}
	}
}

/// User override for a language server binary and arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerOverride {
	/// Override command path or binary name.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub command:                Option<String>,
	/// Override arguments passed to the command.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub args:                   Option<Vec<String>>,
	/// File extensions that use this entry's key as their LSP language ID.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub extensions:             Vec<String>,
	/// Workspace markers to look for before using the language's default
	/// markers.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub root_markers:           Vec<String>,
	/// Extra initialization options merged into
	/// `initializeParams.initializationOptions`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub initialization_options: Option<Value>,
	/// Disable this specific language server even when LSP is globally enabled.
	#[serde(default)]
	pub disabled:               bool,
}

/// Lifecycle state of a language server instance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum ServerStatus {
	/// Not running (or LSP disabled).
	#[default]
	Stopped,
	/// Process spawned; waiting for `initialize` handshake.
	Starting,
	/// Initialized and serving requests.
	Ready,
	/// Failed to start, crashed repeatedly, or encountered a fatal error.
	Error(String),
}

/// Zero-based line and UTF-16 code-unit character offset.
#[derive(
	Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Position {
	/// Zero-based line index.
	pub line:      u32,
	/// Zero-based UTF-16 code unit offset within the line.
	pub character: u32,
}

impl Position {
	/// Creates a new LSP position.
	#[must_use]
	pub const fn new(line: u32, character: u32) -> Self {
		Self { line, character }
	}
}

/// A half-open LSP text range `[start, end)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Range {
	/// Inclusive start position.
	pub start: Position,
	/// Exclusive end position.
	pub end:   Position,
}

impl Range {
	/// Creates a new range.
	#[must_use]
	pub const fn new(start: Position, end: Position) -> Self {
		Self { start, end }
	}
}

/// A location inside a document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
	/// Document URI (`file://...`).
	pub uri:   String,
	/// Range inside the document.
	pub range: Range,
}

/// A link between a source span and a target location.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationLink {
	/// Optional span of the origin symbol.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub origin_selection_range: Option<Range>,
	/// Target document URI.
	pub target_uri:             String,
	/// Full range of the target symbol.
	pub target_range:           Range,
	/// Highlighted range of the target symbol's name.
	pub target_selection_range: Range,
}

/// Unified response for definition / declaration / typeDefinition /
/// implementation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GotoDefinitionResponse {
	/// Single location.
	Scalar(Location),
	/// List of locations.
	Array(Vec<Location>),
	/// List of location links.
	Link(Vec<LocationLink>),
}

impl GotoDefinitionResponse {
	/// Flattens any variant into a list of `(uri, range)` locations.
	#[must_use]
	pub fn into_locations(self) -> Vec<Location> {
		match self {
			Self::Scalar(loc) => vec![loc],
			Self::Array(locs) => locs,
			Self::Link(links) => links
				.into_iter()
				.map(|l| Location { uri: l.target_uri, range: l.target_selection_range })
				.collect(),
		}
	}
}

/// Identifies a text document by URI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDocumentIdentifier {
	/// Document URI.
	pub uri: String,
}

/// Identifies a specific version of a text document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedTextDocumentIdentifier {
	/// Document URI.
	pub uri:     String,
	/// Monotonic document version.
	pub version: i32,
}

/// Identifies a text document with an optional version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalVersionedTextDocumentIdentifier {
	/// Document URI.
	pub uri:     String,
	/// Optional document version (`null` if unknown).
	pub version: Option<i32>,
}

/// Parameters referencing a position inside a document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentPositionParams {
	/// Target document.
	pub text_document: TextDocumentIdentifier,
	/// Position in the document.
	pub position:      Position,
}

/// Full metadata sent with `textDocument/didOpen`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentItem {
	/// Document URI.
	pub uri:         String,
	/// LSP language ID (e.g. `"rust"`, `"typescript"`).
	pub language_id: String,
	/// Initial document version.
	pub version:     i32,
	/// Full text content.
	pub text:        String,
}

/// Incremental or full content change sent with `textDocument/didChange`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentContentChangeEvent {
	/// Replaced range (omitted for full-document sync).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub range: Option<Range>,
	/// Replacement text.
	pub text:  String,
}

/// A textual edit replacing `range` with `new_text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextEdit {
	/// Range to replace.
	pub range:    Range,
	/// Replacement text.
	pub new_text: String,
}

/// Edits targeting a single versioned document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentEdit {
	/// Document to edit.
	pub text_document: OptionalVersionedTextDocumentIdentifier,
	/// Edits to apply.
	pub edits:         Vec<TextEdit>,
}

/// A resource operation or document edit inside
/// `WorkspaceEdit::document_changes`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DocumentChangeOperation {
	/// Text edits to an existing document.
	Edit(TextDocumentEdit),
	/// File create / rename / delete operation.
	Op(ResourceOp),
}

/// File-level resource operations inside `WorkspaceEdit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ResourceOp {
	/// Create a file.
	Create {
		/// URI of the file to create.
		uri: String,
	},
	/// Rename a file.
	#[serde(rename_all = "camelCase")]
	Rename {
		/// Existing URI.
		old_uri: String,
		/// New URI.
		new_uri: String,
	},
	/// Delete a file.
	Delete {
		/// URI of the file to delete.
		uri: String,
	},
}

/// Multi-file edit returned by rename, code actions, etc.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEdit {
	/// Map of document URI → list of text edits.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub changes:          Option<BTreeMap<String, Vec<TextEdit>>>,
	/// Ordered document edits and resource operations.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub document_changes: Option<Vec<DocumentChangeOperation>>,
}

impl WorkspaceEdit {
	/// Collects all per-file text edits from either `document_changes` or
	/// `changes`, grouped by document URI.
	#[must_use]
	pub fn file_edits(&self) -> BTreeMap<String, Vec<TextEdit>> {
		let mut out: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
		if let Some(doc_changes) = &self.document_changes {
			for op in doc_changes {
				if let DocumentChangeOperation::Edit(edit) = op {
					out.entry(edit.text_document.uri.clone())
						.or_default()
						.extend(edit.edits.iter().cloned());
				}
			}
		} else if let Some(changes) = &self.changes {
			for (uri, edits) in changes {
				out.entry(uri.clone())
					.or_default()
					.extend(edits.iter().cloned());
			}
		}
		out
	}
}

/// Diagnostic severity levels per LSP 3.17.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
	/// Error (1).
	Error       = 1,
	/// Warning (2).
	Warning     = 2,
	/// Information (3).
	Information = 3,
	/// Hint (4).
	Hint        = 4,
}

impl Serialize for DiagnosticSeverity {
	fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		s.serialize_u8(*self as u8)
	}
}

impl<'de> Deserialize<'de> for DiagnosticSeverity {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		let v = u8::deserialize(d)?;
		Ok(match v {
			1 => Self::Error,
			2 => Self::Warning,
			3 => Self::Information,
			_ => Self::Hint,
		})
	}
}

/// Related information attached to a diagnostic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticRelatedInformation {
	/// Location of the related info.
	pub location: Location,
	/// Explanatory message.
	pub message:  String,
}

/// A diagnostic published by a language server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
	/// Range of the diagnostic.
	pub range:               Range,
	/// Severity (defaults to Error when omitted).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub severity:            Option<DiagnosticSeverity>,
	/// Optional diagnostic code (number or string).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub code:                Option<Value>,
	/// Human-readable source name (e.g. `"rustc"`, `"ts"`).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub source:              Option<String>,
	/// Diagnostic message.
	pub message:             String,
	/// Optional tags (1 = Unnecessary, 2 = Deprecated).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tags:                Option<Vec<u8>>,
	/// Related locations.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub related_information: Option<Vec<DiagnosticRelatedInformation>>,
	/// Opaque data preserved for code actions.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub data:                Option<Value>,
}

/// Parameters of `textDocument/publishDiagnostics`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishDiagnosticsParams {
	/// Document URI.
	pub uri:         String,
	/// Optional document version.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub version:     Option<i32>,
	/// Full list of current diagnostics for this document.
	pub diagnostics: Vec<Diagnostic>,
}

/// Markup kind (`plaintext` or `markdown`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkupKind {
	/// Plain text.
	#[default]
	PlainText,
	/// Markdown.
	Markdown,
}

/// Documentation or hover markup content.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkupContent {
	/// `PlainText` or Markdown.
	pub kind:  MarkupKind,
	/// Content text.
	pub value: String,
}

/// Plain string or structured [`MarkupContent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Documentation {
	/// Raw string.
	String(String),
	/// Marked-up content.
	Markup(MarkupContent),
}

impl Documentation {
	/// Extracts the display text.
	#[must_use]
	pub fn as_str(&self) -> &str {
		match self {
			Self::String(s) => s,
			Self::Markup(m) => &m.value,
		}
	}
}

/// Legacy marked string in hover responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MarkedString {
	/// Plain or markdown string.
	String(String),
	/// Language-tagged code snippet.
	LanguageString {
		/// Language identifier.
		language: String,
		/// Code snippet.
		value:    String,
	},
}

impl MarkedString {
	/// Renders as Markdown text.
	#[must_use]
	pub fn to_markdown(&self) -> String {
		match self {
			Self::String(s) => s.clone(),
			Self::LanguageString { language, value } => format!("```{language}\n{value}\n```"),
		}
	}
}

/// Contents of a hover response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HoverContents {
	/// Preferred LSP 3.x markup content.
	Markup(MarkupContent),
	/// Single legacy marked string.
	Scalar(MarkedString),
	/// Array of legacy marked strings.
	Array(Vec<MarkedString>),
}

impl HoverContents {
	/// Renders the hover contents into a single Markdown string.
	#[must_use]
	pub fn to_markdown(&self) -> String {
		match self {
			Self::Markup(m) => m.value.clone(),
			Self::Scalar(s) => s.to_markdown(),
			Self::Array(arr) => arr
				.iter()
				.map(MarkedString::to_markdown)
				.filter(|s| !s.is_empty())
				.collect::<Vec<_>>()
				.join("\n\n---\n\n"),
		}
	}
}

/// Result of `textDocument/hover`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hover {
	/// Hover content.
	pub contents: HoverContents,
	/// Optional range of the hovered symbol.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub range:    Option<Range>,
}

/// How completion was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionTriggerKind {
	/// Manually invoked (`Ctrl+Space`).
	Invoked          = 1,
	/// Triggered by a trigger character (e.g. `.`, `:`).
	TriggerCharacter = 2,
	/// Triggered for incomplete completions.
	TriggerForIncompleteCompletions = 3,
}

impl Serialize for CompletionTriggerKind {
	fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		s.serialize_u8(*self as u8)
	}
}

impl<'de> Deserialize<'de> for CompletionTriggerKind {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		Ok(match u8::deserialize(d)? {
			2 => Self::TriggerCharacter,
			3 => Self::TriggerForIncompleteCompletions,
			_ => Self::Invoked,
		})
	}
}

/// Optional trigger context sent with `textDocument/completion`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionContext {
	/// How completion was triggered.
	pub trigger_kind:      CompletionTriggerKind,
	/// Trigger character when `trigger_kind == TriggerCharacter`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub trigger_character: Option<String>,
}

/// LSP `CompletionItemKind` numeric codes (1..=25).
pub type CompletionItemKind = u8;

/// LSP `InsertTextFormat` (1 = `PlainText`, 2 = Snippet).
pub type InsertTextFormat = u8;

/// Either a standard `TextEdit` or an `InsertReplaceEdit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionTextEdit {
	/// Standard edit replacing `range`.
	Edit(TextEdit),
	/// Insert/replace edit (we use `replace` range by default).
	InsertReplace {
		/// Text to insert.
		#[serde(rename = "newText")]
		new_text: String,
		/// Range for insert mode.
		insert:   Range,
		/// Range for replace mode.
		replace:  Range,
	},
}

impl CompletionTextEdit {
	/// Converts into a standard [`TextEdit`].
	#[must_use]
	pub fn into_text_edit(self) -> TextEdit {
		match self {
			Self::Edit(edit) => edit,
			Self::InsertReplace { new_text, replace, .. } => TextEdit { range: replace, new_text },
		}
	}
}

/// One completion candidate returned by `textDocument/completion`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItem {
	/// Display label.
	pub label:                 String,
	/// Kind code (1..=25).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind:                  Option<CompletionItemKind>,
	/// Short type/signature detail.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub detail:                Option<String>,
	/// Documentation (may be populated after `completionItem/resolve`).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub documentation:         Option<Documentation>,
	/// Whether deprecated.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub deprecated:            Option<bool>,
	/// Whether preselected by the server.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub preselect:             Option<bool>,
	/// Sort key override.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sort_text:             Option<String>,
	/// Filter text override.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub filter_text:           Option<String>,
	/// Text inserted if `text_edit` is absent.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub insert_text:           Option<String>,
	/// 1 = `PlainText`, 2 = Snippet.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub insert_text_format:    Option<InsertTextFormat>,
	/// Primary edit to apply.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub text_edit:             Option<CompletionTextEdit>,
	/// Additional edits (e.g. auto-imports).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub additional_text_edits: Option<Vec<TextEdit>>,
	/// Opaque payload preserved for `completionItem/resolve`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub data:                  Option<Value>,
}

/// Paginated list of completion items.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionList {
	/// Whether further typing should re-query the server.
	pub is_incomplete: bool,
	/// Completion items.
	pub items:         Vec<CompletionItem>,
}

/// Result of `textDocument/completion`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionResponse {
	/// Bare array of items.
	Array(Vec<CompletionItem>),
	/// Structured list with `isIncomplete`.
	List(CompletionList),
}

impl CompletionResponse {
	/// Normalizes into a [`CompletionList`].
	#[must_use]
	pub fn into_list(self) -> CompletionList {
		match self {
			Self::Array(items) => CompletionList { is_incomplete: false, items },
			Self::List(list) => list,
		}
	}
}

/// Parameter label inside signature help (string or UTF-16 offset pair).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParameterLabel {
	/// Exact substring label.
	Simple(String),
	/// `[start, end]` offsets in the signature label.
	Offsets([u32; 2]),
}

/// One parameter of a callable signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterInformation {
	/// Parameter label.
	pub label:         ParameterLabel,
	/// Optional documentation.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub documentation: Option<Documentation>,
}

/// One overload signature in signature help.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInformation {
	/// Full signature text.
	pub label:            String,
	/// Optional documentation.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub documentation:    Option<Documentation>,
	/// Parameters.
	#[serde(default)]
	pub parameters:       Vec<ParameterInformation>,
	/// Optional active parameter override for this signature.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub active_parameter: Option<u32>,
}

/// Result of `textDocument/signatureHelp`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelp {
	/// Available signatures.
	pub signatures:       Vec<SignatureInformation>,
	/// Active signature index.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub active_signature: Option<u32>,
	/// Active parameter index.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub active_parameter: Option<u32>,
}

/// Highlight occurrence in `textDocument/documentHighlight`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentHighlight {
	/// Range of the highlight.
	pub range: Range,
	/// 1 = Text, 2 = Read, 3 = Write.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind:  Option<u8>,
}

/// Server-executed command reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
	/// Display title.
	pub title:     String,
	/// Command identifier.
	pub command:   String,
	/// Optional arguments.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub arguments: Option<Vec<Value>>,
}

/// A quick-fix or refactoring action returned by `textDocument/codeAction`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeAction {
	/// Human-readable title.
	pub title:        String,
	/// Action kind (e.g. `"quickfix"`, `"refactor"`,
	/// `"source.organizeImports"`).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind:         Option<String>,
	/// Diagnostics resolved by this action.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub diagnostics:  Option<Vec<Diagnostic>>,
	/// Whether the server marks this as the preferred quick-fix.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub is_preferred: Option<bool>,
	/// Workspace edit to apply directly.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub edit:         Option<WorkspaceEdit>,
	/// Optional command to run.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub command:      Option<Command>,
	/// Opaque data for `codeAction/resolve`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub data:         Option<Value>,
}

/// Entry returned by `textDocument/codeAction`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodeActionOrCommand {
	/// Structured code action.
	CodeAction(Box<CodeAction>),
	/// Bare command.
	Command(Command),
}

/// Result of `textDocument/prepareRename`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrepareRenameResponse {
	/// Range with placeholder text.
	RangeWithPlaceholder {
		/// Symbol range.
		range:       Range,
		/// Initial placeholder text.
		placeholder: String,
	},
	/// Server default behavior marker.
	DefaultBehavior {
		/// `true` when client should use word under cursor.
		#[serde(rename = "defaultBehavior")]
		default_behavior: bool,
	},
	/// Bare range.
	Range(Range),
}

/// Hierarchical symbol returned by `textDocument/documentSymbol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentSymbol {
	/// Symbol name.
	pub name:            String,
	/// Optional detail (e.g. signature).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub detail:          Option<String>,
	/// LSP `SymbolKind` (1..=26).
	pub kind:            u8,
	/// Full range enclosing this symbol.
	pub range:           Range,
	/// Range of the symbol's identifier.
	pub selection_range: Range,
	/// Nested child symbols.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub children:        Option<Vec<Self>>,
}

/// Flat symbol returned by `workspace/symbol` or legacy `documentSymbol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolInformation {
	/// Symbol name.
	pub name:           String,
	/// LSP `SymbolKind` (1..=26).
	pub kind:           u8,
	/// Symbol location.
	pub location:       Location,
	/// Enclosing container name.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub container_name: Option<String>,
}

/// Result of `textDocument/documentSymbol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DocumentSymbolResponse {
	/// Hierarchical tree.
	Nested(Vec<DocumentSymbol>),
	/// Flat list.
	Flat(Vec<SymbolInformation>),
}

/// Formatting options sent with `formatting` / `rangeFormatting`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormattingOptions {
	/// Size of a tab in spaces.
	pub tab_size:                 u32,
	/// Prefer spaces over tabs.
	pub insert_spaces:            bool,
	/// Trim trailing whitespace.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub trim_trailing_whitespace: Option<bool>,
	/// Insert final newline.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub insert_final_newline:     Option<bool>,
}

/// Label part of an inlay hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlayHintLabelPart {
	/// Displayed text fragment.
	pub value:   String,
	/// Optional tooltip.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tooltip: Option<Documentation>,
}

/// Label of an inlay hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InlayHintLabel {
	/// Plain string label.
	String(String),
	/// Multi-part label.
	Parts(Vec<InlayHintLabelPart>),
}

impl InlayHintLabel {
	/// Flattens the label into a display string.
	#[must_use]
	pub fn text(&self) -> String {
		match self {
			Self::String(s) => s.clone(),
			Self::Parts(parts) => parts.iter().map(|p| p.value.as_str()).collect(),
		}
	}
}

/// An inline type or parameter hint returned by `textDocument/inlayHint`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlayHint {
	/// Position where the hint appears.
	pub position:      Position,
	/// Text of the hint.
	pub label:         InlayHintLabel,
	/// 1 = Type, 2 = Parameter.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind:          Option<u8>,
	/// Add padding before the hint.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub padding_left:  Option<bool>,
	/// Add padding after the hint.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub padding_right: Option<bool>,
	/// Optional tooltip.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tooltip:       Option<Documentation>,
}

/// Text document sync kind negotiated during `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextDocumentSyncKind {
	/// Server does not want sync notifications (0).
	None        = 0,
	/// Send full document text on every change (1).
	Full        = 1,
	/// Send incremental range edits on every change (2).
	#[default]
	Incremental = 2,
}

/// Normalized capabilities advertised by a language server during `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCapabilities {
	/// Incremental vs full document sync.
	pub incremental_sync:     bool,
	/// Server supports `textDocument/completion`.
	pub completion:           bool,
	/// Server supports `completionItem/resolve`.
	pub completion_resolve:   bool,
	/// Characters that automatically trigger completion (e.g. `.`, `:`).
	pub completion_triggers:  Vec<String>,
	/// Server supports `textDocument/hover`.
	pub hover:                bool,
	/// Server supports `textDocument/signatureHelp`.
	pub signature_help:       bool,
	/// Characters that trigger signature help (e.g. `(`, `,`).
	pub signature_triggers:   Vec<String>,
	/// Characters that retrigger signature help.
	pub signature_retriggers: Vec<String>,
	/// Server supports `textDocument/definition`.
	pub definition:           bool,
	/// Server supports `textDocument/declaration`.
	pub declaration:          bool,
	/// Server supports `textDocument/typeDefinition`.
	pub type_definition:      bool,
	/// Server supports `textDocument/implementation`.
	pub implementation:       bool,
	/// Server supports `textDocument/references`.
	pub references:           bool,
	/// Server supports `textDocument/documentHighlight`.
	pub document_highlight:   bool,
	/// Server supports `textDocument/codeAction`.
	pub code_action:          bool,
	/// Server supports `textDocument/rename`.
	pub rename:               bool,
	/// Server supports `textDocument/prepareRename`.
	pub prepare_rename:       bool,
	/// Server supports `textDocument/documentSymbol`.
	pub document_symbol:      bool,
	/// Server supports `workspace/symbol`.
	pub workspace_symbol:     bool,
	/// Server supports `textDocument/formatting`.
	pub formatting:           bool,
	/// Server supports `textDocument/rangeFormatting`.
	pub range_formatting:     bool,
	/// Server supports `textDocument/inlayHint`.
	pub inlay_hint:           bool,
	/// Server supports `textDocument/semanticTokens` (the whole document or a
	/// range).
	#[serde(default)]
	pub semantic_tokens:      bool,
}

impl ServerCapabilities {
	/// Parses the raw `capabilities` JSON object from `InitializeResult`.
	#[must_use]
	pub fn from_raw(raw: &Value) -> Self {
		let flag = |key: &str| match raw.get(key) {
			Some(Value::Bool(b)) => *b,
			Some(Value::Object(_)) => true,
			_ => false,
		};
		let str_list = |obj: Option<&Value>, key: &str| -> Vec<String> {
			obj.and_then(|o| o.get(key))
				.and_then(Value::as_array)
				.map_or_default(|arr| {
					arr.iter()
						.filter_map(|v| v.as_str().map(str::to_owned))
						.collect()
				})
		};
		let incremental_sync = match raw.get("textDocumentSync") {
			Some(Value::Number(n)) => n.as_u64() == Some(2),
			Some(Value::Object(obj)) => obj
				.get("change")
				.and_then(Value::as_u64)
				.is_some_and(|c| c == 2),
			_ => false,
		};
		let comp = raw.get("completionProvider");
		let sig = raw.get("signatureHelpProvider");
		let rename_obj = raw.get("renameProvider");
		Self {
			incremental_sync,
			completion: comp.is_some_and(|v| !v.is_null() && *v != Value::Bool(false)),
			completion_resolve: comp
				.and_then(|v| v.get("resolveProvider"))
				.and_then(Value::as_bool)
				.unwrap_or(false),
			completion_triggers: str_list(comp, "triggerCharacters"),
			hover: flag("hoverProvider"),
			signature_help: sig.is_some_and(|v| !v.is_null() && *v != Value::Bool(false)),
			signature_triggers: str_list(sig, "triggerCharacters"),
			signature_retriggers: str_list(sig, "retriggerCharacters"),
			definition: flag("definitionProvider"),
			declaration: flag("declarationProvider"),
			type_definition: flag("typeDefinitionProvider"),
			implementation: flag("implementationProvider"),
			references: flag("referencesProvider"),
			document_highlight: flag("documentHighlightProvider"),
			code_action: flag("codeActionProvider"),
			rename: flag("renameProvider"),
			prepare_rename: rename_obj
				.and_then(|v| v.get("prepareProvider"))
				.and_then(Value::as_bool)
				.unwrap_or(false),
			document_symbol: flag("documentSymbolProvider"),
			workspace_symbol: flag("workspaceSymbolProvider"),
			formatting: flag("documentFormattingProvider"),
			range_formatting: flag("documentRangeFormattingProvider"),
			inlay_hint: flag("inlayHintProvider"),
			semantic_tokens: crate::semantic::SemanticProvider::from_raw(raw).is_some(),
		}
	}
}

/// Converts a `CompletionItemKind` code into a short display tag.
#[must_use]
pub const fn completion_kind_tag(kind: Option<CompletionItemKind>) -> &'static str {
	match kind {
		Some(1) => "txt",
		Some(2) => "mtd",
		Some(3) => "fn",
		Some(4) => "new",
		Some(5) => "fld",
		Some(6) => "var",
		Some(7) => "cls",
		Some(8) => "ifc",
		Some(9) => "mod",
		Some(10) => "prp",
		Some(11) => "uni",
		Some(12) => "val",
		Some(13) => "enm",
		Some(14) => "kw",
		Some(15) => "snp",
		Some(16) => "clr",
		Some(17) => "fil",
		Some(18) => "ref",
		Some(19) => "dir",
		Some(20) => "mem",
		Some(21) => "cst",
		Some(22) => "str",
		Some(23) => "evt",
		Some(24) => "op",
		Some(25) => "typ",
		_ => "sym",
	}
}

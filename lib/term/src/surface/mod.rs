//! Tern Surface Protocol (TSP) surfaces: program-owned documents shown in a
//! pane (`docs/src/protocol/`).
//!
//! A program describes its UI as a tree of semantic components over in-band
//! APC (`ESC _ tsp;… ESC \`); the screen parses the messages
//! ([`wire`]), keeps one [`Document`] per [`Surface`] and applies frames op by
//! op ([`doc`]). An inline or flow surface is anchored in the grid by one row
//! carrying its [`SurfaceId`] and scrolls into history with it; everything in
//! it stays editable by id wherever it sits. Renderers read the documents
//! through [`crate::Screen::surfaces`] and diff by the nodes' stamps; a
//! surface's stylesheets (`s`) ride along with it.
//!
//! The screen side (dispatch, anchoring, crash-close, snapshots) lives in
//! `screen/surface.rs`; this module holds the model. Command lens blocks
//! ([`SurfaceMode::Block`]) are the terminal's own surfaces, holding a shell
//! command's output (`screen/lens.rs`).

pub(crate) mod blob_cache;
pub(crate) mod chunks;
pub(crate) mod doc;
pub mod part;
pub mod search;
pub use wire::Frame;
#[cfg(test)]
mod tests;
pub(crate) mod wire;

use std::{
	collections::{HashMap, HashSet},
	mem,
	num::NonZeroU32,
	path::Path,
	sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use stencil_encoding::hex;
use stencil_filetype::FileType;

pub use self::{
	chunks::{
		ChunkMeta, ChunkSearchHit, DEFAULT_BLOCKS_PER_CHUNK, DecodedChunk, FrozenSurfaceArchive,
		FrozenSurfaceHeader, PagedMain,
	},
	doc::{
		Derived, Document, EpochId, InstanceUid, Kind, Node, Reveal, RevealAt, ScrollBy,
		ScrollRequest,
	},
};

/// A screen-mode surface drawn in place of the live inline surface it
/// covers ([`Surfaces::stand_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandIn {
	/// The screen-mode surface.
	pub screen: SurfaceId,
	/// The inline surface it covers, its document kept unseen.
	pub inline: SurfaceId,
	/// The screen surface has its first presentation, including the
	/// composer of an omp chat. Until then hosts keep drawing the inline
	/// surface, composer included.
	pub drawn:  bool,
}

/// A screen-local handle of a surface: what an anchor row carries. Not the
/// program's wire id, which several closed surfaces in one scrollback may
/// share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SurfaceId(NonZeroU32);

impl SurfaceId {
	/// The handle numbered `n` (0 has none).
	#[must_use]
	pub fn new(n: u32) -> Option<Self> {
		NonZeroU32::new(n).map(Self)
	}

	/// The handle's number (packed lines, snapshots and the daemon wire
	/// carry it).
	#[must_use]
	pub const fn get(self) -> u32 {
		self.0.get()
	}
}

/// How a surface sits in its pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SurfaceMode {
	/// Anchored at a grid row of the main screen, flowing with scrollback;
	/// while live it owns the pane (a session like omp's).
	#[default]
	Inline,
	/// Filling the pane like the alternate screen; discarded on close.
	Screen,
	/// Anchored like `Inline`, but part of a command's output (a CLI's
	/// widget among its printed lines): never owns the pane, and the next
	/// prompt closes it and keeps it like a lens block.
	Flow,
	/// A shell command's diverted output read by a command lens: anchored
	/// like `Inline`, terminal-originated and closed (no program talks to
	/// it), kept past the next prompt (`crate::Lens`).
	Block,
}

/// The base face of a surface's regions (`o`'s `font`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SurfaceFont {
	/// The terminal's mono face on its cell grid: every surface unless asked.
	#[default]
	Mono,
	/// The UI face for people's text; machine strings and kinds stay mono.
	Sans,
}

impl SurfaceFont {
	/// `o`'s `font` value: `"sans"`, else (absent, `"mono"`, unknown) mono.
	#[must_use]
	pub fn parse(value: Option<&str>) -> Self {
		match value {
			Some("sans") => Self::Sans,
			_ => Self::Mono,
		}
	}

	/// The wire name (`"mono"`, `"sans"`).
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Mono => "mono",
			Self::Sans => "sans",
		}
	}
}

/// A surface's lifecycle state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SurfaceState {
	/// Receiving frames; `dock` and `layer` are shown.
	#[default]
	Live,
	/// Live, but the pane is handed back to the grid (`suspend` op): keeps
	/// its place, takes no pointer focus.
	Suspended,
	/// Closed with `keep`: `main` stays in scrollback, not editable until
	/// adopted.
	Closed,
	/// Process hibernated: `main` and `dock` stay rendered and locally
	/// interactive; `layer` stripped, no program listens; adoptable on wake.
	Hibernated,
}

/// Which screen buffer a surface belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Buffer {
	/// The main screen.
	#[default]
	Main,
	/// The alternate screen.
	Alt,
}

/// One program-owned document in a pane.
#[derive(Clone, Debug)]
pub struct Surface {
	/// The screen-local handle.
	pub(crate) key:            SurfaceId,
	/// The program's id.
	pub(crate) id:             String,
	/// Inline, full-screen, flow or a lens block.
	pub(crate) mode:           SurfaceMode,
	/// Live, suspended or closed.
	pub(crate) closed:         bool,
	/// The buffer it belongs to.
	pub(crate) buffer:         Buffer,
	/// `o`'s `title`.
	pub(crate) title:          Option<String>,
	/// `o`'s `role`.
	pub(crate) role:           Option<String>,
	/// `o`'s `font`.
	pub(crate) font:           SurfaceFont,
	/// `o` said `chat:true`: the surface is a chat session
	/// ([`Surface::chat`]).
	pub(crate) chat:           bool,
	/// `o` said `inline:true`: a screen surface drawn in place of the live
	/// inline surface it covers ([`Surfaces::stand_in`]).
	pub(crate) stands_in:      bool,
	/// The document.
	pub(crate) doc:            Document,
	/// The last applied frame's `s`.
	pub(crate) seq:            u64,
	/// The highest `s` acknowledged to the program.
	pub(crate) acked:          u64,
	/// The stylesheets its `s` messages sent, in cascade order.
	pub(crate) sheets:         Vec<ProgramSheet>,
	/// [`Surfaces::sheets`] when `sheets` last changed (0: never).
	pub(crate) sheets_version: u64,
	/// `o` said `listen:false`: the program doesn't read its input, so
	/// nothing (events, acks, answers) is sent for it.
	pub(crate) quiet:          bool,
	/// `o` said `closable:true`: the program keeps nothing that closing
	/// its pane would lose, so the host closes it without asking.
	pub(crate) closable:       bool,
	/// Replayed from another screen's scrollback
	/// ([`crate::Screen::seed_surfaces`]): no program owns it, so a shell
	/// prompt leaves it and no program adopts it.
	pub(crate) seeded:         bool,
	/// Its program was stopped to save resources
	/// ([`crate::Screen::hibernate_live_surfaces`]): neither open nor
	/// closed, it keeps `main` and `dock` until a program adopts it.
	pub(crate) hibernated:     bool,
	/// The paging of a `main` holding only some chunks of a frozen
	/// transcript ([`Surface::from_frozen_tail`]).
	pub(crate) paged:          Option<PagedMain>,
	/// What the last snapshot serialized of the document.
	pub(crate) wire:           WireCache,
	/// How many grid/scrollback rows a [`SurfaceMode::Block`] covers when
	/// output stays in the main grid (`ConPTY` shadow capture: 1 for a normal
	/// single-row anchor).
	pub(crate) covered_rows:   usize,
}

/// The text a composer holds: what a host keeps of a hibernated pane's
/// draft, or hands to the program that wakes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerDraft {
	/// The composer's editor or input node.
	pub node_id:         String,
	/// Its `text`.
	pub text:            String,
	/// The composer holds attachments (`attachment` nodes, or the field's
	/// `attachments` or `decor` blobs) besides the text.
	pub has_attachments: bool,
	/// True iff the writable prompt composer itself has focus and no
	/// prerequisite dialog/overlay is active in the surface.
	pub focused:         bool,
}

/// Whether `node` is a writable prompt composer field (not an ask/bash/python
/// editor, and not readonly, disabled or hidden).
fn is_writable_prompt_field(doc: &Document, node: &Node) -> bool {
	if !part::in_prompt_composer(doc, node) {
		return false;
	}
	if node
		.role()
		.is_some_and(|r| matches!(r, "omp.editor.ask" | "omp.editor.bash" | "omp.editor.python"))
	{
		return false;
	}
	if node.prop("readonly").and_then(Value::as_bool) == Some(true) {
		return false;
	}
	!std::iter::successors(Some(node), |n| n.parent().and_then(|id| doc.get(id))).any(|n| {
		part::asks(n)
			|| n.prop("disabled").and_then(Value::as_bool) == Some(true)
			|| n.prop("hidden").and_then(Value::as_bool) == Some(true)
	})
}

/// A surface's [`doc::WireMemo`], locked as snapshots read the screen
/// shared. A copy of the surface starts without one.
#[derive(Default)]
pub(crate) struct WireCache(pub(crate) parking_lot::Mutex<doc::WireMemo>);

impl Clone for WireCache {
	fn clone(&self) -> Self {
		Self::default()
	}
}

impl std::fmt::Debug for WireCache {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("WireCache")
	}
}

impl Surface {
	/// A fresh live surface.
	pub(crate) fn new(key: SurfaceId, id: &str, mode: SurfaceMode, buffer: Buffer) -> Self {
		Self {
			key,
			id: id.to_owned(),
			mode,
			closed: false,
			buffer,
			title: None,
			role: None,
			font: SurfaceFont::Mono,
			chat: false,
			stands_in: false,
			doc: Document::new(id),
			seq: 0,
			acked: 0,
			sheets: Vec::new(),
			sheets_version: 0,
			quiet: false,
			closable: false,
			seeded: false,
			hibernated: false,
			paged: None,
			wire: WireCache::default(),
			covered_rows: 1,
		}
	}

	/// The program stylesheets (`s`) of this surface in cascade order. They
	/// stay after close, so its scrollback keeps its look.
	#[must_use]
	pub fn sheets(&self) -> &[ProgramSheet] {
		&self.sheets
	}

	/// Changes whenever [`Surface::sheets`] does, increasing screen-wide (0:
	/// never had any), so a renderer compares it instead of the sheets.
	#[must_use]
	pub const fn sheets_version(&self) -> u64 {
		self.sheets_version
	}

	/// Whether its program reads events: open and not opened with
	/// `listen:false`. The view makes controls inert otherwise.
	#[must_use]
	pub const fn listens(&self) -> bool {
		self.is_open() && !self.quiet
	}

	/// The screen-local handle anchor rows carry.
	#[must_use]
	pub const fn key(&self) -> SurfaceId {
		self.key
	}

	/// The program's id (`sf` of its frames).
	#[must_use]
	pub fn id(&self) -> &str {
		&self.id
	}

	/// Inline, full-screen, flow or a lens block.
	#[must_use]
	pub const fn mode(&self) -> SurfaceMode {
		self.mode
	}

	/// Live, suspended, closed or hibernated.
	#[must_use]
	pub const fn state(&self) -> SurfaceState {
		if self.hibernated {
			SurfaceState::Hibernated
		} else if self.closed {
			SurfaceState::Closed
		} else if self.doc.suspended() {
			SurfaceState::Suspended
		} else {
			SurfaceState::Live
		}
	}

	/// Whether frames reach it (live or suspended); a hibernated one has no
	/// program to send them.
	#[must_use]
	pub const fn is_open(&self) -> bool {
		!self.closed && !self.hibernated
	}

	/// Whether its program was hibernated ([`SurfaceState::Hibernated`]).
	#[must_use]
	pub const fn is_hibernated(&self) -> bool {
		self.hibernated
	}

	/// Whether hosts show its `dock`: live or hibernated.
	#[must_use]
	pub const fn has_dock(&self) -> bool {
		matches!(self.state(), SurfaceState::Live | SurfaceState::Hibernated)
	}

	/// The paging of its `main` over a frozen transcript, while it has one.
	#[must_use]
	pub const fn paged(&self) -> Option<&PagedMain> {
		self.paged.as_ref()
	}

	/// The prompt composer's field in `dock` (the focused editor or input
	/// of a prompt composer, else the first) and what it holds.
	#[must_use]
	pub fn composer_draft(&self) -> Option<ComposerDraft> {
		let doc = &self.doc;
		let dock = doc
			.get("dock")
			.filter(|n| n.parent() == Some(doc.root().id()))?;
		let focus = doc.focus();
		let (mut first, mut focused, mut attached) = (None, None, false);
		doc.walk(dock, &mut |node| {
			attached |= node.kind() == Kind::Attachment;
			if matches!(node.kind(), Kind::Editor | Kind::Input) && is_writable_prompt_field(doc, node)
			{
				first.get_or_insert(node);
				if focus == Some(node.id()) {
					focused = Some(node);
				}
			}
		});
		let field = focused.or(first)?;
		let listed = field
			.prop("attachments")
			.and_then(Value::as_array)
			.is_some_and(|a| !a.is_empty());
		let decorated = drawn_blobs(field.kind(), field.props()).next().is_some();
		Some(ComposerDraft {
			node_id:         field.id().to_owned(),
			text:            field.text().to_owned(),
			has_attachments: attached || listed || decorated,
			focused:         focus == Some(field.id()) && !doc.has_blocking_overlay(),
		})
	}

	/// Replaces a hibernated dock editor's draft, caret (byte offset) and
	/// optional `decor` together.
	pub fn set_local_draft(
		&mut self,
		node_id: &str,
		text: String,
		cursor: usize,
		decor: Option<Value>,
	) -> bool {
		let doc = &self.doc;
		if !self.hibernated
			|| !doc.get(node_id).is_some_and(|node| {
				node.kind() == Kind::Editor
					&& is_writable_prompt_field(doc, node)
					&& std::iter::successors(Some(node), |n| n.parent().and_then(|id| doc.get(id)))
						.any(|n| n.id() == "dock" && n.parent() == Some(doc.root().id()))
			}) {
			return false;
		}
		let Some(prefix) = text.get(..cursor) else {
			return false;
		};
		let cursor = prefix.encode_utf16().count();
		let mut changes = json!({"cursor": cursor, "anchor": null});
		changes["text"] = Value::String(text);
		if let Some(decor) = decor {
			changes["decor"] = decor;
		}
		let op = Value::Array(vec![Value::from("set"), Value::from(node_id), changes]);
		self.doc.apply_frame(&[op], 0).is_empty()
	}

	/// The title `o` gave.
	#[must_use]
	pub fn title(&self) -> Option<&str> {
		self.title.as_deref()
	}

	/// The role `o` gave.
	#[must_use]
	pub fn role(&self) -> Option<&str> {
		self.role.as_deref()
	}

	/// The base face `o` gave its regions.
	#[must_use]
	pub const fn font(&self) -> SurfaceFont {
		self.font
	}

	/// Whether it is a chat session: `main` holds a transcript and `dock`
	/// its composer. `o` said `chat:true`, or its role is omp's
	/// `omp.session`. Hosts treat the pane of a live one as an agent.
	#[must_use]
	pub fn chat(&self) -> bool {
		self.chat || self.role() == Some("omp.session")
	}

	/// Whether its program speaks omp's dialect: the surface's role is one
	/// of omp's (`omp.session`, `omp.rewind`). Hosts keep omp's stricter
	/// rules for it (a prompt goes only to the focused editor).
	#[must_use]
	pub fn speaks_omp(&self) -> bool {
		self.role().is_some_and(|role| role.starts_with("omp."))
	}

	/// Whether the user's chat style draws it: a chat session
	/// ([`Surface::chat`]), or another of omp's pages (`omp.rewind`,
	/// `omp.debug`), which wear the style too.
	#[must_use]
	pub fn chat_styled(&self) -> bool {
		self.chat || self.speaks_omp()
	}

	/// The document.
	#[must_use]
	pub const fn doc(&self) -> &Document {
		&self.doc
	}

	/// The last applied frame's sequence number: 0 before the first one
	/// since the program opened or adopted the surface.
	#[must_use]
	pub const fn seq(&self) -> u64 {
		self.seq
	}

	/// Whether its program waits for the `ack` of the last applied frame: the
	/// host owes it once it drew that ([`crate::Screen::surface_rendered`]).
	#[must_use]
	pub const fn unacked(&self) -> bool {
		self.listens() && self.seq > self.acked
	}

	/// The latest `reveal` request (compare its `serial`).
	#[must_use]
	pub const fn reveal(&self) -> Option<&Reveal> {
		self.doc.reveal()
	}

	/// How many `focus` ops left no field focused (compare it;
	/// [`Document::unfocused`]).
	#[must_use]
	pub const fn unfocused(&self) -> u64 {
		self.doc.unfocused()
	}

	/// The latest `scroll` request (compare its `serial`).
	#[must_use]
	pub const fn scroll(&self) -> Option<&ScrollRequest> {
		self.doc.scroll()
	}

	/// A block's captured output as the command wrote it (the `raw` node's
	/// text); `None` unless the surface is a [`SurfaceMode::Block`].
	#[must_use]
	pub fn block_raw(&self) -> Option<&str> {
		(self.mode == SurfaceMode::Block).then(|| self.doc.node_text("raw").unwrap_or_default())
	}

	/// A block's output as plain text, as a terminal of the capture's width
	/// shows it (wrapped rows joined, trailing blanks and empty lines at the
	/// end trimmed, lines joined by `\n`); `None` unless the surface is a
	/// [`SurfaceMode::Block`]. Copy, find and captures read blocks this way.
	#[must_use]
	pub fn block_text(&self) -> Option<String> {
		let raw = self.block_raw()?;
		let mut text = crate::Screen::block_screen(raw, self.block_cols()).capture(
			crate::CaptureFormat::Text,
			crate::Capture { scrollback: true, surfaces: false },
		);
		text.pop();
		Some(text)
	}

	/// The pane width a block captured at (its `b` node's `cols`).
	pub(crate) fn block_cols(&self) -> u16 {
		self
			.doc
			.get("b")
			.and_then(|b| b.prop("cols"))
			.and_then(serde_json::Value::as_u64)
			.and_then(|cols| u16::try_from(cols).ok())
			.unwrap_or(80)
	}

	/// How many terminal rows this surface replaces from its anchor row
	/// down (always `1` except for a `ConPTY` shadow lens block covering
	/// multi-line grid output).
	#[must_use]
	pub const fn covered_rows(&self) -> usize {
		self.covered_rows
	}
}

/// A content-addressed binary blob (`b` verb) for `image` nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
	/// The MIME type the program gave (`mime=`), possibly empty.
	mime:  String,
	/// The bytes.
	bytes: Arc<[u8]>,
	/// Use stamp for least-recently-used eviction.
	used:  u64,
}

impl Blob {
	/// The MIME type the program gave, possibly empty.
	#[must_use]
	pub fn mime(&self) -> &str {
		&self.mime
	}

	/// The format to display, from the bounded header of the bytes already
	/// present, or their declared type if the header isn't identifying.
	#[must_use]
	pub fn file_type(&self) -> Option<FileType> {
		FileType::detect(Path::new(""), Some(&self.mime), &self.bytes)
	}

	/// The bytes.
	#[must_use]
	pub fn bytes(&self) -> &[u8] {
		&self.bytes
	}

	/// The bytes, shared.
	#[must_use]
	pub fn shared(&self) -> Arc<[u8]> {
		Arc::clone(&self.bytes)
	}
}

/// A blob relayed to a host mirroring a screen elsewhere.
///
/// It is one the screen took in (from a `b` message or loaded from the blob
/// cache for a `blobs` query or an `image` node) for that host
/// ([`crate::Config::relay_blobs`], [`crate::Inbox::push_blob`]), or one found
/// for a mirror that lacks it ([`crate::Screen::find_blob`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayedBlob {
	/// The lowercase hex sha256 of `bytes`.
	pub id:    String,
	/// The MIME type the program gave, or the one sniffed from a cached
	/// file; possibly empty.
	pub mime:  String,
	/// The bytes.
	pub bytes: Arc<[u8]>,
}

/// A file a `media` node names, as a frame named it
/// ([`crate::Event::MediaNamed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedMedia {
	/// The node's surface.
	pub surface: SurfaceId,
	/// The node's id.
	pub node:    String,
	/// The file, as the program wrote it: absolute, or relative to the
	/// pane's directory.
	pub path:    String,
	/// The git object shown instead of the file on disk.
	pub rev:     Option<String>,
}

/// The ids of the blobs a node of `kind` with `props` draws: the picture of
/// an `image`, `avatar` or `attachment`, those of an `avatars` stack's faces,
/// and those an `editor`'s or `input`'s `decor` ranges stand for.
pub(crate) fn drawn_blobs(kind: Kind, props: &Map<String, Value>) -> impl Iterator<Item = &str> {
	let (own, listed) = match kind {
		Kind::Image | Kind::Avatar | Kind::Attachment => (props.get("blob"), None),
		Kind::Avatars => (None, props.get("items")),
		Kind::Editor | Kind::Input => (None, props.get("decor")),
		_ => (None, None),
	};
	let listed = listed
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|entry| entry.get("blob"));
	own.into_iter().chain(listed).filter_map(Value::as_str)
}

/// The lowercase hex sha256 of `bytes`: a blob's id.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
	use sha2::Digest as _;
	hex::encode(&sha2::Sha256::digest(bytes))
}

/// Largest blob (`docs/src/protocol/operations.md`, limits).
pub(crate) const MAX_BLOB: usize = 16 << 20;
/// Most blob bytes a screen keeps; unreferenced ones are evicted oldest
/// first beyond it (`docs/src/protocol/operations.md`, limits).
pub(crate) const MAX_BLOBS: usize = 256 << 20;

/// One program stylesheet (`s` verb): CSS the renderer confines to the
/// surface it came with, replaced wholesale per name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramSheet {
	/// The program's name for it (`[A-Za-z0-9_-]{1,64}`).
	pub name: String,
	/// The stylesheet source.
	pub css:  String,
}

/// Most CSS bytes one surface's stylesheets hold together.
pub(crate) const MAX_SHEETS: usize = 256 << 10;

/// What a program's `hello` listed in `features`
/// (`docs/src/protocol/handshake.md`): the events beyond
/// the core set it applies. Hosts read it through [`Surfaces::features`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProgramFeatures {
	/// `edit`: it applies `edit` events (native editing,
	/// `docs/src/protocol/input.md`). A host keeps a native
	/// selection in its editors only then, since keys that act on it reach
	/// the program as nothing but that event.
	pub edit:       bool,
	/// `undo`: it applies `undo` events. A host takes the undo key
	/// from it in its editors only then.
	pub undo:       bool,
	/// `send`: it atomically submits supplied text through the addressed
	/// editable composer's ordinary submission path when that node reports
	/// `sendable:true`.
	pub send:       bool,
	/// `live-audio`: it routes its live voice media through a viewer
	/// (`docs/src/protocol/live-audio.md`): the `live-*` queries and the
	/// `audio-endpoints`, `live-levels` and `live-ended` events.
	pub live_audio: bool,
	/// `hibernate`: it may be stopped while idle and adopt its surface
	/// again when restarted ([`crate::Screen::hibernate_live_surfaces`]).
	pub hibernate:  bool,
}

impl ProgramFeatures {
	/// The features among `names` (a `hello`'s `features`; unknown names
	/// are ignored).
	pub(crate) fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
		let mut features = Self::default();
		for name in names {
			match name {
				"edit" => features.edit = true,
				"undo" => features.undo = true,
				"send" => features.send = true,
				"live-audio" => features.live_audio = true,
				"hibernate" => features.hibernate = true,
				_ => {},
			}
		}
		features
	}

	/// The names a `hello` lists for them.
	pub(crate) fn names(self) -> Vec<&'static str> {
		[
			("edit", self.edit),
			("undo", self.undo),
			("send", self.send),
			("live-audio", self.live_audio),
			("hibernate", self.hibernate),
		]
		.into_iter()
		.filter_map(|(name, on)| on.then_some(name))
		.collect()
	}
}

/// A program's live audio query (feature `live-audio`).
///
/// The host routes it to the viewer hosting the call's media and answers
/// it with an `r` ([`crate::Screen::live_reply`]). [`LiveQuery::Hello`] is
/// the program's `hello` asking for the feature, after which the host
/// tells it the viewers that can host its audio (`audio-endpoints`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveQuery {
	/// Its `hello` listed `live-audio` and the reply did too.
	Hello,
	/// `live-offer`: start call `call`'s media on viewer `endpoint` and
	/// answer with its SDP offer.
	Offer {
		/// The program's token for the media connection.
		call:     String,
		/// The `id` of an `audio-endpoints` entry.
		endpoint: String,
	},
	/// `live-answer`: apply the remote SDP answer to call `call`.
	Answer {
		/// The call.
		call: String,
		/// The SDP answer.
		sdp:  String,
	},
	/// `live-mute`: stop or resume sending the microphone of call `call`.
	Mute {
		/// The call.
		call:  String,
		/// Muted.
		muted: bool,
	},
	/// `live-close`: end call `call`'s media.
	Close {
		/// The call.
		call: String,
	},
}

/// What a program's `hello` said about itself: kept while the program is
/// known, forgotten with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hello {
	/// The name it gave (`app`).
	pub(crate) app:      Option<String>,
	/// The features it listed.
	pub(crate) features: ProgramFeatures,
}

/// The lifecycle of the program speaking the protocol in a pane, as its
/// messages and the shell left it: whether answers reach it and what its
/// `hello` said, changed together so a gone program takes its name along.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Program {
	/// None is known gone, or one asked (`q`) or opened (`o`) since the last
	/// was: answers reach it. Holds its `hello` (empty before one).
	Live(Hello),
	/// It opened a surface with `listen:false`: answers would not be read,
	/// so none is sent until it asks or opens again. Its `hello` stays.
	Deaf(Hello),
	/// Known gone (a shell prompt, the pane's process exiting, RIS) and
	/// nothing has asked or opened since: an answer would reach the shell as
	/// typed text, so none is sent.
	Gone,
}

impl Default for Program {
	fn default() -> Self {
		Self::Live(Hello::default())
	}
}

impl Program {
	/// A program asked (`q`) or opened (`o`): it reads answers again, a new
	/// nameless one after a gone one.
	pub(crate) fn wake(&mut self) {
		*self = match mem::take(self) {
			Self::Gone => Self::Live(Hello::default()),
			Self::Live(hello) | Self::Deaf(hello) => Self::Live(hello),
		};
	}

	/// A program opened a surface with `listen:false`: it gets no answers,
	/// keeping its `hello`.
	pub(crate) fn deafen(&mut self) {
		if let Self::Live(hello) = self {
			*self = Self::Deaf(mem::take(hello));
		}
	}

	/// Whether answers reach it (neither deaf nor gone).
	pub(crate) const fn answers(&self) -> bool {
		matches!(self, Self::Live(_))
	}

	/// What its `hello` said, unless it is gone.
	pub(crate) const fn hello(&self) -> Option<&Hello> {
		match self {
			Self::Live(hello) | Self::Deaf(hello) => Some(hello),
			Self::Gone => None,
		}
	}
}

/// What the host tells programs in the `hello` reply, settable at runtime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceEnv {
	/// Model surfaces and answer `hello`; when false every TSP message is
	/// ignored.
	pub enabled:       bool,
	/// The appearance is dark.
	pub dark:          bool,
	/// Reduce Motion is on.
	pub reduce_motion: bool,
	/// The user's clock is 12-hour (the window's system's; `false`:
	/// 24-hour), for the times programs write.
	pub hour12:        bool,
	/// Divert recognized shell commands' output into lens blocks (with
	/// `Config::lenses` installed).
	pub lenses:        bool,
	/// The host answers native completion requests ([`crate::completion`]);
	/// hosts that start programs say so in their environment.
	pub complete:      bool,
	/// With [`crate::Config::fold_long_output`] on, a finished shell
	/// command's output longer than this many lines folds, and one command
	/// keeps at least as many in the scrollback; `None` keeps every line as
	/// it comes. Folds made before stay.
	pub fold_lines:    Option<NonZeroU32>,
	/// Leave the `tray` feature out of the `hello` reply: programs show
	/// their running agents and jobs their own way instead of in the
	/// host's tray. A change reaches programs already running as a
	/// `features` event the host sends ([`Screen::surface_features`]).
	///
	/// [`Screen::surface_features`]: crate::Screen::surface_features
	pub no_tray:       bool,
	/// A prompt Tern draws keeps the command line run at it, in snapshots
	/// too ([`crate::Screen::command_at`]); off, none is kept and a command
	/// starting leaves its prompt's bar as it is. Lines kept before stay.
	pub keep_commands: bool,
}

/// What the views showing a screen cannot draw or report, which the `hello`
/// reply leaves out ([`crate::Screen::set_surface_blind`]).
///
/// A host sets it while such a view (an older window) shows the screen, and
/// programs then send none of it. A change reaches programs already running
/// as a `features` event the host sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceBlind {
	/// A program's running background jobs as lines under its working row
	/// (feature `jobs`).
	pub jobs:       bool,
	/// A screen surface drawn in place of the inline one (feature
	/// `inline`, [`Surfaces::stand_in`]).
	pub inline:     bool,
	/// A held key reported to the field listing it (feature `hold`).
	pub hold:       bool,
	/// An `md`'s claimed links acting for the program (feature `links`).
	pub links:      bool,
	/// Phone pickers that select without activating (feature `picker-tap`).
	pub picker_tap: bool,
}

/// The program name and version a host announces to its children
/// (`TERM_PROGRAM`, `TERM_PROGRAM_VERSION`) and in the `hello` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TermProgram {
	/// `TERM_PROGRAM` (`tern`).
	pub name:    String,
	/// `TERM_PROGRAM_VERSION`.
	pub version: String,
}

/// Every surface of a screen, plus the state their messages share (blobs,
/// chunk reassembly, the host clock).
#[derive(Clone, Debug, Default)]
pub struct Surfaces {
	/// Surfaces in open order, which is handle order (handles are
	/// allocated increasing and snapshots keep them).
	pub(crate) list:        Vec<Surface>,
	/// The next handle number.
	pub(crate) next:        u32,
	/// Whether the alternate buffer is active.
	pub(crate) alt:         bool,
	/// Blobs by sha256 hex.
	pub(crate) blobs:       HashMap<String, Blob>,
	/// Bytes of blobs kept.
	pub(crate) blob_len:    usize,
	/// Blob use counter.
	pub(crate) blob_use:    u64,
	/// Blobs newly stored ([`Surfaces::blob_version`]).
	pub(crate) blobs_in:    u64,
	/// Blob ids nodes named that neither the store nor the blob
	/// cache held when looked for, each reported once
	/// ([`crate::Screen::take_missing_blobs`]); storing one forgets it.
	pub(crate) sought:      HashSet<String>,
	/// Stylesheet messages accepted (the next [`Surface::sheets_version`]).
	pub(crate) sheets:      u64,
	/// Chunk reassembly.
	pub(crate) chunks:      wire::Reassembler,
	/// Host clock (ms).
	pub(crate) clock:       u64,
	/// Whether the host set the clock yet.
	pub(crate) clock_set:   bool,
	/// The program can't be reached any more ([`Surfaces::lost`]).
	pub(crate) lost:        bool,
	/// The host's hello inputs.
	pub(crate) env:         SurfaceEnv,
	/// Retention budget in bytes.
	pub(crate) budget:      usize,
	/// Surfaces restored from a snapshot whose anchor is expected in
	/// scrollback that hasn't arrived yet.
	pub(crate) awaiting:    Vec<SurfaceId>,
	/// The program speaking the protocol: whether it gets answers and what
	/// its `hello` said.
	pub(crate) program:     Program,
	/// Surfaces a snapshot being replayed marks hibernated once its frames
	/// are in ([`crate::Screen::restore`]).
	pub(crate) hibernating: Vec<SurfaceId>,
}

impl Surfaces {
	/// An empty store.
	pub(crate) fn new(enabled: bool, budget: usize) -> Self {
		Self {
			next: 1,
			env: SurfaceEnv { enabled, ..SurfaceEnv::default() },
			budget,
			..Self::default()
		}
	}

	/// A surface by handle.
	#[must_use]
	pub fn get(&self, key: SurfaceId) -> Option<&Surface> {
		self
			.list
			.binary_search_by_key(&key, Surface::key)
			.ok()
			.map(|at| &self.list[at])
	}

	/// A surface by handle, for view-side changes.
	pub fn get_mut(&mut self, key: SurfaceId) -> Option<&mut Surface> {
		self
			.list
			.binary_search_by_key(&key, Surface::key)
			.ok()
			.map(|at| &mut self.list[at])
	}

	/// Adds a surface in handle order.
	pub(crate) fn insert(&mut self, surface: Surface) {
		let at = self.list.partition_point(|s| s.key < surface.key);
		self.list.insert(at, surface);
	}

	/// Every surface, in open order.
	pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Surface> + ExactSizeIterator {
		self.list.iter()
	}

	/// Surfaces kept.
	#[must_use]
	pub const fn len(&self) -> usize {
		self.list.len()
	}

	/// Whether there are none.
	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.list.is_empty()
	}

	/// The live (or suspended) surface on top of the active buffer: its
	/// screen-mode surface while one covers the pane (the inline surface
	/// stays live beneath it), else its inline one, else its flow one.
	#[must_use]
	pub fn live(&self) -> Option<&Surface> {
		let buffer = self.active();
		self
			.list
			.iter()
			.filter(|s| s.is_open() && s.buffer == buffer)
			.max_by_key(|s| match s.mode {
				SurfaceMode::Screen => 2,
				SurfaceMode::Inline | SurfaceMode::Block => 1,
				SurfaceMode::Flow => 0,
			})
	}

	/// Whether a program with native submission has focused its prompt but
	/// isn't ready to take it yet. It may still be loading a saved draft.
	#[must_use]
	pub fn composer_unready(&self) -> bool {
		let Some(surface) = self.live().filter(|_| self.features().send) else {
			return false;
		};
		let doc = surface.doc();
		doc.focus().and_then(|id| doc.get(id)).is_some_and(|field| {
			matches!(field.kind(), Kind::Editor | Kind::Input)
				&& part::in_prompt_composer(doc, field)
				&& field.prop("sendable").and_then(Value::as_bool) != Some(true)
		})
	}

	/// The handle of [`Surfaces::live`].
	#[must_use]
	pub fn live_id(&self) -> Option<SurfaceId> {
		self.live().map(Surface::key)
	}

	/// The newest hibernated inline surface of the main screen.
	#[must_use]
	pub fn hibernated(&self) -> Option<&Surface> {
		self.list.iter().rev().find(|s| {
			s.state() == SurfaceState::Hibernated
				&& s.mode == SurfaceMode::Inline
				&& s.buffer == Buffer::Main
		})
	}

	/// The main screen's session surface: its open inline surface, else its
	/// hibernated one ([`Surfaces::hibernated`]).
	#[must_use]
	pub fn active_inline(&self) -> Option<&Surface> {
		self
			.open_in(Buffer::Main, SurfaceMode::Inline)
			.and_then(|key| self.get(key))
			.or_else(|| self.hibernated())
	}

	/// The handle of [`Surfaces::active_inline`].
	#[must_use]
	pub fn active_inline_id(&self) -> Option<SurfaceId> {
		self.active_inline().map(Surface::key)
	}

	/// The live screen-mode surface standing in for the live inline surface
	/// it covers (`o`'s `inline:true`), with that inline surface. Hosts draw
	/// it where the inline surface draws once it is [`StandIn::drawn`]:
	/// [`crate::Screen::anchors`] give it the inline surface's anchor, its
	/// `dock` and `layer` are the pane's, and the inline surface's document
	/// stays, unseen, until it closes. Before, the inline surface still
	/// shows, though the screen surface is live and takes the input. `None`
	/// without one, or without a live inline surface in its buffer beneath
	/// it: it then covers the pane as a page ([`Surfaces::page`]).
	#[must_use]
	pub fn stand_in(&self) -> Option<StandIn> {
		let screen = self
			.live()
			.filter(|s| s.mode == SurfaceMode::Screen && s.stands_in)?;
		let inline = self
			.open_in(screen.buffer, SurfaceMode::Inline)
			.and_then(|key| self.get(key))
			.filter(|s| s.state() == SurfaceState::Live)?;
		// omp sends the regions, then the transcript (newest first), then
		// the dock. A large replay spans several frames. An untouched dock
		// is still awaiting its contents, unlike one cleared during use.
		let doc = &screen.doc;
		let pending = screen.role() == Some("omp.session")
			&& doc.get("dock").is_some_and(|dock| {
				dock.children().is_empty() && doc.node_epoch(dock) == doc.birth_epoch(dock)
			});
		Some(StandIn { screen: screen.key, inline: inline.key, drawn: !doc.is_empty() && !pending })
	}

	/// Whether `surface` covers the pane as a page (an app, omp's rewind):
	/// screen-mode, and not the [`Surfaces::stand_in`].
	#[must_use]
	pub fn covers(&self, surface: &Surface) -> bool {
		surface.mode == SurfaceMode::Screen && self.stand_in().is_none_or(|s| s.screen != surface.key)
	}

	/// The live surface while it covers the pane as a page
	/// ([`Surfaces::covers`]).
	#[must_use]
	pub fn page(&self) -> Option<&Surface> {
		self.live().filter(|s| self.covers(s))
	}

	/// The program speaking the protocol, by the name its `hello` gave
	/// (`omp`), while it listens ([`Surfaces::listening`]): hosts show which
	/// program runs in a pane after its command line is lost (a window that
	/// attached after it started).
	#[must_use]
	pub fn app(&self) -> Option<&str> {
		self
			.program
			.hello()
			.and_then(|hello| hello.app.as_deref())
			.filter(|_| self.listening())
	}

	/// The features the program's `hello` listed, while it listens
	/// ([`Surfaces::listening`]); none otherwise.
	#[must_use]
	pub fn features(&self) -> ProgramFeatures {
		self
			.program
			.hello()
			.filter(|_| self.listening())
			.map_or_default(|hello| hello.features)
	}

	/// The program is known gone: it gets no answers until something asks or
	/// opens, and its name and features go with it, as does any chunk
	/// sequence it left unfinished: silently, as nobody is left to tell, and
	/// the next program's first message must not read as interrupting it.
	pub(crate) fn forget_program(&mut self) {
		self.chunks.reset();
		self.program = Program::Gone;
	}

	/// Whether a program reads the events the host originates (acks, view
	/// and pointer events): some surface is open, in either buffer, and its
	/// program listens ([`Surface::listens`]). Once every one is closed, by
	/// the program or by the crash rules, the pty's reader may be a shell
	/// that would take events as typed text.
	#[must_use]
	pub fn listening(&self) -> bool {
		self.list.iter().any(Surface::listens)
	}

	/// Whether an open surface's program said closing its pane loses
	/// nothing (`o`'s `closable:true`): the host skips its "a program is
	/// running" prompt.
	#[must_use]
	pub fn closable(&self) -> bool {
		self
			.list
			.iter()
			.any(|surface| surface.is_open() && surface.closable)
	}

	/// A blob by its sha256 hex id.
	#[must_use]
	pub fn blob(&self, id: &str) -> Option<&Blob> {
		self.blobs.get(id)
	}

	/// Counts the blobs newly stored, never going back: a view that drew an
	/// image before its blob came (a program may send the frame first) sees
	/// it move and draws the image again.
	#[must_use]
	pub const fn blob_version(&self) -> u64 {
		self.blobs_in
	}

	/// The host clock (ms) as last set.
	#[must_use]
	pub const fn clock(&self) -> u64 {
		self.clock
	}

	/// Whether the program that drew them was lost for good
	/// ([`crate::Screen::program_lost`]): nothing it said runs is known to,
	/// so views hold their clocks and animations.
	#[must_use]
	pub const fn lost(&self) -> bool {
		self.lost
	}

	/// The host's hello inputs.
	#[must_use]
	pub const fn env(&self) -> SurfaceEnv {
		self.env
	}

	/// The active buffer.
	pub(crate) const fn active(&self) -> Buffer {
		if self.alt { Buffer::Alt } else { Buffer::Main }
	}

	/// The open surface of `buffer` in `mode` (a buffer holds at most one
	/// of each).
	pub(crate) fn open_in(&self, buffer: Buffer, mode: SurfaceMode) -> Option<SurfaceId> {
		self
			.list
			.iter()
			.find(|s| s.is_open() && s.buffer == buffer && s.mode == mode)
			.map(Surface::key)
	}

	/// The open surface frames with `sf` address: the active buffer's
	/// first.
	pub(crate) fn open_by_id(&self, sf: &str) -> Option<SurfaceId> {
		let active = self.active();
		self
			.list
			.iter()
			.filter(|s| s.is_open() && s.id == sf)
			.min_by_key(|s| s.buffer != active)
			.map(Surface::key)
	}

	/// A fresh handle.
	pub(crate) fn allocate(&mut self) -> SurfaceId {
		loop {
			let n = self.next.max(1);
			self.next = n.wrapping_add(1);
			if let Some(key) = SurfaceId::new(n)
				&& self.get(key).is_none()
			{
				return key;
			}
		}
	}

	/// Removes a surface, returning it.
	pub(crate) fn remove(&mut self, key: SurfaceId) -> Option<Surface> {
		let at = self.list.binary_search_by_key(&key, Surface::key).ok()?;
		self.awaiting.retain(|k| *k != key);
		self.hibernating.retain(|k| *k != key);
		Some(self.list.remove(at))
	}

	/// Empties every surface's document and drops its stylesheets and the
	/// blobs, keeping what its open said ([`crate::Screen::outline`]).
	pub(crate) fn empty_documents(&mut self) {
		for surface in &mut self.list {
			surface.doc = Document::new(&surface.id);
			surface.sheets = Vec::new();
			surface.paged = None;
			surface.wire = WireCache::default();
		}
		self.blobs = HashMap::default();
		self.blob_len = 0;
		self.sought = HashSet::default();
	}

	/// Total retention weight of every document.
	pub(crate) fn weight(&self) -> usize {
		self.list.iter().map(|s| s.doc.weight()).sum()
	}

	/// Stores a blob, evicting unreferenced ones beyond [`MAX_BLOBS`]; false
	/// when it was held already (it is marked used then).
	pub(crate) fn store_blob(&mut self, id: String, mime: String, bytes: Arc<[u8]>) -> bool {
		self.blob_use += 1;
		let used = self.blob_use;
		if let Some(blob) = self.blobs.get_mut(&id) {
			blob.used = used;
			return false;
		}
		self.blob_len += bytes.len();
		self.blobs_in += 1;
		self.sought.remove(&id);
		self.blobs.insert(id, Blob { mime, bytes, used });
		if self.blob_len <= MAX_BLOBS {
			return true;
		}
		let referenced: std::collections::HashSet<String> =
			self.referenced_blobs().map(str::to_owned).collect();
		let mut victims: Vec<(u64, String)> = self
			.blobs
			.iter()
			.filter(|(id, blob)| !referenced.contains(*id) && blob.used != used)
			.map(|(id, blob)| (blob.used, id.clone()))
			.collect();
		victims.sort_unstable();
		for (_, id) in victims {
			if self.blob_len <= MAX_BLOBS {
				break;
			}
			if let Some(blob) = self.blobs.remove(&id) {
				self.blob_len -= blob.bytes.len();
			}
		}
		true
	}

	/// The ids of the blobs every surface's nodes draw ([`drawn_blobs`]),
	/// repeats included.
	pub(crate) fn referenced_blobs(&self) -> impl Iterator<Item = &str> {
		self.list.iter().flat_map(|surface| {
			surface
				.doc
				.nodes()
				.flat_map(|node| drawn_blobs(node.kind(), node.props()))
		})
	}

	/// Marks a blob used (a `q blobs` hit).
	pub(crate) fn touch_blob(&mut self, id: &str) -> bool {
		self.blob_use += 1;
		let used = self.blob_use;
		self
			.blobs
			.get_mut(id)
			.map(|blob| blob.used = used)
			.is_some()
	}

	/// Forgets everything (RIS).
	pub(crate) fn reset(&mut self) -> Vec<SurfaceId> {
		let keys = self.list.iter().map(Surface::key).collect();
		self.list.clear();
		self.blobs.clear();
		self.blob_len = 0;
		self.sought.clear();
		self.awaiting.clear();
		self.hibernating.clear();
		self.forget_program();
		keys
	}
}

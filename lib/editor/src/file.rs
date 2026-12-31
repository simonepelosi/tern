//! The file view: one file block's body (`.ed`).
//!
//! It hosts whichever view
//! shows its file — the code view for text and source, the hex view for
//! binaries, the image view, the editorial Markdown editor — under a slim
//! toolbar, with the block's bars, chips and cards.
//!
//! DOM: `<div class="ed" data-kind data-mode>` holding `.ed-bar`
//! (`role=toolbar`: back and forward through the files the block showed,
//! hidden until there is history; the location, `nav.ed-loc`: the folders
//! as crumbs separated by chevrons, giving way in the middle, and the
//! strong name that never does, with the dirty dot — a click on a crumb asks
//! the host to browse beside it ([`EditorAction::Crumb`]), a secondary press on
//! a folder crumb for that folder's menu, anywhere else on the bar for the
//! block's ([`bar_press`]); the location field,
//! an `input` while editing (⌘L, ⌃G); the chips; a spacer; the view's own
//! tools slot; the facts; the mode control and its folded toggle; `⋯`),
//! `.ed-bars` (the conflict or
//! deleted bar), `.ed-body` (the view, or a card: loading skeleton,
//! failure, metadata) and `.ed-prog` (the load hairline).
//!
//! The toolbar's controls follow one spec per kind and mode ([`Chrome`]),
//! applied whenever the view shows, changes kind or changes mode: nothing
//! of a previous file's controls survives a switch. On a narrow block the
//! toolbar gives way in steps ([`fit`]): the facts, then back/forward, then
//! the mode control folds into one toggle; the mode control and `⋯` stay.
//!
//! The app owns everything the view shows about the file's life
//! ([`Status`]: loading, failures, disk conflicts, read-only reasons,
//! history) and pushes it with [`FileView::status`]; the view renders only
//! what changed. Buttons the app must carry out come back as
//! [`FileAction`]s through [`EditorAction::File`]; mode switches through
//! [`EditorAction::Mode`], the crumbs through [`EditorAction::Crumb`], the
//! location field through [`EditorAction::Open`].

mod chrome;
mod contents;
mod data;
mod disk;
mod fit;
mod location;
mod merge;
#[cfg(test)]
mod tests;
mod views;

use std::{borrow::Cow, path::Path, rc::Rc, sync::Arc};

pub use data::source_at;
use location::{close_location, location_key};
pub use location::{
	drive_path, fragment_position, has_scheme, location_target, path_link, split_position,
};
use stencil_code::{
	Anchor, BlameEntry, CodeHandle, CodeView, Document, Kind, Layout as CodeLayout, LineNumberMode,
	LineRange, MenuContext, Mode, OpenTarget, WhitespaceMode, WrapIndent, WrapMode, git, work,
};
use stencil_i18n::tr;
use stencil_icons::Icon;
use stencil_kit::{
	Chip, ChipTone, IconButton, Kbds, Segmented, SegmentedHandle, Toolbar, caret::CursorStyle,
};
use stencil_math::Size;
use stencil_textbuf::Rope;
use stencil_thread::Wake;
use stencil_ui::{
	Document as UiDocument, Event, EventKind, Key, Keymap, NodeId, PointerButton, Tag,
	css::{Length, Property as P},
	gfx, ui,
};
use stencil_webview::WebDocument as _;

use crate::{
	EditorAction, EditorPolicy, EditorSource, FileAction, FileHandle,
	archive_view::{ArchiveHandle, ArchiveView},
	av::{AudioHandle, AudioView, VideoHandle, VideoView},
	compare::{CompareHandle, CompareView},
	diagram_file::DiagramFileView,
	docx::DocxView,
	font_file::FontView,
	hex::{HexHandle, HexView},
	host::{
		CodeSourceAdapter, Crumb, MenuEntry, encoding_entries, line_ending_entries, policy_waker,
	},
	markup::MarkupView,
	media::{
		ExternalHandle, ImageHandle, ImageView, Media, MediaView, ModelHandle, ModelView, Shown,
	},
	pdf::{PdfFacts, PdfHandle, PdfView},
	slides::{SlidesHandle, SlidesView},
};

/// How long a load may take before the skeleton shows (ms): quick loads
/// never flash it.
const SKELETON_MS: f64 = 50.0;
/// How long the "Updated from disk" chip stays (ms) before it fades.
const UPDATED_MS: f64 = 2_000.0;
/// How long SVG source edits rest before the preview beside them redraws
/// (ms).
const SVG_REDRAW_MS: f64 = 150.0;
/// How long diagram source edits rest before the preview beside them redraws
/// (ms).
const DIAGRAM_REDRAW_MS: f64 = 150.0;
/// Markdown source reads as prose: a taller line than code.
const PROSE_LINE_HEIGHT: f32 = 1.55;

/// How the text views show a file's git changes ([`Prefs::git_changes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GitChanges {
	/// In the text: tinted lines, changed words, old lines between them.
	#[default]
	Full,
	/// Marked in the gutter alone; a marker opens its change.
	Gutter,
	/// Not at all, nor the toolbar's chip.
	Off,
}

/// What the host's settings say about text views ([`FileView::set_prefs`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
	/// Code and hex editor font size in CSS px.
	pub font:              u16,
	/// Code row height as a multiple of `font`; Markdown source keeps the prose
	/// line height.
	pub line_height:       f32,
	/// Soft wrap for this block's kind (code or prose).
	pub wrap:              bool,
	/// Display inset for soft-wrapped continuation rows.
	pub wrap_indent:       WrapIndent,
	/// Line numbers in the gutter.
	pub line_numbers:      bool,
	/// Pin enclosing AST scope headers at the top of the code view.
	pub sticky_scroll:     bool,
	/// Gutter line-number display mode (`Off`, `Absolute`, `Relative`,
	/// `Hybrid`).
	pub line_number_mode:  Option<LineNumberMode>,
	/// Optional tab width override (cells per tab stop).
	pub tab_width:         Option<u8>,
	/// Programming font ligatures (`->`, `=>`, `!=`, …).
	pub font_ligatures:    bool,
	/// GPU-painted code minimap beside the scrollbar rail.
	pub minimap:           bool,
	/// Vertical column rulers / wrap guides (display columns).
	pub rulers:            Vec<u32>,
	/// Whitespace rendering mode (`None`, `Selection`, `Boundary`, `Trailing`,
	/// `All`).
	pub render_whitespace: WhitespaceMode,
	/// How the code view and the Markdown editor show git changes.
	pub git_changes:       GitChanges,
	/// Show inline git blame at the end of the primary caret's line.
	pub blame_inline:      bool,
	/// Show the age-tinted git blame lane in the gutter.
	pub blame_gutter:      bool,
	/// How carets look and move in the code view and the Markdown editor
	/// (shape, blink, glide, trails and pulses).
	pub cursor:            CursorStyle,
	/// Input methods (IME) compose in the code view and the Markdown
	/// editor; off, keys type what the keyboard layout has on them.
	pub ime:               bool,
	/// Vim modal editing in the code view.
	pub vim_mode:          bool,
	/// Optional Vim settings and mappings shared by the host's editors.
	pub vimrc:             Option<Arc<stencil_code::Vimrc>>,
	/// Allow editing in rendered Markdown without affecting Source.
	pub markdown_editing:  bool,
	/// Automatic math delimiter conversion while typing in the Markdown
	/// editor.
	pub math_input:        stencil_markdown::edit::rules::MathInput,
}

impl Default for Prefs {
	fn default() -> Self {
		Self {
			font:              12,
			line_height:       1.42,
			wrap:              false,
			wrap_indent:       WrapIndent::Indent,
			line_numbers:      true,
			line_number_mode:  None,
			tab_width:         None,
			font_ligatures:    true,
			minimap:           false,
			rulers:            Vec::new(),
			render_whitespace: WhitespaceMode::Selection,
			git_changes:       GitChanges::Full,
			blame_inline:      false,
			blame_gutter:      false,
			sticky_scroll:     false,
			cursor:            CursorStyle::PLAIN,
			ime:               true,
			vim_mode:          false,
			vimrc:             None,
			markdown_editing:  true,
			math_input:        stencil_markdown::edit::rules::MathInput::default(),
		}
	}
}

/// The phone's parts of the toolbar ([`FileView::set_touch`]): there the
/// toolbar floats at the foot as one pill, its Find leading and Edit (or
/// Save, with auto-save off) the white pill at its end.
#[derive(Clone, Copy, Debug)]
struct TouchParts {
	/// `.ed-ph-find`: opens the find bar.
	find:  NodeId,
	/// `.ed-ph-save`: saves (unsaved text, auto-save off).
	save:  NodeId,
	/// `.ed-ph-edit`: puts the caret in the text and raises the keyboard.
	edit:  NodeId,
	/// `.ed-ph-info`: the model's facts sheet ([`FileAction::Info`]).
	info:  NodeId,
	/// `.ed-ph-share`: the picture to the system's share sheet
	/// ([`FileAction::Share`]).
	share: NodeId,
	/// `.ed-ph-end`: holds the four above and the table's `+`.
	end:   NodeId,
}

/// A save that failed, shown inline with its fix ([`Status::save_failed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveFailed {
	/// The system's message.
	pub message:        String,
	/// The folder to save into is missing (the fix is Create folders).
	pub missing_parent: bool,
}

/// Where a file's load stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Load {
	/// Asked for; nothing arrived yet.
	#[default]
	Opening,
	/// Arriving: `done` of `total` bytes.
	Loading {
		/// Bytes received.
		done:  u64,
		/// The file's size.
		total: u64,
	},
	/// All of it arrived.
	Ready,
	/// It could not be read.
	Failed(Failure),
}

/// Why a file could not be shown, with the one action that fixes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
	/// What went wrong.
	pub kind:   FailureKind,
	/// The system's own message (the card's detail line).
	pub detail: String,
}

/// The kinds of [`Failure`] the error card knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
	/// No such file (a new file opens a buffer instead; this is a missing
	/// file the block showed before).
	NotFound,
	/// No permission to read it.
	Denied,
	/// The path names a directory.
	IsDirectory,
	/// Larger than any view shows (bytes).
	TooLarge(u64),
	/// An image format no decoder here reads.
	Unsupported,
	/// Its host is unreachable.
	Disconnected,
	/// Anything else (I/O errors).
	Other,
}

/// The bar under the toolbar, when the disk disagrees with the buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bar {
	/// None.
	#[default]
	None,
	/// Changed on disk while the buffer has unsaved edits.
	Conflict,
	/// Deleted on disk (`dirty`: the buffer keeps unsaved text).
	Deleted {
		/// The buffer has unsaved text Save would recreate.
		dirty: bool,
	},
}

/// Where a text view stands, in source offsets.
///
/// Offsets hold across Rendered ↔ Source and across windows: its primary
/// selection, and the scroll anchor, an offset shown `y` px below the
/// viewport's top (the caret when it is on screen, else the top of the first
/// visible line or block). [`FileView::position`] reads it,
/// [`FileView::restore`] puts the view back there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
	/// The primary selection (`anchor == head`: a caret).
	pub selection: stencil_textbuf::Selection,
	/// The scroll anchor's source offset.
	pub top:       usize,
	/// Its distance below the viewport's top, px.
	pub y:         f32,
}

/// Everything the app knows about a block's file that the view shows
/// ([`FileView::status`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
	/// The file's path (the location's tooltip, the location field).
	pub path:        String,
	/// The folders the location names before the file's name, outermost
	/// first, each a crumb ([`EditorAction::Crumb`]): where they start is the
	/// app's choice (Tern: below the file's checkout, else from `~` or the
	/// root).
	pub crumbs:      Vec<String>,
	/// The load.
	pub load:        Load,
	/// The disk bar.
	pub bar:         Bar,
	/// The path did not exist: the first save creates it.
	pub new_file:    bool,
	/// Why the file can't be edited (`None`: it can).
	pub read_only:   Option<String>,
	/// Unsaved text restored after a quit.
	pub restored:    bool,
	/// Reloaded from disk just now (the quiet chip; the app clears it).
	pub updated:     bool,
	/// The text was decoded with this fallback encoding's name.
	pub fallback:    Option<String>,
	/// Why some features are off for a large file.
	pub large:       Option<String>,
	/// There are files to go back to.
	pub back:        bool,
	/// There are files to go forward to.
	pub forward:     bool,
	/// The file's size (bytes; metadata cards).
	pub size:        Option<u64>,
	/// When it was last modified (the app's own wording; metadata cards).
	pub modified:    Option<String>,
	/// It is the tab's preview block (italic name).
	pub preview:     bool,
	/// The buffer differs from the file on disk (the location's dot).
	pub dirty:       bool,
	/// A save has run longer than a moment (the dirty dot turns into a
	/// ring).
	pub saving:      bool,
	/// The last save failed.
	pub save_failed: Option<SaveFailed>,
	/// A note: `path` is its title, it has no directory, and its `⋯` menu
	/// offers Save As… and Copy as Markdown.
	pub note:        bool,
	/// The host saves edits by itself (auto-save): a finger's toolbar
	/// offers Save only without it.
	pub auto_save:   bool,
	/// The text's encoding, as the toolbar's facts name it (`UTF-8`); `None`
	/// for what is not text.
	pub encoding:    Option<String>,
	/// The text's line endings (`LF`, `CRLF`, `Mixed`).
	pub eol:         Option<String>,
}

/// A file block's view (see the module docs).
pub struct FileView {
	/// `.ed`.
	root:              NodeId,
	/// Shared source document paired with this view.
	pub(crate) source: EditorSource,
	/// The toolbar.
	head:              Head,
	/// The frame nodes below the toolbar.
	frame:             Frame,
	/// What the file is.
	kind:              Kind,
	/// How it is shown.
	mode:              Mode,
	/// Markdown opens rendered (the mode control lists that first).
	rendered:          bool,
	/// The host shows the file as a table too ([`Self::set_table`]).
	table:             bool,
	/// The host shows the file as a page too ([`Self::set_page`]).
	page:              bool,
	/// The views that show the file.
	views:             Views,
	/// What the views were last fed.
	fed:               Fed,
	/// The window's waker, for the views' background work.
	waker:             Wake,
	/// The host's text settings (applied to text views as they mount).
	prefs:             Option<Prefs>,
	/// The git bases and chip.
	git:               GitState,
	/// The host's atoms (applied to the code view as it mounts).
	atoms:             Vec<stencil_code::Atom>,
	/// The finger-driven toolbar.
	touch:             Touch,
	/// Load and disk state.
	disk:              Disk,
	/// Metadata-card and External `ⓘ` facts extracted off the UI thread.
	facts:             FactsState,
	/// Whether media players run silently against a deterministic headless sink.
	headless:          bool,
	/// The data views' state and toolbar parts.
	data:              data::DataState,
	/// The Markdown outline, mounted only while open.
	contents:          Option<contents::Pane>,
}

/// The toolbar: its nodes, the crumbs, the mode control and how it fits.
struct Head {
	/// `.ed-bar`.
	bar:       NodeId,
	/// `.kit-toolbar-menu`: `⋯`, then a block's close button
	/// ([`FileView::add_close`]).
	menu:      NodeId,
	/// Back button.
	back:      NodeId,
	/// Forward button.
	forward:   NodeId,
	/// `nav.ed-loc`: the location as crumbs.
	loc:       NodeId,
	/// `.ed-trail`: the folder crumbs (`.ed-step`s, [`fit::Parts::steps`])
	/// and the `…` standing in for those the room leaves out
	/// ([`fit::shorten`]).
	trail:     NodeId,
	/// The folder crumbs' buttons, outermost first.
	crumbs:    Vec<NodeId>,
	/// `button.ed-crumb.ed-loc-name`: the file's own crumb.
	loc_name:  NodeId,
	/// `.ed-dirty`: the unsaved dot (a ring while saving).
	loc_dot:   NodeId,
	/// `input.ed-loc-in`: the location being edited.
	loc_in:    NodeId,
	/// `.ed-chips`.
	chips:     NodeId,
	/// The New chip, whose Save tooltip follows keymap and mode changes.
	new_file:  Option<NodeId>,
	/// `.ed-chip.git`: the git baseline and change count.
	git_chip:  NodeId,
	/// The pill's ‹ › hunk steppers beside the git chip (a phone).
	git_steps: NodeId,
	/// `.ed-tools`: the shown view's own controls (image zoom).
	tools:     NodeId,
	/// `.ed-modes`: the mode control's slot.
	modes:     NodeId,
	/// The mode control, when the kind has several shown modes.
	seg:       Option<SegmentedHandle>,
	/// Markdown's Contents toggle, mounted the first time a Markdown file shows.
	contents:  Option<NodeId>,
	/// The toolbar's action group, home of the Contents toggle.
	actions:   NodeId,
	/// `.ed-mode-t`: the mode control folded into one toggle button (a
	/// narrow block).
	mode_t:    NodeId,
	/// `.ed-facts`: the host's facts (`Ln 12, Col 4`, `1920 × 1080`).
	facts:     NodeId,
	/// How the toolbar fits its room.
	fitting:   Fitting,
	/// The toolbar spec last applied.
	chrome:    Option<Chrome>,
	/// The host's mode-toggle keys label last shown on the toolbar
	/// ([`EditorPolicy::mode_keys`]); a change re-applies the chrome.
	mode_keys: String,
	/// When the "Updated from disk" chip appeared, and the chip.
	updated:   Option<(f64, NodeId)>,
}

/// The body's frame nodes under the toolbar: disk bars, body, card, progress.
struct Frame {
	/// `.ed-bars`.
	bars: NodeId,
	/// `.ed-body`.
	body: NodeId,
	/// `.ed-card`: loading skeleton, failure and metadata cards.
	card: NodeId,
	/// `.ed-prog`.
	prog: NodeId,
}

/// The views that may show the file, each mounted on first need.
struct Views {
	/// The media viewer: the image view (images; SVG in Image mode, and its
	/// live preview beside the source in Source mode), the 3D model viewer
	/// (Model mode) and the platform reader/player of PDFs, video and audio
	/// (External mode), each mounted on first need.
	media:    MediaView,
	/// The code view (text, Markdown and SVG source), mounted on first
	/// need.
	code:     Option<CodeHandle>,
	/// The rendered Markdown editor.
	markdown: Option<crate::markdown::MarkdownHandle>,
	/// The hex view (binaries, "View as hex"), mounted on first need.
	hex:      Option<HexHandle>,
	/// The Word document view (Document mode), mounted on first need.
	docx:     Option<DocxView>,
	/// The read-only markup view (`Kind::Markup` in Rendered mode), mounted on
	/// first need.
	markup:   Option<MarkupView>,
	/// The native diagram view (`Kind::Diagram` in Diagram mode, and its live
	/// preview beside Source mode), mounted on first need.
	diagram:  Option<DiagramFileView>,
	/// The native GPU PDF viewer (PDF mode), mounted on first need.
	pdf:      Option<PdfHandle>,
	/// The presentation slides viewer (Slides mode), mounted on first need.
	slides:   Option<SlidesHandle>,
	/// The archive explorer (Archive mode), mounted on first need.
	archive:  Option<ArchiveHandle>,
	/// The native font inspector (Font mode), mounted on first need.
	font:     Option<FontView>,
	/// The native GPU audio player (Audio mode), mounted on first need.
	audio:    Option<AudioHandle>,
	/// The native GPU video player (Video mode), mounted on first need.
	video:    Option<VideoHandle>,
	/// The phone's table (CSV in Table mode under a finger), mounted on
	/// first need.
	csv:      Option<crate::table::TableHandle>,
	/// Compare with the disk version, while open.
	compare:  Option<CompareHandle>,
	/// The data views (Outline, Form and Packages modes), mounted on first
	/// need.
	data:     Option<crate::data::DataHandle>,
}

/// What the views were last fed: document versions, bytes and a pending anchor.
struct Fed {
	/// The document version the model view shows (a text model).
	model_seen:     Option<u64>,
	/// The document version the document view shows (a text document such as
	/// `.eml`, `.mbox`, `.rtf`).
	doc_seen:       Option<u64>,
	/// The file came as bytes, not text: a binary model offers no Text
	/// mode.
	binary:         bool,
	/// The bytes the hex view shows.
	hex_bytes:      Option<Arc<[u8]>>,
	/// The source the hex view pages.
	hex_source:     Option<Arc<dyn crate::hex::ByteSource>>,
	/// The document version the hex view shows (text viewed as hex).
	hex_seen:       Option<u64>,
	/// The document version the SVG drawing shows, and since when a newer
	/// one waits (Source mode redraws once edits rest).
	svg_seen:       Option<u64>,
	/// When the SVG source last changed without a redraw.
	svg_since:      Option<f64>,
	/// When the diagram source last changed without a live-preview redraw.
	diagram_since:  Option<f64>,
	/// A mode switch's anchor and selection for the view shown next:
	/// source offset, its y below the viewport's top, the selection.
	pending_anchor: Option<(usize, f32, Option<stencil_textbuf::Selection>)>,
}

/// The git bases, blame entries, and what the git chip shows of them.
struct GitState {
	/// The git bases, for the text views (and views mounted later).
	bases: Option<git::Bases>,
	/// Per-line git blame entries, for the code view (and one mounted later).
	blame: Vec<BlameEntry>,
	/// What the git chip shows: baseline and change count.
	shown: Option<(git::Baseline, usize)>,
}

/// The finger-driven (phone) toolbar: whether a finger drives and the pill's
/// parts.
struct Touch {
	/// A finger drives the view (a phone): the toolbar is the foot's pill
	/// ([`FileView::set_touch`]).
	on:    bool,
	/// The pill's own parts.
	parts: TouchParts,
}

/// The file's load and disk state as shown: status, the disk card and
/// conflicts.
struct Disk {
	/// The status last shown.
	shown:         Option<Status>,
	/// When the load started (for the skeleton's delay); `None` once
	/// shown or done.
	opening:       Option<f64>,
	/// The phone's disk card ([`disk`]).
	card:          disk::DiskCard,
	/// The phone's merge view, while the file holds conflicts ([`merge`]).
	merge:         Option<merge::MergeView>,
	/// The document version last scanned for conflict markers.
	merge_seen:    Option<u64>,
	/// What `HEAD` is called in the conflict cards.
	merge_head:    Option<String>,
	/// The raw conflict markers show instead of the cards
	/// ([`FileView::set_raw_conflicts`]).
	raw_conflicts: bool,
}

/// Metadata-card and External `ⓘ` facts extracted off the UI thread.
#[derive(Default)]
struct FactsState {
	/// Identifies what the current or in-flight facts came from so repeated
	/// calls do not respawn the worker.
	source:   FactsSource,
	/// Extraction running on a worker.
	handle:   Option<work::Handle<Option<crate::facts::FactsOutput>>>,
	/// Extracted facts, if any provider matched.
	sheet:    Option<crate::facts::FactSheet>,
	/// Uploaded cover-art texture owned by this view.
	cover:    Option<(stencil_ui::ImageKey, Size)>,
	/// External mode `ⓘ` button mounted in `head.tools`.
	info_btn: Option<NodeId>,
	/// Open External `ⓘ` popover mounted in `frame.body`.
	popover:  Option<NodeId>,
}

/// What [`FactsState`] was last extracted from.
#[derive(Default)]
enum FactsSource {
	/// Nothing extracted yet.
	#[default]
	None,
	/// Extracted from in-memory bytes.
	Bytes(Arc<[u8]>),
	/// Extracted from a paged [`crate::hex::ByteSource`].
	Pages(Arc<dyn crate::hex::ByteSource>),
	/// Extracted from a text document at this version.
	Text(u64),
	/// Extracted from a local file path (native targets only).
	#[cfg(not(target_arch = "wasm32"))]
	Local(std::path::PathBuf),
}

impl FileView {
	/// Mounts a view showing a `kind` file in `mode` under `parent`
	/// (`rendered`: Markdown's default mode is Rendered) backed by `source`,
	/// returning its [`FileHandle`].
	pub fn mount(
		ui: &mut UiDocument,
		parent: NodeId,
		kind: Kind,
		mode: Mode,
		rendered: bool,
		source: EditorSource,
	) -> FileHandle {
		let mut bars = NodeId::default();
		let mut body = NodeId::default();
		let mut card = NodeId::default();
		let mut prog = NodeId::default();
		let root = ui!(retain ui, parent =>
			<div class="ed">
				<div ref={&mut bars} class="ed-bars"/>
				<div ref={&mut body} class="ed-body">
					<div ref={&mut card} class="ed-card"/>
				</div>
				<div ref={&mut prog} class="ed-prog"/>
			</div>
		);
		ui.on(root, EventKind::FocusIn, move |ui, _| {
			ui.emit(root, EditorAction::Activate);
		});
		ui.on(root, EventKind::FocusOut, move |ui, _| {
			ui.emit(root, EditorAction::FocusLeft);
		});
		ui.on(root, EventKind::PointerDown, move |ui, _| {
			ui.emit(root, EditorAction::Activate);
		});
		let toolbar_root = ui.mount_component::<Toolbar>(
			root,
			Toolbar::default()
				.class("ed-bar")
				.label(tr!("file_toolbar.file")),
		);
		let toolbar = *ui
			.component_state::<Toolbar>(toolbar_root)
			.expect("mounted Toolbar state");
		ui.insert_before(root, toolbar.root, Some(bars));

		let nav = ui.create(Tag::Span);
		ui.append(toolbar.lead, nav);

		let loc = ui.create(Tag::Nav);
		ui.append(toolbar.title, loc);
		let mut trail = NodeId::default();
		let mut loc_name = NodeId::default();
		let mut loc_dot = NodeId::default();
		let mut keys = NodeId::default();
		ui!(patch ui, loc =>
			<nav class="ed-loc" aria-label={tr!("file_toolbar.location")}>
				<span ref={&mut trail} class="ed-trail"/>
				<button ref={&mut loc_name} class="ed-crumb ed-loc-name" aria-haspopup="tree" aria-expanded="false"
					on:pointerdown={|_, ev| ev.stop()}
					on:click={move |ui, ev| {
						ui.emit(root, EditorAction::Crumb { at: Crumb::File, node: ev.current });
					}}/>
				<span ref={&mut loc_dot} class="ed-dirty" aria-hidden="true"/>
				<span ref={&mut keys} class="ed-keys"/>
			</nav>
		);

		let loc_in = ui.create(Tag::Input);
		ui.append(toolbar.title, loc_in);
		ui!(patch ui, loc_in =>
			<input class="ed-loc-in" autocomplete="off" spellcheck="false"
				aria-label={tr!("file_toolbar.location_input")}
				placeholder={tr!("file_toolbar.location_placeholder")}
				on:keydown={move |ui, ev| location_key(ui, root, ev)}
				on:blur={move |ui, _| close_location(ui, root)}/>
		);

		let chips = ui.create(Tag::Span);
		ui.append(toolbar.title, chips);
		ui.add_class(chips, "ed-chips");

		let git_chip = ui.create(Tag::Button);
		ui.append(toolbar.title, git_chip);
		ui.add_class(git_chip, "ed-chip");
		ui.add_class(git_chip, "git");
		ui.on_event(git_chip, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(git_chip, EventKind::Click, move |ui, _| step_change(ui, root, false));

		let spacer = ui.create(Tag::Span);
		ui.append(toolbar.title, spacer);
		ui.add_class(spacer, "ed-sp");

		let tools = ui.create(Tag::Span);
		ui.append(toolbar.actions, tools);
		ui.add_class(tools, "ed-tools");

		let dchips = ui.create(Tag::Span);
		ui.append(toolbar.actions, dchips);
		ui.add_class(dchips, "ed-chips");
		ui.add_class(dchips, "ed-dchips");

		let facts = ui.create(Tag::Span);
		ui.append(toolbar.actions, facts);
		ui.add_class(facts, "ed-facts");

		let modes = ui.create(Tag::Span);
		ui.append(toolbar.actions, modes);
		ui.add_class(modes, "ed-modes");

		let mode_t = ui.create(Tag::Span);
		ui.append(toolbar.actions, mode_t);
		ui.add_class(mode_t, "ed-mode-t");

		let menu = ui.create(Tag::Span);
		ui.append(toolbar.menu, menu);

		let git_steps = crate::touch_git::mount_steps(ui, root, toolbar.title, spacer);
		let touch_parts = mount_touch_parts(ui, root, toolbar.lead, toolbar.root);
		let back = IconButton::default()
			.icon(Icon::Back)
			.label(tr!("file_toolbar.back"))
			.mount_in(ui, nav);
		let forward = IconButton::default()
			.icon(Icon::ChevR)
			.label(tr!("file_toolbar.forward"))
			.mount_in(ui, nav);
		for button in [back, forward] {
			ui.add_class(button, "ed-nav");
			ui.on(button, EventKind::PointerDown, |_, ev| ev.stop());
		}
		ui.on(back, EventKind::Click, move |ui, _| {
			if let Some(history) = ui
				.context::<EditorPolicy>(root)
				.and_then(|p| p.history.clone())
			{
				history(ui, root, false);
			}
		});
		ui.on(forward, EventKind::Click, move |ui, _| {
			if let Some(history) = ui
				.context::<EditorPolicy>(root)
				.and_then(|p| p.history.clone())
			{
				history(ui, root, true);
			}
		});
		let more = IconButton::default()
			.icon(Icon::More)
			.label(tr!("file_toolbar.more"))
			.mount_in(ui, menu);
		ui.add_class(more, "ed-more");
		ui.set_attr(more, "aria-haspopup", "menu");
		ui.on(more, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on(more, EventKind::Click, move |ui, ev| more_menu(ui, root, ev));
		ui.on_capture(toolbar.root, EventKind::PointerDown, move |ui, ev| {
			bar_press(ui, root, ev);
		});
		let waker = policy_waker(ui, parent);
		let mut view = Self {
			root,
			source,
			head: Head {
				bar: toolbar.root,
				menu: toolbar.menu,
				back,
				forward,
				loc,
				trail,
				crumbs: Vec::new(),
				loc_name,
				loc_dot,
				loc_in,
				chips,
				new_file: None,
				git_chip,
				git_steps,
				tools,
				modes,
				seg: None,
				contents: None,
				actions: toolbar.actions,
				mode_t,
				facts,
				fitting: Fitting {
					parts:  fit::Parts {
						bar: toolbar.root,
						back,
						loc,
						steps: Vec::new(),
						gap: NodeId::default(),
						facts,
						modes,
						toggle: mode_t,
						more,
						close: None,
					},
					widths: None,
					seen:   None,
					step:   fit::Step::Whole,
					facts:  0,
					trail:  fit::Trail::default(),
				},
				chrome: None,
				mode_keys: String::new(),
				updated: None,
			},
			frame: Frame { bars, body, card, prog },
			kind,
			mode,
			rendered,
			table: false,
			page: false,
			views: Views {
				media:    MediaView::new(body, tools).without_external_card(),
				code:     None,
				markdown: None,
				hex:      None,
				docx:     None,
				markup:   None,
				diagram:  None,
				pdf:      None,
				slides:   None,
				archive:  None,
				font:     None,
				audio:    None,
				video:    None,
				csv:      None,
				compare:  None,
				data:     None,
			},
			fed: Fed {
				model_seen:     None,
				doc_seen:       None,
				binary:         false,
				hex_bytes:      None,
				hex_source:     None,
				hex_seen:       None,
				svg_seen:       None,
				svg_since:      None,
				diagram_since:  None,
				pending_anchor: None,
			},
			waker,
			prefs: None,
			git: GitState { bases: None, blame: Vec::new(), shown: None },
			atoms: Vec::new(),
			touch: Touch { on: false, parts: touch_parts },
			disk: Disk {
				shown:         None,
				opening:       None,
				card:          disk::DiskCard::default(),
				merge:         None,
				merge_seen:    None,
				merge_head:    None,
				raw_conflicts: false,
			},
			facts: FactsState::default(),
			headless: false,
			data: data::DataState::new(keys, dchips),
			contents: None,
		};
		view.mount_crumbs(ui, &[]);
		view.apply_chrome(ui);
		// Views mounted on first need show as the mode says.
		view.views.media.reveal(ui, view.media_shown());
		ui.set_state(root, view);
		FileHandle::from_root(root)
	}

	/// `.ed`, the view's root.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// This view's [`FileHandle`].
	pub const fn handle(&self) -> FileHandle {
		FileHandle::from_root(self.root)
	}

	/// `.ed-body`, where the shown view mounts.
	pub const fn body(&self) -> NodeId {
		self.frame.body
	}

	/// The media viewer (the image, model and external views).
	pub const fn media(&self) -> &MediaView {
		&self.views.media
	}

	/// The media viewer (the image, model and external views).
	pub const fn media_mut(&mut self) -> &mut MediaView {
		&mut self.views.media
	}

	/// The active image or model root node, if mounted.
	pub fn media_root(&self) -> Option<NodeId> {
		match self.mode {
			Mode::Model => self.views.media.model().map(ModelHandle::root),
			_ => self.views.media.image().map(ImageHandle::root),
		}
	}

	/// The image view handle, when mounted.
	pub const fn image(&self) -> Option<ImageHandle> {
		self.views.media.image()
	}

	/// Mounts the image view into the body (and its controls into the
	/// tools slot) unless it is there.
	pub fn ensure_image(&mut self, ui: &mut UiDocument) -> ImageHandle {
		if self.views.media.image().is_none() {
			// Its controls join the bar.
			self.head.fitting.widths = None;
		}
		self.views.media.ensure_image(ui)
	}

	/// The model view handle, when mounted.
	pub const fn model(&self) -> Option<ModelHandle> {
		self.views.media.model()
	}

	/// Mounts the model view into the body (and its controls into the
	/// tools slot) unless it is there.
	pub(crate) fn ensure_model(&mut self, ui: &mut UiDocument) -> ModelHandle {
		if self.views.media.model().is_none() {
			// Its controls join the bar.
			self.head.fitting.widths = None;
		}
		self.views.media.ensure_model(ui)
	}

	/// Shows a text model's `doc` in the model view once it loaded, unless
	/// that version shows already (a reload parses again; the camera
	/// stays).
	fn show_model_text(&mut self, ui: &mut UiDocument, doc: &Document) {
		self.ensure_model(ui);
		let loaded = self
			.disk
			.shown
			.as_ref()
			.is_none_or(|s| s.load == Load::Ready);
		if !loaded || self.fed.model_seen == Some(doc.version) {
			return;
		}
		let _span = tracing::trace_span!("model_text", bytes = doc.text.len()).entered();
		self.fed.model_seen = Some(doc.version);
		let bytes: Arc<[u8]> = Arc::from(doc.text.text(0..doc.text.len()).as_bytes());
		let name = self.shown_path();
		self
			.views
			.media
			.show(ui, Media::Model(&bytes), &name, &self.waker);
	}

	/// Shows a text document's `doc` (e.g. `.eml`, `.mbox`, `.rtf`) in the
	/// document view once it loaded, unless that version shows already.
	fn show_document_text(&mut self, ui: &mut UiDocument, doc: &Document) {
		self.ensure_docx(ui);
		let loaded = self
			.disk
			.shown
			.as_ref()
			.is_none_or(|s| s.load == Load::Ready);
		if !loaded || self.fed.doc_seen == Some(doc.version) {
			return;
		}
		let _span = tracing::trace_span!("document_text", bytes = doc.text.len()).entered();
		self.fed.doc_seen = Some(doc.version);
		let bytes: Vec<u8> = stencil_textbuf::encoding::encode(&doc.text, &doc.meta.stored)
			.flat_map(|chunk| chunk.into_owned())
			.collect();
		let bytes: Arc<[u8]> = Arc::from(bytes);
		let name = self.shown_path();
		let waker = self.waker.clone();
		self.ensure_docx(ui).show(ui, &bytes, &name, &waker);
	}

	/// The shown file's path (empty before its status).
	fn shown_path(&self) -> String {
		self.disk.shown.as_ref().map_or_default(|s| s.path.clone())
	}

	/// The external view handle, when mounted.
	pub const fn external(&self) -> Option<ExternalHandle> {
		self.views.media.external()
	}

	/// Shows the file in External mode from its local copy `local` (the file
	/// itself on this machine, or the host's copy of a remote one; `None`:
	/// none to hand over, and the External card says `reason`). Cheap when
	/// nothing changed.
	pub fn show_external(&mut self, ui: &mut UiDocument, local: Option<&Path>, reason: &str) {
		self.sync_views(ui);
		if self.mode != Mode::External {
			return;
		}
		let name = self.disk.shown.as_ref().map_or_default(|s| {
			Path::new(&s.path)
				.file_name()
				.map_or_else(|| s.path.clone(), |n| n.to_string_lossy().into_owned())
		});
		let fresh = self.views.media.external().is_none();
		let external = self.views.media.ensure_external(ui);
		let url = local.and_then(stencil_os::path::file_url);
		external.with(ui, |ui, external| {
			let same = !fresh
				&& url
					.as_deref()
					.is_some_and(|u| ui.web_slot(external.page()).is_some_and(|s| s.url == u))
				|| url.is_none() && external.unavailable() == Some(reason)
				|| url.as_deref().is_some_and(|u| external.failed_on(u));
			if !same {
				external.show(ui, local, &name, reason);
			}
		});
		#[cfg(not(target_arch = "wasm32"))]
		if let Some(local) = local {
			self.start_facts_local(local);
		}
		self.sync_external(ui);
	}

	/// Swaps the External card in or out when the external view's
	/// availability changed (the engine failed, or a local copy arrived).
	fn sync_external(&mut self, ui: &mut UiDocument) {
		let Some(external) = self.views.media.external() else {
			return;
		};
		let Some(reason) = external
			.with(ui, |_, ext| {
				if ext.take_changed() {
					Some(ext.unavailable().map(str::to_owned))
				} else {
					None
				}
			})
			.flatten()
		else {
			return;
		};
		// The view hides while unavailable.
		self.sync_views(ui);
		self.apply_chrome(ui);
		if let Some(status) = self.disk.shown.clone()
			&& status.load == Load::Ready
		{
			if let Some(reason) = reason {
				self.render_card(ui, chrome::CardContent::Metadata {
					status: &status,
					reason: Some(&reason),
				});
			} else {
				self.render_card(ui, chrome::CardContent::Empty);
			}
		}
	}

	/// Mounts the external view into the body unless it is there.
	pub fn ensure_external(&mut self, ui: &mut UiDocument) -> ExternalHandle {
		self.views.media.ensure_external(ui)
	}

	/// The block's code view handle, when mounted.
	pub const fn code(&self) -> Option<CodeHandle> {
		self.views.code
	}

	/// The rendered Markdown editor handle, when mounted.
	pub const fn markdown(&self) -> Option<crate::markdown::MarkdownHandle> {
		self.views.markdown
	}

	/// The rendered Markdown editor's root element, when mounted.
	pub fn markdown_root(&self) -> Option<NodeId> {
		self
			.views
			.markdown
			.map(crate::markdown::MarkdownHandle::root)
	}

	/// Mounts the block's code view into the body unless it is there, its
	/// rail a column beside the text (the git block's: changes, matches).
	pub fn ensure_code(&mut self, ui: &mut UiDocument) -> CodeHandle {
		let (body, touch) = (self.frame.body, self.touch.on);
		*self.views.code.get_or_insert_with(|| {
			let source = Rc::new(CodeSourceAdapter(Rc::clone(&self.source)));
			let code = CodeHandle::mount(ui, body, source, CodeLayout::Block);
			code.with_view(ui, |ui, code| {
				code.set_railed(ui, true);
				code.set_touch(ui, touch);
			});
			code
		})
	}

	/// Sets the stored versions of the file its host read from the
	/// repository (the index and `HEAD`; `None`: not in one, no git
	/// changes): the code view shows the changes and rendered Markdown marks
	/// changed blocks in its margin, as [`Prefs::git_changes`] says, against
	/// the baseline [`stencil_code::git::pick_first`] picks, named by the
	/// toolbar's chip.
	pub fn set_git_bases(
		&mut self,
		ui: &mut UiDocument,
		doc: Option<&Document>,
		bases: Option<git::Bases>,
	) {
		self.git.bases = bases;
		if let Some(doc) = doc {
			self.feed_git(ui, doc);
		}
	}

	/// The git bases the text views compare with: none while
	/// [`Prefs::git_changes`] is off.
	fn text_bases(&self) -> Option<&git::Bases> {
		self.git.bases.as_ref().filter(|_| {
			self
				.prefs
				.as_ref()
				.is_none_or(|p| p.git_changes != GitChanges::Off)
		})
	}

	/// Hands the mounted text views their git bases.
	fn feed_git(&self, ui: &mut UiDocument, doc: &Document) {
		let bases = self.text_bases();
		if let Some(code) = self.views.code {
			code.with_view(ui, |ui, code| code.set_git_bases(ui, doc, bases.cloned()));
		}
		if let Some(md) = self.views.markdown {
			md.with_view(ui, |_, md| md.set_git_bases(bases.cloned()));
		}
	}

	/// Feeds per-line git blame entries to the code view (and keeps them for
	/// a code view mounted later on a mode switch).
	pub fn set_blame(&mut self, ui: &mut UiDocument, entries: Vec<BlameEntry>) {
		self.git.blame = entries;
		if let Some(code) = self.views.code {
			code.with_view(ui, |ui, code| code.set_blame(ui, self.git.blame.clone()));
		}
	}

	/// Clears any git blame data from this view.
	pub fn clear_blame(&mut self, ui: &mut UiDocument) {
		self.git.blame.clear();
		if let Some(code) = self.views.code {
			code.with_view(ui, |ui, code| code.clear_blame(ui));
		}
	}

	/// Sets the labels the code view edits and draws as atoms
	/// ([`CodeView::set_atoms`]), now and on a code view mounted later (a
	/// mode switch).
	pub fn set_atoms(
		&mut self,
		ui: &mut UiDocument,
		doc: Option<&Document>,
		atoms: Vec<stencil_code::Atom>,
	) {
		self.atoms = atoms;
		if let (Some(code), Some(doc)) = (self.views.code, doc) {
			code.with_view(ui, |ui, code| code.set_atoms(ui, doc, self.atoms.clone()));
		}
	}

	/// Moves to the next git change (`back`: the previous one), wrapping;
	/// false without changes.
	pub fn step_change(&mut self, ui: &mut UiDocument, doc: &Document, back: bool) -> bool {
		match self.mode {
			Mode::Text | Mode::Source => self
				.views
				.code
				.and_then(|c| c.with_view(ui, |ui, c| c.step_change(ui, doc, back)))
				.unwrap_or(false),
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|md| md.with_view(ui, |ui, md| md.step_change(ui, doc, back)))
				.unwrap_or(false),
			_ => false,
		}
	}

	/// Whether the shown view's git changes are current for `doc` (its diff
	/// ran on this version and landed; trivially without bases).
	pub fn git_settled(&self, ui: &UiDocument, doc: &Document) -> bool {
		match self.mode {
			Mode::Text | Mode::Source => self
				.views
				.code
				.and_then(|h| h.view(ui))
				.is_none_or(|c| c.changes().settled(doc)),
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|h| h.view(ui))
				.is_none_or(|m| m.changes().settled(doc)),
			_ => true,
		}
	}

	/// The shown view's git changes against its baseline, in text order
	/// (empty in views that mark none: images, hex, a table).
	pub fn git_hunks<'a>(&self, ui: &'a UiDocument) -> &'a [git::Hunk] {
		let changes = match self.mode {
			Mode::Text | Mode::Source => self
				.views
				.code
				.and_then(|h| h.view(ui))
				.map(CodeView::changes),
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|h| h.view(ui))
				.map(crate::markdown::MarkdownEditor::changes),
			_ => None,
		};
		match changes {
			Some(changes) => changes.hunks(),
			None => &[],
		}
	}

	/// The 0-based line the shown view's first git change starts on in
	/// `doc` (a deletion at the end: the last line); `None` without changes.
	pub fn first_change(&self, ui: &UiDocument, doc: &Document) -> Option<u32> {
		let last = doc.text.len_lines().saturating_sub(1);
		let line = self.git_hunks(ui).first()?.new.start.min(last);
		u32::try_from(line).ok()
	}

	/// Whether the shown binary views finished their background work: the
	/// image decoded and on screen (or failed), the SVG drawing redrawn
	/// after edits, the hex view's pages read and its find counted, Compare's
	/// diff landed.
	pub fn media_settled(&self, ui: &UiDocument) -> bool {
		let image =
			self.mode == Mode::Image || (self.kind == Kind::Vector && self.mode == Mode::Source);
		let image = !image
			|| (self.fed.svg_since.is_none()
				&& self
					.views
					.media
					.image()
					.and_then(|h| h.get(ui))
					.is_some_and(ImageView::settled));
		let hex = self.mode != Mode::Hex
			|| self
				.views
				.hex
				.and_then(|h| h.get(ui))
				.is_none_or(HexView::settled);
		let model = self.mode != Mode::Model
			|| self
				.views
				.media
				.model()
				.and_then(|h| h.get(ui))
				.is_some_and(ModelView::settled);
		let docx =
			self.mode != Mode::Document || self.views.docx.as_ref().is_some_and(DocxView::settled);
		let markup = !(self.mode == Mode::Rendered && self.kind == Kind::Markup)
			|| self.views.markup.as_ref().is_some_and(MarkupView::settled);
		let pdf = self.mode != Mode::Pdf
			|| self
				.views
				.pdf
				.and_then(|h| h.get(ui))
				.is_some_and(PdfView::settled);
		let slides = self.mode != Mode::Slides
			|| self
				.views
				.slides
				.and_then(|h| h.get(ui))
				.is_some_and(SlidesView::settled);
		let archive = self.mode != Mode::Archive
			|| self
				.views
				.archive
				.and_then(|h| h.get(ui))
				.is_some_and(ArchiveView::settled);
		let font = self.mode != Mode::Font || self.views.font.as_ref().is_some_and(FontView::settled);
		let audio = self.mode != Mode::Audio
			|| self
				.views
				.audio
				.and_then(|h| h.get(ui))
				.is_some_and(AudioView::settled);
		let video = self.mode != Mode::Video
			|| self
				.views
				.video
				.and_then(|h| h.get(ui))
				.is_some_and(VideoView::settled);
		let diagram = !(self.kind == Kind::Diagram && self.mode == Mode::Source && !self.touch.on)
			|| self.fed.diagram_since.is_none();
		let facts = self.facts.handle.is_none();
		let compare = self
			.views
			.compare
			.and_then(|h| ui.state::<CompareView>(h.root()))
			.is_none_or(CompareView::settled);
		let data = !data::data_mode(self.mode)
			|| self
				.views
				.data
				.and_then(|h| h.view(ui))
				.is_none_or(|d| d.settled(ui));
		image
			&& hex
			&& model
			&& docx
			&& markup
			&& pdf
			&& slides
			&& archive
			&& font
			&& audio
			&& video
			&& diagram
			&& facts
			&& compare
			&& data
	}

	/// Whether the shown code view knows every wrapped line's rows
	/// ([`CodeView::measured`]); true in other views.
	pub fn measured(&self, ui: &UiDocument) -> bool {
		!matches!(self.mode, Mode::Text | Mode::Source)
			|| self
				.views
				.code
				.and_then(|h| h.view(ui))
				.is_none_or(CodeView::measured)
	}

	/// Whether the shown view waits on the document clock: an edit's re-diff
	/// or the SVG drawing's redraw for the typing to pause, a live SVG source
	/// to render once it does, wrapping for a new width to hold.
	pub fn clock_due(&self, ui: &UiDocument) -> bool {
		let changes = match self.mode {
			Mode::Text | Mode::Source => self
				.views
				.code
				.and_then(|h| h.view(ui))
				.map(CodeView::changes),
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|h| h.view(ui))
				.map(crate::markdown::MarkdownEditor::changes),
			_ => None,
		};
		let image = self.views.media.image().and_then(|h| h.get(ui));
		changes.is_some_and(git::Changes::debouncing)
			|| self.fed.svg_since.is_some()
			|| self.fed.diagram_since.is_some()
			|| image.is_some_and(ImageView::debouncing)
			|| (matches!(self.mode, Mode::Text | Mode::Source)
				&& self
					.views
					.code
					.and_then(|h| h.view(ui))
					.is_some_and(CodeView::resizing))
			|| (self.mode == Mode::Image && image.is_some_and(ImageView::unshown))
	}

	/// The shown view's git baseline and change count, as the chip shows
	/// them (`None`: no changes).
	pub const fn git_changes(&self) -> Option<(git::Baseline, usize)> {
		self.git.shown
	}

	/// Syncs the git chip with the shown view's changes: "vs index" or
	/// "vs HEAD" and how many changes; hidden without any.
	fn sync_git_chip(&mut self, ui: &mut UiDocument) {
		let changes = match self.mode {
			Mode::Text | Mode::Source => self
				.views
				.code
				.and_then(|h| h.view(ui))
				.map(CodeView::changes),
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|h| h.view(ui))
				.map(crate::markdown::MarkdownEditor::changes),
			_ => None,
		};
		let now = changes
			.and_then(|c| Some((c.baseline()?, c.hunks().len())))
			.filter(|(_, n)| *n > 0);
		if now == self.git.shown {
			return;
		}
		self.git.shown = now;
		self.head.fitting.widths = None;
		self.patch_git_chip(ui);
	}

	fn patch_git_chip(&self, ui: &mut UiDocument) {
		let now = self.git.shown;
		let touch = self.touch.on;
		ui.set_attr(self.head.git_steps, "hidden", !(touch && now.is_some()));
		ui.toggle_class(self.head.bar, "has-changes", now.is_some());
		if let Some((baseline, n)) = now {
			let next_change = |ui: &UiDocument| {
				stencil_code::chord_keys(ui, self.root, stencil_code::keys::Chord::StepChange(false))
			};
			let title = match baseline {
				_ if touch => tr!("file_git.phone_hint", count = n),
				git::Baseline::Index => {
					tr!("file_git.unstaged_hint", count = n, shortcut = next_change(ui))
				},
				git::Baseline::Head => {
					tr!("file_git.staged_hint", count = n, shortcut = next_change(ui))
				},
			};
			ui.set_attr(self.head.git_chip, "title", title);
		} else {
			ui.remove_attr(self.head.git_chip, "title");
		}
		ui!(patch ui, self.head.git_chip =>
			<button class="ed-chip git" class:on={now.is_some()}>
				if let Some((baseline, n)) = now {
					if touch {
						<span class="ed-chip-dot" aria-hidden="true">"●"</span>
					}
					<span class="ed-chip-n">{n.to_string()}</span>
					if touch {
						<span>{tr!("file_git.change", count = n)}</span>
					} else {
						<span>{baseline.label()}</span>
					}
				}
			</button>
		);
	}

	/// The hex view handle, when mounted.
	pub const fn hex(&self) -> Option<HexHandle> {
		self.views.hex
	}

	/// The phone's table view handle, when mounted.
	pub const fn table(&self) -> Option<crate::table::TableHandle> {
		self.views.csv
	}

	/// The data views handle (Outline, Form, Packages), when mounted.
	pub const fn data(&self) -> Option<crate::data::DataHandle> {
		self.views.data
	}

	/// Mounts the Word document view into the body unless it is there.
	fn ensure_docx(&mut self, ui: &mut UiDocument) -> &mut DocxView {
		let (body, waker) = (self.frame.body, &self.waker);
		self
			.views
			.docx
			.get_or_insert_with(|| DocxView::mount(ui, body, waker))
	}

	/// The Word document view, when mounted.
	pub const fn docx(&self) -> Option<&DocxView> {
		self.views.docx.as_ref()
	}

	/// The Word document view, when mounted.
	pub const fn docx_mut(&mut self) -> Option<&mut DocxView> {
		self.views.docx.as_mut()
	}

	/// The read-only markup view, when mounted.
	pub const fn markup(&self) -> Option<&MarkupView> {
		self.views.markup.as_ref()
	}

	/// The read-only markup view, when mounted.
	pub const fn markup_mut(&mut self) -> Option<&mut MarkupView> {
		self.views.markup.as_mut()
	}

	/// Mounts the read-only markup view into the body unless it is there.
	fn ensure_markup(&mut self, ui: &mut UiDocument) -> &mut MarkupView {
		let body = self.frame.body;
		self
			.views
			.markup
			.get_or_insert_with(|| MarkupView::mount(ui, body))
	}

	/// The native diagram view, when mounted.
	pub const fn diagram(&self) -> Option<&DiagramFileView> {
		self.views.diagram.as_ref()
	}

	/// The native diagram view, when mounted.
	pub const fn diagram_mut(&mut self) -> Option<&mut DiagramFileView> {
		self.views.diagram.as_mut()
	}

	/// Mounts the native diagram view into the body unless it is there.
	fn ensure_diagram(&mut self, ui: &mut UiDocument) -> &mut DiagramFileView {
		let body = self.frame.body;
		self
			.views
			.diagram
			.get_or_insert_with(|| DiagramFileView::mount(ui, body))
	}

	/// The PDF view handle, when mounted.
	pub const fn pdf(&self) -> Option<PdfHandle> {
		self.views.pdf
	}

	/// Mounts the PDF view into the body (and its controls into the tools slot)
	/// unless it is there.
	pub fn ensure_pdf(&mut self, ui: &mut UiDocument) -> PdfHandle {
		if self.views.pdf.is_none() {
			self.head.fitting.widths = None;
		}
		let (body, tools, waker) = (self.frame.body, self.head.tools, &self.waker);
		*self
			.views
			.pdf
			.get_or_insert_with(|| PdfView::mount(ui, body, tools, waker))
	}

	/// The Slides view handle, when mounted.
	pub const fn slides(&self) -> Option<SlidesHandle> {
		self.views.slides
	}

	/// Mounts the Slides view into the body (and its controls into the tools
	/// slot) unless it is there.
	pub fn ensure_slides(&mut self, ui: &mut UiDocument) -> SlidesHandle {
		if self.views.slides.is_none() {
			self.head.fitting.widths = None;
		}
		let (body, tools, waker) = (self.frame.body, self.head.tools, &self.waker);
		*self
			.views
			.slides
			.get_or_insert_with(|| SlidesView::mount(ui, body, tools, waker))
	}

	/// The PDF's status facts while PDF mode is active; `None` in other modes.
	pub fn pdf_facts(&self, ui: &UiDocument) -> Option<PdfFacts> {
		(self.mode == Mode::Pdf)
			.then(|| self.views.pdf.and_then(|h| h.get(ui)?.facts()))
			.flatten()
	}

	/// The archive view handle, when mounted.
	pub const fn archive(&self) -> Option<ArchiveHandle> {
		self.views.archive
	}

	/// Mounts the archive view into the body unless it is there.
	fn ensure_archive(&mut self, ui: &mut UiDocument) -> ArchiveHandle {
		let (body, waker) = (self.frame.body, self.waker.clone());
		*self
			.views
			.archive
			.get_or_insert_with(|| ArchiveView::mount(ui, body, waker))
	}

	/// The native font inspector, when mounted.
	pub const fn font(&self) -> Option<&FontView> {
		self.views.font.as_ref()
	}

	/// The native font inspector, when mounted.
	pub const fn font_mut(&mut self) -> Option<&mut FontView> {
		self.views.font.as_mut()
	}

	/// Mounts the native font inspector into the body unless it is there.
	fn ensure_font(&mut self, ui: &mut UiDocument) -> &mut FontView {
		let body = self.frame.body;
		self
			.views
			.font
			.get_or_insert_with(|| FontView::mount(ui, body))
	}

	/// Sets whether audio and video players run silently against a deterministic
	/// headless sink (`false` by default on desktop).
	pub fn set_headless(&mut self, ui: &mut UiDocument, headless: bool) {
		self.headless = headless;
		if let Some(audio) = self.views.audio {
			audio.with(ui, |_, audio| audio.set_headless(headless));
		}
		if let Some(video) = self.views.video {
			video.with(ui, |_, video| video.set_headless(headless));
		}
	}

	/// The native audio player handle, when mounted.
	pub const fn audio(&self) -> Option<AudioHandle> {
		self.views.audio
	}

	/// Mounts the native audio player into the body unless it is there.
	pub fn ensure_audio(&mut self, ui: &mut UiDocument) -> AudioHandle {
		let (body, waker, headless) = (self.frame.body, &self.waker, self.headless);
		*self.views.audio.get_or_insert_with(|| {
			let v = AudioHandle::mount(ui, body, waker);
			v.with(ui, |_, audio| audio.set_headless(headless));
			v
		})
	}

	/// The native video player handle, when mounted.
	pub const fn video(&self) -> Option<VideoHandle> {
		self.views.video
	}

	/// The native video player's root node, when mounted.
	pub fn video_root(&self) -> Option<NodeId> {
		self.views.video.map(VideoHandle::root)
	}

	/// Mounts the native video player into the body unless it is there.
	pub fn ensure_video(&mut self, ui: &mut UiDocument) -> VideoHandle {
		let (body, waker, headless) = (self.frame.body, &self.waker, self.headless);
		*self.views.video.get_or_insert_with(|| {
			let v = VideoHandle::mount(ui, body, waker);
			v.with(ui, |_, video| video.set_headless(headless));
			v
		})
	}

	/// Mounts the hex view into the body unless it is there.
	pub fn ensure_hex(&mut self, ui: &mut UiDocument) -> HexHandle {
		let (body, touch) = (self.frame.body, self.touch.on);
		*self.views.hex.get_or_insert_with(|| {
			let hex = HexView::mount(ui, body);
			hex.with(ui, |ui, hex| hex.set_touch(ui, touch));
			hex
		})
	}

	/// Jumps the hex view to byte `offset` (the phone's Jump sheet); false
	/// while hex is not shown.
	pub fn hex_goto(&mut self, ui: &mut UiDocument, offset: u64) -> bool {
		match self.views.hex.filter(|_| self.mode == Mode::Hex) {
			Some(hex) => hex
				.with(ui, |ui, hex| hex.goto_offset(ui, offset))
				.is_some(),
			None => false,
		}
	}

	/// `.ed-tools`, where the shown view puts its toolbar controls.
	pub const fn tools(&self) -> NodeId {
		self.head.tools
	}

	/// Shows the host's facts about the file in the toolbar (`Ln 12, Col
	/// 4`, `1920 × 1080`; empty for none), between the view's tools and
	/// the mode control. The first to give way to a narrow block.
	pub fn set_facts(&mut self, ui: &mut UiDocument, facts: &str) {
		let n = cells(facts);
		// The slot has no box while empty: its showing or going changes
		// the gaps around it, so the bar is measured again.
		if (n == 0) != (self.head.fitting.facts == 0) {
			self.head.fitting.widths = None;
		}
		self.head.fitting.facts = n;
		ui.set_text(self.head.facts, facts);
	}

	/// Fits the toolbar to its room ([`fit`]): measures its parts after a
	/// content change, then applies the least giving way that fits and
	/// drops folder crumbs from the middle to the room left. Reads the
	/// layout as it stands: [`Self::fit`] calls it on the frame's own, so a
	/// resize or a pane's new size is fitted in the frame that shows it,
	/// at no forced layout.
	fn fit_bar(&mut self, ui: &mut UiDocument) {
		// The pill shows what it has: nothing folds.
		if self.touch.on {
			return;
		}
		let f = &mut self.head.fitting;
		let bar = f.parts.bar;
		// Hidden (a PiP strip, another tab), or the location being typed
		// (the field stands in for the location until it closes).
		if !ui.node(bar).layout().has_box || ui.has_class(bar, "loc-edit") {
			return;
		}
		// The host's sheets show or hide the close button (a pane wearing
		// its header): what never gives way changed.
		let close = f.parts.close.is_some_and(|n| ui.node(n).layout().has_box);
		if f.widths.as_ref().is_some_and(|w| w.close != close) {
			f.widths = None;
		}
		if f.widths.is_none() {
			fit::Step::Whole.apply(ui, bar);
			f.widths = fit::measure(ui, &f.parts).map(|w| fit::Widths { cells: f.facts, ..w });
			f.seen = None;
			f.step = fit::Step::Whole;
		}
		let Some(widths) = &f.widths else {
			return;
		};
		// The room in the bar's CSS px, as the widths are.
		let seen = (ui.box_size(bar).w / ui.node(bar).style().computed.zoom(), f.facts);
		if f.seen == Some(seen) {
			return;
		}
		f.seen = Some(seen);
		let fit = widths.fit(seen.0, seen.1);
		if fit.step != f.step {
			f.step = fit.step;
			fit.step.apply(ui, bar);
		}
		f.show_trail(ui, fit.trail);
	}

	/// The toolbar (`.ed-bar`): hosts open the block's menus (⋯, encoding,
	/// line endings) under its right end.
	pub const fn toolbar(&self) -> NodeId {
		self.head.bar
	}

	/// Ends the toolbar with a close button labelled `label` after `⋯`
	/// (`.ed-close`), for a view that is a block of its own, and returns it
	/// for the host to wire. The host's sheets may hide it; the bar fits
	/// either way.
	pub fn add_close(&mut self, ui: &mut UiDocument, label: &str) -> NodeId {
		let close = IconButton::default()
			.icon(Icon::X)
			.label(label)
			.mount_in(ui, self.head.menu);
		ui.add_class(close, "ed-close");
		let f = &mut self.head.fitting;
		f.parts.close = Some(close);
		f.widths = None;
		close
	}

	/// What the file is.
	pub const fn kind(&self) -> Kind {
		self.kind
	}

	/// Whether a save is running (from the last [`Status`]).
	pub fn saving(&self) -> bool {
		self.disk.shown.as_ref().is_some_and(|s| s.saving)
	}

	/// The shown text editor's primary source selection and number of
	/// selections.
	///
	/// Unlike [`Self::position`], this does not measure or move the scroll
	/// anchor.
	pub fn text_selection(&self, ui: &UiDocument) -> Option<(stencil_textbuf::Selection, usize)> {
		match self.mode {
			Mode::Text | Mode::Source => {
				let selections = self.code()?.view(ui)?.selections();
				Some((selections.primary(), selections.len()))
			},
			Mode::Rendered => Some((self.markdown()?.view(ui)?.selection(), 1)),
			_ => None,
		}
	}

	/// The shown code editor's display tab width, when a code editor is active.
	pub fn text_tab_width(&self, ui: &UiDocument) -> Option<u32> {
		match self.mode {
			Mode::Text | Mode::Source => self.code()?.view(ui).map(CodeView::tab_width),
			_ => None,
		}
	}

	/// The selected byte range while the hex editor is shown.
	pub fn hex_selection(&self, ui: &UiDocument) -> Option<std::ops::Range<usize>> {
		self
			.hex()
			.filter(|_| self.mode == Mode::Hex)?
			.get(ui)
			.map(HexView::selection)
	}

	/// The shown view's one-line summary for the toolbar's facts: where the
	/// caret is (`Ln 12, Col 4`), the image's size (`1920 × 1080`), the
	/// hex offset; empty while nothing is shown.
	pub fn summary(&self, ui: &UiDocument) -> String {
		match self.mode {
			Mode::Text | Mode::Source => self.code().and_then(|h| h.view(ui)).map(|code| {
				// `Ln 12, Col 4 · UTF-8 · LF`: where the caret is, then how the
				// file is stored (what Reopen with Encoding and Line Endings
				// change).
				let mut facts = code.summary();
				for part in self
					.disk
					.shown
					.iter()
					.flat_map(|s| [&s.encoding, &s.eol])
					.flatten()
				{
					facts.push_str(" · ");
					facts.push_str(part);
				}
				facts
			}),
			Mode::Rendered => self
				.markdown()
				.and_then(|h| h.view(ui))
				.map(|md| md.summary().to_owned()),
			Mode::Image => self.image().and_then(|h| h.get(ui)).map(ImageView::summary),
			Mode::Model => self.model().and_then(|h| h.get(ui)).map(ModelView::summary),
			Mode::Hex => self.hex().and_then(|h| h.get(ui)).map(HexView::summary),
			Mode::Pdf => self.pdf().and_then(|h| h.get(ui)).map(PdfView::summary),
			Mode::Slides => self
				.slides()
				.and_then(|h| h.get(ui))
				.map(SlidesView::summary),
			Mode::Archive => self
				.archive()
				.and_then(|h| h.get(ui))
				.map(ArchiveView::summary),
			Mode::Font => self.font().map(FontView::summary),
			Mode::Audio => self.audio().and_then(|h| h.get(ui)).map(AudioView::summary),
			Mode::Video => self.video().and_then(|h| h.get(ui)).map(VideoView::summary),
			Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules => self.data_summary(),
			Mode::External | Mode::Card | Mode::Table | Mode::Document | Mode::Diagram => None,
		}
		.unwrap_or_default()
	}

	/// The image's status facts while the image is shown (the status bar's
	/// file variant for images: `1920 × 1080` · `PNG · 8-bit RGBA` ·
	/// `2.4 MB` · `150%` · `812, 330  #3B6CFFFF`); `None` in other modes.
	pub fn image_facts(&self, ui: &UiDocument) -> Option<crate::ImageFacts> {
		self
			.image()
			.filter(|_| self.mode == Mode::Image)?
			.get(ui)
			.map(ImageView::facts)
	}

	/// The model's status facts while the model is shown (the status bar's
	/// file variant for models: `OBJ · 245 KB` · `12,345 vertices` ·
	/// `24,576 triangles`); `None` in other modes.
	pub fn model_facts(&self, ui: &UiDocument) -> Option<crate::ModelFacts> {
		self
			.model()
			.filter(|_| self.mode == Mode::Model)?
			.get(ui)
			.map(ModelView::facts)
	}

	/// The model's size and materials while the model is shown (the phone's
	/// `ⓘ` sheet); `None` in other modes.
	pub fn model_details(&self, ui: &UiDocument) -> Option<crate::ModelDetails> {
		self
			.model()
			.filter(|_| self.mode == Mode::Model)?
			.get(ui)
			.map(ModelView::details)
	}

	/// The image's or video's size at 100% in CSS px, so a picture-in-picture
	/// keeps its aspect; `None` for other kinds.
	pub fn intrinsic(&self, ui: &UiDocument) -> Option<Size> {
		if self.mode == Mode::Image || self.kind == Kind::Image {
			self.image()?.get(ui)?.intrinsic()
		} else if self.mode == Mode::Video || self.kind == Kind::Video {
			self.video()?.get(ui)?.intrinsic()
		} else {
			None
		}
	}

	/// Offers the host's Table view in the mode control: alongside Text
	/// for tabular files, or alongside Outline and Source for structured
	/// records. The host carries out [`Mode::Table`] via [`EditorAction::Mode`].
	pub fn set_table(&mut self, ui: &mut UiDocument, table: bool) {
		if self.table == table {
			return;
		}
		self.table = table;
		self.head.chrome = None;
		self.apply_chrome(ui);
	}

	/// Offers the host's page of an HTML file in the mode control, as
	/// Markdown's: Rendered beside the text, which is its Source. The host
	/// carries out [`Mode::Rendered`] via [`EditorAction::Mode`].
	pub fn set_page(&mut self, ui: &mut UiDocument, page: bool) {
		if self.page == page {
			return;
		}
		self.page = page;
		self.head.chrome = None;
		self.apply_chrome(ui);
	}

	/// Puts the mode control back on the mode shown, after a choice the
	/// host did not carry out (yet): Table asks about unsaved text first, a
	/// page opens beside it.
	pub fn reset_mode_control(&self, ui: &mut UiDocument) {
		if let Some(seg) = self.head.seg {
			seg.set_value(ui, self.mode.name());
		}
	}

	/// Whether a finger drives the view (a phone's shell; `.ed.touch`): the
	/// toolbar becomes the pill at the foot (Find, the views' tools, the
	/// mode switch with words for its options, the changes chip, and Edit or
	/// Save), it never folds its controls to fit, and the views take taps
	/// and long presses for hover and force click.
	pub fn set_touch(&mut self, ui: &mut UiDocument, on: bool) {
		if self.touch.on == on {
			return;
		}
		self.touch.on = on;
		ui.toggle_class(self.root, "touch", on);
		if let Some(code) = self.views.code {
			code.with_view(ui, |ui, code| code.set_touch(ui, on));
		}
		if let Some(hex) = self.views.hex {
			hex.with(ui, |ui, hex| hex.set_touch(ui, on));
		}
		if let Some(md) = self.views.markdown {
			md.with_view(ui, |ui, md| md.set_touch(ui, on));
		}
		self.views.media.set_touch(ui, on);
		// SVG source shows full width, without the drawing beside it.
		self.sync_views(ui);
		if let Some(compare) = self.views.compare {
			compare.with(ui, |ui, compare| compare.set_touch(ui, on));
		}
		if !on {
			self.drop_merge(ui);
		}
		self.disk.merge_seen = None;
		// The disk bar becomes a card, or back.
		if let Some(status) = self.disk.shown.clone() {
			self.sync_bar(ui, status.bar, status.save_failed.as_ref());
		}
		// The mode control's options change from icons to words.
		self.head.chrome = None;
		self.apply_chrome(ui);
		self.head.fitting.widths = None;
		// The git chip changes its words (`● 3 changes` on a phone).
		self.patch_git_chip(ui);
		if on {
			fit::Step::Whole.apply(ui, self.head.bar);
		}
		self.sync_touch(ui);
	}

	/// Whether a finger drives the view ([`Self::set_touch`]).
	pub const fn touch(&self) -> bool {
		self.touch.on
	}

	/// Whether Compare with the disk version shows.
	pub const fn comparing(&self) -> bool {
		self.views.compare.is_some()
	}

	/// Shows the pill's Find, Save and Edit for the file as it stands: Find
	/// while a view that searches shows, Edit while its text can be edited
	/// and the keyboard isn't in it, Save in Edit's place while there is
	/// unsaved text the host won't save by itself.
	fn sync_touch(&self, ui: &mut UiDocument) {
		let p = self.touch.parts;
		let status = self.disk.shown.as_ref();
		let ready = status.is_none_or(|s| s.load == Load::Ready);
		let text = matches!(self.mode, Mode::Text | Mode::Source)
			|| (self.mode == Mode::Rendered && self.kind != Kind::Markup);
		let finds = text
			|| matches!(self.mode, Mode::Hex | Mode::Pdf)
			|| (data::data_mode(self.mode) && self.views.data.is_some())
			|| (self.mode == Mode::Table && self.views.csv.is_some());
		let editing = self.touch.on && self.editing(ui);
		let writable =
			self.touch.on && ready && text && status.is_none_or(|s| s.read_only.is_none()) && !editing;
		ui.toggle_class(self.root, "editing", editing);
		// The Markdown key strip rides the keyboard while it is in the text.
		if let Some(keys) = self.views.markdown.and_then(|md| md.keys(ui)) {
			ui.set_attr(keys, "hidden", !editing || self.mode != Mode::Rendered);
		}
		let save = writable && status.is_some_and(|s| s.dirty && !s.auto_save);
		let edit = writable && !save && (self.mode != Mode::Rendered || self.markdown_editing());
		let info = self.touch.on && self.mode == Mode::Model;
		let share = self.touch.on && self.mode == Mode::Image;
		// The table shows and hides its own `+`.
		let add = self.touch.on && self.mode == Mode::Table && self.views.csv.is_some();
		ui.set_attr(p.find, "hidden", !(self.touch.on && ready && finds));
		ui.set_attr(p.save, "hidden", !save);
		ui.set_attr(p.edit, "hidden", !edit);
		ui.set_attr(p.info, "hidden", !info);
		ui.set_attr(p.share, "hidden", !share);
		// With no button to hold, the switch ends the pill.
		ui.set_attr(p.end, "hidden", !(edit || save || info || share || add));
	}
}

/// Applies `prefs` to `code` (Markdown source gets the prose line height
/// and wraps with prose).
fn apply_prefs(
	ui: &mut UiDocument,
	code: &mut CodeView,
	doc: &Document,
	prefs: &Prefs,
	kind: Kind,
) {
	code.set_font(ui, prefs.font);
	let ln_mode = prefs.line_number_mode.unwrap_or(if prefs.line_numbers {
		LineNumberMode::Absolute
	} else {
		LineNumberMode::Off
	});
	code.set_line_number_mode(ui, ln_mode);
	code.set_sticky_scroll(ui, prefs.sticky_scroll);
	if let Some(tab) = prefs.tab_width {
		code.set_tab_width(ui, doc, u32::from(tab.max(1)));
	}
	code.set_font_ligatures(ui, prefs.font_ligatures);
	code.set_minimap(ui, doc, prefs.minimap);
	code.set_rulers(ui, &prefs.rulers);
	code.set_whitespace(ui, prefs.render_whitespace);
	code.set_git_inline(ui, doc, prefs.git_changes != GitChanges::Gutter);
	code.set_blame_inline(ui, prefs.blame_inline);
	code.set_blame_gutter(ui, doc, prefs.blame_gutter);
	code.set_cursor(ui, prefs.cursor);
	code.set_vim_mode(ui, prefs.vim_mode);
	code.set_vimrc(ui, prefs.vimrc.clone());
	ui.set_ime(code.root(), prefs.ime);
	code.set_line_height(
		ui,
		if matches!(kind, Kind::Markdown | Kind::Markup) {
			PROSE_LINE_HEIGHT
		} else {
			prefs.line_height
		},
	);
	code.set_wrap_indent(ui, doc, prefs.wrap_indent);
	code.set_wrap(
		ui,
		doc,
		if prefs.wrap {
			WrapMode::Whitespace
		} else {
			WrapMode::Never
		},
	);
}

/// How the toolbar fits its room ([`FileView::fit_bar`]).
struct Fitting {
	/// The parts it measures.
	parts:  fit::Parts,
	/// Their natural widths; `None` once the content changed (measured
	/// again at the next tick).
	widths: Option<fit::Widths>,
	/// The room and the facts' length last fitted.
	seen:   Option<(f32, usize)>,
	/// The step applied.
	step:   fit::Step,
	/// The facts' length (cells).
	facts:  usize,
	/// The folder crumbs shown.
	trail:  fit::Trail,
}

impl Fitting {
	/// Shows the folder crumbs `trail` says, `…` in place of the rest.
	fn show_trail(&mut self, ui: &mut UiDocument, trail: fit::Trail) {
		if self.trail == trail {
			return;
		}
		self.trail = trail;
		let (steps, gap) = (&self.parts.steps, self.parts.gap);
		let n = steps.len();
		for (i, &step) in steps.iter().enumerate() {
			ui.toggle_class(step, "cut", !trail.shows(i, n));
		}
		if trail.gap
			&& let Some(parent) = ui.parent(gap)
		{
			ui.insert_before(parent, gap, steps.get(n - trail.tail).copied());
		}
		ui.toggle_class(gap, "on", trail.gap);
	}
}

/// What a file block's toolbar shows for a kind in a mode: the one place
/// that decides it ([`FileView::apply_chrome`]). The `⋯` menu is built from
/// the same kind and mode when it opens ([`FileView::more_entries`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chrome {
	/// What the file is.
	kind:  Kind,
	/// How it is shown.
	mode:  Mode,
	/// The mode control's options, in order (empty: no control).
	modes: &'static [Mode],
	/// The shown view's own tools (the image's zoom menu and `ⓘ`) show.
	tools: bool,
	/// The text is a page's source ([`FileView::set_page`]).
	page:  bool,
}

impl Chrome {
	/// What the control calls and draws `mode` as: a page's text is its
	/// Source.
	fn named(self, mode: Mode) -> Mode {
		if self.page && mode == Mode::Text {
			Mode::Source
		} else {
			mode
		}
	}
}

/// Mounts `spec`'s mode control into `parent`.
///
/// Each mode is an icon with its name and the toggle's `keys` as tooltip;
/// under a finger (`touch`) its word. The control emits
/// [`stencil_kit::SegmentedAction`] with the chosen mode's [`Mode::name`].
fn mount_mode_control(
	ui: &mut UiDocument,
	parent: NodeId,
	spec: Chrome,
	touch: bool,
	keys: &str,
) -> SegmentedHandle {
	let kind = spec.kind;
	let mut seg = Segmented::<()>::default().value(spec.mode.name());
	for &mode in spec.modes {
		let named = spec.named(mode);
		seg = if touch {
			// A thumb reads words: Preview | Source, Picture | Source.
			seg.option(mode.name(), touch_label(kind, named))
		} else {
			let title = shortcut_title(&mode_label(kind, named), keys);
			seg.icon_option(mode.name(), mode_icon(kind, named), title)
		};
	}
	let root = ui.mount_component::<Segmented<()>>(parent, seg);
	let thumb = ui.children(root)[0];
	ui.add_class(root, "mode-seg");
	ui.set_attr(root, "aria-label", tr!("file_toolbar.view"));
	SegmentedHandle { root, thumb }
}

/// Mounts an HTML file's mode control into the toolbar of the view a host
/// shows its page in.
///
/// It offers Rendered (chosen) and Source as the file's own block does
/// ([`FileView::set_page`]); `keys` is the toggle's shortcut.
pub fn mount_page_control(ui: &mut UiDocument, parent: NodeId, keys: &str) -> SegmentedHandle {
	let spec = Chrome {
		kind:  Kind::Code,
		mode:  Mode::Rendered,
		modes: PAGE_MODES,
		tools: false,
		page:  true,
	};
	mount_mode_control(ui, parent, spec, false, keys)
}

/// The mode control of an HTML file: its page and its text.
const PAGE_MODES: &[Mode] = &[Mode::Rendered, Mode::Text];

/// The toolbar spec for `kind` shown in `mode` (`rendered`: Markdown lists
/// Rendered first). The mode control offers only the kind's everyday
/// views; hex and the metadata card are `⋯` choices, and while one of them
/// shows the control steps aside. Its tooltips carry the host's mode-toggle
/// keys ([`shortcut_title`]).
const fn chrome(kind: Kind, mode: Mode, rendered: bool) -> Chrome {
	let modes: &'static [Mode] = match kind {
		Kind::Markdown if rendered => &[Mode::Rendered, Mode::Source],
		Kind::Markdown => &[Mode::Source, Mode::Rendered],
		Kind::Markup if rendered => &[Mode::Rendered, Mode::Source],
		Kind::Markup => &[Mode::Source, Mode::Rendered],
		Kind::Vector => &[Mode::Image, Mode::Source],
		Kind::Diagram => &[Mode::Diagram, Mode::Source],
		Kind::Model => &[Mode::Model, Mode::Text],
		Kind::Data => &[Mode::Outline, Mode::Source],
		Kind::Manifest => &[Mode::Form, Mode::Outline, Mode::Source],
		Kind::Lockfile => &[Mode::Packages, Mode::Source],
		Kind::Tasks => &[Mode::Form, Mode::Source],
		Kind::Rules => &[Mode::Rules, Mode::Source],
		// Binary data has one everyday view (its outline); hex is a `⋯` row.
		_ => &[],
	};
	// Each kind's modes are its everyday views: one of them shows.
	let offered = matches!(
		mode,
		Mode::Rendered
			| Mode::Source
			| Mode::Image
			| Mode::Model
			| Mode::Text
			| Mode::Diagram
			| Mode::Outline
			| Mode::Form
			| Mode::Packages
			| Mode::Rules
	) && !modes.is_empty();
	Chrome {
		kind,
		mode,
		modes: if offered { modes } else { &[] },
		tools: matches!(mode, Mode::Image | Mode::Model | Mode::Pdf | Mode::Slides),
		page: false,
	}
}

/// Appends the shortcut to a tooltip only when the action has one.
pub(crate) fn shortcut_title(base: &str, keys: &str) -> String {
	if keys.is_empty() {
		base.to_owned()
	} else {
		tr!("file_toolbar.mode_shortcut", label = base, keys = keys)
	}
}

/// How many cells `text` takes (wide characters take two).
fn cells(text: &str) -> usize {
	xutf::width_str(text)
}

/// The kind's `data-kind` value (styles).
const fn kind_name(kind: Kind) -> &'static str {
	match kind {
		Kind::Code => "code",
		Kind::Markdown => "markdown",
		Kind::Image => "image",
		Kind::Vector => "svg",
		Kind::Model => "model",
		Kind::Hex => "hex",
		Kind::External => "external",
		Kind::Unsupported => "unsupported",
		Kind::Document => "document",
		Kind::Pdf => "pdf",
		Kind::Markup => "markup",
		Kind::Archive => "archive",
		Kind::Diagram => "diagram",
		Kind::Slides => "slides",
		Kind::Font => "font",
		Kind::Audio => "audio",
		Kind::Video => "video",
		Kind::Data => "data",
		Kind::Manifest => "manifest",
		Kind::Lockfile => "lockfile",
		Kind::BinaryData => "binary-data",
		Kind::Tasks => "tasks",
		Kind::Rules => "rules",
	}
}

/// A mode's icon on the mode control and its folded toggle (a justfile's
/// Form is its recipes).
const fn mode_icon(kind: Kind, mode: Mode) -> stencil_icons::Icon {
	match mode {
		Mode::Form if matches!(kind, Kind::Tasks) => stencil_icons::Icon::Terminal,
		Mode::Rendered => stencil_icons::Icon::Eye,
		Mode::Image => stencil_icons::Icon::Image,
		Mode::Model => stencil_icons::Icon::Cube,
		Mode::Table => stencil_icons::Icon::Table,
		Mode::Document => stencil_icons::Icon::Doc,
		Mode::Pdf => stencil_icons::Icon::FilePdf,
		Mode::Archive => stencil_icons::Icon::Box,
		Mode::Diagram => stencil_icons::Icon::Diagram,
		Mode::Slides => stencil_icons::Icon::Layers,
		Mode::Font => stencil_icons::Icon::Type,
		Mode::Audio => stencil_icons::Icon::Wave,
		Mode::Video => stencil_icons::Icon::Video,
		Mode::Outline => stencil_icons::Icon::ListTree,
		Mode::Form => stencil_icons::Icon::Sliders,
		Mode::Packages => stencil_icons::Icon::Package,
		Mode::Rules => stencil_icons::Icon::Funnel,
		_ => stencil_icons::Icon::Code,
	}
}

/// A mode's word on a finger's mode switch (the pill's `Preview | Source`).
fn touch_label(kind: Kind, mode: Mode) -> Cow<'static, str> {
	match mode {
		Mode::Rendered => tr!("file_mode.preview"),
		Mode::Image if matches!(kind, Kind::Vector) => tr!("file_mode.picture"),
		_ => mode_label(kind, mode),
	}
}

/// Mounts the phone's parts of the toolbar ([`TouchParts`], hidden until
/// [`FileView::set_touch`]): Find into its lead `lead`, Save and Edit at
/// the end of `bar`.
fn mount_touch_parts(ui: &mut UiDocument, root: NodeId, lead: NodeId, bar: NodeId) -> TouchParts {
	let find = IconButton::default()
		.icon(Icon::Search)
		.label(tr!("file_toolbar.find"))
		.mount_in(ui, lead);
	ui.add_class(find, "ed-ph");
	ui.add_class(find, "ed-ph-find");
	ui.set_attr(find, "hidden", true);
	if let Some(&first) = ui.children(lead).first()
		&& first != find
	{
		ui.insert_before(lead, find, Some(first));
	}
	ui.on(find, EventKind::PointerDown, |_, ev| ev.stop());
	ui.on(find, EventKind::Click, move |ui, _| touch_find(ui, root));
	let mut share = NodeId::default();
	let mut info = NodeId::default();
	let mut save = NodeId::default();
	let mut edit = NodeId::default();
	let ph_end = ui.create(Tag::Span);
	ui.append(bar, ph_end);
	ui!(patch ui, ph_end =>
		<span class="ed-ph ed-ph-end">
			<button ref={&mut share} class="ed-ph-share" hidden aria-label={tr!("file_toolbar.share")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={move |ui, _| { ui.emit(root, EditorAction::File(FileAction::Share)); }}><i:share/></button>
			<button ref={&mut info} class="ed-ph-info" hidden aria-label={tr!("file_mode.info")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={move |ui, _| { ui.emit(root, EditorAction::File(FileAction::Info)); }}><i:info/></button>
			<button ref={&mut save} class="ed-ph-save" hidden aria-label={tr!("file_actions.save")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={move |ui, _| { ui.emit(root, EditorAction::File(FileAction::Save)); }}><i:save/>{tr!("file_actions.save")}</button>
			<button ref={&mut edit} class="ed-ph-edit" hidden aria-label={tr!("file_toolbar.edit")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={move |ui, _| touch_edit(ui, root)}><i:pen/>{tr!("file_toolbar.edit")}</button>
		</span>
	);
	TouchParts { find, save, edit, info, share, end: ph_end }
}

/// The pill's Find: the shown view's find bar, with its replace row in an
/// editable text.
fn touch_find(ui: &mut UiDocument, root: NodeId) {
	let Some(found) = FileHandle::from_root(root).with(ui, |ui, view, doc| {
		if matches!(view.mode, Mode::Text | Mode::Source) {
			let replace = view
				.disk
				.shown
				.as_ref()
				.is_none_or(|s| s.read_only.is_none());
			Some((view.views.code, replace))
		} else {
			view.open_find(ui, doc.as_deref());
			None
		}
	}) else {
		return;
	};
	if let Some((Some(code), replace)) = found {
		ui.emit(root, EditorAction::Feel(stencil_code::Feel::Light));
		code.run_chord(ui, stencil_code::keys::Chord::Find(replace));
	}
}

/// Undoes (`redo`: redoes) block `root`'s last edit in the shown text view,
/// as ⌘Z (⇧⌘Z) does: a phone's Undo and Redo in its top bar.
pub fn undo(ui: &mut UiDocument, root: NodeId, redo: bool) {
	let Some(target) = FileHandle::from_root(root).view(ui).map(|v| {
		(v.mode == Mode::Rendered && v.kind != Kind::Markup, v.views.markdown, v.views.code)
	}) else {
		return;
	};
	match target {
		(true, Some(md), _) => crate::markdown::history_step(ui, md.root(), redo),
		(false, _, Some(code)) => {
			let chord = if redo {
				stencil_code::keys::Chord::Redo
			} else {
				stencil_code::keys::Chord::Undo
			};
			code.run_chord(ui, chord);
		},
		_ => {},
	}
}

/// The pill's Edit: the caret at the top line, the keyboard up.
fn touch_edit(ui: &mut UiDocument, root: NodeId) {
	let edited = FileHandle::from_root(root)
		.with(ui, |ui, view, doc| {
			let Some(doc) = doc else {
				return false;
			};
			view.begin_edit(ui, doc);
			true
		})
		.unwrap_or(false);
	if edited {
		ui.emit(root, EditorAction::Feel(stencil_code::Feel::Light));
	}
}

/// A mode's name: the mode control's tooltips, the `⋯` menu's rows (a
/// justfile's Form is its recipes).
fn mode_label(kind: Kind, mode: Mode) -> Cow<'static, str> {
	match mode {
		Mode::Form if kind == Kind::Tasks => tr!("file_mode.recipes"),
		Mode::Text => tr!("file_mode.text"),
		Mode::Rendered => tr!("file_mode.rendered"),
		Mode::Source => tr!("file_mode.source"),
		Mode::Image => tr!("file_mode.image"),
		Mode::Model => tr!("file_mode.model"),
		Mode::Hex => tr!("file_mode.hex"),
		Mode::External => tr!("file_mode.preview"),
		Mode::Card => tr!("file_mode.info"),
		Mode::Table => tr!("file_mode.table"),
		Mode::Document => tr!("file_mode.document"),
		Mode::Pdf => Cow::Borrowed("PDF"),
		Mode::Archive => tr!("file_mode.archive"),
		Mode::Diagram => tr!("file_mode.diagram"),
		Mode::Slides => tr!("file_mode.slides"),
		Mode::Font => tr!("file_mode.font"),
		Mode::Audio => Cow::Borrowed("Audio"),
		Mode::Video => Cow::Borrowed("Video"),
		Mode::Outline => tr!("file_mode.outline"),
		Mode::Form => tr!("file_mode.form"),
		Mode::Packages => tr!("file_mode.packages"),
		Mode::Rules => tr!("file_mode.rules"),
	}
}

/// The folded mode switch's action, separately translated from the mode name.
fn show_mode_label(kind: Kind, mode: Mode) -> Cow<'static, str> {
	match mode {
		Mode::Form if kind == Kind::Tasks => tr!("file_mode.show_recipes"),
		Mode::Text => tr!("file_mode.show_text"),
		Mode::Rendered => tr!("file_mode.show_rendered"),
		Mode::Source => tr!("file_mode.show_source"),
		Mode::Image => tr!("file_mode.show_image"),
		Mode::Model => tr!("file_mode.show_model"),
		Mode::Hex => tr!("file_mode.show_hex"),
		Mode::External => tr!("file_mode.show_preview"),
		Mode::Card => tr!("file_mode.show_info"),
		Mode::Table => tr!("file_mode.show_table"),
		Mode::Document => tr!("file_mode.show_document"),
		Mode::Pdf => Cow::Borrowed("Show PDF"),
		Mode::Archive => tr!("file_mode.show_archive"),
		Mode::Diagram => tr!("file_mode.show_diagram"),
		Mode::Slides => tr!("file_mode.show_slides"),
		Mode::Font => tr!("file_mode.show_font"),
		Mode::Audio => Cow::Borrowed("Show audio"),
		Mode::Video => Cow::Borrowed("Show video"),
		Mode::Outline => tr!("file_mode.show_outline"),
		Mode::Form => tr!("file_mode.show_form"),
		Mode::Packages => tr!("file_mode.show_packages"),
		Mode::Rules => tr!("file_mode.show_rules"),
	}
}

type FailureAction = (Cow<'static, str>, FileAction, bool);

/// A failure card's title and its buttons (label, action, quiet), for the
/// file at `path`.
fn failure_text(failure: &Failure, path: &str) -> (Cow<'static, str>, Vec<FailureAction>) {
	match failure.kind {
		// Says it once: the name in the title, the full path under it; the
		// view closes as any other (Esc in a peek, ⌘W in a block).
		FailureKind::NotFound => {
			let name = Path::new(path)
				.file_name()
				.map_or(Cow::Borrowed(path), |n| n.to_string_lossy());
			(tr!("file_failure.not_found", name = name).into(), Vec::new())
		},
		FailureKind::Denied => (tr!("file_failure.denied"), vec![
			(tr!("file_actions.try_again"), FileAction::Retry, false),
			(tr!("file_actions.reveal"), FileAction::Reveal, true),
		]),
		FailureKind::IsDirectory => (tr!("file_failure.is_directory"), vec![(
			tr!("file_actions.close"),
			FileAction::Close,
			true,
		)]),
		FailureKind::TooLarge(size) => {
			(tr!("file_failure.too_large", size = human_size(size)).into(), vec![
				(tr!("file_actions.open_in_default_app"), FileAction::OpenOutside, false),
				(tr!("file_actions.view_as_hex"), FileAction::ViewAsHex, true),
			])
		},
		FailureKind::Unsupported => (tr!("file_failure.unsupported"), vec![
			(tr!("file_actions.open_in_default_app"), FileAction::OpenOutside, false),
			(tr!("file_actions.view_as_hex"), FileAction::ViewAsHex, true),
		]),
		FailureKind::Disconnected => (tr!("file_failure.disconnected"), vec![(
			tr!("file_actions.try_again"),
			FileAction::Retry,
			false,
		)]),
		FailureKind::Other => (tr!("file_failure.open"), vec![
			(tr!("file_actions.try_again"), FileAction::Retry, false),
			(tr!("file_actions.open_in_default_app"), FileAction::OpenOutside, true),
		]),
	}
}

/// Logs what changed between two statuses of a block's file: the load
/// state, the disk bar, saves, reloads and the limits that apply.
fn log_status(old: &Status, new: &Status) {
	let path = new.path.as_str();
	if std::mem::discriminant(&old.load) != std::mem::discriminant(&new.load) {
		match &new.load {
			Load::Failed(failure) => tracing::warn!(
				path,
				kind = ?failure.kind,
				detail = %failure.detail,
				"the file cannot be shown"
			),
			load => tracing::debug!(path, ?load, "load state changed"),
		}
	}
	if old.bar != new.bar {
		tracing::debug!(path, bar = ?new.bar, "disk bar changed");
	}
	if old.saving != new.saving {
		tracing::debug!(path, saving = new.saving, "save state changed");
	}
	if let Some(failed) = &new.save_failed
		&& old.save_failed.as_ref() != Some(failed)
	{
		tracing::error!(
			path,
			error = %failed.message,
			missing_parent = failed.missing_parent,
			"save failed"
		);
	}
	if new.updated && !old.updated {
		tracing::debug!(path, "reloaded after a change on disk");
	}
	if new.fallback.is_some() && old.fallback != new.fallback {
		tracing::debug!(path, encoding = ?new.fallback, "decoded with a fallback encoding");
	}
	if new.large.is_some() && old.large != new.large {
		tracing::info!(path, reason = ?new.large, size = ?new.size, "large file limits engaged");
	}
}

/// `bytes` as people read sizes: `812 B`, `2.4 KB`, `18 MB`, `1.2 GB`
/// (decimal units, as Finder shows them).
pub fn human_size(bytes: u64) -> String {
	const UNITS: [&str; 4] =
		["file_size.kilobytes", "file_size.megabytes", "file_size.gigabytes", "file_size.terabytes"];
	if bytes < 1000 {
		return tr!("file_size.bytes", value = bytes);
	}
	#[expect(clippy::cast_precision_loss, reason = "a display value")]
	let mut value = bytes as f64 / 1000.0;
	let mut unit = 0;
	while value >= 1000.0 && unit < UNITS.len() - 1 {
		value /= 1000.0;
		unit += 1;
	}
	let precision = usize::from(value < 10.0);
	tr!(UNITS[unit], value = format!("{value:.precision$}"))
}

/// Replaces element `node`'s text (no text node while empty).
fn set_text(ui: &mut UiDocument, node: NodeId, text: &str) {
	ui.set_text(node, text);
}

/// Moves block `root` to its next git change (`back`: the previous one),
/// wrapping: the git chip and the host's palette commands.
pub fn step_change(ui: &mut UiDocument, root: NodeId, back: bool) {
	let moved = FileHandle::from_root(root)
		.with(ui, |ui, view, doc| doc.is_some_and(|doc| view.step_change(ui, doc, back)))
		.unwrap_or(false);
	if moved {
		ui.emit(root, EditorAction::SelectionChanged);
	}
}

/// The `⋯` button: the host shows [`FileView::more_entries`] under it, and
/// the button toggles it.
fn more_menu(ui: &mut UiDocument, root: NodeId, ev: &Event) {
	let rect = ui.rect(ev.current).raw();
	ui.emit(root, EditorAction::Menu {
		x:  rect.x,
		y:  rect.y + rect.h + 4.0,
		at: MenuContext::More { invoker: Some(ev.current) },
	});
}

/// A secondary press on the toolbar (⌃-click on Apple systems) asks the
/// host for a menu where it landed: a folder crumb's ([`MenuContext::Folder`])
/// or, anywhere else, the block's ([`MenuContext::Block`]). It listens in
/// the capture phase, ahead of the controls that keep their presses, and
/// takes the press so nothing under it also acts on it; the location field
/// keeps its own.
fn bar_press(ui: &mut UiDocument, root: NodeId, ev: &mut Event) {
	let secondary = ev.button == PointerButton::Secondary
		|| (Keymap::HOST.ctrl_click_is_secondary()
			&& ev.button == PointerButton::Primary
			&& ev.mods.secondary);
	if !secondary {
		return;
	}
	if ui.closest(ev.target, "input").is_some() {
		return;
	}
	let Some(folder) = FileHandle::from_root(root).view(ui).map(|view| {
		ui.closest(ev.target, ".ed-crumb")
			.and_then(|crumb| view.head.crumbs.iter().position(|&c| c == crumb))
	}) else {
		return;
	};
	ev.stop();
	ev.prevent();
	ui.deny_click();
	ui.emit(root, EditorAction::Menu {
		x:  ev.x,
		y:  ev.y,
		at: folder.map_or(MenuContext::Block, MenuContext::Folder),
	});
}

impl FileView {
	/// The `⋯` menu's rows for the file's kind and mode: the mode
	/// control's choices first (radio rows; the control may be folded),
	/// then the file's actions.
	pub fn more_entries(&self, ui: &UiDocument, doc: Option<&Document>) -> Vec<MenuEntry> {
		let mut rows = Vec::new();
		if let Some(spec) = self.head.chrome.filter(|c| !c.modes.is_empty()) {
			for &mode in spec.modes {
				rows.push(
					MenuEntry::new(mode_label(spec.kind, spec.named(mode)), FileAction::Show(mode))
						.radio(mode == spec.mode),
				);
			}
			rows.push(MenuEntry::separator());
		}
		if self.disk.shown.as_ref().is_some_and(|s| s.note) {
			rows.push(MenuEntry::new(tr!("file_actions.save_as"), FileAction::SaveAs));
			rows
				.push(MenuEntry::new(tr!("file_actions.copy_as_markdown"), FileAction::CopyAsMarkdown));
			return rows;
		}
		// A text model's source is a buffer like any text; binary markup (e.g.
		// gzipped man pages) has no text buffer.
		let text = (self.kind.is_text()
			&& self.mode != Mode::Hex
			&& !(self.kind == Kind::Markup && self.fed.binary))
			|| (self.kind == Kind::Model && self.mode == Mode::Text);
		if text {
			rows.push(MenuEntry::new(tr!("file_actions.save"), FileAction::Save));
			rows.push(MenuEntry::new(tr!("file_actions.save_as"), FileAction::SaveAs));
			// Only when there is something to revert: unsaved edits, or a
			// file that changed or went on disk.
			let diverged = self
				.disk
				.shown
				.as_ref()
				.is_some_and(|s| s.dirty || s.bar != Bar::None);
			rows.push(
				MenuEntry::new(tr!("file_actions.revert_to_saved"), FileAction::Revert)
					.enabled(diverged),
			);
			rows.push(MenuEntry::separator());
			let stored = doc.map(|d| d.meta.stored);
			rows.push(MenuEntry::submenu(
				tr!("file_actions.reopen_with_encoding"),
				encoding_entries(stored.map(|m| m.encoding)),
			));
			rows.push(MenuEntry::submenu(
				tr!("file_actions.line_endings"),
				line_ending_entries(stored.map(|m| m.eol)),
			));
			let wraps = self
				.code()
				.and_then(|h| h.view(ui))
				.is_some_and(CodeView::wraps);
			rows.push(
				MenuEntry::new(tr!("file_actions.wrap_lines"), FileAction::ToggleWrap).checked(wraps),
			);
		}
		if self.kind == Kind::Document && self.mode == Mode::Hex {
			rows.push(MenuEntry::new(
				tr!("file_actions.show_document"),
				FileAction::Show(Mode::Document),
			));
		}
		if self.kind == Kind::Pdf && self.mode == Mode::Hex {
			rows.push(MenuEntry::new("Show PDF", FileAction::Show(Mode::Pdf)));
		}
		if self.kind == Kind::Markup && self.mode == Mode::Hex {
			rows
				.push(MenuEntry::new(tr!("file_mode.show_rendered"), FileAction::Show(Mode::Rendered)));
		}
		if self.kind == Kind::Archive && self.mode == Mode::Hex {
			rows.push(MenuEntry::new(tr!("file_mode.show_archive"), FileAction::Show(Mode::Archive)));
		}
		if self.kind == Kind::Diagram && self.mode == Mode::Hex {
			rows.push(MenuEntry::new(tr!("file_mode.show_diagram"), FileAction::Show(Mode::Diagram)));
		}
		if self.kind == Kind::Slides && self.mode == Mode::Hex {
			rows.push(MenuEntry::new(tr!("file_mode.show_slides"), FileAction::Show(Mode::Slides)));
		}
		if self.kind == Kind::Font && self.mode == Mode::Hex {
			rows.push(MenuEntry::new(tr!("file_mode.show_font"), FileAction::Show(Mode::Font)));
		}
		if self.kind == Kind::Audio && self.mode == Mode::Hex {
			rows.push(MenuEntry::new("Show audio", FileAction::Show(Mode::Audio)));
		}
		if self.kind == Kind::Video && self.mode == Mode::Hex {
			rows.push(MenuEntry::new("Show video", FileAction::Show(Mode::Video)));
		}
		if self.mode == Mode::Hex {
			let back = match self.kind {
				Kind::Data | Kind::BinaryData => Some(Mode::Outline),
				Kind::Manifest | Kind::Tasks => Some(Mode::Form),
				Kind::Lockfile => Some(Mode::Packages),
				Kind::Rules => Some(Mode::Rules),
				_ => None,
			};
			if let Some(mode) = back {
				rows.push(MenuEntry::new(show_mode_label(self.kind, mode), FileAction::Show(mode)));
			}
		}
		rows.push(if self.mode == Mode::Hex {
			MenuEntry::new(tr!("file_actions.open_as_text_anyway"), FileAction::ViewAsText)
		} else {
			MenuEntry::new(tr!("file_actions.view_as_hex_menu"), FileAction::ViewAsHex)
		});
		rows.push(MenuEntry::separator());
		rows.push(MenuEntry::new(stencil_platform::reveal_label(), FileAction::Reveal));
		rows.push(MenuEntry::new(
			tr!("file_actions.open_in_default_app_menu"),
			FileAction::OpenOutside,
		));
		rows.push(MenuEntry::new(tr!("file_actions.copy_path"), FileAction::CopyPath));
		rows.push(MenuEntry::new(
			tr!("file_actions.copy_relative_path"),
			FileAction::CopyRelativePath,
		));
		if self.disk.shown.as_ref().is_some_and(|s| s.restored) {
			rows.push(MenuEntry::separator());
			rows.push(MenuEntry::new(
				tr!("file_actions.discard_restored_changes"),
				FileAction::Discard,
			));
		}
		rows
	}
}

/// The byte offset of 0-based `line`, `col` (characters) in `text`,
/// clamped to the text.
pub fn offset_at(text: &stencil_textbuf::Rope, line: u32, col: u32) -> usize {
	let line = (line as usize).min(text.len_lines().saturating_sub(1));
	let start = text.line_to_byte(line);
	let chars = text.line(line);
	start + xutf::unit_offset::<xutf::Utf8, xutf::Utf32>(chars.as_bytes(), col as usize)
}

/// The 0-based line and column (characters) of byte offset `at` in
/// `text` (clamped to the text).
pub fn line_col(text: &stencil_textbuf::Rope, at: usize) -> (u32, u32) {
	let at = text.floor_char(at.min(text.len()));
	let line = text.byte_to_line(at);
	let start = text.line_to_byte(line);
	let col = text.byte_to_char(at) - text.byte_to_char(start);
	(u32::try_from(line).unwrap_or(u32::MAX), u32::try_from(col).unwrap_or(u32::MAX))
}

/// Encodings a reopen offers, by `encoding_rs` label and catalog key.
pub(crate) const ENCODINGS: &[(&str, &str)] = &[
	("utf-8", "file_encoding.utf_8"),
	("utf-16le", "file_encoding.utf_16le"),
	("utf-16be", "file_encoding.utf_16be"),
	("windows-1252", "file_encoding.windows_1252"),
	("iso-8859-1", "file_encoding.iso_8859_1"),
	("iso-8859-15", "file_encoding.iso_8859_15"),
	("macintosh", "file_encoding.macintosh"),
	("windows-1250", "file_encoding.windows_1250"),
	("windows-1251", "file_encoding.windows_1251"),
	("koi8-r", "file_encoding.koi8_r"),
	("windows-1253", "file_encoding.windows_1253"),
	("windows-1254", "file_encoding.windows_1254"),
	("windows-1255", "file_encoding.windows_1255"),
	("windows-1256", "file_encoding.windows_1256"),
	("shift_jis", "file_encoding.shift_jis"),
	("euc-jp", "file_encoding.euc_jp"),
	("euc-kr", "file_encoding.euc_kr"),
	("gbk", "file_encoding.gbk"),
	("gb18030", "file_encoding.gb18030"),
	("big5", "file_encoding.big5"),
];

/// An encoding as the reopen menu names it, or its WHATWG name.
pub fn encoding_name(encoding: &'static stencil_textbuf::encoding::Encoding) -> Cow<'static, str> {
	let name = encoding.name();
	ENCODINGS
		.iter()
		.find(|(label, _)| label.eq_ignore_ascii_case(name))
		.map_or(Cow::Borrowed(name), |&(_, key)| tr!(key))
}

/// Converts every line break of block `root`'s text to `eol` as one
/// undoable edit, and makes `eol` what Enter inserts from now on
/// ([`FileAction::LineEndings`]).
pub fn convert_eol(ui: &mut UiDocument, root: NodeId, eol: stencil_textbuf::encoding::Eol) {
	use stencil_textbuf::{ChangeSet, EditKind, encoding::Eol};
	let _span = tracing::debug_span!("convert_eol", ?root, crlf = eol == Eol::CrLf).entered();
	let tx = FileHandle::from_root(root)
		.with(ui, |ui, _, doc| {
			let doc = doc?;
			let want = if eol == Eol::CrLf { "\r\n" } else { "\n" };
			let text = &doc.text;
			let mut changes = ChangeSet::builder(text.len());
			for line in 0..text.len_lines() {
				let end = text.line_range(line).end;
				let len = text.line_end_len(line);
				if len == 0 {
					continue;
				}
				let is = if len == 2 {
					"\r\n"
				} else if text.byte(end) == b'\r' {
					"\r"
				} else {
					"\n"
				};
				if is != want {
					changes.replace(end..end + len, want);
				}
			}
			let changes = changes.finish();
			doc.meta.stored.eol = eol;
			if changes.is_empty() {
				return None;
			}
			// One undo group; views map their carets through the document's log.
			let tx = stencil_textbuf::Transaction {
				changes,
				before: stencil_textbuf::Selections::default(),
				after: stencil_textbuf::Selections::default(),
				kind: EditKind::Other,
				at_ms: ui.now,
			};
			doc.apply(&tx);
			Some(tx)
		})
		.flatten();
	if let Some(tx) = tx {
		ui.emit(root, EditorAction::Edited(tx));
		ui.emit(root, EditorAction::SelectionSynced);
	}
}

/// The encoding chip: the host's reopen menu under it, which the chip
/// toggles.
fn encoding_menu(ui: &mut UiDocument, root: NodeId, ev: &Event) {
	let rect = ui.rect(ev.current).raw();
	ui.emit(root, EditorAction::Menu {
		x:  rect.x,
		y:  rect.y + rect.h + 4.0,
		at: MenuContext::Encoding { invoker: Some(ev.current) },
	});
}

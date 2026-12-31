//! The code view: plain text and code, painted.
//!
//! One painted element (`.ed-text`) draws the visible rows, the gutter,
//! carets and selections ([`paint`]); a small DOM layer holds the
//! scrollbar (kit's rail) and the find bar. The element itself is the view's
//! `EditContext` node: it takes focus, receives typing, IME composition,
//! the platform's editing commands and pastes as `BeforeInput`, and reports
//! its caret rectangle (candidate windows) and a window of its text
//! (assistive technology).
//!
//! **Model.** The app owns the [`Document`]; the view keeps its own
//! selections, scroll anchor and caches and follows the document through
//! its change log ([`Document::since`]): every change maps the carets and
//! the anchor, splices the display map and re-marks only the rows of the
//! lines it touched, so a keystroke re-places one row's glyphs.
//!
//! **Scrolling.** The anchor is (document line, row within it, pixels of
//! that row above the viewport); the total height is `rows × row height`
//! in `f64`. Nothing stores an absolute `f32` offset (18M px would lose
//! whole pixels), and content changing above the viewport never moves what
//! it shows: the anchor names a line, not an offset. Trackpad deltas scroll
//! by the pixel with the platform's momentum and rubber-band at the ends;
//! wheel notches scroll three rows. The scrollbar is kit's overview rail
//! ([`stencil_kit::rail`]): its thumb maps the viewport in `f64` px and its
//! marks are the git changes (the caret's lit) and the find matches, else
//! the selection's occurrences; a press on one goes there. Over the text it
//! fades in while scrolling; [`CodeView::set_railed`] stands it beside the
//! text as a column instead (a file's view).
//!
//! **Rows.** The frame holds the visible rows plus [`limits::OVERSCAN`] on
//! each side, each with a copy of its text (a window of it for long lines),
//! token spans and view marks. Scrolling reuses rows that stay visible and
//! fills the new ones from the rope into their own buffers: a steady scroll
//! frame allocates nothing.
//!
//! **Layouts.** [`Layout::Block`] is the file block's body (gutter, own
//! vertical scroll). [`Layout::Inline`] shows a range of the document's
//! lines at its content's height (code blocks inside rendered Markdown, a
//! review's diff hunks), highlighted with its own grammar or, showing a
//! whole document without one, with the document's. Line numbers are
//! opt-in there ([`CodeView::set_line_numbers`], counted from
//! [`CodeView::set_first_number`]); git changes show inline as in a block.
//! One longer than [`limits::OVERSCAN`] rows fills only the rows within
//! that of what its clip viewport shows
//! ([`stencil_ui::Document::visible_part`]), so a long one in a scrolling
//! page places what can show.
//!
//! **Carets.** The host's [`CursorStyle`] ([`CodeView::set_cursor`]) shapes
//! every caret (the editor's own 2 px bar by default; a translucent block
//! over the cell, or an underline) and blinks it on the terminal's period,
//! switching or fading, or holds it steady. The primary caret glides to
//! each new place and leaves `stencil_kit::caret`'s trails and pulses
//! behind it while the view has focus: a
//! [`caret::Motion`] fed its box in text px (x from column 0, y from a
//! visual row re-based near the caret, so scrolling moves nothing and
//! `f32` stays exact), drawn by the painter under the carets. A lone caret
//! boxes the bracket pair beside it, else the innermost pair around it
//! (strings and comments skipped, [`BRACKET_SCAN`] bytes each way), found
//! once per text version and caret.
//!
//! **Wheel scrolling.** Discrete wheels glide through the shared
//! [`WheelScroll`] spring when [`stencil_ui::HostPrefs::smooth_scroll`] is
//! on. Vertical notches still travel three rows;
//! horizontal travel keeps its pixel distance. Precise trackpad deltas are
//! direct. Caret reveals, restored anchors and scrollbar drags cancel glides.
//!
//! **Jumps.** A change stepped to or a rail mark pressed glides there on
//! the document's smooth-scroll curve ([`ScrollGlide`]), following its place
//! as rows on the way are measured; the user's scrolling takes over.
//!
//! **Folding.** A block view folds code (`fold.rs`): the display map keeps
//! the folds and hides their lines, the gutter's fold lane shows chevrons,
//! a folded line ends in a `⋯` chip (a block's then shows its closer line,
//! `fn x() {⋯}`), and carets never rest inside a fold.
//!
//! **Occurrences.** A lone selection on one line tints the other places
//! its text appears (`occur.rs`; whole words when it is a whole word) while
//! find marks nothing; once it rests, the scrollbar ticks every one.
//!
//! **Kill buffer.** What ⌃K deletes goes to one buffer every code view on
//! the UI thread shares, apart from the clipboard (`kill.rs`); ⌃Y inserts
//! it.
//!
//! **Motion and `PiP`.** While an ancestor has `.pip-moving` the view defers
//! wrap re-measurement and pauses highlighting (results queue); under
//! `.pip-glance` it hides the gutter. A wrap width change applies only once
//! the box size has held for [`SETTLE_MS`], so size morphs never reflow per
//! frame.

mod i18n;

mod atom;
pub mod blame;
mod carets;
pub mod cells;
mod changes;
pub mod cursor;
mod diag;
mod display;
pub mod document;
pub mod edit;
mod expand;
pub mod find;
mod fold;
mod follow;
pub mod ghost;
pub mod git;
mod highlight;
mod host;
mod inlay;
pub mod inline_ai;
mod input;
pub mod keys;
mod kill;
mod kind;
pub mod limits;
mod marks;
pub mod minimap;
mod occur;
pub mod paint;
mod quote;
mod rows;
mod scroll;
mod scrollbar;
pub mod select;
mod selection;
mod semantic;
mod settings;
pub mod snippet;
pub mod sticky;
pub mod swatch;
mod tags;
#[cfg(test)]
mod tests;
mod tick;
mod touch;
pub mod vim;
pub mod work;
pub mod wrap;

use std::{cell::RefCell, ops::Range, rc::Rc};

use smallvec::SmallVec;
pub use stencil_ast::{Runnable, RunnableKind};
use stencil_highlight::{Grammar, Lines, Tracker};
use stencil_kit::{
	caret::{self, CursorStyle},
	rail,
};
use stencil_math::Vec2;
use stencil_textbuf::{
	ChangeSet, EditKind, Rope, Selection, Selections, Transaction,
	encoding::{Eol, Indent},
};
use stencil_thread::Wake;
use stencil_ui::{
	Atom as ClassAtom, EditCommand, EditContext, Modifiers, NodeId, PointerButton, ScrollGlide,
	Sheet, TimerId, WheelScroll, css::Value, gfx, sheet, ui,
};
pub use stencil_vim::{ExCommand as VimExCommand, VimMode, VimStatus, vimrc::Vimrc};

pub use self::{
	atom::{Atom, AtomKind},
	blame::BlameEntry,
	diag::{Diagnostic, Severity},
	display::{DisplayMap, Slot},
	document::{Document, FileMeta},
	find::{FindAction, FindBar},
	ghost::{Advance as GhostAdvance, GhostText},
	host::{
		AtomHover, CodeAction, CodeData, CodeHandle, CodePolicy, CodeSource, DocMut, Feel, LineRange,
		MenuContext, OpenTarget, Undoable, chord_keys,
	},
	inlay::{CodeHover, InlayHint, InlayKind, InlayTooltip},
	inline_ai::{AiHunk, HunkState, InlineAiRequest, InlineAiSession, InlineAiStatus},
	kind::{Kind, Mode},
	paint::{COPIED_MS, FLASH_MS, Metrics},
	settings::{LineNumberMode, WhitespaceMode},
	snippet::{DateVars, SnippetDef, SnippetEnv, SnippetSession},
	wrap::{WrapIndent, WrapMode},
};

/// Runs text-system editing command `cmd` in code view `code`.
pub fn command(doc: &mut stencil_ui::Document, code: CodeHandle, cmd: EditCommand) {
	code.command(doc, cmd);
}

/// Runs editor chord `c` in code view `code`, as its keys would.
pub fn run_chord(doc: &mut stencil_ui::Document, code: CodeHandle, c: crate::keys::Chord) {
	code.run_chord(doc, c);
}
use self::{
	paint::{Frame, Row},
	work::{Budget, Handle, Task},
	wrap::RowStart,
};

/// The code view's stylesheet (`editor.css`: the view, its scrollbar, the
/// find bar, hunk and peek bars); hosts add it after kit's, a file editor
/// within its own sheets.
pub const SHEET: Sheet = sheet!("../styles/editor.css", rail);

/// Smallest and largest font sizes (px).
pub const FONT_RANGE: (u16, u16) = (8, 32);
/// How long a new box size must hold before lines re-wrap (ms).
pub const SETTLE_MS: f64 = 120.0;
/// How long the scrollbar stays after the last scroll (ms).
const BAR_HOLD_MS: f64 = 900.0;
/// Most find matches or occurrences a view's rail marks, sampled evenly
/// (more than a track has pixels).
pub const TICKS: usize = 2_048;
/// How long after the last scroll the accessibility text window refreshes
/// (ms).
const A11Y_MS: f64 = 150.0;
/// Quiet time after the last selection change before it becomes the
/// primary selection (ms): longer than key repeat, so held ⇧-arrows and
/// drags copy once, when they stop.
const PRIMARY_MS: f64 = 100.0;
/// Rows a wheel notch scrolls.
const NOTCH_ROWS: f64 = 3.0;
/// Pixels of wheel travel one notch reports.
const NOTCH_PX: f64 = 40.0;
/// Rows of context kept above and below the caret when revealing it.
const MARGIN_ROWS: f64 = 2.0;
/// Columns of context kept left and right of the caret when revealing it.
const MARGIN_COLS: f32 = 4.0;
/// How long (ms) a press inside the selection rests before a drag moves its
/// text: quicker drags select from the press, as outside it.
const HOLD_MS: f64 = 300.0;
/// Bytes the bracket matcher scans at most (each way, looking for a pair
/// around the caret).
const BRACKET_SCAN: usize = 20_000;

/// Where a code view lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
	/// A file block's body: gutter, own vertical scroll.
	Block,
	/// Inside other content (a Markdown code block, a diff hunk): as tall
	/// as its rows, no vertical scroll, no gutter unless asked for.
	Inline,
}

/// The scroll anchor: what sits at the viewport's top.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Anchor {
	/// Document line.
	pub line: usize,
	/// Visual row within the line (wrap).
	pub sub:  u32,
	/// Pixels of that row above the viewport's top.
	pub px:   f32,
}

/// What the status bar shows about a code view ([`CodeView::facts`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
	/// 1-based line of the primary caret.
	pub line:       usize,
	/// 1-based display column of the primary caret.
	pub col:        u32,
	/// Number of selections (carets).
	pub selections: usize,
	/// Characters selected in all selections.
	pub selected:   usize,
	/// Line endings.
	pub eol:        Eol,
	/// The encoding's name.
	pub encoding:   &'static str,
	/// Indentation.
	pub indent:     Indent,
	/// The grammar highlighting the text (`None`: plain text).
	pub language:   Option<String>,
	/// Active Vim status (mode badge, pending keys, macro recording), when Vim
	/// mode is on.
	pub vim:        Option<VimStatus>,
}

/// How an inline view's caret leaves it ([`CodeAction::Exit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
	/// ↑ on its first row.
	Up,
	/// ↓ on its last row.
	Down,
	/// ⌘⏎.
	Leave,
	/// Esc with nothing to collapse.
	Escape,
}

/// Where a code view's highlighting comes from
/// ([`CodeView::highlight_source`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HighlightSource {
	/// The document's highlighter.
	Document,
	/// The view's own, over its range.
	Own,
	/// None: the lines stay plain.
	None,
}

/// A mouse selection in progress.
#[derive(Clone, Debug)]
struct Drag {
	/// What it selects by.
	mode:   DragMode,
	/// The span the drag extends from: the word or line at the press (or
	/// the one a ⇧-click extends), a caret for characters.
	origin: Selection,
	/// The pointer (viewport px).
	at:     Vec2,
	/// The auto-scroll timer while held past an edge.
	timer:  Option<TimerId>,
	/// Where the press was (viewport px).
	from:   Vec2,
	/// The pointer went farther than the slop from `from` (a drag, not a
	/// click).
	far:    bool,
	/// The press's modifiers.
	mods:   Modifiers,
	/// The pressed button (a middle click pastes the primary selection).
	button: PointerButton,
}

/// What a drag selects by.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DragMode {
	/// Characters, words, lines or everything (by the click count).
	Pick(select::Unit),
	/// A column box from (visual row, display column) (⌥-drag, ⇧⌥-drag
	/// from the selection, the middle button).
	Box(u64, f64),
	/// A press inside the primary selection at this time (ms), not yet past
	/// the slop: a release places a caret; a drag after [`HOLD_MS`] moves
	/// the text, a quicker one selects from the press instead.
	Hold(f64),
	/// The primary selection's text being dragged: where it drops (`None`:
	/// off the text).
	Move(Option<usize>),
}

/// Background wrap measurement: row counts for unmeasured lines.
struct Measure {
	/// The text.
	text:   Rope,
	/// Lines to measure, in order.
	lines:  Range<usize>,
	/// The next line.
	next:   usize,
	/// Wrap width (cells).
	width:  u32,
	/// Tab width.
	tab:    u32,
	/// Where continuation rows start on the grid.
	indent: WrapIndent,
	/// Where rows may break.
	mode:   WrapMode,
}

impl Task for Measure {
	type Out = (usize, SmallVec<[u32; 64]>);

	fn run(&mut self, budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		let mut batch: SmallVec<[u32; 64]> = SmallVec::new();
		while self.next < self.lines.end {
			// Long lines too: their row starts come from `LongRows` once shown,
			// but their counts make the height wherever they are.
			let line = self.text.line(self.next);
			let n = wrap::rows(&line, self.width, self.tab, self.indent, self.mode, |_| {});
			batch.push(n);
			self.next += 1;
			if batch.len() == 64 {
				out.push((self.next - 64, std::mem::take(&mut batch)));
				if budget.over() {
					return false;
				}
			}
		}
		if !batch.is_empty() {
			out.push((self.next - batch.len(), batch));
		}
		true
	}
}

/// Background row starts of one long wrapped line.
struct LongRows {
	/// The line's text.
	text:   Rope,
	/// The line.
	line:   usize,
	/// Wrap width (cells).
	width:  u32,
	/// Tab width.
	tab:    u32,
	/// Where continuation rows start on the grid.
	indent: WrapIndent,
	/// Where rows may break.
	mode:   WrapMode,
}

impl Task for LongRows {
	type Out = (usize, Vec<RowStart>);

	fn run(&mut self, _budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		let s = self.text.line(self.line);
		let _span = tracing::trace_span!("wrap_long_line", bytes = s.len()).entered();
		let mut starts = Vec::new();
		wrap::rows(&s, self.width, self.tab, self.indent, self.mode, |r| starts.push(r));
		out.push((self.line, starts));
		true
	}
}

/// A [`LongRows`] task in flight.
struct LongRowsRun {
	/// The line.
	line:    usize,
	/// The document version measured.
	version: u64,
	/// Its results.
	handle:  Handle<(usize, Vec<RowStart>)>,
}

/// Line text of a document sub-range, for an inline view's own highlighter.
struct RangeLines {
	/// The text.
	text:  Rope,
	/// The lines shown.
	lines: Range<usize>,
}

impl Lines for RangeLines {
	fn len(&self) -> usize {
		self.lines.len()
	}

	fn line(&self, i: usize, out: &mut String) {
		out.clear();
		out.extend(
			self
				.text
				.chunks_in(self.text.line_range(self.lines.start + i)),
		);
	}
}

/// The bracket pair a lone caret shows, kept until the text, the caret or
/// the highlighting of the lines its scan read changes.
struct PairCache {
	/// The document version it was found in.
	version: u64,
	/// The caret.
	at:      usize,
	/// The lines the scan could read (their strings and comments decide).
	lines:   Range<usize>,
	/// The pair's opener and closer bytes.
	pair:    Option<(usize, usize)>,
}

/// One mounted code view (see the module docs).
pub struct CodeView {
	/// Where it lives.
	layout:     Layout,
	/// Its elements.
	nodes:      ViewNodes,
	/// The selections.
	sels:       Selections,
	/// The painted rows and the buffers a layout rebuilds them from.
	rows:       Rows,
	/// How document lines become visual rows: the display map, the box, wrap
	/// and the gutter.
	text:       TextLayout,
	/// The font and the cell measured in it.
	font:       Font,
	/// Where the view is scrolled and the motions moving it.
	scroll:     Scroll,
	/// Pointer, finger and IME input in progress.
	input:      Input,
	/// How the carets show: focus, blink, style, glide.
	carets:     Carets,
	/// Find, occurrences and the selection runs that grow from the text.
	search:     Search,
	/// The scrollbar's marks and fade.
	rail:       Rail,
	/// The git changes and the elements showing them.
	git:        GitView,
	/// Per-line git blame state, inline/gutter toggles, and hover card.
	blame:      blame::BlameState,
	/// Painted code minimap state.
	minimap:    Rc<RefCell<minimap::MinimapFrame>>,
	/// Whether the minimap is enabled.
	minimap_on: bool,
	/// The host's diagnostics and their note.
	diags:      diag::Diagnostics,
	/// The host's inline inlay hints.
	inlays:     inlay::InlayHints,
	/// The host's semantic tokens, laid over the grammar's highlighting.
	semantic:   semantic::SemanticTokens,
	/// The host's atoms and their occurrences.
	atoms:      atom::Atoms,
	/// Active ghost-text edit prediction at the primary caret.
	ghost:      ghost::GhostState,
	/// Active inline AI edit session and floating diff bar.
	inline_ai:  Option<inline_ai::InlineAiSession>,
	/// Highlighting of an inline view and the caches read off highlighting.
	highlight:  Highlight,
	/// Background and deferred work.
	work:       Work,
	/// Vim modal editing controller.
	vim:        vim::VimController,
	/// Active TextMate/LSP snippet tabstop session, if any.
	snippet:    Option<snippet::SnippetSession>,
}

/// A code view's elements, fixed at mount.
struct ViewNodes {
	/// The root (the `EditContext` node).
	root:    NodeId,
	/// The painted text element.
	text:    NodeId,
	/// The scrollbar: kit's rail.
	bar:     NodeId,
	/// The painted code minimap.
	minimap: NodeId,
}

/// The frame the painter draws and what a layout reuses to rebuild it:
/// a steady scroll allocates nothing.
struct Rows {
	/// What the painter draws.
	frame:   Rc<RefCell<Frame>>,
	/// Rows out of the frame, kept for reuse.
	pool:    Vec<Row>,
	/// Rows being reassembled (reused between layouts).
	spare:   Vec<Row>,
	/// Old-row index per new row during a layout.
	sources: Vec<u32>,
	/// Which old rows a layout reused.
	used:    Vec<bool>,
	/// Visual rows the frame holds (an inline view's fill around the
	/// window's viewport).
	filled:  Range<u64>,
	/// The inline height last set (px).
	height:  f32,
	/// The document version shown.
	seen:    Option<u64>,
	/// The rows need rebuilding from the document.
	stale:   bool,
}

/// How document lines become visual rows in the view's box: the display
/// map (wraps, folds, phantom rows), the box it wraps for, and the gutter.
struct TextLayout {
	/// The display map.
	map:           DisplayMap,
	/// The box size lines are laid out for.
	size:          gfx::Vec2,
	/// A new box size and when it was first seen (wrap waits for it to
	/// hold).
	pending:       Option<(gfx::Vec2, f64)>,
	/// Where soft wrap breaks lines ([`WrapMode::Never`]: off).
	wrap:          WrapMode,
	/// How line numbers render in the gutter.
	line_numbers:  LineNumberMode,
	/// Sticky Scroll scope headers are pinned at the top of the viewport.
	sticky_scroll: bool,
	/// The line number of the first line shown (`None`: document line `n`
	/// shows `n + 1`).
	first_number:  Option<usize>,
	/// Which whitespace characters render visibly (`·` / `→`).
	whitespace:    WhitespaceMode,
	/// Vertical column rulers / wrap guides (display columns).
	rulers:        SmallVec<[u32; 4]>,
	/// Programming font ligatures enabled (`->`, `=>`, `!=`, …).
	ligatures:     bool,
	/// The block is a `PiP` glance (no gutter).
	glance:        bool,
}

/// The font the view paints in and the cell measured from it: changing
/// any of these re-measures the cell.
struct Font {
	/// The cell at the current font.
	metrics:     Option<Metrics>,
	/// The computed `font-family` the cell was measured in.
	face:        Option<Value>,
	/// Font size (CSS px).
	size:        u16,
	/// The view's effective CSS `zoom` when last measured: the font paints
	/// at `size` times it, and a length written into its style is divided
	/// by it (the metrics, the box and scroll offsets are window px).
	zoom:        f32,
	/// Row height as a multiple of the font size.
	line_height: f32,
	/// Pinch scale gathered toward the next font size step.
	pinch:       f64,
	/// The row a pinch was anchored at (line, row within it, y in the
	/// view) until the new size is measured.
	zoom_anchor: Option<(usize, u32, f32)>,
}

/// Where the view is scrolled and the motions moving it: rubber band,
/// wheel glides and jumps.
struct Scroll {
	/// The scroll anchor.
	anchor:         Anchor,
	/// Horizontal scroll (px).
	x:              f64,
	/// Rubber-band overscroll (`over` px).
	band:           stencil_kit::scroll::Band,
	/// The spring-back timer.
	settle:         Option<TimerId>,
	/// Wheel travel not yet scrolled (px, for notches).
	wheel:          f64,
	/// Discrete wheel travel still gliding on each axis.
	wheel_x:        WheelScroll,
	wheel_y:        WheelScroll,
	/// Absolute vertical target, retained across the anchor's f32 subpixel
	/// rounding.
	wheel_target_y: f64,
	/// A jump gliding to its place ([`CodeView::glide_from`]).
	glide:          ScrollGlide,
	/// The byte the glide centers.
	glide_at:       usize,
	/// A caret reveal asked before the first layout (a goto with the open):
	/// the primary caret is revealed once the view has its box (true:
	/// centered).
	reveal_due:     Option<bool>,
	/// A [`CodeView::place`] asked before the cell was measured (a restored
	/// position): byte and viewport y, placed at the first layout.
	place_due:      Option<(usize, f32)>,
}

/// Pointer interactions offered by the language server attached to a code view.
#[derive(Clone, Copy, Default)]
pub struct LanguagePointer {
	/// Mark identifiers as navigable while the platform link modifier is down.
	pub definition:      bool,
	/// Mark identifiers as navigable to their type while Shift is also down.
	pub type_definition: bool,
	/// Request documentation after the pointer rests over source text.
	pub hover:           bool,
}

/// Pointer, finger and IME input in progress, and the touch chrome a
/// finger brings.
struct Input {
	/// A mouse selection in progress.
	drag:           Option<Drag>,
	/// How the last pointer selection picked (word, line, all), the span it
	/// started from and the selections it left: ⇧-click extends by it while
	/// they stand.
	pick:           Option<(select::Unit, Selection, Selections)>,
	/// The link or path under the pointer with ⌘ (PC: Ctrl) held: its text
	/// (underlined, the pointing hand).
	link:           Option<Range<usize>>,
	/// The pointer over the view (viewport px), for modifier changes while
	/// it rests.
	pointer:        Option<Vec2>,
	/// The pointer is over the gutter (foldable lines show chevrons).
	gutter_hover:   bool,
	/// IME composition at the primary caret: text and selected range.
	preedit:        Option<(String, Option<(usize, usize)>)>,
	/// A finger drives it (a phone): taps and long presses stand in for
	/// hover and force click ([`CodeView::set_touch`]).
	touch:          bool,
	/// The finger on the text, while one is down: its pan scrolls the view.
	pan:            Option<stencil_kit::scroll::Pan>,
	/// A finger's flick coasting on, stepped every frame.
	flick:          Option<stencil_kit::scroll::Flick>,
	/// The finger down caught a flick: its tap does nothing, as iOS does.
	caught:         bool,
	/// The text had the keyboard when the find bar opened (a finger's Done
	/// gives it back only then).
	find_from_text: bool,
	/// A finger's hunk bar, in flow under its hunk's first line.
	hunk_bar:       Option<touch::HunkBar>,
	/// A finger's key strip over the keyboard (`.ed-keys`).
	strip:          Option<NodeId>,
	language:       LanguagePointer,
}

/// How the carets show and type: focus, blink, the host's style, the
/// primary caret's glide and the IME rectangle.
struct Carets {
	/// Focused in a focused window.
	focused:     bool,
	/// The window has key focus.
	window:      bool,
	/// When the blink phase started (ms).
	epoch:       f64,
	/// The host's caret style ([`CodeView::set_cursor`]).
	cursor:      CursorStyle,
	/// Where the primary caret shows mid-glide and the boxes its effects
	/// run between, in text px from visual row `travel_row`'s top (x from
	/// column 0, before horizontal scroll).
	travel:      caret::Motion,
	/// The visual row `travel`'s y counts from: re-based near the caret, so
	/// its boxes stay exact in `f32` however far down the text it is.
	travel_row:  u64,
	/// The primary caret's head when `travel` was last fed: its box changing
	/// under the same head is a re-measure (font, wrap, line height), which
	/// jumps.
	travel_head: Option<usize>,
	/// The IME caret rectangle last reported.
	rect:        Option<gfx::Rect>,
	/// Typing replaces the grapheme after each caret (overwrite mode).
	overwrite:   bool,
}

/// Find, the selection's occurrences, and the selection runs that grow
/// from the text (⌘D, expand selection).
struct Search {
	/// The find bar.
	find:      FindBar,
	/// The selection's other occurrences.
	occur:     occur::Occur,
	/// The selections the last ⌘D / ⌥⌘D left, and whether its run started
	/// by expanding a caret to a word (whole-word matching).
	word_find: Option<(Selections, bool)>,
	/// What expand selection replaced, for shrink.
	expansion: expand::History,
}

/// The scrollbar (kit's rail): where its marks go, what they were made
/// from, and when it fades.
struct Rail {
	/// Where each of the rail's marks goes, in its order.
	jumps:         Vec<Jump>,
	/// What the rail's marks were made from (`None`: stale).
	marks_key:     Option<MarksKey>,
	/// The change marks' tooltips (`Change 2 of 5`), kept while the number
	/// of hunks holds.
	change_labels: Vec<Rc<str>>,
	/// When the scrollbar fades.
	until:         f64,
}

/// The git changes against the host's bases and how the view shows them:
/// inline or in the gutter, expanded hunks, the hover bar and the peek.
struct GitView {
	/// The git changes against the host's bases.
	changes:  git::Changes,
	/// Show the git changes inline (tints, word marks, deleted lines as
	/// phantom rows); off: the gutter lane alone.
	inline:   bool,
	/// Base lines show for every hunk by default, not only deletions'
	/// ([`CodeView::set_old_lines_open`]).
	old_open: bool,
	/// Hunks whose base lines show against the default (a deletion's show,
	/// a modification's don't), by their first base line.
	flipped:  Vec<usize>,
	/// The open hunk peek: its hunk and element.
	peek:     Option<(git::Hunk, NodeId)>,
	/// The hover bar of the hunk under the pointer: the hunk's (first text
	/// line, first base line) and the element.
	hover:    Option<((usize, usize), NodeId)>,
}

/// An inline view's own highlighting, and the caches read off the
/// highlighting shown (string and comment lookups, the bracket pair).
struct Highlight {
	/// An inline view's own highlighter.
	tracker: Option<Tracker>,
	/// An inline view's grammar.
	grammar: Option<Grammar>,
	/// The bracket pair the lone caret last showed (`marks` reruns on
	/// every scroll and blink).
	pair:    RefCell<Option<PairCache>>,
	/// The line [`CodeView::quoted`] last answered for.
	quotes:  quote::Quotes,
}

/// Background and deferred work: the wake handle, wrap measurement on
/// workers, the `PiP` pause and the debounced accessibility and
/// primary-selection updates.
struct Work {
	/// Wake for background work.
	waker:        Wake,
	waker_set:    bool,
	/// Background measurement.
	measuring:    Option<Handle<(usize, SmallVec<[u32; 64]>)>>,
	/// The version measured for.
	measured_at:  u64,
	/// Background long-line rows.
	long_rows:    Vec<LongRowsRun>,
	/// A `PiP` morph is running (deferred work).
	moving:       bool,
	/// When the accessibility window is due (0: not due).
	a11y_due:     f64,
	/// The selections last seen by the primary selection's settle timer.
	primary_seen: Selections,
	/// When the selections become the primary selection (0: not due).
	primary_due:  f64,
}

/// Where a mark on the view's rail goes ([`CodeView::jump`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Jump {
	/// Git hunk `i`: the caret goes to it.
	Change(usize),
	/// The find match starting at this byte: centered.
	Found(usize),
	/// The selection's occurrence starting at this byte: centered.
	Occurrence(usize),
	/// Diagnostic `i`: the caret goes to it.
	Diagnostic(usize),
}

/// What the rail's marks depend on besides the find and occurrence counts
/// (whose arrival re-marks it, [`CodeView::sync_marks`]): when it differs,
/// a layout re-marks the rail; a scroll frame does not.
#[derive(Clone, Copy, PartialEq, Eq)]
struct MarksKey {
	/// The document version (edits move the hunks and the matches).
	version: u64,
	/// Visual rows (wrapping, folds and phantom rows move every mark).
	rows:    u64,
	/// The row height's bits (marks are in px).
	row_h:   u64,
	/// The hunk at the primary caret's line (lit).
	change:  Option<usize>,
	/// The current find match's start (lit).
	current: Option<usize>,
	/// Diagnostic count (triggers rail re-marking when diagnostics
	/// arrive/clear).
	diags:   usize,
}

impl CodeView {
	/// Mounts a code view into `parent`, which it fills ([`Layout::Block`]) or
	/// flows in ([`Layout::Inline`]). Prefer [`CodeHandle::mount`], which
	/// stores the view and its [`CodeSource`] on the root node so input and
	/// actions work.
	pub fn mount(doc: &mut stencil_ui::Document, parent: NodeId, layout: Layout) -> Self {
		let (mut text, mut minimap, mut bar, mut find_host) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let root = ui!(retain doc, parent =>
			<div class="ed-code" class:inline={layout == Layout::Inline} role="textbox" aria-multiline="true" spellcheck="false">
				<div ref={&mut text} class="ed-text" aria-hidden="true"/>
				<div ref={&mut minimap} class="ed-minimap" aria-hidden="true"/>
				<div ref={&mut bar} class="kit-bar ed-sbar" aria-hidden="true"/>
				<div ref={&mut find_host} class="ed-findhost"/>
			</div>
		);
		doc.set_attr(
			root,
			"aria-label",
			if layout == Layout::Inline {
				stencil_i18n::tr!("editor.code_block")
			} else {
				stencil_i18n::tr!("editor.editor")
			},
		);
		doc.set_edit_context(root, Some(EditContext { multiline: true, read_only: false }));
		input::wire(doc, root, text, bar, minimap);
		let mut initial_frame = Frame::default();
		if layout == Layout::Block {
			initial_frame
				.sticky
				.resize_with(sticky::MAX_STICKY_LINES, sticky::StickyRow::sized);
		}
		let frame = Rc::new(RefCell::new(initial_frame));
		doc.set_painted(text, paint::TextPainted(Rc::clone(&frame)));
		let minimap_frame = Rc::new(RefCell::new(minimap::MinimapFrame::default()));
		doc.set_painted(minimap, minimap::MinimapPainted(Rc::clone(&minimap_frame)));
		rail::install(doc, bar, None);
		let find = FindBar::mount(doc, find_host, find::FindSkin::EDITOR, true);
		doc.receive_action::<FindAction>(root, find::on_action);
		// Follow the committed text box, including an inline view's available
		// width.
		doc.observe_size(text, move |doc, text, _| box_changed(doc, root, text));
		Self {
			layout,
			nodes: ViewNodes { root, text, bar, minimap },
			sels: Selections::caret(0),
			rows: Rows {
				frame,
				pool: Vec::new(),
				spare: Vec::new(),
				sources: Vec::new(),
				used: Vec::new(),
				filled: 0..0,
				height: -1.0,
				seen: None,
				stale: true,
			},
			text: TextLayout {
				map:           DisplayMap::new(0..1, 4),
				size:          gfx::Vec2::ZERO,
				pending:       None,
				wrap:          WrapMode::Never,
				line_numbers:  if layout == Layout::Block {
					LineNumberMode::Absolute
				} else {
					LineNumberMode::Off
				},
				sticky_scroll: layout == Layout::Block,
				first_number:  None,
				whitespace:    WhitespaceMode::Selection,
				rulers:        SmallVec::new(),
				ligatures:     true,
				glance:        false,
			},
			font: Font {
				metrics:     None,
				face:        None,
				size:        12,
				zoom:        1.0,
				line_height: 1.5,
				pinch:       1.0,
				zoom_anchor: None,
			},
			scroll: Scroll {
				anchor:         Anchor::default(),
				x:              0.0,
				band:           stencil_kit::scroll::Band::default(),
				settle:         None,
				wheel:          0.0,
				wheel_x:        WheelScroll::default(),
				wheel_y:        WheelScroll::default(),
				wheel_target_y: 0.0,
				glide:          ScrollGlide::default(),
				glide_at:       0,
				reveal_due:     None,
				place_due:      None,
			},
			input: Input {
				drag:           None,
				pick:           None,
				link:           None,
				pointer:        None,
				gutter_hover:   false,
				preedit:        None,
				touch:          false,
				pan:            None,
				flick:          None,
				caught:         false,
				find_from_text: false,
				hunk_bar:       None,
				strip:          None,
				language:       LanguagePointer::default(),
			},
			carets: Carets {
				focused:     false,
				window:      true,
				epoch:       0.0,
				cursor:      CursorStyle::PLAIN,
				travel:      caret::Motion::default(),
				travel_row:  0,
				travel_head: None,
				rect:        None,
				overwrite:   false,
			},
			search: Search {
				find,
				occur: occur::Occur::default(),
				word_find: None,
				expansion: expand::History::default(),
			},
			rail: Rail {
				jumps:         Vec::new(),
				marks_key:     None,
				change_labels: Vec::new(),
				until:         0.0,
			},
			git: GitView {
				changes:  git::Changes::default(),
				inline:   true,
				old_open: false,
				flipped:  Vec::new(),
				peek:     None,
				hover:    None,
			},
			blame: blame::BlameState::default(),
			minimap: minimap_frame,
			minimap_on: false,
			diags: diag::Diagnostics::default(),
			inlays: inlay::InlayHints::default(),
			semantic: semantic::SemanticTokens::default(),
			atoms: atom::Atoms::default(),
			ghost: ghost::GhostState::default(),
			inline_ai: None,
			highlight: Highlight {
				tracker: None,
				grammar: None,
				pair:    RefCell::new(None),
				quotes:  quote::Quotes::default(),
			},
			work: Work {
				waker:        Wake::Noop,
				waker_set:    false,
				measuring:    None,
				measured_at:  0,
				long_rows:    Vec::new(),
				moving:       false,
				a11y_due:     0.0,
				primary_seen: Selections::caret(0),
				primary_due:  0.0,
			},
			vim: vim::VimController::default(),
			snippet: None,
		}
	}
}

/// Whether `node` or an ancestor has class `class` (a class walk: no
/// selector parsing, so frame ticks allocate nothing).
pub fn within(doc: &stencil_ui::Document, node: NodeId, class: &str) -> bool {
	// Interned once for the walk, not once per ancestor.
	let class = ClassAtom::new(class);
	doc.inclusive_ancestors(node)
		.any(|n| doc.node(n).has_class(class))
}

/// The text box of the code view mounted at `root` whose text element
/// is `text` changed in the layout just made (its size observer): the view
/// follows it before the frame draws ([`CodeView::follow_box`]). A view whose
/// source is disconnected follows at its next tick, which a frame is asked
/// for.
fn box_changed(doc: &mut stencil_ui::Document, root: NodeId, text: NodeId) {
	let mut matched = false;
	let ran = host::lend(doc, root, |doc, view, data| {
		if view.nodes.text == text {
			matched = true;
			view.follow_box(doc, data);
		}
	});
	if !ran || !matched {
		let now = doc.now;
		doc.wake_at(now);
	}
}

/// The text Enter inserts for `eol` (the file's dominant ending, never
/// mixed; LF if it were).
pub const fn eol_str(eol: Eol) -> &'static str {
	match eol {
		Eol::CrLf => "\r\n",
		Eol::Cr => "\r",
		Eol::Lf | Eol::Mixed => "\n",
	}
}

/// The comment tokens of `grammar` (line, block).
fn comments(grammar: &Grammar) -> (Option<&'static str>, Option<(&'static str, &'static str)>) {
	let c = stencil_highlight::comments(grammar);
	(c.line, c.block)
}

/// The display name of `grammar`'s language.
#[cfg_attr(
	wasm,
	expect(clippy::missing_const_for_fn, reason = "wasm32 has no grammars to look up")
)]
fn language_name(grammar: &Grammar) -> Option<String> {
	#[cfg(native)]
	{
		let lang = match grammar {
			Grammar::Path(p) => stencil_highlight::language(p),
			Grammar::Name(n) => stencil_highlight::lookup(n),
		};
		lang.map(|l| l.name().to_owned())
	}
	#[cfg(wasm)]
	{
		let _ = grammar;
		None
	}
}

/// Applies `changes` to the document of the code view at `root` as one undo
/// group (e.g. hunk revert, formatting): the view's selections map through it,
/// the view follows, and [`CodeAction::Edited`] /
/// [`CodeAction::SelectionSynced`] emit from `root`.
pub fn apply_changes(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	changes: ChangeSet,
	kind: EditKind,
) {
	host::run(doc, root, |ui, view, data, out| {
		let now = ui.now;
		let before = view.sels.clone();
		let after = before.mapped(&changes);
		let tx = Transaction { changes, before, after, kind, at_ms: now };
		view.apply(ui, data, &tx);
		out.push(CodeAction::Edited(tx));
		out.push(CodeAction::SelectionSynced);
	});
}

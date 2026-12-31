//! Shared runtime state and DOM handles for Tern's Disassembler block
//! (`view/disasm`).
//!
//! Every view submodule (`navband`, `sidebar`, `linear`, `graph`, `pseudo`,
//! `hex`, `inspector`, `drawer`, `modals`, `keys`, `menus`) operates on
//! [`DisasmView`] and [`DisasmManager`] defined here, enabling clean parallel
//! development and modular synchronization across all synchronized views.

#![allow(missing_docs)]

use std::{collections::VecDeque, path::PathBuf, rc::Rc, sync::Arc};

use stencil_canvas::camera::Camera;
use stencil_disasm::{
	AssembleResult, BackendId, BinaryMeta, BytesChunk, CfgGraph, CfgLayout, DecompileOptions,
	DecompiledFunc, DisasmLine, DisasmOp, EaInfo, EvalExprResult, ExportInfo, ExportKind,
	FunctionFolder, FunctionInfo, FunctionLink, ImportInfo, LinearMetrics, ListSort, NameInfo,
	NavBand, PagedList, PatchedByte, ProblemInfo, ProgressEvent, ProximityGraph, SearchHit,
	SearchKind, SegmentInfo, SignatureInfo, StackFrameInfo, StaticSnapshot, StringInfo, TypeDetail,
	TypeLibInfo, TypeSummary, XrefTreeNode, XrefsResult,
};
use stencil_hash::{HashMap, HashSet};
use stencil_ui::{Document, NodeId};

use super::pages::{Load, PageKey};
use crate::session::disasm::SideTab;

/// Maximum navigation history depth (`Esc` / `⌘[` / `⌘]`).
pub const MAX_NAV_HISTORY: usize = 256;
/// Number of rows per linear disassembly page fetched from the worker.
pub const LINEAR_PAGE_ROWS: u64 = 256;
/// Maximum cached linear disassembly pages per block.
pub const LINEAR_CACHE_PAGES: usize = 48;

/// Overall loading/analysis phase for one block's backend worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BackendPhase {
	/// Showing instant Tier-0 static snapshot while worker boots.
	#[default]
	Starting,
	/// Provisioning or analyzing with live progress updates.
	Working(ProgressEvent),
	/// Backend worker is open and ready for full interactive queries.
	Ready,
	/// Backend unavailable or failed to open; staying on Tier-0 static mode.
	Fallback(String),
}

/// What a pending RPC ticket is waiting for.
#[derive(Clone, Debug)]
pub enum PendingKind {
	/// Navigation band refresh.
	NavBand,
	/// Linear virtual-row metrics refresh.
	LinearMetrics,
	/// Linear page fetch for `page_idx` (`start_row = page_idx *
	/// LINEAR_PAGE_ROWS`).
	LinearPage(u64),
	/// Locate virtual row for `ea`, optionally scrolling to center it.
	LinearLocate { ea: u64, center: bool },
	/// CFG fetch for function at `func_ea`.
	Cfg(u64),
	/// Call/Xref proximity graph around `ea`.
	CallGraph(u64),
	/// Decompile function at `func_ea`.
	Decompile { func_ea: u64, il_level: Option<String> },
	/// Page of a navigator table.
	Page { key: PageKey, offset: u64 },
	/// Function folders.
	FunctionFolders,
	/// Segments list.
	Segments,
	/// Detailed layout for local type `name`.
	TypeDetail(String),
	/// Cross-references for `ea` (if `open_modal`, opens the `X` picker).
	Xrefs { ea: u64, open_modal: bool },
	/// Raw virtual memory bytes for synchronized Hex View.
	HexBytes { ea: u64 },
	/// Inspector EA info.
	EaInfo(u64),
	/// Search hits.
	Search { seq: u64 },
	/// Patched bytes list.
	PatchedBytes,
	/// Database mutation (rename, retype, comment, patch, make_*, undo/redo).
	Mutation,
	/// Edit of the function folders.
	FolderMutation,
	/// Python REPL execution.
	ReplExec { code: String },
	/// Script file execution (`Alt+F7`).
	ScriptFile { path: String },
	/// Explicit save (`⌘S`).
	Save,
	/// Function stack frame layout (`Ctrl+K`).
	StackFrame(u64),
	/// Available & loaded type libraries (`Shift+F11`).
	TypeLibs,
	/// Available & applied FLIRT signatures (`Shift+F5`).
	Signatures,
	/// Recursive cross-reference tree (`Shift+X`).
	XrefTree { ea: u64, dir: String },
	/// Find next/previous code, data, unexplored, or problem item.
	FindNext,
	/// Find next/previous register definition or use.
	FindRegAccess,
	/// Expression calculator evaluation (`?`).
	EvalExpr { expr: String },
	/// Assemble instruction preview or patch.
	Assemble { ea: u64, patch: bool },
	/// Export/produce file (`Shift+E`).
	Export { kind: ExportKind },
}

/// Top IDA-style dropdown menu categories in `.da-head`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TopMenuKind {
	/// File operations (Save, Load C Header, Produce File, Run Script, Raw).
	File,
	/// Editing & definitions (Rename, Type, Comments, Convert, Operands, Patch,
	/// Assemble, Segment, Rebase).
	Edit,
	/// Navigation (Jump, Back/Forward, Entry Point, Bookmarks, Xrefs).
	Jump,
	/// Search & Find Next (Text, Bytes, Immediate, Next Code/Data/Unexplored,
	/// Calculator).
	Search,
	/// Surfaces, Split, Layout Presets, Sidebar, Inspector, Drawer, Subviews.
	View,
	/// Hex-Rays / Decompiler actions (Decompile, Hide Casts, Collapse Decls,
	/// Map Lvar, Reset, Copy Comments).
	Decompiler,
}

impl TopMenuKind {
	/// All top-level menus in left-to-right menubar order.
	pub const ALL: [Self; 6] =
		[Self::File, Self::Edit, Self::Jump, Self::Search, Self::View, Self::Decompiler];

	/// Display label shown on the menubar button.
	pub const fn label(self) -> &'static str {
		match self {
			Self::File => "File",
			Self::Edit => "Edit",
			Self::Jump => "Jump",
			Self::Search => "Search",
			Self::View => "View",
			Self::Decompiler => "Decompiler",
		}
	}
}

/// Formats `ea` for a binary of `bitness`.
pub fn fmt_ea(bitness: u32, ea: u64) -> String {
	if bitness <= 32 {
		format!("0x{ea:08x}")
	} else {
		format!("0x{ea:x}")
	}
}

/// The function folder a name is being typed for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderEdit {
	/// A new folder inside `parent`, `functions` moving into it.
	Create { parent: String, functions: Vec<FunctionLink> },
	/// The folder at `path`.
	Rename { path: String },
}

impl FolderEdit {
	/// The operation giving the folder `name`.
	pub fn named(self, name: &str) -> DisasmOp {
		let inside = |parent: &str| format!("{}/{name}", parent.trim_end_matches('/'));
		match self {
			Self::Create { parent, functions } => {
				DisasmOp::CreateFunctionFolder { path: inside(&parent), functions }
			},
			Self::Rename { path } => {
				let new_path = inside(FunctionFolder::parent(&path));
				DisasmOp::RenameFunctionFolder { path, new_path }
			},
		}
	}
}

/// Active floating glass modal / anchored popover inside a Disasm block.
#[derive(Clone, Debug, Default)]
pub enum ActiveModal {
	/// None shown.
	#[default]
	None,
	/// `G` — Jump Anywhere (hex EA, `off:...`, function, string, segment).
	Jump { query: String, selected: usize },
	/// `X` — Cross-References picker (To / From with disassembly preview).
	Xrefs { ea: u64, show_from: bool, filter: String, selected: usize },
	/// `N` — Rename symbol or local variable.
	Rename { target: String, lvar_func: Option<u64>, old_name: String, value: String },
	/// `Y` — Set C type / function prototype (or add/edit local type when
	/// `is_local_type`).
	SetType { target: String, is_local_type: bool, value: String },
	/// `;` / `:` / `I` / `Shift+I` — Edit regular, repeatable, anterior,
	/// posterior, or pseudocode comment.
	Comment { ea: u64, repeatable: bool, kind: Option<String>, value: String },
	/// `⌘F` / `Alt+B` / `Alt+I` — Search binary (text, bytes, immediate).
	Search {
		kind:      SearchKind,
		query:     String,
		hits:      Vec<SearchHit>,
		selected:  usize,
		searching: bool,
	},
	/// Patch bytes dialog at `ea`.
	PatchBytes { ea: u64, hex_input: String },
	/// `?` — Expression calculator dialog.
	Calculator { expr: String },
	/// `T` — Apply structure field offset to operand `op_index` at `ea`.
	StructOffset { ea: u64, op_index: u32, query: String, selected: usize, delta: i64 },
	/// `Alt+Q` — Declare structure variable at `ea`.
	DeclareStruct { ea: u64, query: String, selected: usize },
	/// `M` — Apply symbolic enum constant to operand `op_index` at `ea`.
	EnumPicker { ea: u64, op_index: u32, query: String, selected: usize },
	/// `Alt+P` — Edit function bounds and attributes.
	EditFunction {
		ea:        u64,
		start_hex: String,
		end_hex:   String,
		noreturn:  bool,
		library:   bool,
		thunk:     bool,
	},
	/// Edit segment name, class, and permissions.
	EditSegment { ea: u64, name: String, class: String, perms: String },
	/// Rebase loaded program by signed hex delta.
	RebaseProgram { delta_hex: String },
	/// Assemble instruction at `ea` with live byte preview.
	Assemble { ea: u64, text: String },
	/// `*` (`Shift+8`) — Convert data item at `ea` to array.
	MakeArray { ea: u64, count_str: String },
	/// `=` — Map local variable `src_name` onto another variable in `func_ea`.
	MapLvar { func_ea: u64, src_name: String, selected: usize },
	/// `Alt+F1` — Set manual operand display text.
	ManualOperand { ea: u64, op_index: u32, text: String },
	/// `Shift+E` — Export / produce output file (`.asm`, `.lst`, `.c`, `.h`,
	/// `.map`, patched binary).
	ExportFile { kind: ExportKind, path: String },
	/// `Ctrl+F9` — Parse a C header file into Local Types.
	LoadHeader { path: String },
	/// `Alt+F7` — Execute a Python/IDC script file from disk.
	RunScript { path: String },
	/// `Alt+M` — Add or edit bookmark description at `ea`.
	BookmarkNote { ea: u64, note: String },
	/// `Ctrl+M` — Jump to a saved bookmark.
	JumpBookmark { query: String, selected: usize },
	/// `Y` (pseudocode) — Set C type of local variable `name` in `func_ea`.
	SetLvarType { func_ea: u64, name: String, decl: String },
	/// Set comment on local variable `name` in `func_ea`.
	SetLvarComment { func_ea: u64, name: String, text: String },
	/// Rename stack frame variable at `offset` in `func_ea`.
	RenameStackVar { func_ea: u64, offset: i64, name: String },
	/// Set C type of stack frame variable at `offset` in `func_ea`.
	SetStackVarType { func_ea: u64, offset: i64, decl: String },
	/// `V` — Rename register alias within `func_ea`.
	RenameRegister { func_ea: u64, reg: String, name: String },
	/// `Alt+K` — Set user stack-pointer delta at `ea` inside `func_ea`.
	SetSpDelta { func_ea: u64, ea: u64, delta_str: String },
	/// Force or clear call site prototype at `call_ea` inside `func_ea`.
	ForceCallType { func_ea: u64, call_ea: u64, decl: String },
}

/// Window-wide manager of live disassembler backend sessions (one per block
/// id).
#[derive(Default)]
pub struct DisasmManager {
	/// Active backend sessions by pane id.
	#[cfg(native)]
	pub sessions: HashMap<u64, stencil_disasm::supervisor::DisasmSession>,
	/// Pending RPC tickets per pane id: `ticket -> PendingKind`.
	pub pending:  HashMap<u64, HashMap<u64, PendingKind>>,
	/// Cached backend probes for Settings › Disassembler.
	pub probes:   Vec<stencil_disasm::BackendProbe>,
}

impl DisasmManager {
	/// Submits an operation to block `id`'s active worker session, recording its
	/// pending kind.
	pub fn submit(&mut self, id: u64, op: DisasmOp, kind: PendingKind) -> Option<u64> {
		#[cfg(native)]
		{
			let session = self.sessions.get(&id)?;
			let ticket = session.submit(op);
			self.pending.entry(id).or_default().insert(ticket, kind);
			Some(ticket)
		}
		#[cfg(not(native))]
		{
			let _ = (id, op, kind);
			None
		}
	}

	/// Cancels the currently running request on block `id`'s worker.
	pub fn cancel(&self, id: u64) {
		#[cfg(native)]
		if let Some(session) = self.sessions.get(&id) {
			session.cancel_current();
		}
		#[cfg(not(native))]
		let _ = id;
	}

	/// Closes and removes block `id`'s worker session.
	pub fn close(&mut self, id: u64, save: bool) {
		self.pending.remove(&id);
		#[cfg(native)]
		if let Some(session) = self.sessions.remove(&id) {
			session.shutdown(save);
		}
		#[cfg(not(native))]
		let _ = save;
	}
}

/// Cached state for the infinite-scroll Linear Disassembly surface.
#[derive(Default)]
pub struct LinearState {
	/// Virtual row count & segment spans.
	pub metrics:           LinearMetrics,
	/// Top visible virtual row (fractional for smooth scrolling).
	pub top_row:           f64,
	/// Currently selected virtual row index.
	pub selected_row:      u64,
	/// LRU-bounded page cache: `page_idx -> Vec<DisasmLine>`.
	pub pages:             HashMap<u64, Vec<DisasmLine>>,
	/// Access order for LRU eviction.
	pub page_order:        VecDeque<u64>,
	/// Pages currently requested in flight.
	pub inflight:          HashSet<u64>,
	/// Highlighted token identifier (e.g. `"reg:rax"`, `"sym:start"`) matched
	/// across viewport.
	pub highlight:         Option<String>,
	/// Locked highlight slots (IDA-style highlight lock).
	pub locked_highlights: Vec<String>,
	/// Row height in CSS px.
	pub row_height:        f32,
	/// Viewport height in CSS px (updated from measured layout).
	pub viewport_h:        f32,
	/// Viewport width in CSS px.
	pub viewport_w:        f32,
	/// Shared overlay scrollbar mounted on the linear view.
	pub scrollbar:         Option<stencil_kit::ScrollbarHandle>,
}

impl LinearState {
	/// Inserts a fetched page into the LRU cache.
	pub fn insert_page(&mut self, page_idx: u64, rows: Vec<DisasmLine>) {
		self.inflight.remove(&page_idx);
		self.pages.insert(page_idx, rows);
		self.page_order.retain(|&p| p != page_idx);
		self.page_order.push_back(page_idx);
		while self.page_order.len() > LINEAR_CACHE_PAGES {
			if let Some(evict) = self.page_order.pop_front() {
				self.pages.remove(&evict);
			}
		}
	}

	/// Clears all cached pages (called on database mutations).
	pub fn invalidate(&mut self) {
		self.pages.clear();
		self.page_order.clear();
		self.inflight.clear();
	}

	/// Looks up a cached row by global virtual index.
	pub fn row(&self, row_idx: u64) -> Option<&DisasmLine> {
		let page = row_idx / LINEAR_PAGE_ROWS;
		let off = (row_idx % LINEAR_PAGE_ROWS) as usize;
		self.pages.get(&page).and_then(|rows| rows.get(off))
	}
}

/// State for the interactive pan/zoom CFG & Call/Proximity Graph surface.
pub struct GraphState {
	/// Active control-flow graph.
	pub cfg:            Option<Rc<CfgGraph>>,
	/// Laid-out Sugiyama geometry for `cfg`.
	pub layout:         Rc<CfgLayout>,
	/// Optional proximity / call graph when viewing Call Graph mode.
	pub proximity:      Option<Rc<ProximityGraph>>,
	/// Laid-out geometry for `proximity`.
	pub prox_layout:    Rc<CfgLayout>,
	/// Whether showing proximity/call graph instead of function CFG.
	pub show_proximity: bool,
	/// Pan/zoom camera (reuses `stencil-canvas::Camera`).
	pub camera:         Camera,
	/// Active drag pan start pointer position (view px) and origin.
	pub drag:           Option<(f64, f64, f64, f64)>,
	/// Minimap drag active.
	pub minimap_drag:   bool,
	/// Selected basic block id.
	pub selected_block: Option<u32>,
	/// Selected line index within `selected_block`.
	pub selected_line:  usize,
	/// Hovered edge index `(from, to)`.
	pub hovered_edge:   Option<(u32, u32)>,
	/// Last measured viewport size (px).
	pub viewport:       (f32, f32),
	/// Mounted graph root container.
	pub root:           Option<NodeId>,
}

impl Default for GraphState {
	fn default() -> Self {
		Self {
			cfg:            None,
			layout:         Rc::default(),
			proximity:      None,
			prox_layout:    Rc::default(),
			show_proximity: false,
			camera:         Camera::default(),
			drag:           None,
			minimap_drag:   false,
			selected_block: None,
			selected_line:  0,
			hovered_edge:   None,
			viewport:       (800.0, 600.0),
			root:           None,
		}
	}
}

/// State for the synchronized Pseudocode / Decompiler surface.
#[derive(Default)]
pub struct PseudoState {
	/// Currently displayed decompiled function.
	pub func:             Option<DecompiledFunc>,
	/// Function EA currently requested in flight.
	pub loading_ea:       Option<u64>,
	/// Highlighted line indices corresponding to the current synchronized
	/// `cursor_ea`.
	pub synced_lines:     HashSet<u32>,
	/// Currently clicked/focused token identifier (for variable/symbol
	/// highlighting).
	pub highlight:        Option<String>,
	/// Active line cursor inside pseudocode.
	pub active_line:      Option<u32>,
	/// Mounted pseudocode container node.
	pub root:             Option<NodeId>,
	/// Whether the diagnostic notice banner is collapsed.
	pub notice_collapsed: bool,
	/// Last scroll target fingerprint to scroll active/synced row once.
	pub last_scroll_key:  u64,
	/// Bumped whenever the active or synced row target changes.
	pub scroll_seq:       u64,
	/// Revision counter bumped whenever `func`, `synced_lines`, or `highlight`
	/// changes.
	pub rev:              u64,
}

/// State for the synchronized Hex View surface.
#[derive(Default)]
pub struct HexState {
	/// Currently loaded virtual-address byte window.
	pub chunk:             BytesChunk,
	/// Base EA currently shown at top of hex viewport.
	pub base_ea:           u64,
	/// Whether showing file offsets instead of virtual addresses.
	pub file_offsets:      bool,
	/// Selected byte range `(start_ea, end_ea_inclusive)`.
	pub selection:         Option<(u64, u64)>,
	/// Mounted hex container node.
	pub root:              Option<NodeId>,
	/// Revision tracking.
	pub rev:               u64,
	/// Last chunk edge prefetch requested.
	pub last_requested_ea: Option<u64>,
	/// Last chunk base address rendered.
	pub last_chunk_ea:     u64,
	/// Last cursor address rendered.
	pub last_cursor_ea:    u64,
	/// Monotonic counter bumped when cursor moves to a new address.
	pub cursor_seq:        u64,
}

/// State for the left docked Navigator sidebar (all 7 tabs).
#[derive(Default)]
pub struct SidebarState {
	/// Current search/regex filter text.
	pub filter:          String,
	/// Monotonic filter sequence number (discards stale async replies).
	pub filter_seq:      u64,
	/// Active sort key.
	pub sort:            ListSort,
	/// Pages on their way.
	pub loading:         Vec<Load>,
	/// [`Self::filter_seq`] each table was last loaded at, by [`SideTab`].
	pub loaded_seq:      [u64; SideTab::ALL.len()],
	/// Leave out functions named after their address.
	pub named_only:      bool,
	/// Function folders, each parent before its children.
	pub folders:         Vec<FunctionFolder>,
	/// Open folders and the functions loaded for each.
	pub open_folders:    HashMap<String, PagedList<Rc<FunctionInfo>>>,
	/// Whether [`Self::functions`] is what no folder holds, not every match.
	pub functions_tree:  bool,
	/// Key of the row the arrow keys are on while folders show.
	pub tree_row:        Option<u64>,
	/// Loaded functions (with folders shown, those in none) + total.
	pub functions:       Vec<Rc<FunctionInfo>>,
	pub functions_total: u64,
	/// Loaded strings page + total.
	pub strings:         Vec<Rc<StringInfo>>,
	pub strings_total:   u64,
	/// Loaded types page + total.
	pub types:           Vec<Rc<TypeSummary>>,
	pub types_total:     u64,
	/// Expanded / selected local type detail.
	pub selected_type:   Option<TypeDetail>,
	/// Loaded imports page + total.
	pub imports:         Vec<Rc<ImportInfo>>,
	pub imports_total:   u64,
	/// Loaded exports page + total.
	pub exports:         Vec<Rc<ExportInfo>>,
	pub exports_total:   u64,
	/// Loaded segments.
	pub segments:        Vec<SegmentInfo>,
	/// Selected row index in the current tab.
	pub selected_idx:    usize,
	/// Mounted `SidebarPane` component.
	pub root:            Option<NodeId>,
	pub rev:             u64,
}

/// State for the right docked EA Inspector Sheet.
#[derive(Default)]
pub struct InspectorState {
	/// Latest EA info from backend (or synthesized from static fallback).
	pub ea_info: Option<EaInfo>,
	/// Latest cross-references for current EA.
	pub xrefs:   Option<XrefsResult>,
	/// Mounted DOM root node (`InspectorPane` component).
	pub root:    Option<NodeId>,
	/// Revision counter bumped on inspector updates.
	pub rev:     u64,
}

/// One transcript entry in the bottom Python REPL / Output drawer.
#[derive(Clone, Debug)]
pub struct ReplEntry {
	/// Executed Python code.
	pub code:   String,
	/// Captured stdout/stderr.
	pub output: String,
	/// Trailing expression `repr()`, if any.
	pub value:  Option<String>,
	/// Error / traceback, if any.
	pub error:  Option<String>,
}

/// State for the bottom collapsible REPL / Output / Patches drawer.
#[derive(Default)]
pub struct DrawerState {
	/// Current REPL input text.
	pub input:   String,
	/// REPL command history.
	pub history: Vec<String>,
	/// Transcript entries.
	pub entries: Vec<ReplEntry>,
	/// Analysis & worker log lines.
	pub logs:    Vec<String>,
	/// Patched bytes list.
	pub patches: Vec<PatchedByte>,
	/// Mounted `DrawerPane` component.
	pub root:    Option<NodeId>,
	/// Revision counter bumped on drawer updates.
	pub rev:     u64,
}

/// Which draggable resize handle is currently being dragged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResizeTarget {
	/// Left navigator sidebar ↔ stage divider.
	#[default]
	Side,
	/// Primary ↔ companion split divider inside `.da-stage`.
	Stage,
	/// Stage ↔ right inspector sheet divider.
	Inspector,
	/// Main workspace row ↔ bottom drawer divider.
	Drawer,
}

/// Active pointer-capture drag state for one `.da-resizer` handle.
#[derive(Clone, Copy, Debug)]
pub struct ResizeDrag {
	/// Which divider is being dragged.
	pub target:      ResizeTarget,
	/// Pointer viewport coordinate (`x` for vertical dividers, `y` for
	/// horizontal dividers) at drag start.
	pub start_coord: f32,
	/// Persisted panel size or split ratio at drag start.
	pub start_value: f32,
}

/// Mounted per-pane state for one `DisasmBlock` in Tern's stage.
pub struct DisasmView {
	/// Owning pane id.
	pub id:           u64,
	/// Root `DisasmPane` node (`.da-root`) mounted inside `.tn-body`.
	pub root:         NodeId,
	/// Navigation band `.da-navband`.
	pub navband_root: NodeId,
	/// Active resizer pointer drag, if any.
	pub resize_drag:  Option<ResizeDrag>,

	/// Binary path currently opened.
	pub path:            PathBuf,
	/// Optional raw binary bytes kept for Tier-0 static view & fast local hex.
	pub raw_bytes:       Option<Arc<[u8]>>,
	/// Instant Tier-0 static snapshot.
	pub static_snap:     Option<StaticSnapshot>,
	/// Rich metadata (updated from static snapshot first, then backend
	/// `Opened`).
	pub meta:            BinaryMeta,
	/// Backend connection/analysis phase.
	pub phase:           BackendPhase,
	/// Active backend id once connected.
	pub active_backend:  Option<BackendId>,
	/// Whether the database has unsaved mutations.
	pub dirty:           bool,
	/// Navigation band snapshot.
	pub nav_band:        NavBand,
	/// Hovered EA on navigation band.
	pub nav_hover_ea:    Option<u64>,
	/// Navigation history back stack (`Esc` / `⌘[`).
	pub nav_back:        VecDeque<u64>,
	/// Navigation history forward stack (`⌘]`).
	pub nav_forward:     Vec<u64>,
	/// Current synchronized effective address.
	pub cursor_ea:       u64,
	/// Enclosing function start EA for `cursor_ea`, if known.
	pub current_func_ea: Option<u64>,
	/// Cursor whose function no loaded row holds: its graph and pseudocode wait
	/// for the worker's [`EaInfo`].
	pub unresolved_ea:   Option<u64>,
	/// Active modal dialog state and sync sequence counters.
	pub modal:           ActiveModal,
	pub modal_rev:       u64,
	pub modal_input_seq: u64,

	/// Paginated Names list (`Shift+F4`).
	pub names:             PagedList<Rc<NameInfo>>,
	/// Paginated Analysis Problems list.
	pub problems:          PagedList<Rc<ProblemInfo>>,
	/// Available and loaded type libraries (`Shift+F11`).
	pub type_libs:         Vec<TypeLibInfo>,
	/// Available and applied FLIRT signatures (`Shift+F5`).
	pub signatures:        Vec<SignatureInfo>,
	/// Active function stack frame layout (`Ctrl+K`).
	pub stack_frame:       Option<StackFrameInfo>,
	/// Function EA corresponding to `stack_frame`.
	pub stack_frame_ea:    Option<u64>,
	/// Expanded recursive cross-references tree (`Shift+X`).
	pub xref_tree:         Option<XrefTreeNode>,
	/// Direction for `xref_tree` (`"to"` or `"from"`).
	pub xref_tree_dir:     String,
	/// Decompiler display options (`hide_casts`, `collapse_decls`, `no_cache`).
	pub decompile_opts:    DecompileOptions,
	/// Last clicked/hovered operand index on a disassembly instruction.
	pub hovered_op_index:  Option<u8>,
	/// Currently clicked/selected local variable name in Pseudocode.
	pub selected_lvar:     Option<String>,
	/// Anchor EA for multi-line Shift+Click / Shift+Arrow selection in Linear.
	pub linear_sel_anchor: Option<u64>,
	/// Hex view bytes per row (`8`, `16`, or `32`; default `16`).
	pub hex_cols:          u8,
	/// Hex view byte grouping (`1`, `2`, `4`, or `8`; default `1`).
	pub hex_group:         u8,
	/// Whether grouped hex words render as big-endian.
	pub hex_big_endian:    bool,
	/// Whether inline hex nibble editing mode is active (`F2`).
	pub hex_editing:       bool,
	/// High nibble buffered while editing a byte in Hex View.
	pub hex_edit_nibble:   Option<u8>,
	/// Whether `FindNext` / `Search` repeats backward (`Alt+Up`).
	pub search_backward:   bool,
	/// Most recent search kind for `Ctrl+T` repeat search.
	pub last_search_kind:  SearchKind,
	/// Most recent search query for `Ctrl+T` repeat search.
	pub last_search_query: String,
	/// EA of the most recent `D` key data-size cycle.
	pub data_cycle_ea:     Option<u64>,
	/// Last data size (`1`, `2`, `4`, `8`) applied by `D` key cycling.
	pub data_cycle_size:   u32,
	/// Last evaluated expression in the Calculator (`?`).
	pub calc_expr:         String,
	/// Latest calculator evaluation result.
	pub calc_result:       Option<EvalExprResult>,
	/// Recent `(expr, formatted_result)` calculator history entries.
	pub calc_history:      Vec<(String, String)>,
	/// Latest instruction assembly preview result.
	pub assemble_preview:  Option<AssembleResult>,
	/// Recent mutation summaries for the History drawer tab.
	pub undo_history:      Vec<String>,
	/// Chronological `(ea, label)` navigation log for the History drawer tab.
	pub nav_history_log:   Vec<(u64, String)>,

	/// Sub-view states.
	pub linear:    LinearState,
	pub graph:     GraphState,
	pub pseudo:    PseudoState,
	pub hex:       HexState,
	pub sidebar:   SidebarState,
	pub inspector: InspectorState,
	pub drawer:    DrawerState,
}

impl DisasmView {
	/// Whether keyboard focus is currently inside this block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// Gives the disassembler workspace keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		ui.focus(self.root);
	}

	/// Pushes `prev_ea` onto the back stack and moves `cursor_ea` to `ea`.
	pub fn record_jump(&mut self, ea: u64) {
		if self.cursor_ea != 0 && self.cursor_ea != ea {
			self.nav_back.push_back(self.cursor_ea);
			while self.nav_back.len() > MAX_NAV_HISTORY {
				self.nav_back.pop_front();
			}
			self.nav_forward.clear();
		}
		self.cursor_ea = ea;
		if ea != 0
			&& self
				.nav_history_log
				.last()
				.is_none_or(|(prev, _)| *prev != ea)
		{
			let label = self.symbol_at(ea).unwrap_or_else(|| self.fmt_ea(ea));
			self.nav_history_log.push((ea, label));
			if self.nav_history_log.len() > MAX_NAV_HISTORY {
				let overflow = self.nav_history_log.len() - MAX_NAV_HISTORY;
				self.nav_history_log.drain(0..overflow);
			}
			self.drawer.rev = self.drawer.rev.wrapping_add(1);
		}
	}

	/// Looks up a known display symbol name at `ea`, if cached.
	pub fn symbol_at(&self, ea: u64) -> Option<String> {
		if let Some(info) = self.inspector.ea_info.as_ref().filter(|i| i.ea == ea)
			&& let Some(name) = info.name.as_ref().filter(|s| !s.is_empty())
		{
			return Some(name.clone());
		}
		if let Some(f) = self.sidebar.function(ea) {
			return Some(f.name.clone());
		}
		if let Some(n) = self.names.items.iter().find(|n| n.ea == ea) {
			return Some(n.name.clone());
		}
		if let Some(e) = self.sidebar.exports.iter().find(|e| e.ea == ea) {
			return Some(e.name.clone());
		}
		if let Some(i) = self.sidebar.imports.iter().find(|i| i.ea == ea) {
			return Some(i.name.clone());
		}
		None
	}

	/// Appends a mutation summary to the Undo/History drawer log.
	pub fn push_undo_entry(&mut self, summary: impl Into<String>) {
		let s = summary.into();
		if s.is_empty() {
			return;
		}
		self.undo_history.push(s);
		if self.undo_history.len() > 200 {
			self.undo_history.drain(0..50);
		}
		self.drawer.rev = self.drawer.rev.wrapping_add(1);
	}

	/// Pops the previous EA from navigation history (`Esc` / `⌘[`).
	pub fn go_back(&mut self) -> Option<u64> {
		let prev = self.nav_back.pop_back()?;
		self.nav_forward.push(self.cursor_ea);
		self.cursor_ea = prev;
		Some(prev)
	}

	/// Pops the next EA from forward history (`⌘]`).
	pub fn go_forward(&mut self) -> Option<u64> {
		let next = self.nav_forward.pop()?;
		self.nav_back.push_back(self.cursor_ea);
		self.cursor_ea = next;
		Some(next)
	}

	/// Finds the enclosing function EA for `ea` using the loaded functions list.
	pub fn find_func_containing(&self, ea: u64) -> Option<u64> {
		for f in self.sidebar.loaded_functions() {
			let end = if f.end_ea > f.ea {
				f.end_ea
			} else {
				f.ea.saturating_add(f.size.max(1))
			};
			if ea >= f.ea && ea < end {
				return Some(f.ea);
			}
		}
		None
	}

	/// Formats `ea` with proper hex width (8 digits for 32-bit, 16 or compact
	/// hex for 64-bit).
	pub fn fmt_ea(&self, ea: u64) -> String {
		fmt_ea(self.meta.bitness, ea)
	}

	/// Adds a line to the analysis log drawer.
	pub fn push_log(&mut self, line: impl Into<String>) {
		self.drawer.logs.push(line.into());
		if self.drawer.logs.len() > 2_000 {
			self.drawer.logs.drain(0..500);
		}
		self.drawer.rev = self.drawer.rev.wrapping_add(1);
	}
}

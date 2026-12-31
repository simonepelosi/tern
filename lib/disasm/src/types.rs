//! Shared data model and NDJSON v2 RPC payload types for `stencil-disasm`.
//!
//! Every type here is UI-free and serde-serializable so it can cross both the
//! local Python worker socket and Tern's remote session daemon wire.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Supported disassembler / decompiler backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendId {
	/// Hex-Rays IDA Pro via `idalib` (`idapro` + `ida_domain`).
	Ida,
	/// NSA Ghidra 12+ via `PyGhidra`.
	Ghidra,
	/// Vector 35 Binary Ninja Python API.
	Binja,
}

impl BackendId {
	/// All backends in canonical order.
	pub const ALL: [Self; 3] = [Self::Ida, Self::Ghidra, Self::Binja];

	/// Display name shown in UI badges and errors.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Ida => "IDA Pro",
			Self::Ghidra => "Ghidra",
			Self::Binja => "Binary Ninja",
		}
	}

	/// Short identifier used in settings, RPCs, and file paths.
	pub const fn code(self) -> &'static str {
		match self {
			Self::Ida => "ida",
			Self::Ghidra => "ghidra",
			Self::Binja => "binja",
		}
	}

	/// Subdirectory inside the shared managed database store
	/// (`~/.omp/agent/<store_dir>`).
	pub const fn store_dir(self) -> &'static str {
		match self {
			Self::Ida => "idbs",
			Self::Ghidra => "ghidra-projects",
			Self::Binja => "bndbs",
		}
	}

	/// Primary database file extension (including leading dot).
	pub const fn database_ext(self) -> &'static str {
		match self {
			Self::Ida => ".i64",
			Self::Ghidra => ".gpr",
			Self::Binja => ".bndb",
		}
	}

	/// Canonical database filename for a staged input named `staged_name`.
	pub fn database_name(self, staged_name: &str) -> String {
		match self {
			Self::Ida => format!("{staged_name}.i64"),
			Self::Ghidra => String::from("omp.gpr"),
			Self::Binja => format!("{staged_name}.bndb"),
		}
	}

	/// Backend owning a disassembler database [`stencil_filetype::FileType`].
	pub const fn from_file_type(file_type: stencil_filetype::FileType) -> Option<Self> {
		match file_type {
			stencil_filetype::FileType::IdaDatabase => Some(Self::Ida),
			stencil_filetype::FileType::BinjaDatabase => Some(Self::Binja),
			_ => None,
		}
	}

	/// Whether `path` names an existing database owned by this backend.
	pub fn is_database_path(self, path: &Path) -> bool {
		Self::database_owner(path) == Some(self)
	}

	/// Unpacked companion file extension created while the vendor GUI has the DB
	/// open.
	pub const fn unpacked_ext(self) -> Option<&'static str> {
		match self {
			Self::Ida => Some(".id0"),
			Self::Ghidra | Self::Binja => None,
		}
	}

	/// Whether the backend requires a non-hidden link alias for its project
	/// directory.
	pub const fn needs_project_alias(self) -> bool {
		matches!(self, Self::Ghidra)
	}

	/// Backend whose database format `path` names, if any.
	pub fn database_owner(path: &Path) -> Option<Self> {
		stencil_filetype::FileType::from_path(path).and_then(Self::from_file_type)
	}
}

/// User preference for backend selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendChoice {
	/// Prefer IDA Pro if installed, else Ghidra (auto-provisioned if needed).
	/// Binary Ninja remains opt-in because personal licenses may disallow
	/// headless use.
	#[default]
	Auto,
	/// Always use IDA Pro.
	Ida,
	/// Always use Ghidra.
	Ghidra,
	/// Always use Binary Ninja.
	Binja,
	/// Static Tier-0 analysis only (never launch a backend worker).
	StaticOnly,
}

/// Runtime configuration passed to backend discovery and worker startup.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendConfig {
	/// Which backend to use.
	#[serde(default)]
	pub choice:                BackendChoice,
	/// Explicit IDA Pro install directory (`libidalib.*`).
	#[serde(default)]
	pub ida_install_dir:       Option<PathBuf>,
	/// Explicit Python interpreter for IDA (`idapro` + `ida_domain`).
	#[serde(default)]
	pub ida_python:            Option<PathBuf>,
	/// Explicit Ghidra 12+ install directory.
	#[serde(default)]
	pub ghidra_install_dir:    Option<PathBuf>,
	/// Explicit Binary Ninja install directory or `.app` bundle.
	#[serde(default)]
	pub binja_install_dir:     Option<PathBuf>,
	/// Explicit Python interpreter for Binary Ninja.
	#[serde(default)]
	pub binja_python:          Option<PathBuf>,
	/// Managed database store root. Defaults to `~/.omp/agent` (shared with
	/// `pi`/`omp`).
	#[serde(default)]
	pub store_root:            Option<PathBuf>,
	/// Allow automatic provisioning of Ghidra + Temurin JDK + `PyGhidra` venv
	/// when absent.
	#[serde(default = "default_true")]
	pub auto_provision_ghidra: bool,
}

const fn default_true() -> bool {
	true
}

/// Resolved Python interpreter and environment for launching a backend worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerRuntime {
	/// Backend served by this runtime.
	pub backend:     BackendId,
	/// Detected backend version string, if known (e.g. `"9.5"`, `"12.2"`).
	pub version:     Option<String>,
	/// Resolved install directory.
	pub install_dir: PathBuf,
	/// Path to the Python interpreter executable.
	pub python_path: PathBuf,
	/// Extra environment variables to inject when spawning the worker.
	pub env:         Vec<(String, String)>,
}

/// Detection status for a single backend (shown in Settings › Disassembler).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendProbe {
	/// Backend id.
	pub backend:       BackendId,
	/// Whether a usable installation was discovered.
	pub available:     bool,
	/// Whether the backend can be provisioned automatically on first use.
	pub provisionable: bool,
	/// Detected install directory, if any.
	pub install_dir:   Option<PathBuf>,
	/// Detected version string, if any.
	pub version:       Option<String>,
	/// Human-readable status or diagnostic detail.
	pub detail:        String,
}

/// One architecture slice inside a universal (fat) Mach-O binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachOSlice {
	/// lipo-compatible architecture name (e.g. `"arm64"`, `"arm64e"`,
	/// `"x86_64"`).
	pub arch:     String,
	/// Mach-O `cputype`.
	pub cpu_type: u32,
	/// Byte offset of this slice in the universal file.
	pub offset:   u64,
	/// Byte length of this slice.
	pub size:     u64,
}

/// Selected slice and sibling slices for a universal Mach-O binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FatSelection {
	/// Currently opened slice.
	pub slice:  MachOSlice,
	/// All slices present in the file.
	pub slices: Vec<MachOSlice>,
}

/// Capabilities reported by the active backend for the opened binary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
	/// Whether decompilation (pseudocode / HLIL) is available.
	#[serde(default)]
	pub decompiler:       bool,
	/// Available IL / decompiler representations (e.g. `["pseudocode",
	/// "microcode"]` or `["hlil", "mlil", "llil"]`).
	#[serde(default)]
	pub il_levels:        Vec<String>,
	/// Whether the backend supports database undo/redo.
	#[serde(default)]
	pub undo:             bool,
	/// Whether the backend supports patching bytes.
	#[serde(default)]
	pub patch_bytes:      bool,
	/// Whether the backend supports editing local types.
	#[serde(default)]
	pub edit_types:       bool,
	/// Whether the Python REPL (`exec`) is available.
	#[serde(default)]
	pub python_repl:      bool,
	/// Whether Hex-Rays microcode inspection is available.
	#[serde(default)]
	pub microcode:        bool,
	/// Whether inline instruction assembly / patching is available.
	#[serde(default)]
	pub assemble:         bool,
	/// Whether function stack-frame inspection and editing is available.
	#[serde(default)]
	pub stack_frames:     bool,
	/// Whether segment attribute editing is available.
	#[serde(default)]
	pub segment_edit:     bool,
	/// Whether local variable mapping (`map_lvar` / `unmap_lvar`) is available.
	#[serde(default)]
	pub lvar_mapping:     bool,
	/// Whether type libraries (TIL) listing and loading is available.
	#[serde(default)]
	pub type_libs:        bool,
	/// Whether FLIRT / library signature listing and application is available.
	#[serde(default)]
	pub signatures:       bool,
	/// Whether producing output files (`.asm`, `.lst`, `.c`, `.h`, `.map`,
	/// patched binary) is available.
	#[serde(default)]
	pub export_files:     bool,
	/// Whether functions can be sorted into folders.
	#[serde(default)]
	pub function_folders: bool,
}

/// Summary metadata for an opened binary / database.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryMeta {
	/// Backend serving this database (`None` during Tier-0 static pre-pass).
	#[serde(default)]
	pub backend:       Option<BackendId>,
	/// Backend version string (e.g. `"IDA 9.5"`).
	#[serde(default)]
	pub backend_label: String,
	/// Module / file name.
	#[serde(default)]
	pub module:        String,
	/// Container format (e.g. `"ELF64"`, `"Mach-O"`, `"PE32+"`,
	/// `"WebAssembly"`).
	#[serde(default)]
	pub format:        String,
	/// Normalized CPU architecture (`"x86_64"`, `"arm64"`, `"x86"`, `"arm"`,
	/// `"riscv64"`, ...).
	#[serde(default)]
	pub arch:          String,
	/// Pointer bitness (32 or 64).
	#[serde(default)]
	pub bitness:       u32,
	/// Endianness (`"little"` or `"big"`).
	#[serde(default)]
	pub endian:        String,
	/// Image base virtual address.
	#[serde(default)]
	pub base_ea:       u64,
	/// Lowest mapped virtual address.
	#[serde(default)]
	pub min_ea:        u64,
	/// Highest mapped virtual address (exclusive).
	#[serde(default)]
	pub max_ea:        u64,
	/// Primary entry point virtual address.
	#[serde(default)]
	pub entry_ea:      u64,
	/// Path to the backing database on disk, if any.
	#[serde(default)]
	pub db_path:       Option<String>,
	/// SHA-256 hex digest of the input binary, if available.
	#[serde(default)]
	pub sha256:        Option<String>,
	/// Available universal binary slices, if opened from a fat Mach-O.
	#[serde(default)]
	pub fat:           Option<FatSelection>,
	/// Feature capabilities of the current backend.
	#[serde(default)]
	pub capabilities:  BackendCapabilities,
	/// High-level item counts.
	#[serde(default)]
	pub counts:        BinaryCounts,
}

/// Item counts shown as tabular badges on navigator tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryCounts {
	/// Total functions.
	#[serde(default)]
	pub functions: u64,
	/// Total strings.
	#[serde(default)]
	pub strings:   u64,
	/// Total local types (structs/unions/enums/typedefs).
	#[serde(default)]
	pub types:     u64,
	/// Total imports.
	#[serde(default)]
	pub imports:   u64,
	/// Total exports / entry points.
	#[serde(default)]
	pub exports:   u64,
	/// Total segments / sections.
	#[serde(default)]
	pub segments:  u64,
	/// Total named locations (functions, data, imports, exports, labels).
	#[serde(default)]
	pub names:     u64,
	/// Total analysis problems reported by the backend.
	#[serde(default)]
	pub problems:  u64,
}

/// Classification of an address bucket in the top Navigation Band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavBandKind {
	/// Library / FLIRT / standard runtime function.
	LibraryFunc,
	/// Regular user/application function.
	RegularFunc,
	/// Decoded instruction outside a function.
	Instruction,
	/// Defined data item.
	Data,
	/// String literal.
	String,
	/// External / import thunk or IAT/GOT entry.
	External,
	/// Unexplored / undefined bytes.
	#[default]
	Unexplored,
	/// Unmapped address hole between segments.
	Hole,
}

/// One bucket in the horizontal Navigation Band.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavBandBucket {
	/// Classification color kind.
	pub kind:     NavBandKind,
	/// Start virtual address of this bucket.
	pub start_ea: u64,
	/// End virtual address of this bucket.
	pub end_ea:   u64,
}

/// Complete Navigation Band snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavBand {
	/// Minimum virtual address represented.
	#[serde(default)]
	pub min_ea:   u64,
	/// Maximum virtual address represented.
	#[serde(default)]
	pub max_ea:   u64,
	/// Ordered buckets covering `[min_ea, max_ea)`.
	#[serde(default)]
	pub buckets:  Vec<NavBandBucket>,
	/// Segment spans for overlay markers and hover labels.
	#[serde(default)]
	pub segments: Vec<SegmentInfo>,
}

/// Semantic kind for a syntax-highlighted token in disassembly or pseudocode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
	/// Plain punctuation / whitespace / default foreground.
	#[default]
	Plain,
	/// CPU instruction mnemonic (e.g. `mov`, `call`, `bl`).
	Mnemonic,
	/// Control-flow mnemonic (`jmp`, `je`, `ret`, `b.eq`, `call`).
	BranchMnemonic,
	/// CPU register (`rax`, `x0`, `rsp`).
	Register,
	/// Numeric immediate or offset (`0x2a`, `42`).
	Immediate,
	/// Code or data address literal (`0x401000`).
	Address,
	/// Function or data symbol name (`start`, `main`, `_printf`).
	Symbol,
	/// Imported / external symbol.
	Import,
	/// String literal or string reference preview.
	StringLit,
	/// Local variable or parameter in pseudocode.
	Variable,
	/// C keyword (`if`, `while`, `return`, `struct`).
	Keyword,
	/// Type name (`uint64_t`, `size_t`, `MyStruct`).
	TypeName,
	/// Struct/union member name (`.field`, `->next`).
	Field,
	/// Comment text.
	Comment,
	/// Label definition (`loc_401020:`).
	Label,
	/// Segment/directive keyword (`public`, `ends`, `db`, `dq`).
	Directive,
	/// Punctuation / operators (`+`, `[`, `]`, `,`, `;`).
	Punctuation,
}

/// One interactive, syntax-colored token within a disassembly or pseudocode
/// line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
	/// Rendered text of this token.
	pub text:      String,
	/// Semantic token class for theme styling and highlight matching.
	#[serde(default)]
	pub kind:      TokenKind,
	/// Optional navigation target address (clicking/Enter jumps here).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub target:    Option<u64>,
	/// Optional identifier key used for same-token highlighting (e.g.
	/// `"reg:rax"`, `"lvar:v3"`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ident:     Option<String>,
	/// Optional 0-based operand index on disassembly instructions so operand
	/// actions (`H`/`Q`/`B`/`R`/`O`/`T`/`M`/`K`) target the clicked operand.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub op_index:  Option<u8>,
	/// Optional local variable name on decompiler pseudocode tokens.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lvar_name: Option<String>,
}

/// Structural kind of a row in the infinite-scroll linear disassembly view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinearRowKind {
	/// Segment boundary header banner.
	SegmentHeader,
	/// Function header / prototype banner.
	FunctionHeader,
	/// Anterior comment / extra line above an address.
	Anterior,
	/// Label line (`loc_401000:`).
	Label,
	/// Disassembled instruction.
	#[default]
	Instruction,
	/// Defined data item (`db`, `dd`, `dq`, struct, string).
	Data,
	/// Folded run of unexplored / zero bytes.
	Folded,
	/// Posterior comment line below an address.
	Posterior,
	/// Blank visual separator row.
	Blank,
}

/// One row in the virtualized infinite-scroll linear disassembly view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisasmLine {
	/// Global virtual row index in `[0, total_rows)`.
	#[serde(default)]
	pub row_idx:    u64,
	/// Virtual address associated with this row.
	#[serde(default)]
	pub ea:         u64,
	/// Segment name prefix (e.g. `".text"`, `"LOAD"`).
	#[serde(default)]
	pub seg:        String,
	/// Structural row kind.
	#[serde(default)]
	pub kind:       LinearRowKind,
	/// Raw instruction/data bytes as lowercase hex (e.g. `"48 89 e5"`).
	#[serde(default)]
	pub bytes:      String,
	/// Byte length of the underlying item (0 for banner/comment rows).
	#[serde(default)]
	pub size:       u32,
	/// Optional label defined at this row.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub label:      Option<String>,
	/// Semantic tokens forming the instruction / data / header body.
	#[serde(default)]
	pub tokens:     Vec<Token>,
	/// Optional inline/repeatable comment at the right edge.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub comment:    Option<String>,
	/// Number of incoming xrefs to this EA (rendered as a compact clickable
	/// badge).
	#[serde(default)]
	pub xref_count: u32,
	/// Optional intra-function branch target EA (for drawing flow arrows in the
	/// gutter).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub branch_to:  Option<u64>,
	/// Whether this branch is conditional.
	#[serde(default)]
	pub is_cond:    bool,
	/// Whether this instruction is a call.
	#[serde(default)]
	pub is_call:    bool,
	/// Whether bytes at this EA were patched.
	#[serde(default)]
	pub patched:    bool,
	/// Optional `0xRRGGBB` user item color.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub color:      Option<u32>,
}

/// Virtual-row mapping summary for infinite-scroll disassembly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearMetrics {
	/// Total virtual rows across the entire binary.
	#[serde(default)]
	pub total_rows: u64,
	/// Per-segment virtual row ranges.
	#[serde(default)]
	pub segments:   Vec<LinearSegmentSpan>,
}

/// Mapping between one segment's EA range and its virtual row range.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearSegmentSpan {
	/// Segment name.
	pub name:      String,
	/// Segment start EA.
	pub start_ea:  u64,
	/// Segment end EA (exclusive).
	pub end_ea:    u64,
	/// First virtual row index of this segment.
	pub start_row: u64,
	/// Number of virtual rows in this segment.
	pub row_count: u64,
}

/// Windowed slice of linear disassembly rows returned by `linear_slice`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearSlice {
	/// Starting row index.
	#[serde(default)]
	pub start_row:  u64,
	/// Total rows currently in the linear address space.
	#[serde(default)]
	pub total_rows: u64,
	/// Rows in this window.
	#[serde(default)]
	pub rows:       Vec<DisasmLine>,
}

/// Edge classification in a Control-Flow Graph (CFG).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CfgEdgeKind {
	/// Conditional branch taken (green `--ok`).
	True,
	/// Conditional branch fallthrough / not taken (red `--bad`).
	False,
	/// Unconditional jump or normal fallthrough (muted `--t3`).
	#[default]
	Unconditional,
	/// Switch / jump-table case edge.
	Switch,
	/// Indirect / call / proximity edge.
	Indirect,
}

/// One basic block inside a function CFG.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CfgBlock {
	/// Dense block index (`0..blocks.len()`).
	pub id:       u32,
	/// Start EA of the basic block.
	pub start_ea: u64,
	/// End EA (exclusive) of the basic block.
	pub end_ea:   u64,
	/// Optional block header label (e.g. `"loc_401050"`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub label:    Option<String>,
	/// Tokenized disassembly lines inside this basic block.
	#[serde(default)]
	pub lines:    Vec<DisasmLine>,
}

/// Directed control-flow edge between two basic blocks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CfgEdge {
	/// Source basic block id.
	pub from:  u32,
	/// Destination basic block id.
	pub to:    u32,
	/// Semantic edge kind.
	#[serde(default)]
	pub kind:  CfgEdgeKind,
	/// Optional short edge label (e.g. switch case `"case 3"`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub label: Option<String>,
}

/// Control-Flow Graph for one function.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CfgGraph {
	/// Function start EA.
	#[serde(default)]
	pub func_ea:   u64,
	/// Function name.
	#[serde(default)]
	pub func_name: String,
	/// Entry basic block id.
	#[serde(default)]
	pub entry_id:  u32,
	/// Basic blocks.
	#[serde(default)]
	pub blocks:    Vec<CfgBlock>,
	/// Directed edges.
	#[serde(default)]
	pub edges:     Vec<CfgEdge>,
}

/// Node in a Call Graph or Xrefs Proximity Graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProximityNode {
	/// Dense node id.
	pub id:        u32,
	/// Effective address of the function or symbol.
	pub ea:        u64,
	/// Display name.
	pub name:      String,
	/// Kind label (`"func"`, `"import"`, `"string"`, `"data"`).
	#[serde(default)]
	pub kind:      String,
	/// Whether this node is the focal root of the graph.
	#[serde(default)]
	pub is_center: bool,
}

/// Call Graph / Xrefs Proximity Graph.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProximityGraph {
	/// Center EA.
	#[serde(default)]
	pub center_ea: u64,
	/// Graph nodes.
	#[serde(default)]
	pub nodes:     Vec<ProximityNode>,
	/// Directed edges.
	#[serde(default)]
	pub edges:     Vec<CfgEdge>,
}

/// One syntax-highlighted line of decompiled pseudocode / IL.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PseudoLine {
	/// 0-based line number.
	#[serde(default)]
	pub line:   u32,
	/// Primary EA associated with this line, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ea:     Option<u64>,
	/// Syntax tokens on this line.
	#[serde(default)]
	pub tokens: Vec<Token>,
}

/// Bidirectional span mapping between an EA and a pseudocode line/column range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PseudoEaSpan {
	/// Instruction virtual address.
	pub ea:        u64,
	/// 0-based pseudocode line index.
	pub line:      u32,
	/// Start character column on `line`.
	pub col_start: u32,
	/// End character column (exclusive) on `line`.
	pub col_end:   u32,
}

/// Local variable or parameter reported by the decompiler / stack frame
/// analyzer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalVarInfo {
	/// Variable name (e.g. `"a1"`, `"v4"`, `"buf"`).
	pub name:         String,
	/// C type string (e.g. `"int64_t"`, `"char *"`).
	#[serde(default)]
	pub ty:           String,
	/// Storage location (e.g. `"rdi"`, `"[rbp-0x28]"`, `"stack+0x10"`).
	#[serde(default)]
	pub location:     String,
	/// Whether this variable is a function parameter.
	#[serde(default)]
	pub is_arg:       bool,
	/// Stack offset in bytes, if stack-allocated.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stack_off:    Option<i64>,
	/// Optional user comment attached to this local variable.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub comment:      Option<String>,
	/// Target variable name if this variable is mapped to another local
	/// variable.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mapped_to:    Option<String>,
	/// Whether the variable name was explicitly assigned by the user.
	#[serde(default)]
	pub is_user_name: bool,
	/// Whether the variable type was explicitly assigned by the user.
	#[serde(default)]
	pub is_user_type: bool,
}

/// Optional display and cache controls for `decompile_ex`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompileOptions {
	/// Hide explicit C type casts in pseudocode output (`\`).
	#[serde(default)]
	pub hide_casts:     bool,
	/// Collapse local variable declarations at the top of the function.
	#[serde(default)]
	pub collapse_decls: bool,
	/// Bypass backend decompiler cache and force fresh decompilation.
	#[serde(default)]
	pub no_cache:       bool,
}

/// Full decompiler output for one function.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompiledFunc {
	/// Function start EA.
	#[serde(default)]
	pub func_ea:   u64,
	/// Function name.
	#[serde(default)]
	pub func_name: String,
	/// Active representation level (`"pseudocode"`, `"hlil"`, `"mlil"`,
	/// `"llil"`, `"microcode"`).
	#[serde(default)]
	pub il_level:  String,
	/// Decompiled function signature / prototype.
	#[serde(default)]
	pub signature: String,
	/// Tokenized source lines.
	#[serde(default)]
	pub lines:     Vec<PseudoLine>,
	/// Bidirectional EA ↔ pseudocode location map.
	#[serde(default)]
	pub ea_map:    Vec<PseudoEaSpan>,
	/// Parameters and local variables.
	#[serde(default)]
	pub lvars:     Vec<LocalVarInfo>,
	/// Optional warning/notice (e.g. decompiler unavailable, showing fallback).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub notice:    Option<String>,
}

/// Function entry in the Functions navigator panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionInfo {
	/// Function start EA.
	pub ea:        u64,
	/// Function end EA (exclusive).
	#[serde(default)]
	pub end_ea:    u64,
	/// Raw symbol name.
	pub name:      String,
	/// Demangled name, when different from `name`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub demangled: Option<String>,
	/// Size in bytes.
	#[serde(default)]
	pub size:      u64,
	/// Segment name.
	#[serde(default)]
	pub seg:       String,
	/// Semantic flags (`"lib"`, `"thunk"`, `"noreturn"`, `"user"`).
	#[serde(default)]
	pub flags:     Vec<String>,
	/// Incoming xref count.
	#[serde(default)]
	pub xrefs:     u32,
	/// Folder holding the function (`"/net/http"`), unless it is at the root.
	/// Of several, the one whose functions were asked for, else the first.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub folder:    Option<String>,
}

impl FunctionInfo {
	/// Whether the function has a name of its own, not one made up from its
	/// address.
	pub fn is_named(&self) -> bool {
		self
			.name
			.strip_prefix("sub_")
			.is_none_or(|hex| u64::from_str_radix(hex, 16) != Ok(self.ea))
	}
}

/// Folder in the Functions navigator panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionFolder {
	/// Path from the root, e.g. `"/net/http"`.
	pub path:      String,
	/// Functions directly inside.
	#[serde(default)]
	pub functions: u64,
}

impl FunctionFolder {
	/// The folder's own name.
	pub fn name(&self) -> &str {
		self.path.rsplit('/').next().unwrap_or_default()
	}

	/// The path of the folder around `path` (`"/"` at the top).
	pub fn parent(path: &str) -> &str {
		match path.rsplit_once('/') {
			Some((parent, _)) if !parent.is_empty() => parent,
			_ => "/",
		}
	}
}

/// One entry of the function tree; several folders can list one function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionLink {
	/// Function EA.
	pub ea:     u64,
	/// Path of the folder holding this entry (`"/"` for the root).
	pub folder: String,
}

/// String literal entry in the Strings navigator panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringInfo {
	/// String EA.
	pub ea:       u64,
	/// Decoded UTF-8 preview/text.
	pub text:     String,
	/// Byte length in the binary.
	#[serde(default)]
	pub len:      u32,
	/// Encoding label (`"ascii"`, `"utf8"`, `"utf16le"`, `"utf16be"`,
	/// `"pascal"`).
	#[serde(default)]
	pub encoding: String,
	/// Segment name.
	#[serde(default)]
	pub seg:      String,
	/// Incoming xref count.
	#[serde(default)]
	pub xrefs:    u32,
}

/// Imported symbol entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportInfo {
	/// Import slot / thunk EA.
	pub ea:      u64,
	/// Imported library/module name.
	pub module:  String,
	/// Symbol name (or `#ordinal`).
	pub name:    String,
	/// Optional ordinal number.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ordinal: Option<u64>,
	/// Incoming xref count.
	#[serde(default)]
	pub xrefs:   u32,
}

/// Exported symbol / entry point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportInfo {
	/// Export EA.
	pub ea:        u64,
	/// Export name.
	pub name:      String,
	/// Optional ordinal.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ordinal:   Option<u64>,
	/// Optional forwarder target.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub forwarder: Option<String>,
}

/// Binary segment / section description.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentInfo {
	/// Segment name (e.g. `".text"`, `"__TEXT"`).
	pub name:        String,
	/// Start virtual address.
	pub start_ea:    u64,
	/// End virtual address (exclusive).
	pub end_ea:      u64,
	/// Corresponding file offset, if file-backed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub file_offset: Option<u64>,
	/// Permission string (`"r-x"`, `"rw-"`, `"r--"`).
	#[serde(default)]
	pub perm:        String,
	/// Segment class (`"CODE"`, `"DATA"`, `"BSS"`, `"CONST"`, `"EXTERN"`).
	#[serde(default)]
	pub class:       String,
	/// Segment bitness (16, 32, or 64).
	#[serde(default)]
	pub bitness:     u32,
}

/// Kind of a local type definition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeKind {
	/// `struct` composite type.
	#[default]
	Struct,
	/// `union` composite type.
	Union,
	/// `enum` integer constants.
	Enum,
	/// `typedef` alias or function prototype.
	Typedef,
}

/// Summary row for the Types navigator panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeSummary {
	/// Type name.
	pub name:         String,
	/// Struct / Union / Enum / Typedef.
	#[serde(default)]
	pub kind:         TypeKind,
	/// Byte size (0 for opaque/forward declarations).
	#[serde(default)]
	pub size:         u64,
	/// Byte alignment.
	#[serde(default)]
	pub align:        u32,
	/// Number of fields or enumerators.
	#[serde(default)]
	pub member_count: u32,
}

/// One member field of a struct/union or enumerator of an enum.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeMember {
	/// Field byte offset (or enumerator value for `TypeKind::Enum`).
	#[serde(default)]
	pub offset:  u64,
	/// Member or enumerator name.
	pub name:    String,
	/// Member C type string (empty for enum constants).
	#[serde(default)]
	pub ty:      String,
	/// Member byte size.
	#[serde(default)]
	pub size:    u64,
	/// Optional comment on this member.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub comment: Option<String>,
}

/// Detailed layout and C declaration of a local type.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeDetail {
	/// Type name.
	pub name:    String,
	/// Struct / Union / Enum / Typedef.
	#[serde(default)]
	pub kind:    TypeKind,
	/// Total size in bytes.
	#[serde(default)]
	pub size:    u64,
	/// Alignment in bytes.
	#[serde(default)]
	pub align:   u32,
	/// Full formatted C declaration.
	#[serde(default)]
	pub c_decl:  String,
	/// Expanded members / enumerators.
	#[serde(default)]
	pub members: Vec<TypeMember>,
}

/// One cross-reference entry (incoming or outgoing).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrefEntry {
	/// Referencing address (for `to`) or referenced target address (for `from`).
	pub ea:      u64,
	/// Enclosing function name, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub func:    Option<String>,
	/// Xref kind (`"call"`, `"jump"`, `"read"`, `"write"`, `"offset"`,
	/// `"data"`).
	#[serde(default)]
	pub kind:    String,
	/// One-line disassembly or symbol preview at `ea`.
	#[serde(default)]
	pub preview: String,
}

/// Cross-references to and from a target EA.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrefsResult {
	/// Queried target EA.
	#[serde(default)]
	pub ea:   u64,
	/// Symbol name at `ea`.
	#[serde(default)]
	pub name: String,
	/// Incoming references to `ea`.
	#[serde(default)]
	pub to:   Vec<XrefEntry>,
	/// Outgoing references from `ea` (or function body).
	#[serde(default)]
	pub from: Vec<XrefEntry>,
}

/// Contextual details for the right Inspector Sheet at a given EA.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EaInfo {
	/// Effective address.
	#[serde(default)]
	pub ea:          u64,
	/// File offset corresponding to `ea`, if file-backed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub file_offset: Option<u64>,
	/// Segment name.
	#[serde(default)]
	pub seg:         String,
	/// Symbol name at `ea`, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub name:        Option<String>,
	/// Demangled symbol name, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub demangled:   Option<String>,
	/// Enclosing function name, if inside a function.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub func_name:   Option<String>,
	/// Enclosing function start EA, if inside a function.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub func_ea:     Option<u64>,
	/// C type / prototype applied at `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ty:          Option<String>,
	/// Regular comment at `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub comment:     Option<String>,
	/// Repeatable comment at `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rpt_comment: Option<String>,
	/// Up to 16 raw bytes at `ea` for the Data Interpreter widget.
	#[serde(default)]
	pub raw_bytes:   Vec<u8>,
	/// Anterior extra comment lines above `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub anterior:    Option<String>,
	/// Posterior extra comment lines below `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub posterior:   Option<String>,
	/// Optional `0xRRGGBB` user item color at `ea`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub item_color:  Option<u32>,
	/// Optional raw backend function flags bitmask for the enclosing function.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub func_flags:  Option<u32>,
}

/// Paginated table result returned by `list_*` RPCs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct PagedList<T> {
	/// Total matching entries across all pages.
	#[serde(default)]
	pub total:  u64,
	/// Page offset.
	#[serde(default)]
	pub offset: u64,
	/// Items in this page.
	#[serde(default)]
	pub items:  Vec<T>,
}

impl<T> Default for PagedList<T> {
	fn default() -> Self {
		Self { total: 0, offset: 0, items: Vec::new() }
	}
}

/// Sort key for paginated list queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListSort {
	/// Sort by address ascending.
	#[default]
	Address,
	/// Sort by name/text ascending.
	Name,
	/// Sort by size/length descending.
	SizeDesc,
	/// Sort by xref count descending.
	XrefsDesc,
}

/// Operand display representation requested via
/// `H`/`Q`/`B`/`R`/`O`/`T`/`M`/`K`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperandRepr {
	/// Hexadecimal immediate (`H`).
	Hex,
	/// Signed/unsigned decimal.
	Decimal,
	/// Character constant (`R`).
	Char,
	/// Binary literal (`B`).
	Binary,
	/// Offset / pointer reference (`O`).
	Offset,
	/// Negate sign (`_`).
	Negate,
	/// Bitwise invert (`~`).
	Invert,
	/// Octal literal.
	Octal,
	/// Floating-point representation.
	Float,
	/// Toggle leading zeroes.
	LeadingZeroes,
	/// Stack variable reference (`K`).
	StackVar,
	/// Structure field offset (`T`).
	StructOffset,
	/// Symbolic enum constant (`M`).
	Enum,
	/// Manual operand text override (`Alt+F1`).
	Manual,
	/// Clear custom operand representation back to default.
	Clear,
}

/// String encoding for `make_string_ex` (`Alt+A`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StringEncoding {
	/// Null-terminated C / UTF-8 string.
	#[default]
	C,
	/// Little-endian UTF-16 string.
	Utf16Le,
	/// Big-endian UTF-16 string.
	Utf16Be,
	/// Little-endian UTF-32 string.
	Utf32Le,
	/// Big-endian UTF-32 string.
	Utf32Be,
	/// 1-byte length-prefixed Pascal string.
	Pascal1,
	/// 2-byte length-prefixed Pascal string.
	Pascal2,
	/// 4-byte length-prefixed Pascal string.
	Pascal4,
	/// Delphi length-prefixed string.
	Delphi,
}

/// Data item kind for `make_data_ex`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataKind {
	/// 8-bit byte (`db`).
	#[default]
	Byte,
	/// 16-bit word (`dw`).
	Word,
	/// 32-bit doubleword (`dd`).
	Dword,
	/// 64-bit quadword (`dq`).
	Qword,
	/// 128-bit octaword (`xmmword`).
	Oword,
	/// 32-bit IEEE 754 single-precision float.
	Float,
	/// 64-bit IEEE 754 double-precision float.
	Double,
	/// Alignment padding directive (`align`).
	Align,
	/// Named local structure instance (`Alt+Q`).
	Struct,
}

/// Item classification target for `find_next` navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindNextKind {
	/// Decoded code instruction (`Ctrl+C` / `Alt+C`).
	Code,
	/// Defined data item (`Ctrl+D`).
	Data,
	/// Any explored (code or data) item (`Ctrl+A`).
	Explored,
	/// Unexplored / undefined bytes (`Ctrl+U`).
	Unexplored,
	/// Code outside any function (`Ctrl+P`).
	NotFunction,
	/// Analysis problem / error (`Ctrl+E`).
	Error,
	/// Suspicious / marked address.
	Suspicious,
}

/// Produced output file kind for `export_file` (`File › Produce file`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportKind {
	/// Assembly listing (`.asm`).
	Asm,
	/// Full disassembly listing (`.lst`).
	Lst,
	/// Decompiled C source file (`.c`).
	C,
	/// Local types C header file (`.h`).
	Header,
	/// Linker / symbol map file (`.map`).
	Map,
	/// Binary executable with database patches applied.
	PatchedExe,
}

/// Named address entry for the Names navigator table (`Shift+F4`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameInfo {
	/// Virtual address of the named item.
	#[serde(default)]
	pub ea:        u64,
	/// Raw symbol name.
	pub name:      String,
	/// Demangled symbol name, if different from `name`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub demangled: Option<String>,
	/// Segment name.
	#[serde(default)]
	pub seg:       String,
	/// Name classification (`"func"`, `"data"`, `"import"`, `"export"`,
	/// `"label"`).
	#[serde(default)]
	pub kind:      String,
	/// Whether this name was explicitly set by the user.
	#[serde(default)]
	pub is_user:   bool,
	/// Whether this symbol is marked public / exported.
	#[serde(default)]
	pub is_public: bool,
}

/// Analysis problem entry for the Problems navigator table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemInfo {
	/// Virtual address where the problem occurred.
	#[serde(default)]
	pub ea:          u64,
	/// Problem category label (e.g. `"NOBASE"`, `"BADSTACK"`, `"JUMP"`).
	#[serde(default)]
	pub kind:        String,
	/// Human-readable description of the problem.
	#[serde(default)]
	pub description: String,
	/// Enclosing segment name.
	#[serde(default)]
	pub seg:         String,
}

/// Type library (TIL) entry for the Type Libraries panel (`Shift+F11`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeLibInfo {
	/// Type library name (e.g. `"gnulnx_x64"`, `"macosx64"`).
	pub name:        String,
	/// Human-readable description.
	#[serde(default)]
	pub description: String,
	/// Whether this type library is currently loaded into the database.
	#[serde(default)]
	pub loaded:      bool,
	/// Number of types provided by this library.
	#[serde(default)]
	pub types_count: u64,
}

/// FLIRT / library signature entry for the Signatures panel (`Shift+F5`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureInfo {
	/// Signature file / identifier name.
	pub name:    String,
	/// Library display description.
	#[serde(default)]
	pub library: String,
	/// Number of matched library functions.
	#[serde(default)]
	pub matches: u64,
	/// Current state (e.g. `"applied"`, `"planned"`, `"available"`).
	#[serde(default)]
	pub state:   String,
}

/// One variable or special slot inside a function stack frame (`Ctrl+K`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackVarInfo {
	/// Signed byte offset relative to the frame pointer / saved return address.
	#[serde(default)]
	pub offset:     i64,
	/// Variable size in bytes.
	#[serde(default)]
	pub size:       u32,
	/// Variable name (e.g. `"var_18"`, `"arg_0"`, `" s"`, `" r"`).
	pub name:       String,
	/// C type string.
	#[serde(default)]
	pub ty:         String,
	/// Whether this slot is a stack-passed argument.
	#[serde(default)]
	pub is_arg:     bool,
	/// Whether this slot is a special frame entry (saved regs / return address).
	#[serde(default)]
	pub is_special: bool,
	/// Optional comment on this stack slot.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub comment:    Option<String>,
}

/// Complete stack frame layout for a function (`get_stack_frame`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackFrameInfo {
	/// Function start EA.
	#[serde(default)]
	pub func_ea:         u64,
	/// Function name.
	#[serde(default)]
	pub func_name:       String,
	/// Total frame size in bytes.
	#[serde(default)]
	pub frame_size:      u64,
	/// Local variables area size in bytes.
	#[serde(default)]
	pub lvars_size:      u64,
	/// Saved registers area size in bytes.
	#[serde(default)]
	pub saved_regs_size: u64,
	/// Stack arguments area size in bytes.
	#[serde(default)]
	pub args_size:       u64,
	/// Ordered stack variables and special slots.
	#[serde(default)]
	pub vars:            Vec<StackVarInfo>,
}

/// Recursive node in an expanded Cross-References Tree (`Shift+X`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrefTreeNode {
	/// Effective address of this node.
	#[serde(default)]
	pub ea:        u64,
	/// Symbol or function display name.
	#[serde(default)]
	pub name:      String,
	/// Edge/reference kind leading to this node (e.g. `"root"`, `"call"`,
	/// `"jump"`, `"read"`, `"write"`, `"data"`).
	#[serde(default)]
	pub kind:      String,
	/// Tree depth from root (`0` for root).
	#[serde(default)]
	pub depth:     u32,
	/// Child cross-reference nodes.
	#[serde(default)]
	pub children:  Vec<Self>,
	/// Whether further descendants were truncated by depth or cycle limits.
	#[serde(default)]
	pub truncated: bool,
}

/// Result of evaluating an address/integer expression (`eval_expr`, `?`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalExprResult {
	/// Original expression string.
	#[serde(default)]
	pub expr:   String,
	/// Whether evaluation succeeded.
	#[serde(default)]
	pub ok:     bool,
	/// Unsigned 64-bit result value.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value:  Option<u64>,
	/// Signed 64-bit interpretation of `value`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub signed: Option<i64>,
	/// Hexadecimal representation (e.g. `"0x401000"`).
	#[serde(default)]
	pub hex:    String,
	/// Unsigned decimal representation.
	#[serde(default)]
	pub dec:    String,
	/// Binary representation (e.g. `"0b101010"`).
	#[serde(default)]
	pub bin:    String,
	/// Octal representation (e.g. `"0o52"`).
	#[serde(default)]
	pub oct:    String,
	/// Printable ASCII byte preview.
	#[serde(default)]
	pub ascii:  String,
	/// Symbol or `symbol+0xoff` resolved at `value`, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub symbol: Option<String>,
	/// Error message when `ok` is `false`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error:  Option<String>,
}

/// Result of assembling an instruction at `ea` (`assemble`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssembleResult {
	/// Whether assembly succeeded.
	#[serde(default)]
	pub ok:    bool,
	/// Target virtual address.
	#[serde(default)]
	pub ea:    u64,
	/// Encoded machine-code bytes.
	#[serde(default)]
	pub bytes: Vec<u8>,
	/// Space-separated lowercase hex string of `bytes`.
	#[serde(default)]
	pub hex:   String,
	/// Error message when `ok` is `false`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

/// Result of producing an exported file (`export_file`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportResult {
	/// Whether export succeeded.
	#[serde(default)]
	pub ok:            bool,
	/// Destination path written.
	#[serde(default)]
	pub path:          String,
	/// Number of bytes written.
	#[serde(default)]
	pub bytes_written: u64,
	/// Optional status or error detail message.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message:       Option<String>,
}

/// Which UI caches should be invalidated after a mutation or REPL script.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidationScope {
	/// Linear disassembly chunks.
	Disasm,
	/// Control-flow graphs.
	Cfg,
	/// Decompiled pseudocode.
	Pseudo,
	/// Functions list.
	Functions,
	/// Function folders and what they hold.
	Folders,
	/// Strings list.
	Strings,
	/// Types list & details.
	Types,
	/// Imports / exports / segments.
	Tables,
	/// Hex bytes & patched-bytes list.
	Bytes,
	/// Navigation band.
	NavBand,
	/// Everything.
	All,
}

/// Result of a database mutation RPC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationResult {
	/// Affected EA, if applicable.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ea:          Option<u64>,
	/// Human-readable confirmation summary (for toast/status).
	#[serde(default)]
	pub summary:     String,
	/// Scopes that changed and should be refreshed.
	#[serde(default)]
	pub invalidated: Vec<InvalidationScope>,
}

/// Output of executing a Python snippet in the backend worker REPL (`exec`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
	/// Captured stdout + stderr.
	#[serde(default)]
	pub output:      String,
	/// `repr()` of trailing expression value, if any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value:       Option<String>,
	/// Traceback or error message, if execution failed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error:       Option<String>,
	/// Scopes to refresh after script execution.
	#[serde(default)]
	pub invalidated: Vec<InvalidationScope>,
}

/// Search query kind (`⌘F` / `Alt+B` / `Alt+I`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
	/// Text/regex across disassembly & symbols.
	Text,
	/// Hex byte pattern (supports `??` wildcards, e.g. `"48 8b ?? 24"`).
	Bytes,
	/// Immediate integer value (e.g. `0xdeadbeef`).
	Immediate,
}

/// One search result hit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
	/// Address of match.
	pub ea:      u64,
	/// Enclosing function or segment name.
	#[serde(default)]
	pub context: String,
	/// Preview snippet.
	#[serde(default)]
	pub preview: String,
}

/// One patched byte range tracked by the backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchedByte {
	/// Virtual address.
	pub ea:       u64,
	/// Original byte value.
	pub original: u8,
	/// Patched byte value.
	pub patched:  u8,
}

/// Raw bytes read from virtual memory (`read_bytes`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BytesChunk {
	/// Starting EA.
	#[serde(default)]
	pub ea:          u64,
	/// Raw byte values.
	#[serde(default)]
	pub bytes:       Vec<u8>,
	/// Optional starting file offset.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub file_offset: Option<u64>,
}

/// Provisioning / opening progress event streamed to the UI while starting up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
	/// Short phase label (e.g. `"Downloading Ghidra 12.2"`, `"Auto-analyzing
	/// binary"`).
	pub phase:   String,
	/// Optional detail line.
	#[serde(default)]
	pub detail:  String,
	/// Optional percentage `0..=100`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub percent: Option<u8>,
}

/// Laid-out CFG geometry produced by `lib/disasm/src/layout.rs`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CfgLayout {
	/// Total bounding width of the graph in page coordinates.
	pub width:  f64,
	/// Total bounding height of the graph in page coordinates.
	pub height: f64,
	/// Positioned basic-block rectangles (parallel to `CfgGraph::blocks` by
	/// `id`).
	pub nodes:  Vec<LayoutNode>,
	/// Routed orthogonal/polyline edges.
	pub edges:  Vec<LayoutEdge>,
}

/// Positioned basic block in page coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutNode {
	/// Basic block id (`CfgBlock::id`).
	pub id:     u32,
	/// Left x coordinate (px).
	pub x:      f64,
	/// Top y coordinate (px).
	pub y:      f64,
	/// Box width (px).
	pub width:  f64,
	/// Box height (px).
	pub height: f64,
	/// Sugiyama layer / rank index.
	pub layer:  u32,
}

/// Routed edge polyline in page coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutEdge {
	/// Source basic block id.
	pub from:    u32,
	/// Target basic block id.
	pub to:      u32,
	/// Semantic edge kind.
	pub kind:    CfgEdgeKind,
	/// Whether this edge was reversed as a cycle back-edge (renders dashed).
	pub is_back: bool,
	/// Ordered polyline vertices `(x, y)` from source bottom port to target top
	/// port.
	pub points:  Vec<(f64, f64)>,
	/// Optional short label.
	pub label:   Option<String>,
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn new_enums_serialize_snake_case_and_round_trip() {
		let encodings = [
			(StringEncoding::C, "\"c\""),
			(StringEncoding::Utf16Le, "\"utf16_le\""),
			(StringEncoding::Utf16Be, "\"utf16_be\""),
			(StringEncoding::Utf32Le, "\"utf32_le\""),
			(StringEncoding::Utf32Be, "\"utf32_be\""),
			(StringEncoding::Pascal1, "\"pascal1\""),
			(StringEncoding::Pascal2, "\"pascal2\""),
			(StringEncoding::Pascal4, "\"pascal4\""),
			(StringEncoding::Delphi, "\"delphi\""),
		];
		for (val, expected) in encodings {
			let s = serde_json::to_string(&val).unwrap();
			assert_eq!(s, expected);
			let back: StringEncoding = serde_json::from_str(&s).unwrap();
			assert_eq!(back, val);
		}

		let data_kinds = [
			(DataKind::Byte, "\"byte\""),
			(DataKind::Word, "\"word\""),
			(DataKind::Dword, "\"dword\""),
			(DataKind::Qword, "\"qword\""),
			(DataKind::Oword, "\"oword\""),
			(DataKind::Float, "\"float\""),
			(DataKind::Double, "\"double\""),
			(DataKind::Align, "\"align\""),
			(DataKind::Struct, "\"struct\""),
		];
		for (val, expected) in data_kinds {
			let s = serde_json::to_string(&val).unwrap();
			assert_eq!(s, expected);
			let back: DataKind = serde_json::from_str(&s).unwrap();
			assert_eq!(back, val);
		}

		let reprs = [
			(OperandRepr::Hex, "\"hex\""),
			(OperandRepr::Decimal, "\"decimal\""),
			(OperandRepr::Char, "\"char\""),
			(OperandRepr::Binary, "\"binary\""),
			(OperandRepr::Offset, "\"offset\""),
			(OperandRepr::Negate, "\"negate\""),
			(OperandRepr::Invert, "\"invert\""),
			(OperandRepr::Octal, "\"octal\""),
			(OperandRepr::Float, "\"float\""),
			(OperandRepr::LeadingZeroes, "\"leading_zeroes\""),
			(OperandRepr::StackVar, "\"stack_var\""),
			(OperandRepr::StructOffset, "\"struct_offset\""),
			(OperandRepr::Enum, "\"enum\""),
			(OperandRepr::Manual, "\"manual\""),
			(OperandRepr::Clear, "\"clear\""),
		];
		for (val, expected) in reprs {
			let s = serde_json::to_string(&val).unwrap();
			assert_eq!(s, expected);
			let back: OperandRepr = serde_json::from_str(&s).unwrap();
			assert_eq!(back, val);
		}

		let find_kinds = [
			(FindNextKind::Code, "\"code\""),
			(FindNextKind::Data, "\"data\""),
			(FindNextKind::Explored, "\"explored\""),
			(FindNextKind::Unexplored, "\"unexplored\""),
			(FindNextKind::NotFunction, "\"not_function\""),
			(FindNextKind::Error, "\"error\""),
			(FindNextKind::Suspicious, "\"suspicious\""),
		];
		for (val, expected) in find_kinds {
			let s = serde_json::to_string(&val).unwrap();
			assert_eq!(s, expected);
			let back: FindNextKind = serde_json::from_str(&s).unwrap();
			assert_eq!(back, val);
		}

		let export_kinds = [
			(ExportKind::Asm, "\"asm\""),
			(ExportKind::Lst, "\"lst\""),
			(ExportKind::C, "\"c\""),
			(ExportKind::Header, "\"header\""),
			(ExportKind::Map, "\"map\""),
			(ExportKind::PatchedExe, "\"patched_exe\""),
		];
		for (val, expected) in export_kinds {
			let s = serde_json::to_string(&val).unwrap();
			assert_eq!(s, expected);
			let back: ExportKind = serde_json::from_str(&s).unwrap();
			assert_eq!(back, val);
		}
	}

	#[test]
	fn legacy_worker_json_deserializes_with_defaults() {
		let caps: BackendCapabilities = serde_json::from_value(json!({
			"decompiler": true,
			"il_levels": ["pseudocode"],
			"undo": true,
			"patch_bytes": true,
			"edit_types": true,
			"python_repl": true
		}))
		.unwrap();
		assert!(caps.decompiler);
		assert!(!caps.microcode);
		assert!(!caps.assemble);
		assert!(!caps.stack_frames);
		assert!(!caps.segment_edit);
		assert!(!caps.lvar_mapping);
		assert!(!caps.type_libs);
		assert!(!caps.signatures);
		assert!(!caps.export_files);

		let tok: Token = serde_json::from_value(json!({
			"text": "rax",
			"kind": "register"
		}))
		.unwrap();
		assert_eq!(tok.op_index, None);
		assert_eq!(tok.lvar_name, None);

		let line: DisasmLine = serde_json::from_value(json!({
			"ea": 0x40_1000,
			"kind": "instruction"
		}))
		.unwrap();
		assert_eq!(line.color, None);

		let lvar: LocalVarInfo = serde_json::from_value(json!({
			"name": "v1",
			"ty": "int",
			"location": "eax",
			"is_arg": false
		}))
		.unwrap();
		assert_eq!(lvar.comment, None);
		assert_eq!(lvar.mapped_to, None);
		assert!(!lvar.is_user_name);
		assert!(!lvar.is_user_type);

		let counts: BinaryCounts = serde_json::from_value(json!({
			"functions": 10,
			"strings": 20,
			"types": 3,
			"imports": 4,
			"exports": 2,
			"segments": 5
		}))
		.unwrap();
		assert_eq!(counts.names, 0);
		assert_eq!(counts.problems, 0);

		let info: EaInfo = serde_json::from_value(json!({
			"ea": 0x40_1000,
			"seg": ".text"
		}))
		.unwrap();
		assert_eq!(info.anterior, None);
		assert_eq!(info.posterior, None);
		assert_eq!(info.item_color, None);
		assert_eq!(info.func_flags, None);
	}

	#[test]
	fn new_structs_round_trip() {
		let opts =
			DecompileOptions { hide_casts: true, collapse_decls: true, no_cache: false };
		assert_eq!(
			serde_json::from_str::<DecompileOptions>(&serde_json::to_string(&opts).unwrap()).unwrap(),
			opts
		);

		let name = NameInfo {
			ea:        0x40_1000,
			name:      String::from("main"),
			demangled: Some(String::from("int main()")),
			seg:       String::from(".text"),
			kind:      String::from("func"),
			is_user:   true,
			is_public: true,
		};
		assert_eq!(
			serde_json::from_str::<NameInfo>(&serde_json::to_string(&name).unwrap()).unwrap(),
			name
		);

		let problem = ProblemInfo {
			ea:          0x40_1200,
			kind:        String::from("BADSTACK"),
			description: String::from("negative sp value"),
			seg:         String::from(".text"),
		};
		assert_eq!(
			serde_json::from_str::<ProblemInfo>(&serde_json::to_string(&problem).unwrap()).unwrap(),
			problem
		);

		let til = TypeLibInfo {
			name:        String::from("gnulnx_x64"),
			description: String::from("GNU C x64"),
			loaded:      true,
			types_count: 1420,
		};
		assert_eq!(
			serde_json::from_str::<TypeLibInfo>(&serde_json::to_string(&til).unwrap()).unwrap(),
			til
		);

		let sig = SignatureInfo {
			name:    String::from("libc_x64"),
			library: String::from("glibc 2.38"),
			matches: 42,
			state:   String::from("applied"),
		};
		assert_eq!(
			serde_json::from_str::<SignatureInfo>(&serde_json::to_string(&sig).unwrap()).unwrap(),
			sig
		);

		let frame = StackFrameInfo {
			func_ea:         0x40_1000,
			func_name:       String::from("main"),
			frame_size:      0x40,
			lvars_size:      0x28,
			saved_regs_size: 0x08,
			args_size:       0x10,
			vars:            vec![StackVarInfo {
				offset:     -0x18,
				size:       8,
				name:       String::from("buf"),
				ty:         String::from("char *"),
				is_arg:     false,
				is_special: false,
				comment:    Some(String::from("input buffer")),
			}],
		};
		assert_eq!(
			serde_json::from_str::<StackFrameInfo>(&serde_json::to_string(&frame).unwrap()).unwrap(),
			frame
		);

		let tree = XrefTreeNode {
			ea:        0x40_1000,
			name:      String::from("main"),
			kind:      String::from("root"),
			depth:     0,
			children:  vec![XrefTreeNode {
				ea:        0x40_0f00,
				name:      String::from("_start"),
				kind:      String::from("call"),
				depth:     1,
				children:  Vec::new(),
				truncated: false,
			}],
			truncated: false,
		};
		assert_eq!(
			serde_json::from_str::<XrefTreeNode>(&serde_json::to_string(&tree).unwrap()).unwrap(),
			tree
		);

		let eval = EvalExprResult {
			expr:   String::from("0x401000 + 0x10"),
			ok:     true,
			value:  Some(0x40_1010),
			signed: Some(0x40_1010),
			hex:    String::from("0x401010"),
			dec:    String::from("4198416"),
			bin:    String::from("0b10000000001000000010000"),
			oct:    String::from("0o20010020"),
			ascii:  String::from("..@"),
			symbol: Some(String::from("main+0x10")),
			error:  None,
		};
		assert_eq!(
			serde_json::from_str::<EvalExprResult>(&serde_json::to_string(&eval).unwrap()).unwrap(),
			eval
		);

		let asm = AssembleResult {
			ok:    true,
			ea:    0x40_1000,
			bytes: vec![0x90],
			hex:   String::from("90"),
			error: None,
		};
		assert_eq!(
			serde_json::from_str::<AssembleResult>(&serde_json::to_string(&asm).unwrap()).unwrap(),
			asm
		);

		let exp = ExportResult {
			ok:            true,
			path:          String::from("/tmp/out.c"),
			bytes_written: 1024,
			message:       Some(String::from("exported 1 function")),
		};
		assert_eq!(
			serde_json::from_str::<ExportResult>(&serde_json::to_string(&exp).unwrap()).unwrap(),
			exp
		);
	}

	#[test]
	fn only_a_name_made_from_the_address_is_no_name() {
		let named = |name: &str| {
			let info = serde_json::json!({ "ea": 0x1400_u64, "name": name });
			serde_json::from_value::<FunctionInfo>(info)
				.unwrap()
				.is_named()
		};
		assert!(!named("sub_1400"));
		assert!(named("sub_1500"), "a kept name of a moved function");
		assert!(named("sub_total") && named("main"));
	}

	#[test]
	fn a_folder_knows_its_name_and_parent() {
		let folder = FunctionFolder { path: String::from("/net/http"), functions: 0 };
		assert_eq!(folder.name(), "http");
		assert_eq!(FunctionFolder::parent("/net/http"), "/net");
		assert_eq!(FunctionFolder::parent("/net"), "/");
	}
}

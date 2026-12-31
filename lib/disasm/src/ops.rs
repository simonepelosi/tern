//! High-level asynchronous operations, replies, and events between UI/daemon
//! callers and the `stencil-disasm` worker supervisor.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
	error::DisasmError,
	types::{
		AssembleResult, BackendConfig, BackendId, BinaryMeta, BytesChunk, CfgGraph, DataKind,
		DecompileOptions, DecompiledFunc, EaInfo, EvalExprResult, ExecResult, ExportInfo, ExportKind,
		ExportResult, FindNextKind, FunctionFolder, FunctionInfo, FunctionLink, ImportInfo,
		LinearMetrics, LinearSlice, ListSort, MutationResult, NameInfo, NavBand, OperandRepr,
		PagedList, PatchedByte, ProblemInfo, ProgressEvent, ProximityGraph, SearchHit, SearchKind,
		SegmentInfo, SignatureInfo, StackFrameInfo, StringEncoding, StringInfo, TypeDetail,
		TypeLibInfo, TypeSummary, XrefTreeNode, XrefsResult,
	},
};

/// Request submitted to a running [`crate::supervisor::DisasmSession`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DisasmOp {
	/// Fetch the Navigation Band across the mapped virtual address space.
	NavBand {
		/// Number of horizontal buckets to sample (e.g. 512).
		buckets: u32,
	},
	/// Fetch total virtual row count and per-segment row spans for infinite
	/// scroll.
	LinearMetrics,
	/// Fetch a contiguous window of linear disassembly rows starting at
	/// `start_row`.
	LinearSlice {
		/// 0-based virtual row index.
		start_row: u64,
		/// Number of rows to return.
		count:     u32,
	},
	/// Locate the virtual row index corresponding to effective address `ea`.
	LinearLocate {
		/// Effective address.
		ea: u64,
	},
	/// Fetch the Control-Flow Graph for the function containing `func_ea`.
	Cfg {
		/// Function EA (or any EA inside the function).
		func_ea: u64,
	},
	/// Fetch a Call Graph or Xrefs Proximity Graph around `ea`.
	CallGraph {
		/// Center EA.
		ea:    u64,
		/// Traversal depth (`1..=3`).
		depth: u32,
		/// `"both"`, `"callers"`, or `"callees"`.
		dir:   String,
	},
	/// Decompile the function containing `func_ea` (optionally at a specific IL
	/// level).
	Decompile {
		/// Function EA (or any EA inside the function).
		func_ea:  u64,
		/// Optional IL representation (`"pseudocode"`, `"microcode"`, `"hlil"`,
		/// `"mlil"`, `"llil"`).
		il_level: Option<String>,
	},
	/// Paginated, filterable Functions table.
	ListFunctions {
		/// Start item index.
		offset:     u64,
		/// Page size.
		limit:      u32,
		/// Optional case-insensitive substring/regex filter.
		filter:     Option<String>,
		/// Sort key.
		sort:       ListSort,
		/// Leave out functions named after their address.
		#[serde(default)]
		named_only: bool,
		/// Only what this folder holds directly (`"/"`: what no folder holds);
		/// `None` lists every function.
		#[serde(default)]
		folder:     Option<String>,
	},
	/// Every function folder, each parent before its children.
	ListFunctionFolders {
		/// Count only functions with a name of their own.
		named_only: bool,
	},
	/// Create a function folder and move `functions` into it.
	CreateFunctionFolder {
		/// Path from the root.
		path:      String,
		/// Entries to move.
		functions: Vec<FunctionLink>,
	},
	/// Rename or move a function folder.
	RenameFunctionFolder {
		/// Current path.
		path:     String,
		/// New path.
		new_path: String,
	},
	/// Delete a function folder, leaving what it holds in its parent.
	DeleteFunctionFolder {
		/// Path from the root.
		path: String,
	},
	/// Move functions into a folder (`"/"`: out of theirs).
	MoveFunctions {
		/// Entries to move.
		functions: Vec<FunctionLink>,
		/// Destination path.
		folder:    String,
	},
	/// Paginated, filterable Strings table.
	ListStrings {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
		/// Optional filter.
		filter: Option<String>,
		/// Sort key.
		sort:   ListSort,
	},
	/// Paginated, filterable Imports table.
	ListImports {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
		/// Optional filter.
		filter: Option<String>,
	},
	/// Paginated, filterable Exports table.
	ListExports {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
		/// Optional filter.
		filter: Option<String>,
	},
	/// All binary segments / sections.
	ListSegments,
	/// Paginated, filterable Local Types table.
	ListTypes {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
		/// Optional filter.
		filter: Option<String>,
	},
	/// Detailed field layout and C declaration for a named local type.
	TypeDetail {
		/// Type name.
		name: String,
	},
	/// Incoming and outgoing cross-references for `ea`.
	Xrefs {
		/// Effective address.
		ea: u64,
	},
	/// Read `size` raw bytes at virtual address `ea` for synchronized Hex View.
	ReadBytes {
		/// Start EA.
		ea:   u64,
		/// Byte count.
		size: u32,
	},
	/// Contextual address details for the right Inspector Sheet.
	EaInfo {
		/// Effective address.
		ea: u64,
	},
	/// Search binary by text, hex byte sequence, or immediate value.
	Search {
		/// Search kind.
		kind:  SearchKind,
		/// Search query.
		query: String,
		/// Maximum hits to return.
		limit: u32,
	},
	/// List all patched bytes recorded in the database.
	PatchedBytes,
	/// Rename symbol / function / global at `target` (hex EA string or symbol
	/// name).
	Rename {
		/// Target EA or symbol.
		target: String,
		/// New name.
		name:   String,
	},
	/// Rename a decompiler local variable or parameter inside `func_ea`.
	RenameLvar {
		/// Function EA.
		func_ea:  u64,
		/// Existing variable name.
		old_name: String,
		/// Replacement variable name.
		new_name: String,
	},
	/// Set a regular, repeatable, anterior, posterior, or pseudocode comment.
	Comment {
		/// Effective address.
		ea:         u64,
		/// Comment body (empty clears it).
		text:       String,
		/// Repeatable comment flag.
		repeatable: bool,
		/// Optional comment slot (`"regular"`, `"repeatable"`, `"anterior"`,
		/// `"posterior"`, `"pseudo"`).
		kind:       Option<String>,
	},
	/// Apply a C type or function prototype declaration at `target`.
	SetType {
		/// Target EA or symbol.
		target: String,
		/// C declaration string.
		decl:   String,
	},
	/// Add or update a local struct / union / enum / typedef from a C
	/// declaration.
	UpsertType {
		/// C declaration string.
		decl: String,
	},
	/// Delete a named local type.
	DeleteType {
		/// Type name.
		name: String,
	},
	/// Convert bytes at `ea` into code instructions (`C`).
	MakeCode {
		/// Effective address.
		ea: u64,
	},
	/// Convert bytes at `ea` into a data item of `size` bytes (1, 2, 4, or 8;
	/// `D`).
	MakeData {
		/// Effective address.
		ea:   u64,
		/// Data item width in bytes (`1`, `2`, `4`, `8`).
		size: u32,
	},
	/// Convert bytes at `ea` into a string literal (`A`).
	MakeString {
		/// Effective address.
		ea: u64,
	},
	/// Convert data at `ea` into an array of `count` elements.
	MakeArray {
		/// Effective address.
		ea:    u64,
		/// Element count.
		count: u32,
	},
	/// Undefine item at `ea` back to unexplored bytes (`U`).
	Undefine {
		/// Effective address.
		ea: u64,
	},
	/// Create a function starting at `ea` (`P`).
	MakeFunction {
		/// Effective address.
		ea: u64,
	},
	/// Change operand display representation (`H`/`R`/`O`).
	SetOperandRepr {
		/// Instruction EA.
		ea:       u64,
		/// 0-based operand index.
		op_index: u32,
		/// Desired representation.
		repr:     OperandRepr,
	},
	/// Patch raw bytes at `ea`.
	PatchBytes {
		/// Start EA.
		ea:    u64,
		/// Replacement byte values.
		bytes: Vec<u8>,
	},
	/// Undo the most recent database transaction.
	Undo,
	/// Redo the most recently undone database transaction.
	Redo,
	/// Execute a Python snippet in the worker's live REPL namespace.
	Exec {
		/// Python source code.
		code: String,
	},
	/// Persist database changes to disk (`⌘S`).
	Save,
	/// Close the worker cleanly (optionally saving first).
	Close {
		/// Whether to save dirty changes before exiting.
		save: bool,
	},
	/// Convert bytes at `ea` into a string with an explicit encoding and
	/// optional byte length (`Alt+A`).
	MakeStringEx {
		/// Effective address.
		ea:       u64,
		/// String encoding.
		encoding: StringEncoding,
		/// Optional explicit byte length.
		length:   Option<u32>,
	},
	/// Convert bytes at `ea` into typed data (`Byte`..`Struct`, `Alt+Q`).
	MakeDataEx {
		/// Effective address.
		ea:          u64,
		/// Data item kind.
		kind:        DataKind,
		/// Structure type name when `kind == DataKind::Struct`.
		struct_name: Option<String>,
		/// Optional element repeat count.
		count:       Option<u32>,
	},
	/// Change operand display representation with optional target (struct/enum
	/// name or manual text) and delta (`T`/`M`/`K`/`O`).
	SetOperandReprEx {
		/// Instruction EA.
		ea:       u64,
		/// 0-based operand index.
		op_index: u32,
		/// Desired representation.
		repr:     OperandRepr,
		/// Optional target struct/enum name or manual operand string.
		target:   Option<String>,
		/// Optional offset/struct delta.
		delta:    Option<i64>,
	},
	/// Delete the function containing `ea`.
	DeleteFunction {
		/// Function EA.
		ea: u64,
	},
	/// Edit function boundaries, flags, and color (`Alt+P`).
	EditFunction {
		/// Function EA.
		ea:       u64,
		/// Optional new function start EA.
		start_ea: Option<u64>,
		/// Optional new function end EA (exclusive).
		end_ea:   Option<u64>,
		/// Optional noreturn flag override.
		noreturn: Option<bool>,
		/// Optional library function flag override.
		library:  Option<bool>,
		/// Optional thunk function flag override.
		thunk:    Option<bool>,
		/// Optional `0xRRGGBB` function color (`0xffffffff` clears).
		color:    Option<u32>,
	},
	/// Set the end address of the function containing `ea` (`E`).
	SetFuncEnd {
		/// Function EA.
		ea:     u64,
		/// New end EA (exclusive).
		end_ea: u64,
	},
	/// Inspect the stack frame layout of the function containing `func_ea`
	/// (`Ctrl+K`).
	GetStackFrame {
		/// Function EA.
		func_ea: u64,
	},
	/// Rename a stack frame variable at `offset` in `func_ea`.
	RenameStackVar {
		/// Function EA.
		func_ea: u64,
		/// Signed frame offset.
		offset:  i64,
		/// New variable name.
		name:    String,
	},
	/// Set the C type declaration of a stack frame variable at `offset`.
	SetStackVarType {
		/// Function EA.
		func_ea: u64,
		/// Signed frame offset.
		offset:  i64,
		/// C type declaration string.
		decl:    String,
	},
	/// Set a user stack-pointer delta at `ea` inside `func_ea` (`Alt+K`).
	SetSpDelta {
		/// Function EA.
		func_ea: u64,
		/// Instruction EA.
		ea:      u64,
		/// Stack pointer delta in bytes.
		delta:   i64,
	},
	/// Rename a register within `func_ea` (`V`).
	RenameRegister {
		/// Function EA.
		func_ea: u64,
		/// Canonical register name (e.g. `"rax"`, `"x0"`).
		reg:     String,
		/// User alias name (empty clears).
		name:    String,
		/// Optional comment for the register alias.
		comment: Option<String>,
	},
	/// Decompile `func_ea` with extended display/cache options.
	DecompileEx {
		/// Function EA.
		func_ea:  u64,
		/// Optional IL representation (`"pseudocode"`, `"microcode"`, `"hlil"`,
		/// `"mlil"`, `"llil"`).
		il_level: Option<String>,
		/// Display and caching options.
		options:  DecompileOptions,
	},
	/// Set the C type of a decompiler local variable (`Y` in pseudocode).
	SetLvarType {
		/// Function EA.
		func_ea: u64,
		/// Local variable name.
		name:    String,
		/// C type declaration string.
		decl:    String,
	},
	/// Set a comment on a decompiler local variable.
	SetLvarComment {
		/// Function EA.
		func_ea: u64,
		/// Local variable name.
		name:    String,
		/// Comment body (empty clears).
		text:    String,
	},
	/// Map one decompiler local variable onto another (`=`).
	MapLvar {
		/// Function EA.
		func_ea:  u64,
		/// Source variable name to map away.
		src_name: String,
		/// Destination variable name to merge into.
		dst_name: String,
	},
	/// Remove an existing local variable mapping.
	UnmapLvar {
		/// Function EA.
		func_ea: u64,
		/// Mapped variable name.
		name:    String,
	},
	/// Force or clear the call prototype at `call_ea` inside `func_ea`.
	ForceCallType {
		/// Enclosing function EA.
		func_ea: u64,
		/// Call site EA.
		call_ea: u64,
		/// C call declaration (`None` clears forced call type).
		decl:    Option<String>,
	},
	/// Reset decompiler state / cache for `func_ea` (`F5` fresh).
	ResetDecompiler {
		/// Function EA.
		func_ea: u64,
	},
	/// Copy pseudocode comments into the disassembly listing for `func_ea`.
	CopyPseudoComments {
		/// Function EA.
		func_ea: u64,
	},
	/// Paginated, filterable Names table (`Shift+F4`).
	ListNames {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
		/// Optional case-insensitive filter.
		filter: Option<String>,
		/// Sort key.
		sort:   ListSort,
	},
	/// Paginated analysis Problems table.
	ListProblems {
		/// Start item index.
		offset: u64,
		/// Page size.
		limit:  u32,
	},
	/// List available and loaded type libraries (`Shift+F11`).
	ListTypeLibs,
	/// Load a named type library (`.til`) into the database.
	LoadTypeLib {
		/// Type library name.
		name: String,
	},
	/// List applied and available FLIRT / library signatures (`Shift+F5`).
	ListSignatures,
	/// Apply a named FLIRT / library signature file.
	ApplySignature {
		/// Signature file name.
		name: String,
	},
	/// Build an expanded recursive Cross-References tree (`Shift+X`).
	XrefTree {
		/// Root EA.
		ea:    u64,
		/// Traversal direction (`"to"`, `"from"`, or `"both"`).
		dir:   String,
		/// Maximum recursion depth.
		depth: u32,
	},
	/// Find the next/previous item matching `kind` from `ea`.
	FindNext {
		/// Starting EA.
		ea:       u64,
		/// Target item classification.
		kind:     FindNextKind,
		/// Search backward (`< ea`) when `true`, forward (`> ea`) when `false`.
		backward: bool,
	},
	/// Find the next/previous definition or use of register `reg` from `ea`.
	FindRegAccess {
		/// Starting EA.
		ea:       u64,
		/// Register name.
		reg:      String,
		/// Match register writes/definitions when `true`, reads/uses when
		/// `false`.
		find_def: bool,
		/// Search backward when `true`, forward when `false`.
		backward: bool,
	},
	/// Evaluate an integer/address/symbol expression (`?`).
	EvalExpr {
		/// Expression text.
		expr: String,
		/// Optional current EA (`$` / `here`).
		ea:   Option<u64>,
	},
	/// Assemble an instruction at `ea` and optionally patch the database.
	Assemble {
		/// Target instruction EA.
		ea:    u64,
		/// Assembly text (e.g. `"nop"`, `"xor eax, eax"`).
		text:  String,
		/// Apply assembled bytes to the database when `true`.
		patch: bool,
	},
	/// Revert patched bytes back to original bytes over `[ea, ea + size)`.
	RevertPatch {
		/// Start EA.
		ea:   u64,
		/// Byte count to revert.
		size: u32,
	},
	/// Set or clear (`None`) the `0xRRGGBB` user color of the item at `ea`.
	SetItemColor {
		/// Effective address.
		ea:    u64,
		/// Optional `0xRRGGBB` color (`None` resets to default).
		color: Option<u32>,
	},
	/// Edit segment name, class, or permissions at `ea`.
	EditSegment {
		/// Any EA inside the target segment.
		ea:    u64,
		/// Optional new segment name.
		name:  Option<String>,
		/// Optional new segment class (`"CODE"`, `"DATA"`, `"BSS"`, ...).
		class: Option<String>,
		/// Optional new permission string (`"r-x"`, `"rw-"`, ...).
		perms: Option<String>,
	},
	/// Rebase the entire loaded program by signed `delta` bytes.
	RebaseProgram {
		/// Signed address delta.
		delta: i64,
	},
	/// Trigger backend auto-analysis over the full program or `[start_ea,
	/// end_ea)`.
	Reanalyze {
		/// Optional range start EA.
		start_ea: Option<u64>,
		/// Optional range end EA (exclusive).
		end_ea:   Option<u64>,
	},
	/// Parse a C header file on disk and import its types into Local Types.
	LoadHeader {
		/// Path to the C header file.
		path: String,
	},
	/// Produce an output file (`.asm`, `.lst`, `.c`, `.h`, `.map`, or patched
	/// executable).
	ExportFile {
		/// Output file format.
		kind:    ExportKind,
		/// Destination file path.
		path:    String,
		/// Optional function EA (e.g. when exporting a single function's C
		/// pseudocode).
		func_ea: Option<u64>,
	},
	/// Execute a Python/IDC script file from disk in the worker (`Alt+F7`).
	RunScriptFile {
		/// Path to the script file.
		path: String,
	},
}

/// Typed reply payload for a completed [`DisasmOp`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum DisasmReply {
	/// Navigation band buckets and segments.
	NavBand(NavBand),
	/// Linear virtual-row metrics.
	LinearMetrics(LinearMetrics),
	/// Windowed linear disassembly rows.
	LinearSlice(LinearSlice),
	/// Virtual row index for a queried EA (`None` if out of range).
	LinearLocate(Option<u64>),
	/// Control-flow graph for a function.
	Cfg(CfgGraph),
	/// Call graph or xrefs proximity graph.
	CallGraph(ProximityGraph),
	/// Decompiled pseudocode / IL.
	Decompile(DecompiledFunc),
	/// Paginated functions list.
	Functions(PagedList<FunctionInfo>),
	/// Function folders.
	FunctionFolders(Vec<FunctionFolder>),
	/// Paginated strings list.
	Strings(PagedList<StringInfo>),
	/// Paginated imports list.
	Imports(PagedList<ImportInfo>),
	/// Paginated exports list.
	Exports(PagedList<ExportInfo>),
	/// All segments.
	Segments(Vec<SegmentInfo>),
	/// Paginated local types list.
	Types(PagedList<TypeSummary>),
	/// Local type layout & C declaration.
	TypeDetail(TypeDetail),
	/// Cross-references to & from an EA.
	Xrefs(XrefsResult),
	/// Raw virtual memory bytes.
	Bytes(BytesChunk),
	/// Contextual address details for inspector sheet.
	EaInfo(EaInfo),
	/// Search results.
	Search(Vec<SearchHit>),
	/// Patched bytes list.
	PatchedBytes(Vec<PatchedByte>),
	/// Database mutation outcome + invalidation hints.
	Mutation(MutationResult),
	/// Python REPL execution output.
	Exec(ExecResult),
	/// Database save confirmation.
	Saved {
		/// Saved database path.
		path: String,
	},
	/// Clean worker close confirmation.
	Closed,
	/// Function stack frame layout (`get_stack_frame`).
	StackFrame(StackFrameInfo),
	/// Paginated named addresses list (`list_names`).
	Names(PagedList<NameInfo>),
	/// Paginated analysis problems list (`list_problems`).
	Problems(PagedList<ProblemInfo>),
	/// Available and loaded type libraries (`list_type_libs`).
	TypeLibs(Vec<TypeLibInfo>),
	/// Available and applied FLIRT signatures (`list_signatures`).
	Signatures(Vec<SignatureInfo>),
	/// Expanded recursive cross-references tree (`xref_tree`).
	XrefTree(XrefTreeNode),
	/// Address returned by `find_next` or `find_reg_access` (`None` if not
	/// found).
	FoundEa(Option<u64>),
	/// Evaluated calculator expression result (`eval_expr`).
	EvalExpr(EvalExprResult),
	/// Assembled instruction result (`assemble`).
	Assemble(AssembleResult),
	/// Exported file summary (`export_file`).
	Export(ExportResult),
}

/// Parameters for opening a binary or database in a
/// [`crate::supervisor::DisasmSession`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenOptions {
	/// Path to the executable or `.i64`/`.idb`/`.bndb` database.
	pub path:       PathBuf,
	/// Optional universal Mach-O slice architecture (e.g. `"arm64"`,
	/// `"x86_64"`).
	pub slice_arch: Option<String>,
	/// Optional explicit backend override for this session.
	pub backend:    Option<BackendId>,
	/// Backend discovery & store configuration.
	pub config:     BackendConfig,
}

/// Events streamed from the background supervisor thread back to the UI/daemon.
#[derive(Debug)]
pub enum DisasmEvent {
	/// Provisioning, startup, or auto-analysis progress update.
	Progress(ProgressEvent),
	/// Backend worker finished opening and auto-analyzing the binary.
	Opened {
		/// Rich metadata reported by the backend.
		meta:  BinaryMeta,
		/// Whether the database has unsaved state (e.g. freshly analyzed).
		dirty: bool,
	},
	/// Backend failed to start or open the binary (UI stays in Tier-0 static
	/// mode).
	OpenFailed {
		/// Human-readable error message.
		message: String,
	},
	/// Answer to a previously submitted [`DisasmOp`] ticket.
	Reply {
		/// Ticket returned by `submit`.
		ticket: u64,
		/// Operation result.
		result: Result<DisasmReply, DisasmError>,
		/// Latest dirty flag reported by the worker.
		dirty:  bool,
	},
	/// Periodic or idle autosave completed.
	AutoSaved {
		/// Path saved.
		path: String,
	},
	/// Worker process exited unexpectedly.
	WorkerExited {
		/// Exit diagnostic message.
		message: String,
	},
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::types::StackVarInfo;

	#[test]
	fn new_disasm_ops_serde_round_trip() {
		let ops = vec![
			DisasmOp::MakeStringEx {
				ea:       0x1000,
				encoding: StringEncoding::Utf16Le,
				length:   Some(32),
			},
			DisasmOp::MakeDataEx {
				ea:          0x1020,
				kind:        DataKind::Struct,
				struct_name: Some(String::from("MyStruct")),
				count:       Some(4),
			},
			DisasmOp::SetOperandReprEx {
				ea:       0x1040,
				op_index: 1,
				repr:     OperandRepr::StructOffset,
				target:   Some(String::from("MyStruct")),
				delta:    Some(-8),
			},
			DisasmOp::DeleteFunction { ea: 0x1000 },
			DisasmOp::EditFunction {
				ea:       0x1000,
				start_ea: Some(0x1000),
				end_ea:   Some(0x1100),
				noreturn: Some(true),
				library:  Some(false),
				thunk:    Some(false),
				color:    Some(0x33_4455),
			},
			DisasmOp::SetFuncEnd { ea: 0x1000, end_ea: 0x1120 },
			DisasmOp::GetStackFrame { func_ea: 0x1000 },
			DisasmOp::RenameStackVar { func_ea: 0x1000, offset: -0x18, name: String::from("buf") },
			DisasmOp::SetStackVarType {
				func_ea: 0x1000,
				offset:  -0x18,
				decl:    String::from("char[16]"),
			},
			DisasmOp::SetSpDelta { func_ea: 0x1000, ea: 0x1010, delta: -0x20 },
			DisasmOp::RenameRegister {
				func_ea: 0x1000,
				reg:     String::from("rbx"),
				name:    String::from("ctx"),
				comment: Some(String::from("context ptr")),
			},
			DisasmOp::DecompileEx {
				func_ea:  0x1000,
				il_level: Some(String::from("pseudocode")),
				options:  DecompileOptions {
					hide_casts:     true,
					collapse_decls: false,
					no_cache:       true,
				},
			},
			DisasmOp::SetLvarType {
				func_ea: 0x1000,
				name:    String::from("v1"),
				decl:    String::from("size_t"),
			},
			DisasmOp::SetLvarComment {
				func_ea: 0x1000,
				name:    String::from("v1"),
				text:    String::from("loop counter"),
			},
			DisasmOp::MapLvar {
				func_ea:  0x1000,
				src_name: String::from("v2"),
				dst_name: String::from("v1"),
			},
			DisasmOp::UnmapLvar { func_ea: 0x1000, name: String::from("v2") },
			DisasmOp::ForceCallType {
				func_ea: 0x1000,
				call_ea: 0x1030,
				decl:    Some(String::from("int(const char *)")),
			},
			DisasmOp::ResetDecompiler { func_ea: 0x1000 },
			DisasmOp::CopyPseudoComments { func_ea: 0x1000 },
			DisasmOp::ListNames {
				offset: 0,
				limit:  100,
				filter: Some(String::from("main")),
				sort:   ListSort::Name,
			},
			DisasmOp::ListProblems { offset: 0, limit: 50 },
			DisasmOp::ListTypeLibs,
			DisasmOp::LoadTypeLib { name: String::from("gnulnx_x64") },
			DisasmOp::ListSignatures,
			DisasmOp::ApplySignature { name: String::from("libc_x64") },
			DisasmOp::XrefTree { ea: 0x1000, dir: String::from("to"), depth: 3 },
			DisasmOp::FindNext {
				ea:       0x1000,
				kind:     FindNextKind::Unexplored,
				backward: false,
			},
			DisasmOp::FindRegAccess {
				ea:       0x1000,
				reg:      String::from("rax"),
				find_def: true,
				backward: true,
			},
			DisasmOp::EvalExpr { expr: String::from("main + 0x10"), ea: Some(0x1000) },
			DisasmOp::Assemble { ea: 0x1000, text: String::from("nop"), patch: true },
			DisasmOp::RevertPatch { ea: 0x1000, size: 4 },
			DisasmOp::SetItemColor { ea: 0x1000, color: Some(0xff_aa00) },
			DisasmOp::EditSegment {
				ea:    0x1000,
				name:  Some(String::from(".code")),
				class: Some(String::from("CODE")),
				perms: Some(String::from("r-x")),
			},
			DisasmOp::RebaseProgram { delta: 0x1_0000 },
			DisasmOp::Reanalyze { start_ea: Some(0x1000), end_ea: Some(0x2000) },
			DisasmOp::LoadHeader { path: String::from("/tmp/defs.h") },
			DisasmOp::ExportFile {
				kind:    ExportKind::C,
				path:    String::from("/tmp/out.c"),
				func_ea: Some(0x1000),
			},
			DisasmOp::RunScriptFile { path: String::from("/tmp/fixup.py") },
		];

		for op in ops {
			let encoded = serde_json::to_string(&op).unwrap();
			let decoded: DisasmOp = serde_json::from_str(&encoded).unwrap();
			assert_eq!(decoded, op);
		}
	}

	#[test]
	fn new_disasm_replies_serde_round_trip() {
		// Internally tagged `DisasmReply` supports serde round-trip on all
		// struct-payload variants (sequence/primitive variants such as
		// `TypeLibs`, `Signatures`, and `FoundEa` mirror existing `Segments` and
		// `LinearLocate` and are decoded via `supervisor::decode_reply`).
		let replies = vec![
			DisasmReply::StackFrame(StackFrameInfo {
				func_ea: 0x1000,
				func_name: String::from("main"),
				vars: vec![StackVarInfo {
					offset: -8,
					size: 8,
					name: String::from("var_8"),
					..StackVarInfo::default()
				}],
				..StackFrameInfo::default()
			}),
			DisasmReply::Names(PagedList {
				total:  1,
				offset: 0,
				items:  vec![NameInfo {
					ea: 0x1000,
					name: String::from("main"),
					..NameInfo::default()
				}],
			}),
			DisasmReply::Problems(PagedList {
				total:  1,
				offset: 0,
				items:  vec![ProblemInfo {
					ea:          0x1004,
					kind:        String::from("JUMP"),
					description: String::from("unresolved indirect jump"),
					seg:         String::from(".text"),
				}],
			}),
			DisasmReply::XrefTree(XrefTreeNode {
				ea: 0x1000,
				name: String::from("main"),
				kind: String::from("root"),
				..XrefTreeNode::default()
			}),
			DisasmReply::EvalExpr(EvalExprResult {
				expr: String::from("0x10 + 4"),
				ok: true,
				value: Some(20),
				signed: Some(20),
				hex: String::from("0x14"),
				dec: String::from("20"),
				bin: String::from("0b10100"),
				oct: String::from("0o24"),
				..EvalExprResult::default()
			}),
			DisasmReply::Assemble(AssembleResult {
				ok:    true,
				ea:    0x1000,
				bytes: vec![0x90],
				hex:   String::from("90"),
				error: None,
			}),
			DisasmReply::Export(ExportResult {
				ok:            true,
				path:          String::from("/tmp/out.asm"),
				bytes_written: 256,
				message:       None,
			}),
		];

		for reply in replies {
			let encoded = serde_json::to_string(&reply).unwrap();
			let decoded: DisasmReply = serde_json::from_str(&encoded).unwrap();
			assert_eq!(decoded, reply);
		}

		// Verify sequence/option reply constructors hold payloads cleanly.
		let til = DisasmReply::TypeLibs(vec![TypeLibInfo {
			name: String::from("macosx64"),
			loaded: true,
			..TypeLibInfo::default()
		}]);
		assert!(matches!(til, DisasmReply::TypeLibs(v) if v.len() == 1));
		let sigs = DisasmReply::Signatures(vec![SignatureInfo {
			name: String::from("libc"),
			matches: 12,
			..SignatureInfo::default()
		}]);
		assert!(matches!(sigs, DisasmReply::Signatures(v) if v.len() == 1));
		assert_eq!(DisasmReply::FoundEa(Some(0x1080)), DisasmReply::FoundEa(Some(0x1080)));
		assert_eq!(DisasmReply::FoundEa(None), DisasmReply::FoundEa(None));
	}
}

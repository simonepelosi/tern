//! Right docked EA Inspector Sheet for `DisasmBlock`.
//!
//! Displays contextual information for `view.cursor_ea` in Tern's calm
//! `.gb-inspector` grammar:
//! 1. Address Summary (EA, Offset, Segment, Symbol/Demangled, Function + flags,
//!    quiet inline actions row)
//! 2. Comments & Type (inline display + subtle `+ Anterior` / `+ Posterior`)
//! 3. Stack Frame (`Ctrl+K`) + Decompiler Local Variables
//! 4. Cross-References & Interactive Recursive Xrefs Tree (`Shift+X`)
//! 5. Live Data Interpreter (`u8`..`u64`, `i8`..`i64`, `f32`, `f64`, UTF-8,
//!    UTF-16LE in LE & BE, click-to-copy on every value)

use stencil_disasm::{EaInfo, XrefEntry, XrefTreeNode};
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, ui};
use tern_icons::Icon;

use super::{ActiveModal, DisasmView, InspectorState, chord_label, chord_title};
use crate::{session::disasm::DisasmBlock, view::keymap::DisasmChord};

/// What the stack section says before its frame loads.
fn load_frame_hint() -> String {
	let keys = chord_label(DisasmChord::StackFrame);
	if keys.is_empty() {
		String::from("Load frame to inspect stack variables.")
	} else {
		format!("Load frame ({keys}) to inspect stack variables.")
	}
}

/// Maximum incoming/outgoing cross-references shown inline before linking to
/// the full `X` picker.
const MAX_INLINE_XREFS: usize = 12;

/// Maximum recursive Xref tree nodes rendered to keep inspector layout crisp.
const MAX_XREF_TREE_NODES: usize = 128;

/// IDA standard function flag bit: `FUNC_NORET`.
const FUNC_FLAG_NORET: u32 = 0x01;
/// IDA standard function flag bit: `FUNC_LIB`.
const FUNC_FLAG_LIB: u32 = 0x04;
/// IDA standard function flag bit: `FUNC_THUNK`.
const FUNC_FLAG_THUNK: u32 = 0x80;

#[derive(Clone)]
enum InspAct {
	Close,
	ToggleBookmark(u64),
	Jump(u64),
	EditFunction(u64),
	OpenRename { target: String, lvar_func: Option<u64>, old_name: String },
	OpenSetType { ea: u64, value: String },
	OpenComment { ea: u64, repeatable: bool, kind: Option<String>, value: String },
	OpenNamedComment(u64, &'static str),
	OpenXrefs(u64, bool),
	LoadStackFrame(u64),
	RenameStackVar { func_ea: u64, offset: i64, name: String },
	SetStackVarType { func_ea: u64, offset: i64, decl: String },
	SetLvarType { func_ea: u64, name: String, decl: String },
	SetLvarComment { func_ea: u64, name: String, text: String },
	MapLvar { func_ea: u64, src_name: String },
	LoadXrefTree(u64, &'static str),
	CopyText(String, String),
}

#[derive(Clone, Default)]
struct AddrSummaryData {
	ea:            u64,
	ea_fmt:        String,
	file_off_str:  String,
	seg_name:      String,
	seg_perm:      Option<String>,
	sym_name:      Option<String>,
	demangled:     Option<String>,
	func_name:     Option<String>,
	func_ea:       Option<u64>,
	is_noret:      bool,
	is_lib:        bool,
	is_thunk:      bool,
	is_bookmarked: bool,
	cur_name:      String,
	cur_ty:        String,
	cur_cmt:       String,
}

#[derive(Clone, Default)]
struct CommentsData {
	ea:   u64,
	ty:   Option<String>,
	ant:  Option<String>,
	reg:  Option<String>,
	rpt:  Option<String>,
	post: Option<String>,
}

#[derive(Clone)]
struct StackVarData {
	offset:     i64,
	off_str:    String,
	name:       String,
	ty:         String,
	is_arg:     bool,
	is_special: bool,
	tip:        String,
}

#[derive(Clone)]
struct StackSectionData {
	target_fea: u64,
	has_loaded: bool,
	summary:    Option<String>,
	func_ea:    u64,
	vars:       Vec<StackVarData>,
}

#[derive(Clone)]
struct LvarData {
	name:   String,
	ty:     String,
	loc:    String,
	cmt:    String,
	is_arg: bool,
	tip:    String,
}

#[derive(Clone)]
struct XrefRowData {
	ea:       u64,
	kind_str: String,
	kind_cls: &'static str,
	label:    String,
	ea_str:   String,
	tip:      String,
}

#[derive(Clone, Default)]
struct XrefsData {
	ea:       u64,
	to_len:   usize,
	from_len: usize,
	loaded:   bool,
	incoming: Vec<XrefRowData>,
	outgoing: Vec<XrefRowData>,
}

#[derive(Clone)]
struct XrefTreeRowData {
	ea:        u64,
	indent_px: f32,
	kind_cls:  &'static str,
	kind_str:  String,
	label:     String,
	ea_str:    String,
	tip:       String,
	truncated: bool,
}

#[derive(Clone)]
enum InterpRowData {
	Single {
		ty:    &'static str,
		val:   String,
		label: &'static str,
	},
	Pair {
		ty:       &'static str,
		le:       String,
		be:       String,
		label_le: String,
		label_be: String,
	},
}

#[derive(Clone, Default)]
struct InterpData {
	is_be:       bool,
	endian_lbl:  &'static str,
	hex_preview: Option<String>,
	rows:        Vec<InterpRowData>,
}

#[derive(Clone, Default)]
struct InspectorProps {
	ea:               u64,
	ea_str:           String,
	addr:             AddrSummaryData,
	comments:         CommentsData,
	stack:            Option<StackSectionData>,
	lvars_func_ea:    u64,
	lvars:            Vec<LvarData>,
	xrefs:            XrefsData,
	xref_tree_from:   bool,
	xref_tree_loaded: bool,
	xref_tree_rows:   Vec<XrefTreeRowData>,
	interp:           InterpData,
}

struct InspectorPane;

impl RetainedComponent for InspectorPane {
	type Action = std::convert::Infallible;
	type Props<'a> = InspectorProps;
	type State = InspectorProps;

	fn mount(doc: &mut Document, parent: NodeId, props: InspectorProps) -> (NodeId, InspectorProps) {
		let root = doc.create(Tag::Aside);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut InspectorProps, props: InspectorProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, p: &mut InspectorProps) {
		let has_cmts = p.comments.ty.is_some()
			|| p.comments.ant.is_some()
			|| p.comments.reg.is_some()
			|| p.comments.rpt.is_some()
			|| p.comments.post.is_some();

		ui!(patch doc, root =>
			<aside class="da-sheet" aria-label="Address Inspector">
				<header class="da-sheet-head">
					<span class="da-sheet-title">{stencil_i18n::tr!("disasm.inspector")}</span>
					<span class="da-sheet-ea">{p.ea_str.clone()}</span>
					<button class="da-ic-btn da-sheet-close" title={stencil_i18n::tr!("disasm.close_inspector_shortcut")}
						aria-label={stencil_i18n::tr!("disasm.close_inspector")}
						on:click={InspAct::Close}>
						<i:x/>
					</button>
				</header>
				<div class="da-sheet-body">
					<section class="da-insp-sec">
						<div class="da-insp-head">
							<span>{stencil_i18n::tr!("disasm.address")}</span>
							<button class="da-insp-icon" class:on={p.addr.is_bookmarked}
								title={stencil_i18n::tr!("disasm.toggle_bookmark_m")} aria-label={stencil_i18n::tr!("disasm.toggle_bookmark")}
								on:click={InspAct::ToggleBookmark(p.addr.ea)}>
								<i:star/>
							</button>
						</div>
						<div class="da-kv">
							<div class="da-kv-row">
								<span class="da-kv-k">{"EA"}</span>
								<span class="da-kv-v da-mono da-sel">{p.addr.ea_fmt.clone()}</span>
							</div>
							<div class="da-kv-row">
								<span class="da-kv-k">{"Offset"}</span>
								<span class="da-kv-v da-mono da-sel">{p.addr.file_off_str.clone()}</span>
							</div>
							<div class="da-kv-row">
								<span class="da-kv-k">{"Segment"}</span>
								<span class="da-kv-v da-kv-inline">
									{p.addr.seg_name.clone()}
									if let Some(ref perm) = p.addr.seg_perm {
										<span class="da-chip">{perm.clone()}</span>
									}
								</span>
							</div>
							if let Some(ref sym) = p.addr.sym_name {
								<div class="da-kv-row">
									<span class="da-kv-k">{"Symbol"}</span>
									<span class="da-kv-v da-mono da-sel" title={sym.clone()}>{sym.clone()}</span>
								</div>
							}
							if let Some(ref dem) = p.addr.demangled {
								<div class="da-kv-row">
									<span class="da-kv-k">{"Demangled"}</span>
									<span class="da-kv-v da-sel" title={dem.clone()}>{dem.clone()}</span>
								</div>
							}
							if let Some(ref fname) = p.addr.func_name {
								<div class="da-kv-row">
									<span class="da-kv-k">{"Function"}</span>
									if let Some(fea) = p.addr.func_ea {
										<span class="da-kv-v da-link" title={fname.clone()}
											on:click={InspAct::Jump(fea)}>{fname.clone()}</span>
									} else {
										<span class="da-kv-v da-link" title={fname.clone()}>{fname.clone()}</span>
									}
								</div>
							}
							if p.addr.is_noret || p.addr.is_lib || p.addr.is_thunk {
								<div class="da-kv-row">
									<span class="da-kv-k">{"Flags"}</span>
									<span class="da-row-chips">
										if p.addr.is_noret {
											<span class="da-chip da-perm-w">{"noret"}</span>
										}
										if p.addr.is_lib {
											<span class="da-chip da-perm-x">{"lib"}</span>
										}
										if p.addr.is_thunk {
											<span class="da-chip">{"thunk"}</span>
										}
									</span>
								</div>
							}
						</div>
						<div class="da-insp-links">
							<button class="da-insp-link" title="Rename symbol (N)"
								on:click={InspAct::OpenRename {
									target: format!("0x{:x}", p.addr.ea),
									lvar_func: None,
									old_name: p.addr.cur_name.clone(),
								}}>{stencil_i18n::tr!("files_carly.files_phone_acts.rename")}</button>
							<button class="da-insp-link" title="Set C type or prototype (Y)"
								on:click={InspAct::OpenSetType {
									ea: p.addr.ea,
									value: p.addr.cur_ty.clone(),
								}}>{"Type"}</button>
							<button class="da-insp-link" title={stencil_i18n::tr!("disasm.edit_comment")}
								on:click={InspAct::OpenComment {
									ea: p.addr.ea,
									repeatable: false,
									kind: None,
									value: p.addr.cur_cmt.clone(),
								}}>{stencil_i18n::tr!("disasm.comment")}</button>
							<button class="da-insp-link" title="Open Cross-References (X)"
								on:click={InspAct::OpenXrefs(p.addr.ea, false)}>{"Xrefs"}</button>
							if let Some(fea) = p.addr.func_ea {
								<button class="da-insp-link" title={chord_title("Edit function bounds and attributes", DisasmChord::EditFunction)}
									on:click={InspAct::EditFunction(fea)}>{stencil_i18n::tr!("disasm.edit")}</button>
							}
						</div>
					</section>

					<section class="da-insp-sec">
						<div class="da-insp-head">
							<span>{"Comments & Type"}</span>
							<div class="da-insp-head-acts">
								<button class="da-insp-link" title="Edit anterior comment lines above EA (I)"
									on:click={InspAct::OpenNamedComment(p.comments.ea, "anterior")}>{"+ Anterior"}</button>
								<button class="da-insp-link" title={chord_title("Edit posterior comment lines below EA", DisasmChord::PosteriorComment)}
									on:click={InspAct::OpenNamedComment(p.comments.ea, "posterior")}>{"+ Posterior"}</button>
							</div>
						</div>
						<div class="da-insp-stack">
							if !has_cmts {
								<div class="da-insp-muted">{"No type or comments at this address."}</div>
							} else {
								if let Some(ref ty) = p.comments.ty {
									<div class="da-insp-item">
										<span class="da-insp-sub">{"Type"}</span>
										<pre class="da-insp-code da-mono da-sel" title="Double-click to edit type (Y)"
											on:dblclick={InspAct::OpenSetType {
												ea: p.comments.ea,
												value: ty.clone(),
											}}>{ty.clone()}</pre>
									</div>
								}
								if let Some(ref ant) = p.comments.ant {
									<div class="da-insp-item">
										<span class="da-insp-sub">{"Anterior"}</span>
										<div class="da-insp-cmt da-sel" title="Double-click to edit anterior comment (I)"
											on:dblclick={InspAct::OpenNamedComment(p.comments.ea, "anterior")}>{ant.clone()}</div>
									</div>
								}
								if let Some(ref cmt) = p.comments.reg {
									<div class="da-insp-item">
										<span class="da-insp-sub">{stencil_i18n::tr!("disasm.comment")}</span>
										<div class="da-insp-cmt da-sel" title={stencil_i18n::tr!("disasm.double_click_to_edit_comment")}
											on:dblclick={InspAct::OpenComment {
												ea: p.comments.ea,
												repeatable: false,
												kind: None,
												value: cmt.clone(),
											}}>{cmt.clone()}</div>
									</div>
								}
								if let Some(ref rpt) = p.comments.rpt {
									<div class="da-insp-item">
										<span class="da-insp-sub">{"Repeatable"}</span>
										<div class="da-insp-cmt da-sel" title="Double-click to edit repeatable comment (:)"
											on:dblclick={InspAct::OpenComment {
												ea: p.comments.ea,
												repeatable: true,
												kind: Some(String::from("repeatable")),
												value: rpt.clone(),
											}}>{rpt.clone()}</div>
									</div>
								}
								if let Some(ref post) = p.comments.post {
									<div class="da-insp-item">
										<span class="da-insp-sub">{"Posterior"}</span>
										<div class="da-insp-cmt da-sel" title={chord_title("Double-click to edit posterior comment", DisasmChord::PosteriorComment)}
											on:dblclick={InspAct::OpenNamedComment(p.comments.ea, "posterior")}>{post.clone()}</div>
									</div>
								}
							}
						</div>
					</section>

					if let Some(ref sf) = p.stack {
						<section class="da-insp-sec">
							<div class="da-insp-head">
								<span>{"Stack Frame"}</span>
								<button class="da-insp-link" title={chord_title("Load or refresh function stack frame", DisasmChord::StackFrame)}
									on:click={InspAct::LoadStackFrame(sf.target_fea)}>
									{if sf.has_loaded { "Refresh" } else { "Load" }}
								</button>
							</div>
							<div class="da-insp-stack">
								if !sf.has_loaded {
									<div class="da-insp-muted">{load_frame_hint()}</div>
								} else {
									if let Some(ref sum) = sf.summary {
										<div class="da-insp-meta">{sum.clone()}</div>
									}
									if sf.vars.is_empty() {
										<div class="da-insp-muted">{"No stack slots defined in this frame."}</div>
									} else {
										<div class="da-lvar-list">
											for (i, var) in sf.vars.iter().enumerate(), key = (i, var.offset) {
												<div class="da-lvar-row" class:is-arg={var.is_arg} class:is-special={var.is_special} title={var.tip.clone()}>
													<span class="da-lvar-off da-mono">{var.off_str.clone()}</span>
													<span class="da-lvar-name da-mono">{var.name.clone()}</span>
													<span class="da-lvar-ty da-mono">{var.ty.clone()}</span>
													<button class="da-lvar-ren" title="Rename stack variable" aria-label="Rename stack variable"
														on:click={move |doc, ev| {
															ev.stop();
															if let Some(st) = doc.component_state::<InspectorPane>(root)
																&& let Some(sf) = &st.stack
																&& let Some(v) = sf.vars.get(i)
															{
																doc.emit(ev.current, InspAct::RenameStackVar {
																	func_ea: sf.func_ea,
																	offset: v.offset,
																	name: v.name.clone(),
																});
															}
														}}><i:pen/></button>
													<button class="da-lvar-ren" title="Set stack variable C type" aria-label="Set stack variable C type"
														on:click={move |doc, ev| {
															ev.stop();
															if let Some(st) = doc.component_state::<InspectorPane>(root)
																&& let Some(sf) = &st.stack
																&& let Some(v) = sf.vars.get(i)
															{
																doc.emit(ev.current, InspAct::SetStackVarType {
																	func_ea: sf.func_ea,
																	offset: v.offset,
																	decl: v.ty.clone(),
																});
															}
														}}><i:type/></button>
												</div>
											}
										</div>
									}
								}
							</div>
						</section>
					}

					if !p.lvars.is_empty() {
						<section class="da-insp-sec">
							<div class="da-insp-head">
								<span>{"Decompiler Locals"}</span>
								<span class="da-insp-cnt">{p.lvars.len().to_string()}</span>
							</div>
							<div class="da-lvar-list">
								for (i, var) in p.lvars.iter().enumerate(), key = (i, var.name.clone()) {
									<div class="da-lvar-row" class:is-arg={var.is_arg} title={var.tip.clone()}>
										<span class="da-lvar-name da-mono">{var.name.clone()}</span>
										<span class="da-lvar-ty da-mono">{var.ty.clone()}</span>
										<span class="da-lvar-loc da-mono">{var.loc.clone()}</span>
										<button class="da-lvar-ren" title="Rename local variable (N)" aria-label={stencil_i18n::tr!("disasm.rename_variable")}
											on:click={move |doc, ev| {
												ev.stop();
												if let Some(st) = doc.component_state::<InspectorPane>(root)
													&& let Some(v) = st.lvars.get(i)
												{
													doc.emit(ev.current, InspAct::OpenRename {
														target: v.name.clone(),
														lvar_func: Some(st.lvars_func_ea),
														old_name: v.name.clone(),
													});
												}
											}}><i:pen/></button>
										<button class="da-lvar-ren" title="Set local variable type (Y)" aria-label="Set variable type"
											on:click={move |doc, ev| {
												ev.stop();
												if let Some(st) = doc.component_state::<InspectorPane>(root)
													&& let Some(v) = st.lvars.get(i)
												{
													doc.emit(ev.current, InspAct::SetLvarType {
														func_ea: st.lvars_func_ea,
														name: v.name.clone(),
														decl: v.ty.clone(),
													});
												}
											}}><i:type/></button>
										<button class="da-lvar-ren" title="Set local variable comment" aria-label="Comment variable"
											on:click={move |doc, ev| {
												ev.stop();
												if let Some(st) = doc.component_state::<InspectorPane>(root)
													&& let Some(v) = st.lvars.get(i)
												{
													doc.emit(ev.current, InspAct::SetLvarComment {
														func_ea: st.lvars_func_ea,
														name: v.name.clone(),
														text: v.cmt.clone(),
													});
												}
											}}><i:message/></button>
										<button class="da-lvar-ren" title="Map local variable (=)" aria-label="Map variable"
											on:click={move |doc, ev| {
												ev.stop();
												if let Some(st) = doc.component_state::<InspectorPane>(root)
													&& let Some(v) = st.lvars.get(i)
												{
													doc.emit(ev.current, InspAct::MapLvar {
														func_ea: st.lvars_func_ea,
														src_name: v.name.clone(),
													});
												}
											}}><i:link/></button>
									</div>
								}
							</div>
						</section>
					}

					<section class="da-insp-sec">
						<div class="da-insp-head">
							<span class="da-insp-head-lbl">
								<span>{"Cross-References"}</span>
								<span class="da-insp-cnt">{format!("{} · {}", p.xrefs.to_len, p.xrefs.from_len)}</span>
							</span>
							<button class="da-insp-link" title="Open full Xrefs picker (X)"
								on:click={InspAct::OpenXrefs(p.xrefs.ea, false)}>{stencil_i18n::tr!("disasm.all")}</button>
						</div>
						<div class="da-xref-list">
							if !p.xrefs.loaded {
								<div class="da-insp-muted">{"No cross-references loaded."}</div>
							} else if p.xrefs.incoming.is_empty() && p.xrefs.outgoing.is_empty() {
								<div class="da-insp-muted">{"No cross-references at this address."}</div>
							} else {
								if !p.xrefs.incoming.is_empty() {
									<div class="da-insp-sub">{format!("Incoming ({})", p.xrefs.to_len)}</div>
									for (i, row) in p.xrefs.incoming.iter().enumerate(), key = (i, row.ea) {
										<div class="da-xref-row" title={row.tip.clone()}
											on:click={InspAct::Jump(row.ea)}>
											<span class={format!("da-xref-kind {}", row.kind_cls)}>{row.kind_str.clone()}</span>
											<span class="da-xref-fn">{row.label.clone()}</span>
											<span class="da-xref-ea da-mono">{row.ea_str.clone()}</span>
										</div>
									}
									if p.xrefs.to_len > MAX_INLINE_XREFS {
										<button class="da-insp-link da-xref-more"
											on:click={InspAct::OpenXrefs(p.xrefs.ea, false)}>
											{format!("Show all {} incoming…", p.xrefs.to_len)}
										</button>
									}
								}
								if !p.xrefs.outgoing.is_empty() {
									<div class="da-insp-sub">{format!("Outgoing ({})", p.xrefs.from_len)}</div>
									for (i, row) in p.xrefs.outgoing.iter().enumerate(), key = (i, row.ea) {
										<div class="da-xref-row" title={row.tip.clone()}
											on:click={InspAct::Jump(row.ea)}>
											<span class={format!("da-xref-kind {}", row.kind_cls)}>{row.kind_str.clone()}</span>
											<span class="da-xref-fn">{row.label.clone()}</span>
											<span class="da-xref-ea da-mono">{row.ea_str.clone()}</span>
										</div>
									}
									if p.xrefs.from_len > MAX_INLINE_XREFS {
										<button class="da-insp-link da-xref-more"
											on:click={InspAct::OpenXrefs(p.xrefs.ea, true)}>
											{format!("Show all {} outgoing…", p.xrefs.from_len)}
										</button>
									}
								}
							}
						</div>
					</section>

					<section class="da-insp-sec">
						<div class="da-insp-head">
							<span>{"Xrefs Tree"}</span>
							<div class="da-insp-seg" role="group" aria-label="Xrefs tree direction">
								<button class="da-insp-seg-btn" class:on={!p.xref_tree_from}
									title={chord_title("Load recursive incoming Xrefs To tree", DisasmChord::XrefsTree)}
									on:click={InspAct::LoadXrefTree(p.ea, "to")}>{stencil_i18n::tr!("disasm.to")}</button>
								<button class="da-insp-seg-btn" class:on={p.xref_tree_from}
									title="Load recursive outgoing Xrefs From tree"
									on:click={InspAct::LoadXrefTree(p.ea, "from")}>{stencil_i18n::tr!("disasm.from")}</button>
							</div>
						</div>
						<div class="da-xref-list">
							if !p.xref_tree_loaded {
								<div class="da-insp-muted">{stencil_i18n::tr!("disasm.xref_tree_hint")}</div>
							} else {
								for (i, row) in p.xref_tree_rows.iter().enumerate(), key = (i, row.ea) {
									<div class="da-xref-tree-row" style:padding-left={row.indent_px} title={row.tip.clone()}
										on:click={InspAct::Jump(row.ea)}>
										<span class={format!("da-xref-kind {}", row.kind_cls)}>{row.kind_str.clone()}</span>
										<span class="da-xref-fn">{row.label.clone()}</span>
										<span class="da-xref-ea da-mono">{row.ea_str.clone()}</span>
										if row.truncated {
											<span class="da-insp-cnt" title="Further branches truncated">{"…"}</span>
										}
									</div>
								}
							}
						</div>
					</section>

					<section class="da-insp-sec">
						<div class="da-insp-head">
							<span>{"Data Interpreter"}</span>
							<span class="da-insp-cnt">{p.interp.endian_lbl}</span>
						</div>
						<div class="da-interp">
							if let Some(ref hex_preview) = p.interp.hex_preview {
								<div class="da-interp-hex da-mono da-sel" title="Click to copy raw hex bytes"
									on:click={InspAct::CopyText(hex_preview.clone(), String::from("hex bytes"))}>
									{hex_preview.clone()}
								</div>
								<div class="da-interp-tbl">
									<div class="da-interp-row da-interp-hdr">
										<span class="da-interp-ty">{"Type"}</span>
										<span class="da-interp-col" class:is-native={!p.interp.is_be}>{"LE"}</span>
										<span class="da-interp-col" class:is-native={p.interp.is_be}>{"BE"}</span>
									</div>
									for (ty, row) in p.interp.rows.iter().map(|row| match row {
										InterpRowData::Single { ty, .. } | InterpRowData::Pair { ty, .. } => (*ty, row),
									}), key = ty {
										<div class="da-interp-row" class:da-interp-single={matches!(row, InterpRowData::Single { .. })}>
											<span class="da-interp-ty">{ty}</span>
											match row {
												InterpRowData::Single { val, label, .. } => {
													<span class="da-interp-val da-mono da-sel is-native"
														title={format!("{val} (click to copy)")}
														on:click={InspAct::CopyText(val.clone(), (*label).to_owned())}>{val.clone()}</span>
												},
												InterpRowData::Pair { le, be, label_le, label_be, .. } => {
													<span class="da-interp-col da-mono da-sel" class:is-native={!p.interp.is_be}
														title={format!("{le} (click to copy)")}
														on:click={InspAct::CopyText(le.clone(), label_le.clone())}>{le.clone()}</span>
													<span class="da-interp-col da-mono da-sel" class:is-native={p.interp.is_be}
														title={format!("{be} (click to copy)")}
														on:click={InspAct::CopyText(be.clone(), label_be.clone())}>{be.clone()}</span>
												},
											}
										</div>
									}
								</div>
							} else {
								<div class="da-insp-muted">{"No raw bytes available at this address."}</div>
							}
						</div>
					</section>
				</div>
			</aside>
		);
	}
}

/// Mounts the right inspector sheet inside `parent` and records DOM handle on
/// `state`.
pub fn mount(ui: &mut Document, parent: NodeId, id: u64, state: &mut InspectorState) {
	let root = ui.mount_component::<InspectorPane>(parent, InspectorProps::default());
	ui.on_action::<InspAct>(root, move |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| match &act {
			InspAct::Close => super::toggle_inspector(app, id),
			InspAct::ToggleBookmark(ea) => super::toggle_bookmark(app, id, *ea),
			InspAct::Jump(ea) => super::jump_to(app, id, *ea),
			InspAct::EditFunction(fea) => super::open_edit_function_modal(app, id, *fea),
			InspAct::OpenRename { target, lvar_func, old_name } => {
				super::open_modal(app, id, ActiveModal::Rename {
					target:    target.clone(),
					lvar_func: *lvar_func,
					old_name:  old_name.clone(),
					value:     old_name.clone(),
				});
			},
			InspAct::OpenSetType { ea, value } => {
				super::open_modal(app, id, ActiveModal::SetType {
					target:        format!("0x{ea:x}"),
					is_local_type: false,
					value:         value.clone(),
				});
			},
			InspAct::OpenComment { ea, repeatable, kind, value } => {
				super::open_modal(app, id, ActiveModal::Comment {
					ea:         *ea,
					repeatable: *repeatable,
					kind:       kind.clone(),
					value:      value.clone(),
				});
			},
			InspAct::OpenNamedComment(ea, kind) => super::open_comment_modal(app, id, *ea, kind),
			InspAct::OpenXrefs(ea, from) => super::open_xrefs_modal(app, id, *ea, *from),
			InspAct::LoadStackFrame(fea) => super::request_stack_frame(app, id, *fea),
			InspAct::RenameStackVar { func_ea, offset, name } => {
				super::open_modal(app, id, ActiveModal::RenameStackVar {
					func_ea: *func_ea,
					offset:  *offset,
					name:    name.clone(),
				});
			},
			InspAct::SetStackVarType { func_ea, offset, decl } => {
				super::open_modal(app, id, ActiveModal::SetStackVarType {
					func_ea: *func_ea,
					offset:  *offset,
					decl:    decl.clone(),
				});
			},
			InspAct::SetLvarType { func_ea, name, decl } => {
				super::open_modal(app, id, ActiveModal::SetLvarType {
					func_ea: *func_ea,
					name:    name.clone(),
					decl:    decl.clone(),
				});
			},
			InspAct::SetLvarComment { func_ea, name, text } => {
				super::open_modal(app, id, ActiveModal::SetLvarComment {
					func_ea: *func_ea,
					name:    name.clone(),
					text:    text.clone(),
				});
			},
			InspAct::MapLvar { func_ea, src_name } => {
				super::open_modal(app, id, ActiveModal::MapLvar {
					func_ea:  *func_ea,
					src_name: src_name.clone(),
					selected: 0,
				});
			},
			InspAct::LoadXrefTree(ea, dir) => super::request_xref_tree(app, id, *ea, dir),
			InspAct::CopyText(text, label) => super::menus::copy_text(app, text, label),
		});
		true
	});

	state.root = Some(root);
	state.rev = 1;
}

/// Synchronizes the Inspector Sheet against `view` and `block`.
pub fn sync(ui: &mut Document, view: &mut DisasmView, block: &DisasmBlock) {
	if !block.inspector_open {
		return;
	}
	let Some(root) = view.inspector.root else {
		return;
	};

	let ea = view.cursor_ea;
	let ea_str = view.fmt_ea(ea);
	let matching_info = view.inspector.ea_info.as_ref().filter(|i| i.ea == ea);

	let addr = build_address_summary(view, block, matching_info, ea);
	let comments = build_type_and_comments(view, matching_info, ea);
	let stack = build_stack_frame(view, matching_info);
	let (lvars_func_ea, lvars) = build_lvars(view);
	let xrefs = build_xrefs(view, ea);
	let xref_tree_from = view.xref_tree_dir.eq_ignore_ascii_case("from");
	let xref_tree_loaded = view.xref_tree.is_some();
	let mut xref_tree_rows = Vec::new();
	if let Some(tree) = view.xref_tree.as_ref() {
		let mut remaining = MAX_XREF_TREE_NODES;
		collect_xref_tree_rows(view, tree, &mut remaining, &mut xref_tree_rows);
	}
	let interp = build_data_interpreter(view, matching_info, ea);

	ui.patch_component::<InspectorPane>(root, InspectorProps {
		ea,
		ea_str,
		addr,
		comments,
		stack,
		lvars_func_ea,
		lvars,
		xrefs,
		xref_tree_from,
		xref_tree_loaded,
		xref_tree_rows,
		interp,
	});
}

fn build_address_summary(
	view: &DisasmView,
	block: &DisasmBlock,
	info: Option<&EaInfo>,
	ea: u64,
) -> AddrSummaryData {
	let seg = view
		.sidebar
		.segments
		.iter()
		.find(|s| ea >= s.start_ea && ea < s.end_ea);

	let file_off = info.and_then(|i| i.file_offset).or_else(|| {
		seg.and_then(|s| {
			s.file_offset
				.map(|fo| fo.saturating_add(ea.saturating_sub(s.start_ea)))
		})
	});
	let file_off_str = file_off.map_or_else(|| String::from("—"), |o| format!("0x{o:x}"));

	let seg_name = info
		.map(|i| i.seg.as_str())
		.filter(|s| !s.is_empty())
		.or_else(|| seg.map(|s| s.name.as_str()))
		.unwrap_or("—")
		.to_owned();
	let seg_perm = seg
		.map(|s| s.perm.as_str())
		.filter(|p| !p.is_empty())
		.map(str::to_owned);

	let fallback_sym = view
		.sidebar
		.functions
		.iter()
		.find(|f| f.ea == ea)
		.map(|f| (f.name.as_str(), f.demangled.as_deref()))
		.or_else(|| {
			view
				.sidebar
				.exports
				.iter()
				.find(|e| e.ea == ea)
				.map(|e| (e.name.as_str(), None))
		})
		.or_else(|| {
			view
				.sidebar
				.imports
				.iter()
				.find(|i| i.ea == ea)
				.map(|i| (i.name.as_str(), None))
		});

	let sym_name = info
		.and_then(|i| i.name.as_deref())
		.or_else(|| fallback_sym.map(|(n, _)| n));
	let demangled = info
		.and_then(|i| i.demangled.as_deref())
		.or_else(|| fallback_sym.and_then(|(_, d)| d))
		.filter(|d| Some(*d) != sym_name)
		.map(str::to_owned);

	let func_ea = info.and_then(|i| i.func_ea).or(view.current_func_ea);
	let func_info = func_ea.and_then(|fea| view.sidebar.function(fea));
	let func_name = info
		.and_then(|i| i.func_name.as_deref())
		.or_else(|| {
			func_info.map(|f| {
				if block.demangle {
					f.demangled.as_deref().unwrap_or(&f.name)
				} else {
					f.name.as_str()
				}
			})
		})
		.map(str::to_owned);

	let (is_noret, is_lib, is_thunk) = if let Some(flags) = info.and_then(|i| i.func_flags) {
		((flags & FUNC_FLAG_NORET) != 0, (flags & FUNC_FLAG_LIB) != 0, (flags & FUNC_FLAG_THUNK) != 0)
	} else if let Some(f) = func_info {
		(
			f.flags.iter().any(|fl| fl == "noreturn"),
			f.flags.iter().any(|fl| fl == "lib"),
			f.flags.iter().any(|fl| fl == "thunk"),
		)
	} else {
		(false, false, false)
	};

	let is_bookmarked = block.bookmarks.iter().any(|b| b.ea == ea);
	let cur_name = sym_name.unwrap_or("").to_owned();
	let cur_ty = info.and_then(|i| i.ty.clone()).unwrap_or_default();
	let cur_cmt = info.and_then(|i| i.comment.clone()).unwrap_or_default();

	AddrSummaryData {
		ea,
		ea_fmt: view.fmt_ea(ea),
		file_off_str,
		seg_name,
		seg_perm,
		sym_name: sym_name.map(str::to_owned),
		demangled,
		func_name,
		func_ea,
		is_noret,
		is_lib,
		is_thunk,
		is_bookmarked,
		cur_name,
		cur_ty,
		cur_cmt,
	}
}

fn build_type_and_comments(view: &DisasmView, info: Option<&EaInfo>, ea: u64) -> CommentsData {
	let ty = info
		.and_then(|i| i.ty.as_deref())
		.or_else(|| {
			view
				.pseudo
				.func
				.as_ref()
				.filter(|f| f.func_ea == ea && !f.signature.is_empty())
				.map(|f| f.signature.as_str())
		})
		.map(str::to_owned);
	let reg = info
		.and_then(|i| i.comment.as_deref())
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	let rpt = info
		.and_then(|i| i.rpt_comment.as_deref())
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	let ant = info
		.and_then(|i| i.anterior.as_deref())
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	let post = info
		.and_then(|i| i.posterior.as_deref())
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	CommentsData { ea, ty, ant, reg, rpt, post }
}

fn build_stack_frame(view: &DisasmView, info: Option<&EaInfo>) -> Option<StackSectionData> {
	let func_ea = info.and_then(|i| i.func_ea).or(view.current_func_ea);
	let loaded = view
		.stack_frame
		.as_ref()
		.filter(|sf| func_ea.is_none_or(|fea| sf.func_ea == fea));
	let target_fea = loaded.map(|sf| sf.func_ea).or(func_ea)?;
	let (has_loaded, summary, func_ea_out, vars) = if let Some(sf) = loaded {
		let summary = format!(
			"frame 0x{:x} · lvars 0x{:x} · saved 0x{:x} · args 0x{:x}",
			sf.frame_size, sf.lvars_size, sf.saved_regs_size, sf.args_size
		);
		let vars = sf
			.vars
			.iter()
			.map(|var| {
				let off_str = format_signed_hex(var.offset);
				let sz_str = format!("{}B", var.size);
				let tip = match &var.comment {
					Some(c) if !c.is_empty() => {
						format!("{off_str} ({sz_str}) {} {} — {c}", var.ty, var.name)
					},
					_ => format!("{off_str} ({sz_str}) {} {}", var.ty, var.name),
				};
				StackVarData {
					offset: var.offset,
					off_str,
					name: var.name.clone(),
					ty: var.ty.clone(),
					is_arg: var.is_arg,
					is_special: var.is_special,
					tip,
				}
			})
			.collect();
		(true, Some(summary), sf.func_ea, vars)
	} else {
		(false, None, target_fea, Vec::new())
	};
	Some(StackSectionData { target_fea, has_loaded, summary, func_ea: func_ea_out, vars })
}

fn build_lvars(view: &DisasmView) -> (u64, Vec<LvarData>) {
	let Some(func) = view.pseudo.func.as_ref().filter(|f| !f.lvars.is_empty()) else {
		return (0, Vec::new());
	};
	let lvars = func
		.lvars
		.iter()
		.map(|var| {
			let loc = if !var.location.is_empty() {
				var.location.clone()
			} else if let Some(off) = var.stack_off {
				format_signed_hex(off)
			} else {
				String::from("—")
			};
			let mut tip = format!("{} {} @ {loc}", var.ty, var.name);
			if let Some(mapped) = &var.mapped_to {
				tip.push_str(&format!(" (mapped to {mapped})"));
			}
			if let Some(cmt) = var.comment.as_deref().filter(|s| !s.is_empty()) {
				tip.push_str(&format!(" // {cmt}"));
			}
			LvarData {
				name: var.name.clone(),
				ty: var.ty.clone(),
				loc,
				cmt: var.comment.clone().unwrap_or_default(),
				is_arg: var.is_arg,
				tip,
			}
		})
		.collect();
	(func.func_ea, lvars)
}

fn build_xrefs(view: &DisasmView, ea: u64) -> XrefsData {
	let xrefs = view.inspector.xrefs.as_ref().filter(|x| x.ea == ea);
	let to_len = xrefs.map_or(0, |x| x.to.len());
	let from_len = xrefs.map_or(0, |x| x.from.len());
	let Some(xrefs) = xrefs else {
		return XrefsData {
			ea,
			to_len,
			from_len,
			loaded: false,
			incoming: Vec::new(),
			outgoing: Vec::new(),
		};
	};
	let incoming = xrefs
		.to
		.iter()
		.take(MAX_INLINE_XREFS)
		.map(|e| build_xref_row(view, e))
		.collect();
	let outgoing = xrefs
		.from
		.iter()
		.take(MAX_INLINE_XREFS)
		.map(|e| build_xref_row(view, e))
		.collect();
	XrefsData { ea, to_len, from_len, loaded: true, incoming, outgoing }
}

fn build_xref_row(view: &DisasmView, entry: &XrefEntry) -> XrefRowData {
	let kind_str = if entry.kind.is_empty() {
		"ref"
	} else {
		entry.kind.as_str()
	};
	let kind_cls = xref_kind_class(kind_str);
	let ea_str = view.fmt_ea(entry.ea);
	let ctx = entry.func.as_deref().unwrap_or("");
	let preview = if entry.preview.is_empty() {
		ea_str.clone()
	} else {
		entry.preview.clone()
	};
	let label = if !ctx.is_empty() {
		ctx.to_owned()
	} else {
		preview.clone()
	};
	let tip = if ctx.is_empty() {
		format!("{ea_str}: {preview}")
	} else {
		format!("{ctx} ({ea_str}): {preview}")
	};
	XrefRowData { ea: entry.ea, kind_str: kind_str.to_owned(), kind_cls, label, ea_str, tip }
}

fn collect_xref_tree_rows(
	view: &DisasmView,
	node: &XrefTreeNode,
	remaining: &mut usize,
	out: &mut Vec<XrefTreeRowData>,
) {
	if *remaining == 0 {
		return;
	}
	*remaining -= 1;
	let kind_str = if node.kind.is_empty() {
		"ref"
	} else {
		node.kind.as_str()
	};
	let kind_cls = xref_kind_class(kind_str);
	let ea_str = view.fmt_ea(node.ea);
	let label = if node.name.is_empty() {
		ea_str.clone()
	} else {
		node.name.clone()
	};
	let tip = format!("{label} ({ea_str}) [{kind_str}]");
	let indent_px = 6.0 + (node.depth.min(8) as f32) * 14.0;
	out.push(XrefTreeRowData {
		ea: node.ea,
		indent_px,
		kind_cls,
		kind_str: kind_str.to_owned(),
		label,
		ea_str,
		tip,
		truncated: node.truncated,
	});
	for child in &node.children {
		collect_xref_tree_rows(view, child, remaining, out);
	}
}

fn build_data_interpreter(view: &DisasmView, info: Option<&EaInfo>, ea: u64) -> InterpData {
	let bytes = resolve_bytes_at(view, info, ea);
	let is_be = view.meta.endian.eq_ignore_ascii_case("big");
	let endian_lbl = if is_be { "Big-endian" } else { "Little-endian" };
	if bytes.is_empty() {
		return InterpData { is_be, endian_lbl, hex_preview: None, rows: Vec::new() };
	}
	let hex_preview = bytes
		.iter()
		.take(16)
		.map(|b| format!("{b:02x}"))
		.collect::<Vec<_>>()
		.join(" ");
	let mut rows = Vec::new();
	let b0 = bytes[0];
	rows.push(InterpRowData::Single {
		ty:    "u8",
		val:   format!("{b0} (0x{b0:02x})"),
		label: "u8",
	});
	rows.push(InterpRowData::Single { ty: "i8", val: format!("{}", b0 as i8), label: "i8" });
	if bytes.len() >= 2 {
		let arr: [u8; 2] = [bytes[0], bytes[1]];
		let u16_le = u16::from_le_bytes(arr);
		let u16_be = u16::from_be_bytes(arr);
		rows.push(InterpRowData::Pair {
			ty:       "u16",
			le:       format!("{u16_le} (0x{u16_le:04x})"),
			be:       format!("{u16_be} (0x{u16_be:04x})"),
			label_le: String::from("u16 (LE)"),
			label_be: String::from("u16 (BE)"),
		});
		rows.push(InterpRowData::Pair {
			ty:       "i16",
			le:       format!("{}", i16::from_le_bytes(arr)),
			be:       format!("{}", i16::from_be_bytes(arr)),
			label_le: String::from("i16 (LE)"),
			label_be: String::from("i16 (BE)"),
		});
	}
	if bytes.len() >= 4 {
		let arr: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
		let u32_le = u32::from_le_bytes(arr);
		let u32_be = u32::from_be_bytes(arr);
		rows.push(InterpRowData::Pair {
			ty:       "u32",
			le:       format!("{u32_le} (0x{u32_le:08x})"),
			be:       format!("{u32_be} (0x{u32_be:08x})"),
			label_le: String::from("u32 (LE)"),
			label_be: String::from("u32 (BE)"),
		});
		rows.push(InterpRowData::Pair {
			ty:       "i32",
			le:       format!("{}", i32::from_le_bytes(arr)),
			be:       format!("{}", i32::from_be_bytes(arr)),
			label_le: String::from("i32 (LE)"),
			label_be: String::from("i32 (BE)"),
		});
		rows.push(InterpRowData::Pair {
			ty:       "f32",
			le:       format_float(f32::from_le_bytes(arr) as f64),
			be:       format_float(f32::from_be_bytes(arr) as f64),
			label_le: String::from("f32 (LE)"),
			label_be: String::from("f32 (BE)"),
		});
	}
	if bytes.len() >= 8 {
		let arr: [u8; 8] =
			[bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]];
		let u64_le = u64::from_le_bytes(arr);
		let u64_be = u64::from_be_bytes(arr);
		rows.push(InterpRowData::Pair {
			ty:       "u64",
			le:       format!("{u64_le} (0x{u64_le:x})"),
			be:       format!("{u64_be} (0x{u64_be:x})"),
			label_le: String::from("u64 (LE)"),
			label_be: String::from("u64 (BE)"),
		});
		rows.push(InterpRowData::Pair {
			ty:       "i64",
			le:       format!("{}", i64::from_le_bytes(arr)),
			be:       format!("{}", i64::from_be_bytes(arr)),
			label_le: String::from("i64 (LE)"),
			label_be: String::from("i64 (BE)"),
		});
		rows.push(InterpRowData::Pair {
			ty:       "f64",
			le:       format_float(f64::from_le_bytes(arr)),
			be:       format_float(f64::from_be_bytes(arr)),
			label_le: String::from("f64 (LE)"),
			label_be: String::from("f64 (BE)"),
		});
	}
	rows.push(InterpRowData::Single {
		ty:    "UTF-8",
		val:   decode_utf8_preview(&bytes),
		label: "UTF-8",
	});
	if bytes.len() >= 2 {
		rows.push(InterpRowData::Single {
			ty:    "UTF-16",
			val:   decode_utf16le_preview(&bytes),
			label: "UTF-16",
		});
	}
	InterpData { is_be, endian_lbl, hex_preview: Some(hex_preview), rows }
}

fn resolve_bytes_at(view: &DisasmView, info: Option<&EaInfo>, ea: u64) -> Vec<u8> {
	if let Some(info) = info
		&& !info.raw_bytes.is_empty()
	{
		return info.raw_bytes.iter().copied().take(16).collect();
	}

	// Fallback 1: synchronized Hex chunk window.
	let chunk = &view.hex.chunk;
	if !chunk.bytes.is_empty() && ea >= chunk.ea {
		let off = (ea - chunk.ea) as usize;
		if off < chunk.bytes.len() {
			let end = (off + 16).min(chunk.bytes.len());
			return chunk.bytes[off..end].to_vec();
		}
	}

	// Fallback 2: Tier-0 raw file bytes mapped via segment file offset or image
	// base.
	if let Some(raw) = &view.raw_bytes {
		let seg_off = view
			.sidebar
			.segments
			.iter()
			.find(|s| ea >= s.start_ea && ea < s.end_ea)
			.and_then(|s| {
				s.file_offset
					.map(|fo| fo.saturating_add(ea.saturating_sub(s.start_ea)))
			})
			.or_else(|| ea.checked_sub(view.meta.base_ea));
		if let Some(off) = seg_off {
			let off = off as usize;
			if off < raw.len() {
				let end = (off + 16).min(raw.len());
				return raw[off..end].to_vec();
			}
		}
	}

	Vec::new()
}

fn decode_utf8_preview(bytes: &[u8]) -> String {
	let slice = &bytes[..bytes.len().min(16)];
	let raw = String::from_utf8_lossy(slice);
	let mut out = String::with_capacity(raw.len() + 2);
	out.push('"');
	for ch in raw.chars() {
		match ch {
			'\0' => out.push_str("\\0"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c.is_control() => out.push('.'),
			c => out.push(c),
		}
	}
	out.push('"');
	out
}

fn decode_utf16le_preview(bytes: &[u8]) -> String {
	let pairs = bytes.len().min(16) / 2;
	let units: Vec<u16> = (0..pairs)
		.map(|i| u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]))
		.collect();
	let mut out = String::with_capacity(pairs + 3);
	out.push_str("u\"");
	for res in char::decode_utf16(units) {
		match res.unwrap_or('\u{FFFD}') {
			'\0' => out.push_str("\\0"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c.is_control() => out.push('.'),
			c => out.push(c),
		}
	}
	out.push('"');
	out
}

fn format_signed_hex(off: i64) -> String {
	if off < 0 {
		format!("-0x{:x}", off.unsigned_abs())
	} else {
		format!("+0x{off:x}")
	}
}

fn format_float(v: f64) -> String {
	if v.is_nan() {
		String::from("NaN")
	} else if v.is_infinite() {
		if v.is_sign_negative() {
			String::from("-inf")
		} else {
			String::from("+inf")
		}
	} else if v == 0.0 || (v.abs() >= 1e-4 && v.abs() < 1e7) {
		format!("{v:.6}")
	} else {
		format!("{v:.4e}")
	}
}

fn xref_kind_class(kind: &str) -> &'static str {
	match kind.to_ascii_lowercase().as_str() {
		"call" => "da-xref-call",
		"jmp" | "jump" | "branch" => "da-xref-jmp",
		"read" => "da-xref-read",
		"write" => "da-xref-write",
		_ => "da-xref-other",
	}
}

//! Floating Geist Glass modals for `DisasmBlock`.
//!
//! Covers Jump Anywhere (`G`), Cross-References (`X` / `Ctrl+X`), Rename (`N`),
//! Set C Type / Local Type (`Y`), Comment (`;` / `:` / `I` / `Shift+I` / `/`),
//! Binary Search (`⌘F` / `Alt+B` / `Alt+I`), Patch Bytes, Expression Calculator
//! (`?`), Structure Offset (`T`), Declare Struct (`Alt+Q`), Enum Constant
//! (`M`), Edit Function (`Alt+P`), Edit Segment, Rebase Program, Assemble
//! Instruction, Make Array (`*`), Map Local Variable (`=`), Manual Operand
//! (`Alt+F1`), Export / Produce File (`Shift+E`), Load C Header (`Ctrl+F9`),
//! Run Script (`Alt+F7`), Bookmarks (`Alt+M` / `Ctrl+M`), Local Variable Type &
//! Comment, Stack Variable Rename & Type, Rename Register (`V`), Change SP
//! Delta, and Force Call Type.

use std::{borrow::Cow, rc::Rc};

use stencil_disasm::{
	DataKind, DisasmOp, EvalExprResult, ExportKind, LocalVarInfo, OperandRepr, SearchKind,
	StaticSnapshot, TypeKind, TypeSummary, XrefEntry, static_eval_expr,
};
use stencil_hash::{HashMap, HashSet};
use stencil_kit::ToastLevel;
use stencil_ui::{Document, Key, KeyPress, NodeId, RetainedComponent, Tag, ui};

use super::{ActiveModal, BackendPhase, DisasmView, PendingKind, chord_label};
use crate::{
	session::{
		Pane,
		disasm::{Bookmark, DisasmBlock},
	},
	view::{
		Tern,
		keymap::{self, DisasmChord},
	},
};

/// Maximum number of candidate rows shown in Jump Anywhere.
const MAX_JUMP_RESULTS: usize = 60;
/// Maximum search hits requested from the backend worker.
const MAX_SEARCH_HITS: u32 = 200;

/// One candidate destination shown in the `G` Jump Anywhere modal.
#[derive(Clone, Debug)]
struct JumpItem {
	ea:     u64,
	kind:   &'static str,
	label:  String,
	detail: String,
	score:  u32,
}

/// All export formats shown in the Export / Produce File modal.
const EXPORT_KINDS: [(ExportKind, &str, &str); 6] = [
	(ExportKind::Asm, "asm", "ASM"),
	(ExportKind::Lst, "lst", "LST"),
	(ExportKind::C, "c", "Decompiled C"),
	(ExportKind::Header, "header", "C Header"),
	(ExportKind::Map, "map", "MAP"),
	(ExportKind::PatchedExe, "patched_exe", "Patched Exe"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
	Plain,
	Xref,
	Hit,
}

#[derive(Clone)]
struct ModalRow {
	key:   (u64, usize),
	cells: Vec<(&'static str, String)>,
}

#[derive(Clone)]
struct ModalList {
	row_kind: RowKind,
	selected: usize,
	empty:    Option<String>,
	rows:     Vec<ModalRow>,
}

#[derive(Clone)]
struct StatusMsg {
	text:         String,
	is_ok:        bool,
	is_err:       bool,
	patch_status: bool,
	mono:         bool,
}

#[derive(Clone)]
enum CalcGrid {
	Empty,
	Error(String),
	Rows(Vec<(&'static str, String, String)>),
}

#[derive(Clone)]
enum HeadExtra {
	None,
	Xrefs { to_n: usize, from_n: usize, show_from: bool },
	Comment { badge: String, show_toggle: bool, repeatable: bool },
	Search { kind: SearchKind, backward: bool },
}

#[derive(Clone)]
enum ModalBody {
	FilterList {
		ph:   &'static str,
		mono: bool,
		list: ModalList,
	},
	FilterDeltaList {
		ph:          &'static str,
		delta_ph:    &'static str,
		delta_title: &'static str,
		list:        ModalList,
	},
	ListOnly {
		list: ModalList,
	},
	Search {
		ph:     &'static str,
		status: String,
		list:   ModalList,
	},
	Calculator {
		ph:   &'static str,
		grid: CalcGrid,
	},
	TextArea {
		ph:   &'static str,
		rows: &'static str,
	},
	EditFunc {
		noreturn: bool,
		library:  bool,
		thunk:    bool,
	},
	EditSeg,
	ExportFile {
		kind: ExportKind,
	},
	SingleInput {
		label:      Option<&'static str>,
		ph:         &'static str,
		mono:       bool,
		spellcheck: bool,
		status:     Option<StatusMsg>,
	},
	TwoInputs {
		label1: &'static str,
		ph1:    &'static str,
		label2: &'static str,
		ph2:    &'static str,
	},
}

#[derive(Clone)]
struct ModalFoot {
	hint:         Option<String>,
	cancel_label: Cow<'static, str>,
	preview_btn:  bool,
	apply_label:  Cow<'static, str>,
	jump_calc:    bool,
	apply_hidden: bool,
}

#[derive(Clone)]
struct ModalSpec {
	key:             String,
	wide:            bool,
	title:           String,
	sub:             Option<String>,
	kbd:             Option<String>,
	head_extra:      HeadExtra,
	warn:            Option<&'static str>,
	info:            Option<String>,
	body:            ModalBody,
	foot:            Option<ModalFoot>,
	init_primary:    String,
	init_secondary:  String,
	init_tertiary:   String,
	focus_secondary: bool,
	input_sync_seq:  u64,
}

#[derive(Clone, Copy)]
enum FuncFlag {
	NoReturn,
	Library,
	Thunk,
}

#[derive(Clone)]
enum ModalAct {
	Close,
	Submit,
	PrimaryInput(String),
	SecondaryInput(String),
	TertiaryInput(String),
	PickRow(usize),
	XrefDir(bool),
	ToggleCommentRepeatable,
	SearchKind(SearchKind),
	SearchDir(bool),
	ExecuteSearch,
	EvalCalc,
	CopyCalc { text: String, label: String },
	JumpCalc,
	ToggleFuncFlag(FuncFlag),
	SetSegClass(&'static str),
	SetSegPerms(&'static str),
	AssemblePreview,
	SetExportKind(ExportKind),
}

struct ModalCardState {
	spec:      ModalSpec,
	input_seq: Option<u64>,
}

struct ModalCard;

impl RetainedComponent for ModalCard {
	type Action = std::convert::Infallible;
	type Props<'a> = ModalSpec;
	type State = ModalCardState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let scrim = doc.create(Tag::Div);
		doc.add_class(scrim, "da-modal-scrim");
		doc.append(parent, scrim);
		(scrim, ModalCardState { spec: props, input_seq: None })
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, p: Self::Props<'_>) {
		state.spec = p;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self::State) {
		let spec = &state.spec;
		let (mut primary, mut secondary, mut tertiary) = (None, None, None);
		ui!(patch doc, root =>
			<div class="da-modal-scrim"
				on:click={move |doc, ev| {
					if ev.target == ev.current {
						ev.stop();
						doc.emit(ev.current, ModalAct::Close);
					}
				}}>
				<div class="da-modal" class:wide={spec.wide} data-modal={spec.key.clone()} role="dialog"
					on:click={|_, ev| ev.stop()}>
				<div class="da-modal-body">
					<div class="da-modal-head">
						<span class="da-modal-title">{spec.title.clone()}</span>
						if let Some(sub) = &spec.sub {
							<span class="da-modal-sub mono">{sub.clone()}</span>
						}
						if let Some(kbd) = spec.kbd.as_deref().filter(|keys| !keys.is_empty()) {
							<span class="da-modal-kbd">{kbd}</span>
						}
						match &spec.head_extra {
							HeadExtra::None => {},
							HeadExtra::Xrefs { to_n, from_n, show_from } => {
								<div class="da-modal-seg">
									<button class="da-modal-seg-btn" class:on={!*show_from}
										on:click={ModalAct::XrefDir(false)}>{format!("To ({to_n})")}</button>
									<button class="da-modal-seg-btn" class:on={*show_from}
										on:click={ModalAct::XrefDir(true)}>{format!("From ({from_n})")}</button>
								</div>
							},
							HeadExtra::Comment { badge, show_toggle, repeatable } => {
								<div class="da-modal-toggles">
									<span class="da-modal-tag">{badge.as_str()}</span>
									if *show_toggle {
										<button class="btn sm da-modal-toggle" class:on={*repeatable}
											on:click={ModalAct::ToggleCommentRepeatable}>{"Repeatable"}</button>
									}
								</div>
							},
							HeadExtra::Search { kind, backward } => {
								<div class="da-modal-toggles">
									<div class="da-modal-seg">
										<button class="da-modal-seg-btn" class:on={*kind == SearchKind::Text}
											on:click={ModalAct::SearchKind(SearchKind::Text)}>{stencil_i18n::tr!("disasm.text")}</button>
										<button class="da-modal-seg-btn" class:on={*kind == SearchKind::Bytes}
											on:click={ModalAct::SearchKind(SearchKind::Bytes)}>{"Bytes"}</button>
										<button class="da-modal-seg-btn" class:on={*kind == SearchKind::Immediate}
											on:click={ModalAct::SearchKind(SearchKind::Immediate)}>{"Immediate"}</button>
									</div>
									<div class="da-modal-seg">
										<button class="da-modal-seg-btn" class:on={!*backward} title={stencil_i18n::tr!("disasm.search_downward_forward")}
											on:click={ModalAct::SearchDir(false)}>{"↓ Down"}</button>
										<button class="da-modal-seg-btn" class:on={*backward} title={stencil_i18n::tr!("disasm.search_upward_backward")}
											on:click={ModalAct::SearchDir(true)}>{"↑ Up"}</button>
									</div>
								</div>
							},
						}
					</div>
					if let Some(warn) = spec.warn {
						<div class="da-modal-warn">{warn}</div>
					}
					if let Some(info) = &spec.info {
						<div class="da-modal-status">{info.clone()}</div>
					}
					match &spec.body {
						ModalBody::FilterList { ph, mono, list } => {
							<div class="da-modal-field">
								<input ref={&mut primary} class="da-modal-in" class:mono={*mono}
									placeholder={*ph} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
							<div class="da-modal-list">
								if list.rows.is_empty() {
									if let Some(msg) = &list.empty {
										<div class="da-modal-empty">{msg.clone()}</div>
									}
								} else {
									for (i, row) in list.rows.iter().enumerate(), key = row.key {
										<div class="da-modal-row"
											class:da-xref-row={list.row_kind == RowKind::Xref}
											class:da-hit-row={list.row_kind == RowKind::Hit}
											class:on={i == list.selected}
											on:click={ModalAct::PickRow(i)}>
											for (ci, (cls, txt)) in row.cells.iter().enumerate(), key = ci {
												<span class={*cls}>{txt.clone()}</span>
											}
										</div>
									}
								}
							</div>
						},
						ModalBody::FilterDeltaList { ph, delta_ph, delta_title, list } => {
							<div class="da-modal-field row">
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder={*ph} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
								<input ref={&mut secondary} class="da-modal-in da-modal-in-sm mono"
									placeholder={*delta_ph} title={*delta_title} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::SecondaryInput(v));
									}}/>
							</div>
							<div class="da-modal-list">
								if list.rows.is_empty() {
									if let Some(msg) = &list.empty {
										<div class="da-modal-empty">{msg.clone()}</div>
									}
								} else {
									for (i, row) in list.rows.iter().enumerate(), key = row.key {
										<div class="da-modal-row" class:on={i == list.selected}
											on:click={ModalAct::PickRow(i)}>
											for (ci, (cls, txt)) in row.cells.iter().enumerate(), key = ci {
												<span class={*cls}>{txt.clone()}</span>
											}
										</div>
									}
								}
							</div>
						},
						ModalBody::ListOnly { list } => {
							<div class="da-modal-list">
								if list.rows.is_empty() {
									if let Some(msg) = &list.empty {
										<div class="da-modal-empty">{msg.clone()}</div>
									}
								} else {
									for (i, row) in list.rows.iter().enumerate(), key = row.key {
										<div class="da-modal-row" class:on={i == list.selected}
											on:click={ModalAct::PickRow(i)}>
											for (ci, (cls, txt)) in row.cells.iter().enumerate(), key = ci {
												<span class={*cls}>{txt.clone()}</span>
											}
										</div>
									}
								}
							</div>
						},
						ModalBody::Search { ph, status, list } => {
							<div class="da-modal-field row">
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder={*ph} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
								<button class="btn sm accent" on:click={ModalAct::ExecuteSearch}>{stencil_i18n::tr!("core.tabbar.find")}</button>
							</div>
							<div class="da-modal-status">{status.clone()}</div>
							<div class="da-modal-list">
								if list.rows.is_empty() {
									if let Some(msg) = &list.empty {
										<div class="da-modal-empty">{msg.clone()}</div>
									}
								} else {
									for (i, row) in list.rows.iter().enumerate(), key = row.key {
										<div class="da-modal-row da-hit-row" class:on={i == list.selected}
											on:click={ModalAct::PickRow(i)}>
											for (ci, (cls, txt)) in row.cells.iter().enumerate(), key = ci {
												<span class={*cls}>{txt.clone()}</span>
											}
										</div>
									}
								}
							</div>
						},
						ModalBody::Calculator { ph, grid } => {
							<div class="da-modal-field row">
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder={*ph} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
								<button class="btn sm" on:click={ModalAct::EvalCalc}>{"Eval"}</button>
							</div>
							<div class="da-calc-grid">
								match grid {
									CalcGrid::Empty => {
										<div class="da-modal-empty">{"Enter an expression using hex, decimal, binary, operators, $, or symbols"}</div>
									},
									CalcGrid::Error(err) => {
										<div class="da-modal-status is-err">{err.clone()}</div>
									},
									CalcGrid::Rows(rows) => {
										for (label, display, copy) in rows.iter(), key = *label {
											<div class="da-calc-row" title={stencil_i18n::tr!("disasm.click_to_copy")}
												on:click={ModalAct::CopyCalc { text: copy.clone(), label: (*label).to_owned() }}>
												<span class="da-calc-k">{*label}</span>
												<span class="da-calc-v mono">{display.clone()}</span>
											</div>
										}
									},
								}
							</div>
						},
						ModalBody::TextArea { ph, rows } => {
							<div class="da-modal-field">
								<textarea ref={&mut primary} class="da-modal-area mono"
									rows={*rows} placeholder={*ph} spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
						},
						ModalBody::EditFunc { noreturn, library, thunk } => {
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{"Start EA"}</span>
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder="0x401000" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
								<span class="da-modal-lbl">{"End EA"}</span>
								<input ref={&mut secondary} class="da-modal-in mono"
									placeholder="0x401100" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::SecondaryInput(v));
									}}/>
							</div>
							<div class="da-modal-field">
								<div class="da-modal-toggles">
									<button class="btn sm da-modal-toggle" class:on={*noreturn}
										on:click={ModalAct::ToggleFuncFlag(FuncFlag::NoReturn)}>{"No Return"}</button>
									<button class="btn sm da-modal-toggle" class:on={*library}
										on:click={ModalAct::ToggleFuncFlag(FuncFlag::Library)}>{"Library"}</button>
									<button class="btn sm da-modal-toggle" class:on={*thunk}
										on:click={ModalAct::ToggleFuncFlag(FuncFlag::Thunk)}>{"Thunk"}</button>
								</div>
							</div>
						},
						ModalBody::EditSeg => {
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{stencil_i18n::tr!("disasm.name")}</span>
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder=".text, __TEXT…" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{"Class"}</span>
								<input ref={&mut secondary} class="da-modal-in mono"
									placeholder="CODE, DATA, BSS, CONST" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::SecondaryInput(v));
									}}/>
							</div>
							<div class="da-modal-preset-row">
								for p in ["CODE", "DATA", "BSS", "CONST"], key = p {
									<button class="btn sm quiet" on:click={move |doc, ev| {
										ev.stop();
										if let Some(n) = secondary {
											doc.set_input_value(n, p);
										}
										doc.emit(ev.current, ModalAct::SetSegClass(p));
									}}>{p}</button>
								}
							</div>
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{"Perms"}</span>
								<input ref={&mut tertiary} class="da-modal-in mono"
									placeholder="r-x, rw-, r--" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::TertiaryInput(v));
									}}/>
							</div>
							<div class="da-modal-preset-row">
								for p in ["r-x", "rw-", "r--", "rwx"], key = p {
									<button class="btn sm quiet mono" on:click={move |doc, ev| {
										ev.stop();
										if let Some(n) = tertiary {
											doc.set_input_value(n, p);
										}
										doc.emit(ev.current, ModalAct::SetSegPerms(p));
									}}>{p}</button>
								}
							</div>
						},
						ModalBody::ExportFile { kind } => {
							<div class="da-modal-field">
								<div class="da-modal-toggles">
									for (ek, code, label) in EXPORT_KINDS.iter(), key = *code {
										<button class="btn sm da-modal-toggle" class:on={*ek == *kind}
											on:click={ModalAct::SetExportKind(*ek)}>{*label}</button>
									}
								</div>
							</div>
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{stencil_i18n::tr!("disasm.output")}</span>
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder="/path/to/output.c" autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
						},
						ModalBody::SingleInput { label, ph, mono, spellcheck, status } => {
							<div class="da-modal-field" class:row={label.is_some()}>
								if let Some(lbl) = label {
									<span class="da-modal-lbl">{*lbl}</span>
								}
								<input ref={&mut primary} class="da-modal-in" class:mono={*mono}
									placeholder={*ph} autocomplete="off"
									spellcheck={if *spellcheck { None } else { Some("false") }}
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
							if let Some(st) = status {
								<div class="da-modal-status"
									class:da-patch-status={st.patch_status}
									class:mono={st.mono}
									class:is-ok={st.is_ok}
									class:is-err={st.is_err}>{st.text.clone()}</div>
							}
						},
						ModalBody::TwoInputs { label1, ph1, label2, ph2 } => {
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{*label1}</span>
								<input ref={&mut primary} class="da-modal-in mono"
									placeholder={*ph1} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::PrimaryInput(v));
									}}/>
							</div>
							<div class="da-modal-field row">
								<span class="da-modal-lbl">{*label2}</span>
								<input ref={&mut secondary} class="da-modal-in mono"
									placeholder={*ph2} autocomplete="off" spellcheck="false"
									on:input={move |doc, ev| {
										let v = doc.input_value(ev.target).to_owned();
										doc.emit(ev.current, ModalAct::SecondaryInput(v));
									}}/>
							</div>
						},
					}
					if let Some(foot) = &spec.foot {
						<div class="da-modal-foot">
							if let Some(hint) = foot.hint.as_deref() {
								<span class="da-modal-hint">{hint}</span>
								<span class="da-modal-sp"/>
							}
							<button class="btn sm quiet" on:click={ModalAct::Close}>{foot.cancel_label.as_ref()}</button>
							if foot.preview_btn {
								<button class="btn sm" on:click={ModalAct::AssemblePreview}>{stencil_i18n::tr!("files_carly.explorer.preview")}</button>
							}
							<button class="btn sm accent" class:hidden={foot.apply_hidden}
								on:click={if foot.jump_calc { ModalAct::JumpCalc } else { ModalAct::Submit }}>
								{foot.apply_label.as_ref()}
							</button>
						</div>
					}
				</div>
			</div>
			</div>
		);

		let previous = state.input_seq.replace(spec.input_sync_seq);
		if previous != Some(spec.input_sync_seq)
			&& let Some(n) = primary
		{
			doc.set_input_value(n, &spec.init_primary);
		}
		if previous.is_none() {
			if let Some(n) = secondary {
				doc.set_input_value(n, &spec.init_secondary);
			}
			if let Some(n) = tertiary {
				doc.set_input_value(n, &spec.init_tertiary);
			}
			if let Some(n) = if spec.focus_secondary {
				secondary.or(primary)
			} else {
				primary
			} {
				doc.focus(n);
			}
		}
	}
}

/// Actions bubble to the pane's stable modal slot across dialog changes.
pub fn mount(ui: &mut Document, root: NodeId, id: u64) {
	ui.on_action(root, move |doc, act: &ModalAct| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_action(app, id, &act));
		true
	});
}

/// Key the card by dialog identity, not query or selection, so input focus and
/// composition survive list updates. Construct results only inside the memo.
pub fn sync(ui: &mut Document, view: &DisasmView, block: &DisasmBlock) {
	let slot = super::modal_slot(ui, view.root);
	let open = !matches!(view.modal, ActiveModal::None);
	let revision = open.then(|| {
		(
			view.modal_rev,
			view.modal_input_seq,
			view.inspector.rev,
			view.sidebar.rev,
			view.pseudo.rev,
			keymap::revision(),
		)
	});
	ui!(retain ui, slot =>
		<div class="da-modal-host" memo={revision}>
			for key in open.then(|| modal_key(&view.modal)).into_iter(), key = key.clone() {
				<ModalCard props={build_modal_spec(view, block, key)}/>
			}
		</div>
	);
}

/// Handles keyboard navigation and submission for the active modal.
///
/// Returns `true` when the key press was consumed by the modal.
pub fn handle_key(app: &mut Tern, id: u64, press: &KeyPress) -> bool {
	let modal = match app.stage.registered::<crate::view::disasm::DisasmView>(id) {
		Some(v) if !matches!(v.modal, ActiveModal::None) => v.modal.clone(),
		_ => return false,
	};

	match press.key {
		Key::Escape => {
			super::close_modal(app, id);
			true
		},
		Key::Up => move_selection(app, id, -1),
		Key::Down => move_selection(app, id, 1),
		Key::Tab => {
			if let ActiveModal::Xrefs { .. } = modal {
				toggle_xref_dir(app, id);
				true
			} else {
				false
			}
		},
		Key::Enter => match modal {
			ActiveModal::SetType { is_local_type: true, .. } => {
				if press.mods.primary {
					submit_active(app, id);
					true
				} else {
					false
				}
			},
			ActiveModal::SetType { is_local_type: false, .. } => {
				if !press.mods.shift || press.mods.primary {
					submit_active(app, id);
					true
				} else {
					false
				}
			},
			ActiveModal::Calculator { expr } => {
				if press.mods.primary {
					jump_calculator_result(app, id);
				} else {
					run_calculator_eval(app, id, expr);
				}
				true
			},
			_ => {
				submit_active(app, id);
				true
			},
		},
		_ => false,
	}
}

fn handle_action(app: &mut Tern, id: u64, act: &ModalAct) {
	match act {
		ModalAct::Close => super::close_modal(app, id),
		ModalAct::Submit => submit_active(app, id),
		ModalAct::PrimaryInput(val) => {
			enum Follow {
				None,
				Render,
				Calc(String),
			}
			let follow = if let Some(v) = app.stage.registered_mut::<DisasmView>(id) {
				let mut f = Follow::None;
				match &mut v.modal {
					ActiveModal::Jump { query, selected } => {
						*query = val.clone();
						*selected = 0;
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Render;
					},
					ActiveModal::Xrefs { filter, selected, .. } => {
						*filter = val.clone();
						*selected = 0;
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Render;
					},
					ActiveModal::Rename { value, .. } => *value = val.clone(),
					ActiveModal::SetType { value, .. } => *value = val.clone(),
					ActiveModal::Comment { value, .. } => *value = val.clone(),
					ActiveModal::Search { query, hits, selected, searching, .. } => {
						*query = val.clone();
						if !hits.is_empty() || *searching {
							hits.clear();
							*selected = 0;
							*searching = false;
							v.modal_rev = v.modal_rev.wrapping_add(1);
							f = Follow::Render;
						}
					},
					ActiveModal::PatchBytes { hex_input, .. } => {
						*hex_input = val.clone();
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Render;
					},
					ActiveModal::Calculator { expr } => {
						*expr = val.clone();
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Calc(val.clone());
					},
					ActiveModal::StructOffset { query, selected, .. }
					| ActiveModal::DeclareStruct { query, selected, .. }
					| ActiveModal::EnumPicker { query, selected, .. }
					| ActiveModal::JumpBookmark { query, selected } => {
						*query = val.clone();
						*selected = 0;
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Render;
					},
					ActiveModal::EditFunction { start_hex, .. } => *start_hex = val.clone(),
					ActiveModal::EditSegment { name, .. } => *name = val.clone(),
					ActiveModal::RebaseProgram { delta_hex } => {
						*delta_hex = val.clone();
						v.modal_rev = v.modal_rev.wrapping_add(1);
						f = Follow::Render;
					},
					ActiveModal::Assemble { text, .. } => *text = val.clone(),
					ActiveModal::MakeArray { count_str, .. } => *count_str = val.clone(),
					ActiveModal::ManualOperand { text, .. } => *text = val.clone(),
					ActiveModal::ExportFile { path, .. }
					| ActiveModal::LoadHeader { path }
					| ActiveModal::RunScript { path } => *path = val.clone(),
					ActiveModal::BookmarkNote { note, .. } => *note = val.clone(),
					ActiveModal::SetLvarType { decl, .. }
					| ActiveModal::SetStackVarType { decl, .. }
					| ActiveModal::ForceCallType { decl, .. } => *decl = val.clone(),
					ActiveModal::SetLvarComment { text, .. } => *text = val.clone(),
					ActiveModal::RenameStackVar { name, .. } => *name = val.clone(),
					ActiveModal::RenameRegister { reg, .. } => *reg = val.clone(),
					ActiveModal::SetSpDelta { delta_str, .. } => *delta_str = val.clone(),
					ActiveModal::None | ActiveModal::MapLvar { .. } => {},
				}
				f
			} else {
				Follow::None
			};
			match follow {
				Follow::None => {},
				Follow::Render => app.render(),
				Follow::Calc(expr) => run_calculator_eval(app, id, expr),
			}
		},
		ModalAct::SecondaryInput(val) => {
			let mut need_render = false;
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id) {
				match &mut v.modal {
					ActiveModal::StructOffset { delta, .. } => {
						*delta = parse_signed_i64(val).unwrap_or(0);
						v.modal_rev = v.modal_rev.wrapping_add(1);
						need_render = true;
					},
					ActiveModal::EditFunction { end_hex, .. } => *end_hex = val.clone(),
					ActiveModal::EditSegment { class, .. } => *class = val.clone(),
					ActiveModal::RenameRegister { name, .. } => *name = val.clone(),
					_ => {},
				}
			}
			if need_render {
				app.render();
			}
		},
		ModalAct::TertiaryInput(val) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::EditSegment { perms, .. } = &mut v.modal
			{
				*perms = val.clone();
			}
		},
		ModalAct::PickRow(ix) => pick_modal_row(app, id, *ix),
		ModalAct::XrefDir(from) => set_xref_dir(app, id, *from),
		ModalAct::ToggleCommentRepeatable => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::Comment { repeatable, kind, .. } = &mut v.modal
			{
				*repeatable = !*repeatable;
				*kind = Some(String::from(if *repeatable { "repeatable" } else { "regular" }));
				v.modal_rev = v.modal_rev.wrapping_add(1);
			}
			app.render();
		},
		ModalAct::SearchKind(next_kind) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::Search { kind, hits, selected, searching, .. } = &mut v.modal
			{
				*kind = *next_kind;
				hits.clear();
				*selected = 0;
				*searching = false;
				v.modal_rev = v.modal_rev.wrapping_add(1);
			}
			app.render();
		},
		ModalAct::SearchDir(backward) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id) {
				v.search_backward = *backward;
				v.modal_rev = v.modal_rev.wrapping_add(1);
			}
			app.render();
		},
		ModalAct::ExecuteSearch => execute_search(app, id),
		ModalAct::EvalCalc => {
			let expr = app
				.stage
				.registered::<DisasmView>(id)
				.and_then(|v| match &v.modal {
					ActiveModal::Calculator { expr } => Some(expr.clone()),
					_ => None,
				})
				.unwrap_or_default();
			run_calculator_eval(app, id, expr);
		},
		ModalAct::CopyCalc { text, label } => {
			if !text.is_empty() {
				super::menus::copy_text(app, text, label);
			}
		},
		ModalAct::JumpCalc => jump_calculator_result(app, id),
		ModalAct::ToggleFuncFlag(flag) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::EditFunction { noreturn, library, thunk, .. } = &mut v.modal
			{
				match flag {
					FuncFlag::NoReturn => *noreturn = !*noreturn,
					FuncFlag::Library => *library = !*library,
					FuncFlag::Thunk => *thunk = !*thunk,
				}
				v.modal_rev = v.modal_rev.wrapping_add(1);
			}
			app.render();
		},
		ModalAct::SetSegClass(preset) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::EditSegment { class, .. } = &mut v.modal
			{
				*class = (*preset).to_owned();
			}
		},
		ModalAct::SetSegPerms(preset) => {
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::EditSegment { perms, .. } = &mut v.modal
			{
				*perms = (*preset).to_owned();
			}
		},
		ModalAct::AssemblePreview => {
			let Some((target_ea, insn)) =
				app.stage
					.registered::<DisasmView>(id)
					.and_then(|v| match &v.modal {
						ActiveModal::Assemble { ea, text } => Some((*ea, text.trim().to_owned())),
						_ => None,
					})
			else {
				return;
			};
			if insn.is_empty() {
				return;
			}
			super::submit_op(
				app,
				id,
				DisasmOp::Assemble { ea: target_ea, text: insn, patch: false },
				PendingKind::Assemble { ea: target_ea, patch: false },
			);
		},
		ModalAct::SetExportKind(ek) => {
			let next_path = super::default_export_path(app, id, *ek);
			if let Some(v) = app.stage.registered_mut::<DisasmView>(id)
				&& let ActiveModal::ExportFile { kind, path } = &mut v.modal
			{
				*kind = *ek;
				*path = next_path;
				v.modal_rev = v.modal_rev.wrapping_add(1);
				v.modal_input_seq = v.modal_input_seq.wrapping_add(1);
			}
			app.render();
		},
	}
}

fn pick_modal_row(app: &mut Tern, id: u64, ix: usize) {
	enum Picked {
		None,
		Jump(u64),
		Op(DisasmOp),
	}
	let block = app.session.pane(id).and_then(Pane::disasm).cloned();
	let picked = {
		let Some(view) = app.stage.registered::<DisasmView>(id) else {
			return;
		};
		match &view.modal {
			ActiveModal::Jump { query, .. } => block
				.as_ref()
				.and_then(|b| {
					jump_candidates(view, b, query)
						.get(ix)
						.map(|it| Picked::Jump(it.ea))
				})
				.unwrap_or(Picked::None),
			ActiveModal::Xrefs { ea, show_from, filter, .. } => {
				filtered_xrefs(view, *ea, *show_from, filter)
					.get(ix)
					.map_or(Picked::None, |e| Picked::Jump(e.ea))
			},
			ActiveModal::Search { hits, .. } => {
				hits.get(ix).map_or(Picked::None, |h| Picked::Jump(h.ea))
			},
			ActiveModal::StructOffset { ea, op_index, query, delta, .. } => {
				filtered_struct_types(view, query)
					.get(ix)
					.map_or(Picked::None, |ty| {
						Picked::Op(DisasmOp::SetOperandReprEx {
							ea:       *ea,
							op_index: *op_index,
							repr:     OperandRepr::StructOffset,
							target:   Some(ty.name.clone()),
							delta:    Some(*delta),
						})
					})
			},
			ActiveModal::DeclareStruct { ea, query, .. } => filtered_struct_types(view, query)
				.get(ix)
				.map_or(Picked::None, |ty| {
					Picked::Op(DisasmOp::MakeDataEx {
						ea:          *ea,
						kind:        DataKind::Struct,
						struct_name: Some(ty.name.clone()),
						count:       None,
					})
				}),
			ActiveModal::EnumPicker { ea, op_index, query, .. } => filtered_enum_types(view, query)
				.get(ix)
				.map_or(Picked::None, |ty| {
					Picked::Op(DisasmOp::SetOperandReprEx {
						ea:       *ea,
						op_index: *op_index,
						repr:     OperandRepr::Enum,
						target:   Some(ty.name.clone()),
						delta:    None,
					})
				}),
			ActiveModal::MapLvar { func_ea, src_name, .. } => map_lvar_candidates(view, src_name)
				.get(ix)
				.map_or(Picked::None, |lv| {
					Picked::Op(DisasmOp::MapLvar {
						func_ea:  *func_ea,
						src_name: src_name.clone(),
						dst_name: lv.name.clone(),
					})
				}),
			ActiveModal::JumpBookmark { query, .. } => block
				.as_ref()
				.and_then(|b| {
					filtered_bookmarks(view, b, query)
						.get(ix)
						.map(|m| Picked::Jump(m.ea))
				})
				.unwrap_or(Picked::None),
			_ => Picked::None,
		}
	};
	match picked {
		Picked::None => {},
		Picked::Jump(ea) => {
			super::jump_to(app, id, ea);
			super::close_modal(app, id);
		},
		Picked::Op(op) => {
			super::submit_op(app, id, op, PendingKind::Mutation);
			super::close_modal(app, id);
		},
	}
}

/// Stable identity key for keeping an open modal's `<input>` mounted across
/// updates.
fn modal_key(modal: &ActiveModal) -> String {
	match modal {
		ActiveModal::None => String::new(),
		ActiveModal::Jump { .. } => String::from("jump"),
		ActiveModal::Xrefs { ea, .. } => format!("xrefs:{ea:x}"),
		ActiveModal::Rename { target, lvar_func, old_name, .. } => {
			format!("rename:{target}:{old_name}:{lvar_func:?}")
		},
		ActiveModal::SetType { target, is_local_type, .. } => {
			format!("type:{target}:{is_local_type}")
		},
		ActiveModal::Comment { ea, kind, .. } => {
			let slot = match kind.as_deref() {
				Some("anterior") => "anterior",
				Some("posterior") => "posterior",
				Some("pseudo") => "pseudo",
				_ => "inline",
			};
			format!("comment:{ea:x}:{slot}")
		},
		ActiveModal::Search { .. } => String::from("search"),
		ActiveModal::PatchBytes { ea, .. } => format!("patch:{ea:x}"),
		ActiveModal::Calculator { .. } => String::from("calculator"),
		ActiveModal::StructOffset { ea, op_index, .. } => format!("struct_off:{ea:x}:{op_index}"),
		ActiveModal::DeclareStruct { ea, .. } => format!("decl_struct:{ea:x}"),
		ActiveModal::EnumPicker { ea, op_index, .. } => format!("enum_pick:{ea:x}:{op_index}"),
		ActiveModal::EditFunction { ea, .. } => format!("edit_func:{ea:x}"),
		ActiveModal::EditSegment { ea, .. } => format!("edit_seg:{ea:x}"),
		ActiveModal::RebaseProgram { .. } => String::from("rebase"),
		ActiveModal::Assemble { ea, .. } => format!("assemble:{ea:x}"),
		ActiveModal::MakeArray { ea, .. } => format!("make_array:{ea:x}"),
		ActiveModal::MapLvar { func_ea, src_name, .. } => {
			format!("map_lvar:{func_ea:x}:{src_name}")
		},
		ActiveModal::ManualOperand { ea, op_index, .. } => format!("manual_op:{ea:x}:{op_index}"),
		ActiveModal::ExportFile { .. } => String::from("export_file"),
		ActiveModal::LoadHeader { .. } => String::from("load_header"),
		ActiveModal::RunScript { .. } => String::from("run_script"),
		ActiveModal::BookmarkNote { ea, .. } => format!("bmark_note:{ea:x}"),
		ActiveModal::JumpBookmark { .. } => String::from("jump_bmark"),
		ActiveModal::SetLvarType { func_ea, name, .. } => format!("lvar_type:{func_ea:x}:{name}"),
		ActiveModal::SetLvarComment { func_ea, name, .. } => format!("lvar_cmt:{func_ea:x}:{name}"),
		ActiveModal::RenameStackVar { func_ea, offset, .. } => {
			format!("ren_svar:{func_ea:x}:{offset}")
		},
		ActiveModal::SetStackVarType { func_ea, offset, .. } => {
			format!("type_svar:{func_ea:x}:{offset}")
		},
		ActiveModal::RenameRegister { func_ea, .. } => format!("ren_reg:{func_ea:x}"),
		ActiveModal::SetSpDelta { func_ea, ea, .. } => format!("sp_delta:{func_ea:x}:{ea:x}"),
		ActiveModal::ForceCallType { func_ea, call_ea, .. } => {
			format!("force_call:{func_ea:x}:{call_ea:x}")
		},
	}
}

fn make_list(
	raw: Vec<(u64, Vec<(&'static str, String)>)>,
	selected: usize,
	row_kind: RowKind,
	empty: Option<String>,
) -> ModalList {
	let sel = selected.min(raw.len().saturating_sub(1));
	let mut seen: HashMap<u64, usize> = HashMap::default();
	let rows = raw
		.into_iter()
		.map(|(base, cells)| {
			let occ = seen.entry(base).or_default();
			let key = (base, *occ);
			*occ += 1;
			ModalRow { key, cells }
		})
		.collect();
	ModalList { row_kind, selected: sel, empty, rows }
}

fn build_modal_spec(view: &DisasmView, block: &DisasmBlock, key: String) -> ModalSpec {
	let sync_seq = view.modal_input_seq;
	match &view.modal {
		ActiveModal::Jump { query, selected } => {
			let items = jump_candidates(view, block, query);
			let rows = items
				.iter()
				.map(|item| {
					let mut cells = vec![
						("da-modal-tag", item.kind.to_owned()),
						("da-modal-row-lbl", item.label.clone()),
					];
					if !item.detail.is_empty() {
						cells.push(("da-modal-row-sub", item.detail.clone()));
					}
					cells.push(("da-modal-row-ea mono", view.fmt_ea(item.ea)));
					(item.ea, cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: stencil_i18n::tr!("disasm.jump_anywhere").into_owned(),
				sub: None,
				kbd: Some(chord_label(DisasmChord::Jump)),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::FilterList {
					ph:   "0x401000, main+0x10, off:0x100, symbol, string, segment…",
					mono: true,
					list: make_list(
						rows,
						*selected,
						RowKind::Plain,
						Some(String::from("No matching addresses or symbols")),
					),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::Xrefs { ea, show_from, filter, selected } => {
			let (to_n, from_n) = view
				.inspector
				.xrefs
				.as_ref()
				.filter(|x| x.ea == *ea || x.ea == 0)
				.map_or((0, 0), |x| (x.to.len(), x.from.len()));
			let entries = filtered_xrefs(view, *ea, *show_from, filter);
			let empty_msg = if view.inspector.xrefs.as_ref().is_none_or(|x| x.ea != *ea) {
				"Loading cross-references…"
			} else if *show_from {
				"No outgoing references"
			} else {
				"No incoming references"
			};
			let rows = entries
				.iter()
				.map(|entry| {
					let func = entry.func.clone().unwrap_or_else(|| String::from("—"));
					let kind = if entry.kind.is_empty() {
						String::from("ref")
					} else {
						entry.kind.clone()
					};
					let cells = vec![
						("da-modal-row-ea mono", view.fmt_ea(entry.ea)),
						("da-xref-func", func),
						("da-modal-tag", kind),
						("da-xref-prev mono", entry.preview.clone()),
					];
					(entry.ea, cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: format!("Cross-references · {}", view.fmt_ea(*ea)),
				sub: None,
				kbd: None,
				head_extra: HeadExtra::Xrefs { to_n, from_n, show_from: *show_from },
				warn: None,
				info: None,
				body: ModalBody::FilterList {
					ph:   "Filter by address, function, kind, or preview…",
					mono: false,
					list: make_list(rows, *selected, RowKind::Xref, Some(String::from(empty_msg))),
				},
				foot: None,
				init_primary: filter.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::Rename { target, lvar_func, old_name, value } => {
			let initial = if value.is_empty() { old_name } else { value };
			let sub = if old_name.is_empty() {
				target
			} else {
				old_name
			};
			ModalSpec {
				key,
				wide: false,
				title: String::from(if lvar_func.is_some() {
					"Rename variable"
				} else {
					"Rename symbol"
				}),
				sub: Some(sub.to_owned()),
				kbd: None,
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::SingleInput {
					label:      None,
					ph:         "New symbol name…",
					mono:       true,
					spellcheck: false,
					status:     None,
				},
				foot: Some(ModalFoot {
					hint:         None,
					cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
					preview_btn:  false,
					apply_label:  stencil_i18n::tr!("files_carly.files_phone_acts.rename"),
					jump_calc:    false,
					apply_hidden: false,
				}),
				init_primary: initial.to_owned(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::SetType { target, is_local_type, value } => ModalSpec {
			key,
			wide: *is_local_type,
			title: String::from(if *is_local_type {
				"Edit local type"
			} else {
				"Set C declaration"
			}),
			sub: (!target.is_empty()).then(|| target.clone()),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::TextArea {
				ph:   if *is_local_type {
					"struct Foo {\n    uint64_t a;\n    uint32_t b;\n};"
				} else {
					"int __fastcall foo(const char *s, size_t n);"
				},
				rows: if *is_local_type { "6" } else { "3" },
			},
			foot: Some(ModalFoot {
				hint:         Some(format!(
					"{} apply",
					keymap::chord_label(if *is_local_type { "cmd+enter" } else { "enter" })
				)),
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: value.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::Comment { ea, repeatable, kind, value } => ModalSpec {
			key,
			wide: false,
			title: format!("Comment · {}", view.fmt_ea(*ea)),
			sub: None,
			kbd: None,
			head_extra: HeadExtra::Comment {
				badge:       comment_slot_label(kind.as_deref(), *repeatable),
				show_toggle: !matches!(kind.as_deref(), Some("anterior" | "posterior" | "pseudo")),
				repeatable:  *repeatable,
			},
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "Comment text (leave empty to clear)…",
				mono:       false,
				spellcheck: true,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.file_close.save"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: value.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::Search { kind, query, hits, selected, searching } => {
			let rows = if *searching {
				Vec::new()
			} else {
				hits
					.iter()
					.map(|hit| {
						let mut cells = vec![("da-modal-row-ea mono", view.fmt_ea(hit.ea))];
						if !hit.context.is_empty() {
							cells.push(("da-xref-func", hit.context.clone()));
						}
						cells.push(("da-xref-prev mono", hit.preview.clone()));
						(hit.ea, cells)
					})
					.collect()
			};
			let empty = searching.then(|| String::from("Searching binary…"));
			ModalSpec {
				key,
				wide: true,
				title: stencil_i18n::tr!("disasm.search_binary").into_owned(),
				sub: None,
				kbd: None,
				head_extra: HeadExtra::Search { kind: *kind, backward: view.search_backward },
				warn: None,
				info: None,
				body: ModalBody::Search {
					ph:     search_placeholder(*kind),
					status: search_status_text(*searching, hits.len()),
					list:   make_list(rows, *selected, RowKind::Hit, empty),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::PatchBytes { ea, hex_input } => {
			let (text, is_err) = patch_preview_text(hex_input);
			let is_ok = !is_err && !hex_input.trim().is_empty();
			ModalSpec {
				key,
				wide: false,
				title: format!("Patch bytes · {}", view.fmt_ea(*ea)),
				sub: None,
				kbd: None,
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::SingleInput {
					label:      None,
					ph:         "90 90 90 (hex bytes)",
					mono:       true,
					spellcheck: false,
					status:     Some(StatusMsg { text, is_ok, is_err, patch_status: true, mono: false }),
				},
				foot: Some(ModalFoot {
					hint:         None,
					cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
					preview_btn:  false,
					apply_label:  Cow::Borrowed("Patch"),
					jump_calc:    false,
					apply_hidden: false,
				}),
				init_primary: hex_input.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::Calculator { expr } => {
			let res = active_calc_result(view, expr);
			let has_val = res.as_ref().is_some_and(|r| r.ok && r.value.is_some());
			let grid = match res {
				None => CalcGrid::Empty,
				Some(r) if !r.ok => CalcGrid::Error(
					r.error
						.unwrap_or_else(|| String::from("Invalid expression")),
				),
				Some(r) => {
					let dec_display = match r.signed {
						Some(s) if s < 0 => format!("{}  (signed: {s})", r.dec),
						_ => r.dec.clone(),
					};
					let ascii_display = if r.ascii.is_empty() {
						String::from("—")
					} else {
						format!("\"{}\"", r.ascii)
					};
					let sym_display = r.symbol.clone().unwrap_or_else(|| String::from("—"));
					CalcGrid::Rows(vec![
						("Hex", r.hex.clone(), r.hex),
						("Dec", dec_display, r.dec),
						("Oct", r.oct.clone(), r.oct),
						("Bin", r.bin.clone(), r.bin),
						("ASCII", ascii_display, r.ascii),
						("Symbol", sym_display, r.symbol.unwrap_or_default()),
					])
				},
			};
			ModalSpec {
				key,
				wide: true,
				title: stencil_i18n::tr!("disasm.expression_calculator").into_owned(),
				sub: None,
				kbd: Some(String::from("?")),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::Calculator {
					ph: "0x401000 + 0x20, main + 16, $ - base, ~0xff…",
					grid,
				},
				foot: Some(ModalFoot {
					hint:         Some(format!(
						"Click any value to copy · {} jump",
						keymap::chord_label("cmd+enter")
					)),
					cancel_label: stencil_i18n::tr!("files_carly.file_close.close"),
					preview_btn:  false,
					apply_label:  stencil_i18n::tr!("disasm.jump_to_result"),
					jump_calc:    true,
					apply_hidden: !has_val,
				}),
				init_primary: expr.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::StructOffset { ea, op_index, query, selected, delta } => {
			let rows = filtered_struct_types(view, query)
				.iter()
				.map(|ty| {
					let tag = match ty.kind {
						TypeKind::Union => "union",
						_ => "struct",
					};
					let cells = vec![
						("da-modal-tag", tag.to_owned()),
						("da-modal-row-lbl mono", ty.name.clone()),
						("da-modal-row-sub", format!("{} fields · {} B", ty.member_count, ty.size)),
					];
					(stencil_hash::hash(&ty.name), cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: format!("Structure offset · {} (op {op_index})", view.fmt_ea(*ea)),
				sub: None,
				kbd: Some(chord_label(DisasmChord::OpStructOffset)),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::FilterDeltaList {
					ph:          "Filter struct / union types…",
					delta_ph:    "Delta (0)",
					delta_title: "Signed byte delta (e.g. 0, -8, 0x10)",
					list:        make_list(
						rows,
						*selected,
						RowKind::Plain,
						Some(String::from("No matching struct or union types")),
					),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: if *delta != 0 {
					delta.to_string()
				} else {
					String::new()
				},
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::DeclareStruct { ea, query, selected } => {
			let rows = filtered_struct_types(view, query)
				.iter()
				.map(|ty| {
					let tag = match ty.kind {
						TypeKind::Union => "union",
						_ => "struct",
					};
					let cells = vec![
						("da-modal-tag", tag.to_owned()),
						("da-modal-row-lbl mono", ty.name.clone()),
						("da-modal-row-sub", format!("{} fields · {} B", ty.member_count, ty.size)),
					];
					(stencil_hash::hash(&ty.name), cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: format!("Declare struct variable · {}", view.fmt_ea(*ea)),
				sub: None,
				kbd: Some(chord_label(DisasmChord::DeclareStructVar)),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::FilterList {
					ph:   "Filter struct / union types…",
					mono: true,
					list: make_list(
						rows,
						*selected,
						RowKind::Plain,
						Some(String::from("No matching struct or union types")),
					),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::EnumPicker { ea, op_index, query, selected } => {
			let rows = filtered_enum_types(view, query)
				.iter()
				.map(|ty| {
					let cells = vec![
						("da-modal-tag", String::from("enum")),
						("da-modal-row-lbl mono", ty.name.clone()),
						("da-modal-row-sub", format!("{} values", ty.member_count)),
					];
					(stencil_hash::hash(&ty.name), cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: format!("Symbolic enum constant · {} (op {op_index})", view.fmt_ea(*ea)),
				sub: None,
				kbd: Some(String::from("M")),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::FilterList {
					ph:   "Filter enum types…",
					mono: true,
					list: make_list(
						rows,
						*selected,
						RowKind::Plain,
						Some(String::from("No matching enum types")),
					),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::EditFunction { ea, start_hex, end_hex, noreturn, library, thunk } => ModalSpec {
			key,
			wide: true,
			title: format!("Edit function · {}", view.fmt_ea(*ea)),
			sub: None,
			kbd: Some(chord_label(DisasmChord::EditFunction)),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::EditFunc { noreturn: *noreturn, library: *library, thunk: *thunk },
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: start_hex.clone(),
			init_secondary: end_hex.clone(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::EditSegment { ea, name, class, perms } => ModalSpec {
			key,
			wide: false,
			title: format!("Edit segment · {}", view.fmt_ea(*ea)),
			sub: None,
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::EditSeg,
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: name.clone(),
			init_secondary: class.clone(),
			init_tertiary: perms.clone(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::RebaseProgram { delta_hex } => {
			let (text, is_ok, is_err) = rebase_preview_text(view, delta_hex);
			ModalSpec {
				key,
				wide: false,
				title: String::from("Rebase program"),
				sub: Some(format!("base {}", view.fmt_ea(view.meta.base_ea))),
				kbd: None,
				head_extra: HeadExtra::None,
				warn: Some(
					"Rebasing shifts all segments, functions, symbols, and cross-references by the \
					 signed delta below. Save your database before rebasing.",
				),
				info: None,
				body: ModalBody::SingleInput {
					label:      Some("Delta"),
					ph:         "+0x10000, -0x400000, or decimal",
					mono:       true,
					spellcheck: false,
					status:     Some(StatusMsg {
						text,
						is_ok,
						is_err,
						patch_status: false,
						mono: false,
					}),
				},
				foot: Some(ModalFoot {
					hint:         None,
					cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
					preview_btn:  false,
					apply_label:  Cow::Borrowed("Rebase"),
					jump_calc:    false,
					apply_hidden: false,
				}),
				init_primary: delta_hex.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::Assemble { ea, text } => {
			let (st, is_ok, is_err) = assemble_preview_text(view, *ea);
			ModalSpec {
				key,
				wide: false,
				title: format!("Assemble instruction · {}", view.fmt_ea(*ea)),
				sub: Some(view.meta.arch.clone()),
				kbd: None,
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::SingleInput {
					label:      None,
					ph:         "nop, xor eax, eax, mov rax, 0x1…",
					mono:       true,
					spellcheck: false,
					status:     Some(StatusMsg {
						text: st,
						is_ok,
						is_err,
						patch_status: false,
						mono: true,
					}),
				},
				foot: Some(ModalFoot {
					hint:         None,
					cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
					preview_btn:  true,
					apply_label:  Cow::Borrowed("Patch Instruction"),
					jump_calc:    false,
					apply_hidden: false,
				}),
				init_primary: text.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::MakeArray { ea, count_str } => ModalSpec {
			key,
			wide: false,
			title: format!("Make array · {}", view.fmt_ea(*ea)),
			sub: None,
			kbd: Some(String::from("*")),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      Some("Elements"),
				ph:         "Element count (e.g. 16 or 0x20)",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  Cow::Borrowed("Create Array"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: count_str.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::MapLvar { func_ea, src_name, selected } => {
			let rows = map_lvar_candidates(view, src_name)
				.iter()
				.map(|lv| {
					let tag = if lv.is_arg { "arg" } else { "var" };
					let detail = if lv.location.is_empty() {
						lv.ty.clone()
					} else {
						format!("{} · {}", lv.ty, lv.location)
					};
					let cells = vec![
						("da-modal-tag", tag.to_owned()),
						("da-modal-row-lbl mono", lv.name.clone()),
						("da-modal-row-sub mono", detail),
					];
					(stencil_hash::hash(&lv.name), cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: false,
				title: format!("Map local variable · {src_name}"),
				sub: None,
				kbd: Some(String::from("=")),
				head_extra: HeadExtra::None,
				warn: None,
				info: Some(format!(
					"Select destination variable in {} to merge `{src_name}` into:",
					view.fmt_ea(*func_ea)
				)),
				body: ModalBody::ListOnly {
					list: make_list(
						rows,
						*selected,
						RowKind::Plain,
						Some(String::from("No other local variables in this function")),
					),
				},
				foot: Some(ModalFoot {
					hint:         None,
					cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
					preview_btn:  false,
					apply_label:  Cow::Borrowed("Map Variable"),
					jump_calc:    false,
					apply_hidden: false,
				}),
				init_primary: String::new(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::ManualOperand { ea, op_index, text } => ModalSpec {
			key,
			wide: false,
			title: format!("Manual operand · {} (op {op_index})", view.fmt_ea(*ea)),
			sub: None,
			kbd: Some(keymap::chord_label("alt+f1")),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "Custom operand text (leave empty to reset)…",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: text.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::ExportFile { kind, path } => ModalSpec {
			key,
			wide: true,
			title: stencil_i18n::tr!("disasm.produce_export_file").into_owned(),
			sub: None,
			kbd: Some(chord_label(DisasmChord::ExportFile)),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::ExportFile { kind: *kind },
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("disasm.export"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: path.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::LoadHeader { path } => ModalSpec {
			key,
			wide: false,
			title: String::from("Load C header file"),
			sub: None,
			kbd: Some(chord_label(DisasmChord::LoadHeader)),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "/path/to/types.h",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  Cow::Borrowed("Import Header"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: path.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::RunScript { path } => ModalSpec {
			key,
			wide: false,
			title: stencil_i18n::tr!("disasm.run_script_file").into_owned(),
			sub: None,
			kbd: Some(chord_label(DisasmChord::RunScript)),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "/path/to/script.py",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("disasm.run_script"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: path.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::BookmarkNote { ea, note } => ModalSpec {
			key,
			wide: false,
			title: format!("Bookmark · {}", view.fmt_ea(*ea)),
			sub: None,
			kbd: Some(keymap::chord_label("alt+m")),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "Bookmark description…",
				mono:       false,
				spellcheck: true,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("disasm.save_bookmark"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: note.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::JumpBookmark { query, selected } => {
			let items = filtered_bookmarks(view, block, query);
			let empty_msg = if block.bookmarks.is_empty() {
				format!(
					"No bookmarks saved (press {} to mark an address)",
					keymap::chord_label("alt+m")
				)
			} else {
				String::from("No matching bookmarks")
			};
			let rows = items
				.iter()
				.map(|mark| {
					let ea_str = view.fmt_ea(mark.ea);
					let label = if mark.note.is_empty() {
						view.symbol_at(mark.ea).unwrap_or_else(|| ea_str.clone())
					} else {
						mark.note.clone()
					};
					let cells = vec![
						("da-modal-tag", String::from("Mark")),
						("da-modal-row-lbl", label),
						("da-modal-row-ea mono", ea_str),
					];
					(mark.ea, cells)
				})
				.collect();
			ModalSpec {
				key,
				wide: true,
				title: stencil_i18n::tr!("disasm.jump_to_bookmark_dialog").into_owned(),
				sub: None,
				kbd: Some(chord_label(DisasmChord::JumpBookmark)),
				head_extra: HeadExtra::None,
				warn: None,
				info: None,
				body: ModalBody::FilterList {
					ph:   "Filter bookmarks by description or address…",
					mono: false,
					list: make_list(rows, *selected, RowKind::Plain, Some(empty_msg)),
				},
				foot: None,
				init_primary: query.clone(),
				init_secondary: String::new(),
				init_tertiary: String::new(),
				focus_secondary: false,
				input_sync_seq: sync_seq,
			}
		},
		ActiveModal::SetLvarType { func_ea, name, decl } => ModalSpec {
			key,
			wide: false,
			title: format!("Set variable type · {name}"),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "uint64_t, const char *, struct Foo *…",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: decl.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::SetLvarComment { func_ea, name, text } => ModalSpec {
			key,
			wide: false,
			title: format!("Variable comment · {name}"),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "Comment text (leave empty to clear)…",
				mono:       false,
				spellcheck: true,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.file_close.save"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: text.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::RenameStackVar { func_ea, offset, name } => ModalSpec {
			key,
			wide: false,
			title: format!("Rename stack variable · {}", fmt_signed_hex(*offset)),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "New stack variable name…",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_acts.rename"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: name.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::SetStackVarType { func_ea, offset, decl } => ModalSpec {
			key,
			wide: false,
			title: format!("Set stack variable type · {}", fmt_signed_hex(*offset)),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "char[32], uint64_t, struct Header…",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: decl.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::RenameRegister { func_ea, reg, name } => ModalSpec {
			key,
			wide: false,
			title: String::from("Rename register"),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: Some(String::from("V")),
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::TwoInputs {
				label1: "Register",
				ph1:    "rax, rbx, x0…",
				label2: "Alias",
				ph2:    "Alias name (leave empty to clear)…",
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_acts.rename"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: reg.clone(),
			init_secondary: name.clone(),
			init_tertiary: String::new(),
			focus_secondary: !reg.trim().is_empty(),
			input_sync_seq: sync_seq,
		},
		ActiveModal::SetSpDelta { func_ea, ea, delta_str } => ModalSpec {
			key,
			wide: false,
			title: format!("Change SP delta · {}", view.fmt_ea(*ea)),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      Some("Delta"),
				ph:         "-0x20, 0x10, or decimal bytes",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: delta_str.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::ForceCallType { func_ea, call_ea, decl } => ModalSpec {
			key,
			wide: false,
			title: format!("Force call type · {}", view.fmt_ea(*call_ea)),
			sub: Some(view.fmt_ea(*func_ea)),
			kbd: None,
			head_extra: HeadExtra::None,
			warn: None,
			info: None,
			body: ModalBody::SingleInput {
				label:      None,
				ph:         "int __fastcall(const char *, size_t) — leave empty to clear",
				mono:       true,
				spellcheck: false,
				status:     None,
			},
			foot: Some(ModalFoot {
				hint:         None,
				cancel_label: stencil_i18n::tr!("files_carly.file_close.cancel"),
				preview_btn:  false,
				apply_label:  stencil_i18n::tr!("files_carly.files_phone_branches.apply"),
				jump_calc:    false,
				apply_hidden: false,
			}),
			init_primary: decl.clone(),
			init_secondary: String::new(),
			init_tertiary: String::new(),
			focus_secondary: false,
			input_sync_seq: sync_seq,
		},
		ActiveModal::None => unreachable!(),
	}
}

fn jump_candidates(view: &DisasmView, block: &DisasmBlock, raw_query: &str) -> Vec<JumpItem> {
	let q = raw_query.trim();
	let mut items = Vec::new();
	let mut seen_names: HashSet<(u64, String)> = HashSet::default();

	// File offset syntax (`off:0x100`, `offset:256`).
	if let Some(off) = parse_file_offset(q) {
		let ea = file_offset_to_ea(view, off);
		items.push(JumpItem {
			ea,
			kind: "Off",
			label: format!("File offset 0x{off:x}"),
			detail: view.fmt_ea(ea),
			score: 10_000,
		});
	} else if let Some(ea) = parse_hex_ea(q) {
		items.push(JumpItem {
			ea,
			kind: "Addr",
			label: format!("Jump to {}", view.fmt_ea(ea)),
			detail: String::new(),
			score: 10_000,
		});
	} else if let Some(ea) = eval_jump_expr(view, q) {
		let detail = view.symbol_at(ea).unwrap_or_default();
		items.push(JumpItem {
			ea,
			kind: "Expr",
			label: format!("{q} = {}", view.fmt_ea(ea)),
			detail,
			score: 9_900,
		});
	}

	let ql = q.to_ascii_lowercase();

	for mark in &block.bookmarks {
		let label = if mark.note.is_empty() {
			view.fmt_ea(mark.ea)
		} else {
			mark.note.clone()
		};
		if let Some(score) = match_score(&ql, &label, Some(mark.ea)) {
			items.push(JumpItem {
				ea: mark.ea,
				kind: "Mark",
				label,
				detail: String::new(),
				score: score + 40,
			});
		}
	}

	for func in view.sidebar.loaded_functions() {
		let label = func.demangled.as_deref().unwrap_or(&func.name);
		let score =
			match_score(&ql, label, Some(func.ea)).or_else(|| match_score(&ql, &func.name, None));
		// A function that several folders list is loaded once for each.
		if let Some(score) = score
			&& seen_names.insert((func.ea, func.name.clone()))
		{
			items.push(JumpItem {
				ea:     func.ea,
				kind:   "Func",
				label:  label.to_owned(),
				detail: func.seg.clone(),
				score:  score + 30,
			});
		}
	}

	for name in &view.names.items {
		if seen_names.contains(&(name.ea, name.name.clone())) {
			continue;
		}
		let label = name.demangled.as_deref().unwrap_or(&name.name);
		let score =
			match_score(&ql, label, Some(name.ea)).or_else(|| match_score(&ql, &name.name, None));
		if let Some(score) = score {
			seen_names.insert((name.ea, name.name.clone()));
			items.push(JumpItem {
				ea:     name.ea,
				kind:   "Name",
				label:  label.to_owned(),
				detail: name.seg.clone(),
				score:  score + 28,
			});
		}
	}

	for exp in &view.sidebar.exports {
		if seen_names.contains(&(exp.ea, exp.name.clone())) {
			continue;
		}
		if let Some(score) = match_score(&ql, &exp.name, Some(exp.ea)) {
			items.push(JumpItem {
				ea:     exp.ea,
				kind:   "Export",
				label:  exp.name.clone(),
				detail: String::new(),
				score:  score + 25,
			});
		}
	}

	for imp in &view.sidebar.imports {
		if seen_names.contains(&(imp.ea, imp.name.clone())) {
			continue;
		}
		if let Some(score) = match_score(&ql, &imp.name, Some(imp.ea)) {
			items.push(JumpItem {
				ea:     imp.ea,
				kind:   "Import",
				label:  imp.name.clone(),
				detail: imp.module.clone(),
				score:  score + 20,
			});
		}
	}

	if !ql.is_empty() {
		for s in &view.sidebar.strings {
			if let Some(score) = match_score(&ql, &s.text, Some(s.ea)) {
				let preview = format!("\"{}\"", truncate_str(&s.text, 48));
				items.push(JumpItem {
					ea:     s.ea,
					kind:   "Str",
					label:  preview,
					detail: s.seg.clone(),
					score:  score + 18,
				});
			}
		}
	}

	for seg in &view.sidebar.segments {
		if let Some(score) = match_score(&ql, &seg.name, Some(seg.start_ea)) {
			items.push(JumpItem {
				ea:     seg.start_ea,
				kind:   "Seg",
				label:  seg.name.clone(),
				detail: seg.perm.clone(),
				score:  score + 15,
			});
		}
	}

	items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.ea.cmp(&b.ea)));
	items.truncate(MAX_JUMP_RESULTS);
	items
}

// ---------------------------------------------------------------------------
// 2. Cross-References (`X` / `Ctrl+X`)
// ---------------------------------------------------------------------------

fn filtered_xrefs(view: &DisasmView, ea: u64, show_from: bool, filter: &str) -> Vec<XrefEntry> {
	let Some(xr) = view
		.inspector
		.xrefs
		.as_ref()
		.filter(|x| x.ea == ea || x.ea == 0)
	else {
		return Vec::new();
	};
	let src = if show_from { &xr.from } else { &xr.to };
	let ql = filter.trim().to_ascii_lowercase();
	if ql.is_empty() {
		return src.clone();
	}
	src.iter()
		.filter(|e| {
			view.fmt_ea(e.ea).to_ascii_lowercase().contains(&ql)
				|| e
					.func
					.as_deref()
					.is_some_and(|f| f.to_ascii_lowercase().contains(&ql))
				|| e.kind.to_ascii_lowercase().contains(&ql)
				|| e.preview.to_ascii_lowercase().contains(&ql)
		})
		.cloned()
		.collect()
}

fn set_xref_dir(app: &mut Tern, id: u64, from: bool) {
	if let Some(v) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		&& let ActiveModal::Xrefs { show_from, selected, .. } = &mut v.modal
	{
		*show_from = from;
		*selected = 0;
		v.modal_rev = v.modal_rev.wrapping_add(1);
	}
	app.render();
}

fn toggle_xref_dir(app: &mut Tern, id: u64) {
	if let Some(v) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		&& let ActiveModal::Xrefs { show_from, selected, .. } = &mut v.modal
	{
		*show_from = !*show_from;
		*selected = 0;
		v.modal_rev = v.modal_rev.wrapping_add(1);
	}
	app.render();
}

// ---------------------------------------------------------------------------
// 5. Comment (`;` / `:` / `I` / `Shift+I` / `/`)
// ---------------------------------------------------------------------------

fn comment_slot_label(kind: Option<&str>, repeatable: bool) -> String {
	match kind {
		Some("anterior") => String::from("Anterior (I)"),
		Some("posterior") => {
			let keys = chord_label(DisasmChord::PosteriorComment);
			if keys.is_empty() {
				String::from("Posterior")
			} else {
				format!("Posterior ({keys})")
			}
		},
		Some("pseudo") => String::from("Pseudocode (/)"),
		Some("repeatable") => String::from("Repeatable (;)"),
		Some("regular") => String::from("Regular (:)"),
		_ if repeatable => String::from("Repeatable (;)"),
		_ => String::from("Regular (:)"),
	}
}

// ---------------------------------------------------------------------------
// 6. Search (`⌘F` / `Alt+T` / `Alt+B` / `Alt+I`)
// ---------------------------------------------------------------------------

const fn search_placeholder(kind: SearchKind) -> &'static str {
	match kind {
		SearchKind::Text => "Search disassembly, strings, or symbols…",
		SearchKind::Bytes => "Hex pattern with optional ?? wildcards (e.g. 48 8b ?? 24)",
		SearchKind::Immediate => "Immediate constant (e.g. 0xdeadbeef or 42)",
	}
}

fn search_status_text(searching: bool, count: usize) -> String {
	if searching {
		String::from("Searching…")
	} else if count == 0 {
		String::from("Press Enter to search")
	} else if count == 1 {
		String::from("1 match")
	} else {
		format!("{count} matches")
	}
}

fn execute_search(app: &mut Tern, id: u64) {
	let Some((kind, query, seq)) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			let rev = v.modal_rev.wrapping_add(1);
			if let ActiveModal::Search { kind, query, hits, selected, searching } = &mut v.modal {
				let q = query.trim().to_owned();
				if q.is_empty() {
					return None;
				}
				let k = *kind;
				hits.clear();
				*selected = 0;
				*searching = true;
				v.last_search_kind = k;
				v.last_search_query = q.clone();
				v.modal_rev = rev;
				Some((k, q, rev))
			} else {
				None
			}
		})
	else {
		return;
	};
	super::submit_op(
		app,
		id,
		DisasmOp::Search { kind, query, limit: MAX_SEARCH_HITS },
		PendingKind::Search { seq },
	);
	app.render();
}

// ---------------------------------------------------------------------------
// 8. Expression Calculator (`?`)
// ---------------------------------------------------------------------------

fn run_calculator_eval(app: &mut Tern, id: u64, expr: String) {
	let trimmed = expr.trim().to_owned();
	if trimmed.is_empty() {
		if let Some(v) = app
			.stage
			.registered_mut::<crate::view::disasm::DisasmView>(id)
		{
			v.calc_expr.clear();
			v.calc_result = None;
			v.modal_rev = v.modal_rev.wrapping_add(1);
		}
		app.render();
		return;
	}
	let is_ready = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.is_some_and(|v| v.phase == BackendPhase::Ready);
	if is_ready {
		super::eval_calculator(app, id, trimmed);
	} else {
		if let Some(v) = app
			.stage
			.registered_mut::<crate::view::disasm::DisasmView>(id)
		{
			v.calc_expr = trimmed.clone();
			v.calc_result = Some(eval_expr_static(v, &trimmed));
			v.modal_rev = v.modal_rev.wrapping_add(1);
		}
		app.render();
	}
}

fn jump_calculator_result(app: &mut Tern, id: u64) {
	let target = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			let expr = match &v.modal {
				ActiveModal::Calculator { expr } => expr.as_str(),
				_ => return None,
			};
			active_calc_result(v, expr).and_then(|r| if r.ok { r.value } else { None })
		});
	if let Some(ea) = target {
		super::jump_to(app, id, ea);
		super::close_modal(app, id);
	}
}

fn active_calc_result(view: &DisasmView, expr: &str) -> Option<EvalExprResult> {
	let trimmed = expr.trim();
	if trimmed.is_empty() {
		return None;
	}
	if let Some(res) = &view.calc_result
		&& res.expr.trim() == trimmed
	{
		return Some(res.clone());
	}
	Some(eval_expr_static(view, trimmed))
}

fn filtered_struct_types(view: &DisasmView, query: &str) -> Vec<Rc<TypeSummary>> {
	let ql = query.trim().to_ascii_lowercase();
	let mut out: Vec<(u32, Rc<TypeSummary>)> = view
		.sidebar
		.types
		.iter()
		.filter(|t| matches!(t.kind, TypeKind::Struct | TypeKind::Union))
		.filter_map(|t| match_score(&ql, &t.name, None).map(|s| (s, t.clone())))
		.collect();
	out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
	out.into_iter()
		.take(MAX_JUMP_RESULTS)
		.map(|(_, t)| t)
		.collect()
}

fn filtered_enum_types(view: &DisasmView, query: &str) -> Vec<Rc<TypeSummary>> {
	let ql = query.trim().to_ascii_lowercase();
	let mut out: Vec<(u32, Rc<TypeSummary>)> = view
		.sidebar
		.types
		.iter()
		.filter(|t| t.kind == TypeKind::Enum)
		.filter_map(|t| match_score(&ql, &t.name, None).map(|s| (s, t.clone())))
		.collect();
	out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
	out.into_iter()
		.take(MAX_JUMP_RESULTS)
		.map(|(_, t)| t)
		.collect()
}

fn rebase_preview_text(view: &DisasmView, delta_hex: &str) -> (String, bool, bool) {
	let trimmed = delta_hex.trim();
	if trimmed.is_empty() {
		return (String::from("Enter a signed hex or decimal byte offset"), false, false);
	}
	match parse_signed_i64(trimmed) {
		Some(delta) => {
			let next_base = view.meta.base_ea.wrapping_add_signed(delta);
			(
				format!("Delta: {}  →  New base: {}", fmt_signed_hex(delta), view.fmt_ea(next_base)),
				delta != 0,
				false,
			)
		},
		None => (String::from("Invalid signed integer (use e.g. 0x10000 or -0x400000)"), false, true),
	}
}

fn assemble_preview_text(view: &DisasmView, ea: u64) -> (String, bool, bool) {
	let Some(prev) = view.assemble_preview.as_ref().filter(|p| p.ea == ea) else {
		return (
			String::from("Click Preview to inspect machine bytes, or Patch Instruction to apply"),
			false,
			false,
		);
	};
	if prev.ok {
		let n = prev.bytes.len();
		let noun = if n == 1 { "byte" } else { "bytes" };
		(format!("Assembled ({n} {noun}): {}", prev.hex), true, false)
	} else {
		(
			prev
				.error
				.clone()
				.unwrap_or_else(|| String::from("Assembly failed")),
			false,
			true,
		)
	}
}

fn map_lvar_candidates(view: &DisasmView, src_name: &str) -> Vec<LocalVarInfo> {
	let Some(func) = view.pseudo.func.as_ref() else {
		return Vec::new();
	};
	func
		.lvars
		.iter()
		.filter(|lv| lv.name != src_name)
		.cloned()
		.collect()
}

fn filtered_bookmarks(view: &DisasmView, block: &DisasmBlock, query: &str) -> Vec<Bookmark> {
	let ql = query.trim().to_ascii_lowercase();
	let mut out: Vec<(u32, Bookmark)> = block
		.bookmarks
		.iter()
		.filter_map(|m| {
			let label = if m.note.is_empty() {
				view.fmt_ea(m.ea)
			} else {
				m.note.clone()
			};
			match_score(&ql, &label, Some(m.ea)).map(|s| (s, m.clone()))
		})
		.collect();
	out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.ea.cmp(&b.1.ea)));
	out.into_iter().map(|(_, m)| m).collect()
}

// ---------------------------------------------------------------------------
// Keyboard selection & submission helpers
// ---------------------------------------------------------------------------

fn move_selection(app: &mut Tern, id: u64, delta: isize) -> bool {
	let block = app.session.pane(id).and_then(Pane::disasm).cloned();
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	else {
		return false;
	};
	let count = match &view.modal {
		ActiveModal::Jump { query, .. } => block
			.as_ref()
			.map_or(0, |b| jump_candidates(view, b, query).len()),
		ActiveModal::Xrefs { ea, show_from, filter, .. } => {
			filtered_xrefs(view, *ea, *show_from, filter).len()
		},
		ActiveModal::Search { hits, .. } => hits.len(),
		ActiveModal::StructOffset { query, .. } | ActiveModal::DeclareStruct { query, .. } => {
			filtered_struct_types(view, query).len()
		},
		ActiveModal::EnumPicker { query, .. } => filtered_enum_types(view, query).len(),
		ActiveModal::MapLvar { src_name, .. } => map_lvar_candidates(view, src_name).len(),
		ActiveModal::JumpBookmark { query, .. } => block
			.as_ref()
			.map_or(0, |b| filtered_bookmarks(view, b, query).len()),
		_ => return false,
	};
	if count == 0 {
		return true;
	}
	match &mut view.modal {
		ActiveModal::Jump { selected, .. }
		| ActiveModal::Xrefs { selected, .. }
		| ActiveModal::Search { selected, .. }
		| ActiveModal::StructOffset { selected, .. }
		| ActiveModal::DeclareStruct { selected, .. }
		| ActiveModal::EnumPicker { selected, .. }
		| ActiveModal::MapLvar { selected, .. }
		| ActiveModal::JumpBookmark { selected, .. } => {
			let cur = *selected as isize;
			let max = (count - 1) as isize;
			*selected = (cur + delta).clamp(0, max) as usize;
		},
		_ => return false,
	}
	view.modal_rev = view.modal_rev.wrapping_add(1);
	app.render();
	true
}

fn submit_active(app: &mut Tern, id: u64) {
	let modal = match app.stage.registered::<crate::view::disasm::DisasmView>(id) {
		Some(v) => v.modal.clone(),
		None => return,
	};
	match modal {
		ActiveModal::None => {},
		ActiveModal::Jump { query, selected } => {
			let target = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|view| {
					let block = app.session.pane(id).and_then(Pane::disasm)?;
					let items = jump_candidates(view, block, &query);
					items
						.get(selected)
						.or_else(|| items.first())
						.map(|i| i.ea)
						.or_else(|| parse_file_offset(&query).map(|o| file_offset_to_ea(view, o)))
						.or_else(|| parse_hex_ea(&query))
						.or_else(|| eval_jump_expr(view, &query))
				});
			if let Some(ea) = target {
				super::jump_to(app, id, ea);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Address or symbol not found",
					"",
				);
			}
		},
		ActiveModal::Xrefs { ea, show_from, filter, selected } => {
			let target = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|view| {
					let entries = filtered_xrefs(view, ea, show_from, &filter);
					entries
						.get(selected)
						.or_else(|| entries.first())
						.map(|e| e.ea)
				});
			if let Some(dst) = target {
				super::jump_to(app, id, dst);
				super::close_modal(app, id);
			}
		},
		ActiveModal::Rename { target, lvar_func, old_name, value } => {
			let name = value.trim().to_owned();
			if !name.is_empty() {
				let op = if let Some(func_ea) = lvar_func {
					DisasmOp::RenameLvar { func_ea, old_name, new_name: name }
				} else {
					DisasmOp::Rename { target, name }
				};
				super::submit_op(app, id, op, PendingKind::Mutation);
			}
			super::close_modal(app, id);
		},
		ActiveModal::SetType { target, is_local_type, value } => {
			let decl = value.trim().to_owned();
			if !decl.is_empty() {
				let op = if is_local_type {
					DisasmOp::UpsertType { decl }
				} else {
					DisasmOp::SetType { target, decl }
				};
				super::submit_op(app, id, op, PendingKind::Mutation);
			}
			super::close_modal(app, id);
		},
		ActiveModal::Comment { ea, repeatable, kind, value } => {
			super::submit_op(
				app,
				id,
				DisasmOp::Comment { ea, text: value, repeatable, kind },
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
		ActiveModal::Search { hits, selected, .. } => {
			if let Some(hit) = hits.get(selected).or_else(|| hits.first()) {
				let ea = hit.ea;
				super::jump_to(app, id, ea);
				super::close_modal(app, id);
			} else {
				execute_search(app, id);
			}
		},
		ActiveModal::PatchBytes { ea, hex_input } => match parse_hex_bytes(&hex_input) {
			Ok(bytes) if !bytes.is_empty() => {
				super::submit_op(app, id, DisasmOp::PatchBytes { ea, bytes }, PendingKind::Mutation);
				super::close_modal(app, id);
			},
			Ok(_) => {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Enter at least one hex byte",
					"",
				);
			},
			Err(msg) => {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, msg, "");
			},
		},
		ActiveModal::Calculator { expr } => {
			run_calculator_eval(app, id, expr);
		},
		ActiveModal::StructOffset { ea, op_index, query, selected, delta } => {
			let chosen = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| {
					let items = filtered_struct_types(v, &query);
					items
						.get(selected)
						.or_else(|| items.first())
						.map(|t| t.name.clone())
				});
			if let Some(name) = chosen {
				super::submit_op(
					app,
					id,
					DisasmOp::SetOperandReprEx {
						ea,
						op_index,
						repr: OperandRepr::StructOffset,
						target: Some(name),
						delta: Some(delta),
					},
					PendingKind::Mutation,
				);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"No matching struct type selected",
					"",
				);
			}
		},
		ActiveModal::DeclareStruct { ea, query, selected } => {
			let chosen = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| {
					let items = filtered_struct_types(v, &query);
					items
						.get(selected)
						.or_else(|| items.first())
						.map(|t| t.name.clone())
				});
			if let Some(name) = chosen {
				super::submit_op(
					app,
					id,
					DisasmOp::MakeDataEx {
						ea,
						kind: DataKind::Struct,
						struct_name: Some(name),
						count: None,
					},
					PendingKind::Mutation,
				);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"No matching struct type selected",
					"",
				);
			}
		},
		ActiveModal::EnumPicker { ea, op_index, query, selected } => {
			let chosen = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| {
					let items = filtered_enum_types(v, &query);
					items
						.get(selected)
						.or_else(|| items.first())
						.map(|t| t.name.clone())
				});
			if let Some(name) = chosen {
				super::submit_op(
					app,
					id,
					DisasmOp::SetOperandReprEx {
						ea,
						op_index,
						repr: OperandRepr::Enum,
						target: Some(name),
						delta: None,
					},
					PendingKind::Mutation,
				);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"No matching enum type selected",
					"",
				);
			}
		},
		ActiveModal::EditFunction { ea, start_hex, end_hex, noreturn, library, thunk } => {
			let start_ea = if start_hex.trim().is_empty() {
				None
			} else if let Some(v) = parse_hex_ea(&start_hex) {
				Some(v)
			} else {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, "Invalid start EA", "");
				return;
			};
			let end_ea = if end_hex.trim().is_empty() {
				None
			} else if let Some(v) = parse_hex_ea(&end_hex) {
				Some(v)
			} else {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, "Invalid end EA", "");
				return;
			};
			super::submit_op(
				app,
				id,
				DisasmOp::EditFunction {
					ea,
					start_ea,
					end_ea,
					noreturn: Some(noreturn),
					library: Some(library),
					thunk: Some(thunk),
					color: None,
				},
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
		ActiveModal::EditSegment { ea, name, class, perms } => {
			let name = non_empty_trimmed(&name);
			let class = non_empty_trimmed(&class);
			let perms = non_empty_trimmed(&perms);
			if name.is_some() || class.is_some() || perms.is_some() {
				super::submit_op(
					app,
					id,
					DisasmOp::EditSegment { ea, name, class, perms },
					PendingKind::Mutation,
				);
			}
			super::close_modal(app, id);
		},
		ActiveModal::RebaseProgram { delta_hex } => {
			if let Some(delta) = parse_signed_i64(&delta_hex) {
				super::submit_op(app, id, DisasmOp::RebaseProgram { delta }, PendingKind::Mutation);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Invalid rebase delta",
					"Use signed hex (e.g. +0x10000, -0x400000) or decimal",
				);
			}
		},
		ActiveModal::Assemble { ea, text } => {
			let insn = text.trim().to_owned();
			if insn.is_empty() {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Enter an assembly instruction",
					"",
				);
				return;
			}
			super::submit_op(
				app,
				id,
				DisasmOp::Assemble { ea, text: insn, patch: true },
				PendingKind::Assemble { ea, patch: true },
			);
			super::close_modal(app, id);
		},
		ActiveModal::MakeArray { ea, count_str } => match parse_u32_count(&count_str) {
			Some(count) if count > 0 => {
				super::submit_op(app, id, DisasmOp::MakeArray { ea, count }, PendingKind::Mutation);
				super::close_modal(app, id);
			},
			_ => {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Enter a positive element count",
					"",
				);
			},
		},
		ActiveModal::MapLvar { func_ea, src_name, selected } => {
			let dst = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| {
					let vars = map_lvar_candidates(v, &src_name);
					vars
						.get(selected)
						.or_else(|| vars.first())
						.map(|lv| lv.name.clone())
				});
			if let Some(dst_name) = dst {
				super::submit_op(
					app,
					id,
					DisasmOp::MapLvar { func_ea, src_name, dst_name },
					PendingKind::Mutation,
				);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"No destination variable available",
					"",
				);
			}
		},
		ActiveModal::ManualOperand { ea, op_index, text } => {
			super::submit_op(
				app,
				id,
				DisasmOp::SetOperandReprEx {
					ea,
					op_index,
					repr: OperandRepr::Manual,
					target: Some(text.trim().to_owned()),
					delta: None,
				},
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
		ActiveModal::ExportFile { kind, path } => {
			let p = path.trim().to_owned();
			if p.is_empty() {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Enter an output file path",
					"",
				);
				return;
			}
			let func_ea = if kind == ExportKind::C {
				app.stage
					.registered::<crate::view::disasm::DisasmView>(id)
					.and_then(|v| v.current_func_ea)
			} else {
				None
			};
			super::submit_op(
				app,
				id,
				DisasmOp::ExportFile { kind, path: p, func_ea },
				PendingKind::Export { kind },
			);
			super::close_modal(app, id);
		},
		ActiveModal::LoadHeader { path } => {
			let p = path.trim().to_owned();
			if p.is_empty() {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, "Enter a C header path", "");
				return;
			}
			super::submit_op(app, id, DisasmOp::LoadHeader { path: p }, PendingKind::Mutation);
			super::close_modal(app, id);
		},
		ActiveModal::RunScript { path } => {
			let p = path.trim().to_owned();
			if p.is_empty() {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Enter a script file path",
					"",
				);
				return;
			}
			super::submit_op(
				app,
				id,
				DisasmOp::RunScriptFile { path: p.clone() },
				PendingKind::ScriptFile { path: p },
			);
			super::close_modal(app, id);
		},
		ActiveModal::BookmarkNote { ea, note } => {
			let fallback = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| v.symbol_at(ea).or_else(|| Some(v.fmt_ea(ea))))
				.unwrap_or_else(|| format!("0x{ea:x}"));
			let label = if note.trim().is_empty() {
				fallback
			} else {
				note.trim().to_owned()
			};
			if let Some(pane) = app.session.pane_mut(id)
				&& let Some(b) = pane.disasm_mut()
			{
				if let Some(existing) = b.bookmarks.iter_mut().find(|m| m.ea == ea) {
					existing.note = label;
				} else {
					b.bookmarks.push(Bookmark { ea, note: label });
				}
			}
			if let Some(v) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				v.sidebar.rev = v.sidebar.rev.wrapping_add(1);
			}
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&format!("Saved bookmark at 0x{ea:x}"),
				"",
			);
			super::close_modal(app, id);
		},
		ActiveModal::JumpBookmark { query, selected } => {
			let target = app
				.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|view| {
					let block = app.session.pane(id).and_then(Pane::disasm)?;
					let items = filtered_bookmarks(view, block, &query);
					items.get(selected).or_else(|| items.first()).map(|m| m.ea)
				});
			if let Some(ea) = target {
				super::jump_to(app, id, ea);
				super::close_modal(app, id);
			}
		},
		ActiveModal::SetLvarType { func_ea, name, decl } => {
			let d = decl.trim().to_owned();
			if !d.is_empty() {
				super::submit_op(
					app,
					id,
					DisasmOp::SetLvarType { func_ea, name, decl: d },
					PendingKind::Mutation,
				);
			}
			super::close_modal(app, id);
		},
		ActiveModal::SetLvarComment { func_ea, name, text } => {
			super::submit_op(
				app,
				id,
				DisasmOp::SetLvarComment { func_ea, name, text },
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
		ActiveModal::RenameStackVar { func_ea, offset, name } => {
			let n = name.trim().to_owned();
			if !n.is_empty() {
				super::submit_op(
					app,
					id,
					DisasmOp::RenameStackVar { func_ea, offset, name: n },
					PendingKind::Mutation,
				);
			}
			super::close_modal(app, id);
		},
		ActiveModal::SetStackVarType { func_ea, offset, decl } => {
			let d = decl.trim().to_owned();
			if !d.is_empty() {
				super::submit_op(
					app,
					id,
					DisasmOp::SetStackVarType { func_ea, offset, decl: d },
					PendingKind::Mutation,
				);
			}
			super::close_modal(app, id);
		},
		ActiveModal::RenameRegister { func_ea, reg, name } => {
			let r = reg.trim().to_owned();
			if r.is_empty() {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, "Enter a register name", "");
				return;
			}
			super::submit_op(
				app,
				id,
				DisasmOp::RenameRegister {
					func_ea,
					reg: r,
					name: name.trim().to_owned(),
					comment: None,
				},
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
		ActiveModal::SetSpDelta { func_ea, ea, delta_str } => {
			if let Some(delta) = parse_signed_i64(&delta_str) {
				super::submit_op(
					app,
					id,
					DisasmOp::SetSpDelta { func_ea, ea, delta },
					PendingKind::Mutation,
				);
				super::close_modal(app, id);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Invalid SP delta",
					"Use signed hex (e.g. -0x20) or decimal",
				);
			}
		},
		ActiveModal::ForceCallType { func_ea, call_ea, decl } => {
			let opt = non_empty_trimmed(&decl);
			super::submit_op(
				app,
				id,
				DisasmOp::ForceCallType { func_ea, call_ea, decl: opt },
				PendingKind::Mutation,
			);
			super::close_modal(app, id);
		},
	}
}

// ---------------------------------------------------------------------------
// Parsing, expression evaluation & fuzzy matching helpers
// ---------------------------------------------------------------------------

/// Evaluates an expression locally using `static_eval_expr` and known backend
/// symbols when the backend worker is unavailable or for instant Jump preview.
fn eval_expr_static(view: &DisasmView, expr: &str) -> EvalExprResult {
	let cur = (view.cursor_ea != 0).then_some(view.cursor_ea);
	if let Some(snap) = &view.static_snap {
		let res = static_eval_expr(snap, expr, cur);
		if res.ok {
			return res;
		}
	} else {
		let empty = StaticSnapshot::default();
		let res = static_eval_expr(&empty, expr, cur);
		if res.ok {
			return res;
		}
	}
	if let Some(val) = resolve_symbol_offset(view, expr) {
		return EvalExprResult {
			expr:   expr.to_owned(),
			ok:     true,
			value:  Some(val),
			signed: Some(val as i64),
			hex:    format!("0x{val:x}"),
			dec:    val.to_string(),
			bin:    format!("0b{val:b}"),
			oct:    format!("0o{val:o}"),
			ascii:  format_u64_ascii(val),
			symbol: view.symbol_at(val),
			error:  None,
		};
	}
	let empty = StaticSnapshot::default();
	static_eval_expr(view.static_snap.as_ref().unwrap_or(&empty), expr, cur)
}

/// Evaluates an arithmetic or symbol+offset expression for Jump Anywhere (`G`).
fn eval_jump_expr(view: &DisasmView, raw: &str) -> Option<u64> {
	let q = raw.trim();
	if q.is_empty() {
		return None;
	}
	let looks_like_expr = q.bytes().any(|b| {
		matches!(
			b,
			b'+'
				| b'-'
				| b'*'
				| b'/'
				| b'%'
				| b'<'
				| b'>'
				| b'&'
				| b'|'
				| b'^'
				| b'~'
				| b'('
				| b')'
				| b'$'
		)
	}) || matches!(
		q.to_ascii_lowercase().as_str(),
		"here" | "base" | "imagebase" | "entry" | "min_ea" | "max_ea"
	);
	if !looks_like_expr {
		return None;
	}
	let res = eval_expr_static(view, q);
	if res.ok { res.value } else { None }
}

/// Resolves `<symbol> + <offset>` or `<symbol> - <offset>` using loaded backend
/// tables (`names`, `functions`, `exports`, `imports`, `segments`).
fn resolve_symbol_offset(view: &DisasmView, raw: &str) -> Option<u64> {
	let q = raw.trim();
	let (lhs, op, rhs) = if let Some((l, r)) = q.rsplit_once('+') {
		(l.trim(), 1i64, r.trim())
	} else if let Some((l, r)) = q.rsplit_once('-') {
		if l.trim().is_empty() {
			return None;
		}
		(l.trim(), -1i64, r.trim())
	} else {
		return None;
	};
	let base = lookup_symbol_ea(view, lhs)?;
	let off = parse_u64_lit(rhs)?;
	if op >= 0 {
		Some(base.wrapping_add(off))
	} else {
		Some(base.wrapping_sub(off))
	}
}

fn lookup_symbol_ea(view: &DisasmView, sym: &str) -> Option<u64> {
	if let Some(ea) = parse_u64_lit(sym) {
		return Some(ea);
	}
	if matches!(sym, "$" | "." | "here") {
		return (view.cursor_ea != 0).then_some(view.cursor_ea);
	}
	if let Some(f) = view
		.sidebar
		.functions
		.iter()
		.find(|f| f.name == sym || f.demangled.as_deref() == Some(sym))
	{
		return Some(f.ea);
	}
	if let Some(n) = view
		.names
		.items
		.iter()
		.find(|n| n.name == sym || n.demangled.as_deref() == Some(sym))
	{
		return Some(n.ea);
	}
	if let Some(e) = view.sidebar.exports.iter().find(|e| e.name == sym) {
		return Some(e.ea);
	}
	if let Some(i) = view.sidebar.imports.iter().find(|i| i.name == sym) {
		return Some(i.ea);
	}
	if let Some(s) = view.sidebar.segments.iter().find(|s| s.name == sym) {
		return Some(s.start_ea);
	}
	None
}

fn format_u64_ascii(val: u64) -> String {
	if val == 0 {
		return String::new();
	}
	let bytes = val.to_le_bytes();
	let len = bytes
		.iter()
		.rposition(|&b| b != 0)
		.map_or(0, |last| last + 1);
	bytes[..len]
		.iter()
		.map(|&b| {
			if (0x20..=0x7e).contains(&b) {
				char::from(b)
			} else {
				'.'
			}
		})
		.collect()
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
	let t = raw.trim();
	(!t.is_empty()).then(|| t.to_owned())
}

fn truncate_str(s: &str, max_chars: usize) -> String {
	let clean: String = s
		.chars()
		.map(|c| match c {
			'\n' | '\r' | '\t' => ' ',
			other => other,
		})
		.collect();
	if clean.chars().count() <= max_chars {
		clean
	} else {
		let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
		out.push('…');
		out
	}
}

fn fmt_signed_hex(v: i64) -> String {
	if v < 0 {
		format!("-0x{:x}", v.unsigned_abs())
	} else {
		format!("+0x{v:x}")
	}
}

/// Parses an unsigned integer literal (`0x10`, `10h`, `0b1010`, `0o77`, or
/// decimal `42`).
fn parse_u64_lit(raw: &str) -> Option<u64> {
	let s = raw.trim();
	if s.is_empty() {
		return None;
	}
	if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
		u64::from_str_radix(hex, 16).ok()
	} else if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
		u64::from_str_radix(bin, 2).ok()
	} else if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
		u64::from_str_radix(oct, 8).ok()
	} else if let Some(hex) = s.strip_suffix('h').or_else(|| s.strip_suffix('H')) {
		u64::from_str_radix(hex, 16).ok()
	} else {
		s.parse::<u64>().ok()
	}
}

/// Parses a signed 64-bit integer (`+0x100`, `-0x20`, `-16`, `4096`).
fn parse_signed_i64(raw: &str) -> Option<i64> {
	let s = raw.trim();
	if s.is_empty() {
		return None;
	}
	let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
		(true, r.trim())
	} else if let Some(r) = s.strip_prefix('+') {
		(false, r.trim())
	} else {
		(false, s)
	};
	let mag = parse_u64_lit(rest)?;
	if neg {
		if mag == (i64::MAX as u64) + 1 {
			Some(i64::MIN)
		} else {
			i64::try_from(mag).ok().map(|v| -v)
		}
	} else {
		i64::try_from(mag).ok()
	}
}

/// Parses an element count as `u32` (decimal or `0x` hex).
fn parse_u32_count(raw: &str) -> Option<u32> {
	parse_u64_lit(raw).and_then(|v| u32::try_from(v).ok())
}

/// Parses a hex address (`0x401000`, `401000`, `401000h`).
fn parse_hex_ea(raw: &str) -> Option<u64> {
	let s = raw.trim();
	if s.is_empty() {
		return None;
	}
	let body = s
		.strip_prefix("0x")
		.or_else(|| s.strip_prefix("0X"))
		.or_else(|| s.strip_suffix('h'))
		.or_else(|| s.strip_suffix('H'))
		.unwrap_or(s);
	if body.is_empty() || body.len() > 16 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
		return None;
	}
	u64::from_str_radix(body, 16).ok()
}

/// Parses a file offset (`off:0x100`, `off:256`, `offset:0x100`).
fn parse_file_offset(raw: &str) -> Option<u64> {
	let s = raw.trim();
	let rest = s
		.strip_prefix("off:")
		.or_else(|| s.strip_prefix("OFF:"))
		.or_else(|| s.strip_prefix("offset:"))
		.or_else(|| s.strip_prefix("OFFSET:"))?
		.trim();
	parse_u64_lit(rest)
}

/// Translates a file offset into a virtual effective address using segment
/// maps.
fn file_offset_to_ea(view: &DisasmView, off: u64) -> u64 {
	let segs = if !view.sidebar.segments.is_empty() {
		&view.sidebar.segments
	} else {
		&view.nav_band.segments
	};
	for seg in segs {
		if let Some(foff) = seg.file_offset {
			let len = seg.end_ea.saturating_sub(seg.start_ea);
			if off >= foff && off < foff.saturating_add(len) {
				return seg.start_ea.saturating_add(off - foff);
			}
		}
	}
	view.meta.base_ea.saturating_add(off)
}

/// Case-insensitive fuzzy/substring scorer for Jump Anywhere candidates.
fn match_score(query_lower: &str, candidate: &str, ea: Option<u64>) -> Option<u32> {
	if query_lower.is_empty() {
		return Some(100);
	}
	let cl = candidate.to_ascii_lowercase();
	if cl == query_lower {
		return Some(1000);
	}
	if cl.starts_with(query_lower) {
		return Some(800u32.saturating_sub(cl.len().min(200) as u32));
	}
	if let Some(pos) = cl.find(query_lower) {
		return Some(500u32.saturating_sub(pos.min(200) as u32));
	}
	if let Some(addr) = ea {
		let hex = format!("{addr:x}");
		if hex.contains(query_lower.trim_start_matches("0x")) {
			return Some(350);
		}
	}
	// Subsequence match.
	let mut q_chars = query_lower.chars().peekable();
	let mut matched = 0u32;
	for ch in cl.chars() {
		if q_chars.peek() == Some(&ch) {
			q_chars.next();
			matched += 1;
		}
	}
	if q_chars.peek().is_none() && matched > 0 {
		Some(200u32.saturating_sub(cl.len().min(150) as u32))
	} else {
		None
	}
}

/// Parses a hex byte string like `"90 90 90"`, `"0x90, 0xeb"`, or `"9090eb02"`.
fn parse_hex_bytes(input: &str) -> Result<Vec<u8>, &'static str> {
	let trimmed = input.trim();
	if trimmed.is_empty() {
		return Ok(Vec::new());
	}
	let mut nibbles = String::with_capacity(trimmed.len());
	let mut chars = trimmed.chars().peekable();
	while let Some(c) = chars.next() {
		if c.is_ascii_whitespace() || c == ',' || c == ';' {
			continue;
		}
		if c == '0' && matches!(chars.peek(), Some('x' | 'X')) {
			chars.next();
			continue;
		}
		if c == '\\' && matches!(chars.peek(), Some('x' | 'X')) {
			chars.next();
			continue;
		}
		if c.is_ascii_hexdigit() {
			nibbles.push(c);
		} else {
			return Err("Invalid hex character in byte sequence");
		}
	}
	if nibbles.len() % 2 != 0 {
		return Err("Odd number of hex digits");
	}
	let mut out = Vec::with_capacity(nibbles.len() / 2);
	for pair in nibbles.as_bytes().chunks_exact(2) {
		let hi = hex_val(pair[0]).ok_or("Invalid hex digit")?;
		let lo = hex_val(pair[1]).ok_or("Invalid hex digit")?;
		out.push((hi << 4) | lo);
	}
	Ok(out)
}

const fn hex_val(b: u8) -> Option<u8> {
	match b {
		b'0'..=b'9' => Some(b - b'0'),
		b'a'..=b'f' => Some(b - b'a' + 10),
		b'A'..=b'F' => Some(b - b'A' + 10),
		_ => None,
	}
}

fn patch_preview_text(input: &str) -> (String, bool) {
	if input.trim().is_empty() {
		return (String::from("Enter space-separated hex bytes (e.g. 90 90 90)"), false);
	}
	match parse_hex_bytes(input) {
		Ok(bytes) => {
			let hex: Vec<String> = bytes.iter().take(16).map(|b| format!("{b:02x}")).collect();
			let tail = if bytes.len() > 16 { " …" } else { "" };
			let noun = if bytes.len() == 1 { "byte" } else { "bytes" };
			(format!("{} {noun}: {}{tail}", bytes.len(), hex.join(" ")), false)
		},
		Err(err) => (err.to_owned(), true),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		plugins::PluginKeys,
		settings::{Binding, Settings},
		view::keymap::Action,
	};

	#[test]
	fn an_open_dialog_updates_its_shortcut_without_resetting_the_input() {
		let mut ui = Document::new();
		let body = ui.body();
		let mut settings = Settings::default();
		let plugins = PluginKeys::default();
		let block = DisasmBlock::new(Default::default(), None, &settings.disasm);
		let mut view = super::super::mount(&mut ui, body, 1, &block);
		view.modal = ActiveModal::LoadHeader { path: String::new() };
		let bind = |settings: &mut Settings, key: &str| {
			settings.keybinds.clear();
			settings
				.keybinds
				.insert(key.into(), Binding::One(Action::Disasm(DisasmChord::LoadHeader).to_string()));
			assert!(keymap::apply(settings, &plugins).is_empty());
		};
		bind(&mut settings, "f6");
		sync(&mut ui, &view, &block);
		let hint = |ui: &Document| ui.text_content(ui.query_all(".da-modal-kbd").unwrap()[0]);
		assert_eq!(hint(&ui), "F6");
		let input = ui.focused().expect("header path field");
		ui.set_input_value(input, "types.h");

		bind(&mut settings, "f7");
		bind(&mut settings, "f8");
		sync(&mut ui, &view, &block);
		keymap::apply(&Settings::default(), &plugins);
		assert_eq!(hint(&ui), "F8");
		assert_eq!(ui.focused(), Some(input));
		assert_eq!(ui.input_value(input), "types.h");
	}
}

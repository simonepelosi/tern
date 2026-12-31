//! Disassembler blocks: native GPU-accelerated binary analysis workspace in
//! Tern.
//!
//! ```text
//! .tn-pane.disasm
//!   .da-root
//!     .da-head      calm 36px Geist bar: [sidebar] [Disasm|Graph|Pseudo|Hex] · segment › symbol · backend · [split|dir|swap|info|repl|save|⋯|✕]
//!     .da-navband   6px interactive muted-Geist address-space minimap
//!     .da-main
//!       .da-side    collapsible docked navigator (Funcs · Names · Strings · Types · Imports · Exports · Segs · Marks · Problems · Libs)
//!       .da-stage   primary surface (Linear ⇄ Graph ⇄ Pseudo ⇄ Hex) + optional synced companion split
//!       .da-sheet   resizable right EA Inspector sheet (Xrefs · Stack/Locals · Data Interpreter · Type)
//!     .da-drawer    collapsible bottom drawer (Python REPL · Analysis Log · Patched Bytes · Calculator · History)
//!     .da-modal-host floating glass modals (Jump G, Xrefs X, Rename N, Set Type Y, Comment ;, Search, Patch)
//! ```

pub mod drawer;
pub mod graph;
pub mod hex;
pub mod inspector;
pub mod keys;
pub mod linear;
pub mod menus;
pub mod modals;
pub mod navband;
pub mod pages;
pub mod pseudo;
pub mod sidebar;
pub mod state;
pub mod world;

use std::{
	fs,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
};

use stencil_disasm::{
	BackendId, DecompileOptions, DisasmOp, DisasmReply, ExportKind, FindNextKind, InvalidationScope,
	LayoutMetrics, OperandRepr, PagedList, SearchKind, analyze_static, layout_cfg, layout_proximity,
	static_linear_slice,
};
#[cfg(native)]
use stencil_disasm::{DisasmError, DisasmEvent, OpenOptions};
use stencil_kit::ToastLevel;
use stencil_ui::{
	Document, EventKind, InlineStyle, NodeId, PointerButton, RetainedComponent, Tag,
	css::{Length, Property, Value},
	ui,
};
use tern_icons::Icon;

pub use self::state::{
	ActiveModal, BackendPhase, DisasmManager, DisasmView, DrawerState, FolderEdit, GraphState,
	HexState, InspectorState, LINEAR_PAGE_ROWS, LinearState, PendingKind, PseudoState, ReplEntry,
	ResizeDrag, ResizeTarget, SidebarState, TopMenuKind,
};
use super::{
	Tern,
	commands::Command,
	guard,
	keymap::{self, Action, DisasmChord},
	services::Capability,
};
use crate::session::{
	Pane,
	disasm::{
		Bookmark, DEFAULT_DRAWER_HEIGHT, DEFAULT_INSPECTOR_WIDTH, DEFAULT_SIDE_WIDTH,
		DEFAULT_SPLIT_RATIO, DisasmBlock, DrawerTab, LayoutPreset, PrimaryMode, SideTab,
		SplitCompanion, StageSurface,
	},
	file::{FileRef, Open, Where},
	hosts,
};

/// Prefer configured keys, but a local Shift gesture runs before the keymap
/// and can't start a global sequence, even one bound to the same action.
fn chord_label(chord: DisasmChord) -> String {
	let shift = stencil_ui::Modifiers { shift: true, ..Default::default() };
	let map = keymap::current();
	let action = Action::Disasm(chord);
	if let Some(binding) = map.keys(&action).find(|binding| {
		let [first, rest @ ..] = *binding else {
			return false;
		};
		if first.mods != shift {
			return true;
		}
		let key = super::keys::binding_press(first).latin_key().lowercase();
		keys::SHIFT_GESTURES
			.iter()
			.find(|(k, _)| *k == key)
			.is_none_or(|(_, local)| rest.is_empty() && *local == chord)
	}) {
		return keymap::label(&keymap::caps(binding));
	}
	keys::SHIFT_GESTURES
		.iter()
		.find(|(_, local)| *local == chord)
		.map_or_else(String::new, |&(key, _)| {
			keymap::label(&keymap::caps(&[stencil_ui::Shortcut { key, mods: shift }]))
		})
}

fn chord_title(title: &str, chord: DisasmChord) -> String {
	let keys = chord_label(chord);
	if keys.is_empty() {
		title.to_owned()
	} else {
		format!("{title}  {keys}")
	}
}

/// Opens `file` in a new (or reused) `DisasmBlock` pane at `how`.
pub fn open_file(app: &mut Tern, file: FileRef, how: Where) -> Option<u64> {
	let how = match how {
		Where::Preview | Where::Replace(_) => Where::Default,
		other => other,
	};
	let block = DisasmBlock::new(file.path.clone(), None, &app.session.settings.disasm);
	let id = app.session.open_disasm(file.host, block, how);
	app.render();
	Some(id)
}

/// Opens an arbitrary path on local host in a `DisasmBlock` (called from
/// metadata cards, palette, or File menu).
pub fn open_path(app: &mut Tern, path: PathBuf, slice_arch: Option<String>, how: Where) -> u64 {
	let block = DisasmBlock::new(path, slice_arch, &app.session.settings.disasm);
	let id = app.session.open_disasm(hosts::LOCAL, block, how);
	app.render();
	id
}

#[derive(Clone)]
enum DisasmAct {
	CycleSidebar,
	OpenJump,
	SetMode(PrimaryMode),
	SwitchSlice(String),
	ToggleSplit,
	ToggleSplitDir,
	SwapPanes,
	ToggleInspector,
	ToggleDrawer,
	SaveDb,
	OpenActionsMenu(f32, f32),
	Close,
	ResizeStart { target: ResizeTarget, node: NodeId, x: f32, y: f32 },
	ResizeMove { target: ResizeTarget, x: f32, y: f32 },
	ResizeEnd { target: ResizeTarget, node: NodeId },
	ResizeReset(ResizeTarget),
}

#[derive(Clone, Default)]
struct ResizerProps {
	target:     ResizeTarget,
	horizontal: bool,
	hidden:     bool,
	dragging:   bool,
}

struct Resizer;

impl RetainedComponent for Resizer {
	type Action = std::convert::Infallible;
	type Props<'a> = ResizerProps;
	type State = ResizerProps;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let node = doc.create(Tag::Div);
		doc.add_class(node, "da-resizer");
		doc.set_attr(node, "role", "separator");
		doc.append(parent, node);
		(node, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, p: Self::Props<'_>) {
		*state = p;
	}

	fn render(doc: &mut Document, root: NodeId, p: &mut Self::State) {
		let target = p.target;
		let title = match target {
			ResizeTarget::Side => "Drag to resize sidebar (double-click to reset)",
			ResizeTarget::Stage => "Drag to resize split (double-click to reset)",
			ResizeTarget::Inspector => "Drag to resize inspector (double-click to reset)",
			ResizeTarget::Drawer => "Drag to resize drawer (double-click to reset)",
		};
		let orient = if p.horizontal {
			"horizontal"
		} else {
			"vertical"
		};
		ui!(patch doc, root =>
			<div class="da-resizer"
				class:da-resizer-h={p.horizontal}
				class:da-resizer-v={!p.horizontal}
				class:hidden={p.hidden}
				class:is-dragging={p.dragging}
				role="separator"
				aria-orientation={orient}
				title={title}
				on:pointerdown={move |doc, ev| {
					if ev.button != PointerButton::Primary {
						return;
					}
					ev.prevent();
					ev.stop();
					doc.set_pointer_capture(ev.current);
					doc.emit(ev.current, DisasmAct::ResizeStart {
						target,
						node: ev.current,
						x: ev.x,
						y: ev.y,
					});
				}}
				on:pointermove={move |doc, ev| {
					doc.emit(ev.current, DisasmAct::ResizeMove {
						target,
						x: ev.x,
						y: ev.y,
					});
				}}
				on:pointerup={move |doc, ev| doc.emit(ev.current, DisasmAct::ResizeEnd { target, node: ev.current })}
				on:pointercancel={move |doc, ev| doc.emit(ev.current, DisasmAct::ResizeEnd { target, node: ev.current })}
				on:lostpointercapture={move |doc, ev| doc.emit(ev.current, DisasmAct::ResizeEnd { target, node: ev.current })}
				on:dblclick={move |doc, ev| {
					ev.stop();
					doc.emit(ev.current, DisasmAct::ResizeReset(target));
				}}/>
		);
	}
}

#[derive(Clone, Default)]
struct SliceItem {
	arch:   String,
	active: bool,
}

#[derive(Clone, Default)]
struct DisasmPaneProps {
	mode:           PrimaryMode,
	crumb_seg:      Option<String>,
	crumb_sym:      String,
	crumb_tip:      String,
	slices:         Vec<SliceItem>,
	status_text:    String,
	is_busy:        bool,
	is_ready:       bool,
	is_warn:        bool,
	dirty:          bool,
	side_collapsed: bool,
	side_hidden:    bool,
	show_split:     bool,
	split_vertical: bool,
	split_swapped:  bool,
	inspector_open: bool,
	drawer_open:    bool,
	dragging:       Option<ResizeTarget>,
}

pub(in crate::view) const DISASM: stencil_ui::Sheet =
	stencil_ui::sheet!("../../../styles/disasm.css");

struct DisasmPane;

impl RetainedComponent for DisasmPane {
	type Action = std::convert::Infallible;
	type Props<'a> = DisasmPaneProps;
	type State = DisasmPaneProps;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-disasm", &DISASM));

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "da-root");
		doc.set_attr(root, "tabindex", 0);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, p: Self::Props<'_>) {
		*state = p;
	}

	fn render(doc: &mut Document, root: NodeId, p: &mut Self::State) {
		let bool_str = |b: bool| if b { "true" } else { "false" };
		let crumb_seg_txt = p
			.crumb_seg
			.as_deref()
			.map_or_else(String::new, |s| format!("{s} › "));
		let save_title = if p.dirty {
			stencil_i18n::tr!("disasm.save_database_unsaved")
		} else {
			stencil_i18n::tr!("disasm.save_database")
		};

		let slice_pills: Vec<(String, bool)> = p
			.slices
			.iter()
			.map(|s| (s.arch.clone(), s.active))
			.collect();
		let mode = p.mode;
		let crumb_tip = p.crumb_tip.clone();
		let crumb_seg_none = p.crumb_seg.is_none();
		let crumb_sym = p.crumb_sym.clone();
		let status_text = p.status_text.clone();
		let is_busy = p.is_busy;
		let is_ready = p.is_ready;
		let is_warn = p.is_warn;
		let dirty = p.dirty;
		let side_collapsed = p.side_collapsed;
		let side_hidden = p.side_hidden;
		let show_split = p.show_split;
		let split_vertical = p.split_vertical;
		let split_swapped = p.split_swapped;
		let inspector_open = p.inspector_open;
		let drawer_open = p.drawer_open;
		let dragging = p.dragging;

		ui!(patch doc, root =>
			<div class="da-root"
				class:side-collapsed={side_collapsed && !side_hidden}
				class:side-hidden={side_hidden}
				class:has-split={show_split}
				class:has-inspector={inspector_open}
				class:has-drawer={drawer_open}
				tabindex=0>
				<div class="da-head" role="toolbar" aria-label={stencil_i18n::tr!("disasm.disassembler_toolbar")}>
					<div class="da-head-left">
						<button class="da-ic-btn da-side-toggle"
							class:on={!side_hidden}
							aria-pressed={bool_str(!side_hidden)}
							title={stencil_i18n::tr!("disasm.toggle_navigator_shortcut")}
							aria-label={stencil_i18n::tr!("disasm.toggle_navigator")}
							on:click={DisasmAct::CycleSidebar}><i:sidebar/></button>
						<div class="da-seg" role="tablist" aria-label={stencil_i18n::tr!("disasm.primary_view")}>
							<button class="da-seg-btn da-seg-ic"
								class:on={mode == PrimaryMode::Linear}
								role="tab"
								aria-selected={bool_str(mode == PrimaryMode::Linear)}
								title="Linear disassembly  Space"
								aria-label="Linear disassembly"
								on:click={DisasmAct::SetMode(PrimaryMode::Linear)}><i:align-left/></button>
							<button class="da-seg-btn da-seg-ic"
								class:on={mode == PrimaryMode::Graph}
								role="tab"
								aria-selected={bool_str(mode == PrimaryMode::Graph)}
								title="Control-flow graph  Space"
								aria-label="Control-flow graph"
								on:click={DisasmAct::SetMode(PrimaryMode::Graph)}><i:diagram/></button>
							<button class="da-seg-btn da-seg-ic"
								class:on={mode == PrimaryMode::Pseudo}
								role="tab"
								aria-selected={bool_str(mode == PrimaryMode::Pseudo)}
								title="Pseudocode  F5"
								aria-label="Pseudocode"
								on:click={DisasmAct::SetMode(PrimaryMode::Pseudo)}><i:braces/></button>
							<button class="da-seg-btn da-seg-ic"
								class:on={mode == PrimaryMode::Hex}
								role="tab"
								aria-selected={bool_str(mode == PrimaryMode::Hex)}
								title="Hex view"
								aria-label="Hex view"
								on:click={DisasmAct::SetMode(PrimaryMode::Hex)}><i:binary/></button>
						</div>
					</div>
					<div class="da-head-crumb">
						<button class="da-crumb-btn"
							title={crumb_tip}
							aria-label={stencil_i18n::tr!("disasm.jump_to_address_or_symbol")}
							on:click={DisasmAct::OpenJump}>
							<span class="da-crumb-seg" class:hidden={crumb_seg_none}>{crumb_seg_txt}</span>
							<span class="da-crumb-sym">{crumb_sym}</span>
						</button>
						<span class="da-slice-host" class:hidden={slice_pills.is_empty()}>
							for (arch, active) in slice_pills.iter(), key = arch.clone() {
								<button class="da-slice-pill" class:on={*active}
									on:click={DisasmAct::SwitchSlice(arch.clone())}>{arch.clone()}</button>
							}
						</span>
						<span class="da-head-meta"
							class:is-busy={is_busy}
							class:is-ready={is_ready}
							class:is-warn={is_warn}>
							<span class="da-meta-spin" class:hidden={!is_busy} aria-hidden="true"/>
							<span class="da-meta-text">{status_text}</span>
						</span>
					</div>
					<div class="da-head-right">
						<button class="da-ic-btn da-btn-split"
							class:on={show_split}
							aria-pressed={bool_str(show_split)}
							title={stencil_i18n::tr!("disasm.toggle_split_view")}
							aria-label={stencil_i18n::tr!("disasm.toggle_split_view")}
							on:click={DisasmAct::ToggleSplit}><i:split/></button>
						<button class="da-ic-btn da-btn-split-dir"
							class:hidden={!show_split}
							class:on={show_split && split_vertical}
							aria-pressed={bool_str(show_split && split_vertical)}
							title={stencil_i18n::tr!("disasm.toggle_horizontal_vertical_split")}
							aria-label={stencil_i18n::tr!("disasm.toggle_horizontal_or_vertical_split")}
							on:click={DisasmAct::ToggleSplitDir}><i:split-down/></button>
						<button class="da-ic-btn da-btn-swap"
							class:hidden={!show_split}
							class:on={show_split && split_swapped}
							aria-pressed={bool_str(show_split && split_swapped)}
							title={stencil_i18n::tr!("disasm.swap_split_panes")}
							aria-label={stencil_i18n::tr!("disasm.swap_split_panes")}
							on:click={DisasmAct::SwapPanes}><i:swap/></button>
						<button class="da-ic-btn da-btn-insp"
							class:on={inspector_open}
							aria-pressed={bool_str(inspector_open)}
							title={stencil_i18n::tr!("disasm.toggle_inspector_shortcut")}
							aria-label={stencil_i18n::tr!("disasm.toggle_inspector")}
							on:click={DisasmAct::ToggleInspector}><i:info/></button>
						<button class="da-ic-btn da-btn-repl"
							class:on={drawer_open}
							aria-pressed={bool_str(drawer_open)}
							title={stencil_i18n::tr!("disasm.toggle_console_tools_shortcut", shortcut = keymap::chord_label("cmd+j"))}
							aria-label={stencil_i18n::tr!("disasm.toggle_console_and_tools")}
							on:click={DisasmAct::ToggleDrawer}><i:terminal/></button>
						<button class="da-ic-btn da-btn-save"
							class:is-dirty={dirty}
							title={chord_title(&save_title, DisasmChord::Save)}
							aria-label={stencil_i18n::tr!("disasm.save_database")}
							on:click={DisasmAct::SaveDb}>
							<i:save/>
							<span class="da-dirty-dot" class:hidden={!dirty} aria-hidden="true"/>
						</button>
						<button class="da-ic-btn da-actions-btn"
							aria-haspopup="menu"
							title={stencil_i18n::tr!("disasm.actions_menus")}
							aria-label={stencil_i18n::tr!("disasm.actions_and_menus")}
							on:pointerdown={move |doc, ev| {
								if ev.button != PointerButton::Primary {
									return;
								}
								ev.stop();
								ev.prevent();
								let rect = doc.rect(ev.current).raw();
								doc.emit(ev.current, DisasmAct::OpenActionsMenu(rect.x, rect.y + rect.h + 4.0));
							}}><i:more/></button>
					</div>
					// Hidden where the pane wears its header, which has its own (shell.css).
					<button class="da-ic-btn tn-bar-x"
						title={Command::ClosePane.title()}
						aria-label={stencil_i18n::tr!("stage.stage.close_block")}
						on:click={DisasmAct::Close}><i:x/></button>
				</div>
				<div class="da-nav-slot"/>
				<div class="da-main">
					<div class="da-side-slot" class:hidden={side_hidden}/>
					<Resizer props={ResizerProps {
						target:     ResizeTarget::Side,
						horizontal: false,
						hidden:     side_collapsed || side_hidden,
						dragging:   dragging == Some(ResizeTarget::Side),
					}}/>
					<div class="da-stage"
						class:is-split-v={show_split && split_vertical}
						class:is-swapped={show_split && split_swapped}>
						<div class="da-primary-slot"/>
						<Resizer props={ResizerProps {
							target:     ResizeTarget::Stage,
							horizontal: split_vertical,
							hidden:     !show_split,
							dragging:   dragging == Some(ResizeTarget::Stage),
						}}/>
						<div class="da-split-slot" class:hidden={!show_split}/>
					</div>
					<Resizer props={ResizerProps {
						target:     ResizeTarget::Inspector,
						horizontal: false,
						hidden:     !inspector_open,
						dragging:   dragging == Some(ResizeTarget::Inspector),
					}}/>
					<div class="da-insp-slot"/>
				</div>
				<Resizer props={ResizerProps {
					target:     ResizeTarget::Drawer,
					horizontal: true,
					hidden:     !drawer_open,
					dragging:   dragging == Some(ResizeTarget::Drawer),
				}}/>
				<div class="da-drawer-slot"/>
				<footer class="da-foot hidden"/>
				<div class="da-modal-host"/>
			</div>
		);
	}
}

/// Direct child of `parent` carrying `class`.
fn child_with_class(ui: &Document, parent: NodeId, class: &str) -> Option<NodeId> {
	ui.children(parent)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, class))
}

/// Locates `.da-modal-host` inside `root` (`.da-root`).
pub(super) fn modal_slot(ui: &Document, root: NodeId) -> NodeId {
	child_with_class(ui, root, "da-modal-host").expect("DisasmPane modal slot")
}

/// Locates `.da-stage` inside `root` (`.da-root`).
fn stage_node(ui: &Document, root: NodeId) -> Option<NodeId> {
	let main = child_with_class(ui, root, "da-main")?;
	child_with_class(ui, main, "da-stage")
}

/// Locates `(.da-primary-slot, .da-split-slot)` inside `root` (`.da-root`).
fn stage_slots(ui: &Document, root: NodeId) -> Option<(NodeId, NodeId)> {
	let stage = stage_node(ui, root)?;
	let primary = child_with_class(ui, stage, "da-primary-slot")?;
	let split = child_with_class(ui, stage, "da-split-slot")?;
	Some((primary, split))
}

/// Locates a mounted stage surface root carrying `class` inside
/// `.da-primary-slot` or `.da-split-slot`.
fn stage_surface_node(ui: &Document, root: NodeId, class: &str) -> Option<NodeId> {
	let (primary, split) = stage_slots(ui, root)?;
	child_with_class(ui, primary, class).or_else(|| child_with_class(ui, split, class))
}

/// Mounts a [`DisasmView`] inside `.tn-body` for pane `id`.
fn mount(ui: &mut Document, body: NodeId, id: u64, block: &DisasmBlock) -> DisasmView {
	let init_props = DisasmPaneProps {
		mode: block.primary_surface.to_primary_mode(),
		crumb_sym: block.name().to_owned(),
		crumb_tip: String::from("Jump anywhere  G"),
		status_text: String::from("Starting…"),
		is_busy: true,
		side_collapsed: block.side_collapsed,
		side_hidden: block.side_hidden,
		show_split: block.split_open && !block.primary_surface.same_widget(block.split_surface),
		split_vertical: block.split_vertical,
		split_swapped: block.split_swapped,
		inspector_open: block.inspector_open,
		drawer_open: block.drawer_open,
		..Default::default()
	};
	let root = ui.mount_component::<DisasmPane>(body, init_props);
	ui.on_action(root, move |doc, act: &DisasmAct| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_disasm_action(app, id, &act));
		true
	});

	// Keyboard handler on root: claim only what `handle_key` takes, so typing
	// in the modals' fields and the window's own chords pass through.
	ui.on(root, EventKind::KeyDown, move |doc, ev| {
		let Some(press) = ev.key_press() else {
			return;
		};
		let Some(scope) = doc.context::<keys::KeyScope>(ev.current).copied() else {
			return;
		};
		let in_field = doc
			.closest(ev.target, "input,textarea,[contenteditable]")
			.is_some();
		if !keys::claims(&scope, &press, in_field) {
			return;
		}
		ev.stop();
		ev.prevent();
		crate::view::defer(doc, move |app| {
			keys::handle_key(app, id, &press);
		});
	});

	let nav_host = child_with_class(ui, root, "da-nav-slot").expect("DisasmPane nav slot");
	let main = child_with_class(ui, root, "da-main").expect("DisasmPane main");
	let side_host = child_with_class(ui, main, "da-side-slot").expect("DisasmPane side slot");
	let (primary_slot, split_slot) = stage_slots(ui, root).expect("DisasmPane stage slots");
	let insp_host = child_with_class(ui, main, "da-insp-slot").expect("DisasmPane inspector slot");
	let drawer_host = child_with_class(ui, root, "da-drawer-slot").expect("DisasmPane drawer slot");
	let modal_slot = child_with_class(ui, root, "da-modal-host").expect("DisasmPane modal slot");

	let navband_root = navband::mount(ui, nav_host, id);
	modals::mount(ui, modal_slot, id);

	let mut linear_state = LinearState { row_height: 20.0, ..LinearState::default() };
	let mut graph_state = GraphState::default();
	let mut pseudo_state = PseudoState::default();
	let mut hex_state = HexState::default();
	let mut sidebar_state = SidebarState::default();
	let mut inspector_state = InspectorState::default();
	let mut drawer_state = DrawerState::default();

	sidebar::mount(ui, side_host, id, &mut sidebar_state);
	linear::mount(ui, primary_slot, id, &mut linear_state);
	graph::mount(ui, primary_slot, id, &mut graph_state);
	pseudo::mount(ui, split_slot, id, &mut pseudo_state);
	hex::mount(ui, split_slot, id, &mut hex_state);
	inspector::mount(ui, insp_host, id, &mut inspector_state);
	drawer::mount(ui, drawer_host, id, &mut drawer_state);

	// Instant Tier-0 static analysis so UI renders in <5ms while worker boots.
	let mut view = DisasmView {
		id,
		root,
		navband_root,
		resize_drag: None,
		path: block.path.clone(),
		raw_bytes: None,
		static_snap: None,
		meta: stencil_disasm::BinaryMeta { module: block.name().to_owned(), ..Default::default() },
		phase: BackendPhase::Starting,
		active_backend: block.backend,
		dirty: false,
		nav_band: Default::default(),
		nav_hover_ea: None,
		nav_back: Default::default(),
		nav_forward: Vec::new(),
		cursor_ea: block.cursor_ea,
		current_func_ea: None,
		unresolved_ea: None,
		modal: ActiveModal::None,
		modal_rev: 0,
		modal_input_seq: 0,
		names: PagedList::default(),
		problems: PagedList::default(),
		type_libs: Vec::new(),
		signatures: Vec::new(),
		stack_frame: None,
		stack_frame_ea: None,
		xref_tree: None,
		xref_tree_dir: String::from("to"),
		decompile_opts: DecompileOptions::default(),
		hovered_op_index: None,
		selected_lvar: None,
		linear_sel_anchor: None,
		hex_cols: 16,
		hex_group: 1,
		hex_big_endian: false,
		hex_editing: false,
		hex_edit_nibble: None,
		search_backward: false,
		last_search_kind: SearchKind::Text,
		last_search_query: String::new(),
		data_cycle_ea: None,
		data_cycle_size: 0,
		calc_expr: String::new(),
		calc_result: None,
		calc_history: Vec::new(),
		assemble_preview: None,
		undo_history: Vec::new(),
		nav_history_log: Vec::new(),
		linear: linear_state,
		graph: graph_state,
		pseudo: pseudo_state,
		hex: hex_state,
		sidebar: sidebar_state,
		inspector: inspector_state,
		drawer: drawer_state,
	};

	seed_static_snapshot(&mut view, &block.path, block.slice_arch.as_deref());
	view
}

/// Populates instant Tier-0 static metadata/strings/segments/hex from disk.
fn seed_static_snapshot(view: &mut DisasmView, path: &Path, slice_arch: Option<&str>) {
	if let Ok(snap) = analyze_static(path, slice_arch) {
		view.meta = snap.meta.clone();
		view.nav_band = snap.nav_band.clone();
		view.linear.metrics = snap.linear_metrics.clone();
		view.sidebar.functions = snap.functions.iter().cloned().map(Rc::new).collect();
		view.sidebar.functions_total = snap.functions.len() as u64;
		view.sidebar.strings = snap.strings.iter().cloned().map(Rc::new).collect();
		view.sidebar.strings_total = snap.strings.len() as u64;
		view.sidebar.imports = snap.imports.iter().cloned().map(Rc::new).collect();
		view.sidebar.imports_total = snap.imports.len() as u64;
		view.sidebar.exports = snap.exports.iter().cloned().map(Rc::new).collect();
		view.sidebar.exports_total = snap.exports.len() as u64;
		view.sidebar.segments = snap.segments.clone();
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
		if view.cursor_ea == 0 {
			view.cursor_ea = snap.meta.entry_ea.max(snap.meta.min_ea);
		}
		if let Ok(bytes) = fs::read(path) {
			let slice_rows = static_linear_slice(&snap, &bytes, 0, LINEAR_PAGE_ROWS as usize);
			view.linear.insert_page(0, slice_rows.rows);
			let hex_len = bytes.len().min(4096);
			view.hex.chunk = stencil_disasm::BytesChunk {
				ea:          view.meta.base_ea,
				bytes:       bytes[..hex_len].to_vec(),
				file_offset: Some(0),
			};
			view.hex.base_ea = view.meta.base_ea;
			view.hex.rev = view.hex.rev.wrapping_add(1);
			view.raw_bytes = Some(Arc::from(bytes));
		}
		view.static_snap = Some(snap);
		view.push_log(format!(
			"Tier-0 static analysis ready: {} ({}, {} {}-bit)",
			view.meta.module, view.meta.format, view.meta.arch, view.meta.bitness
		));
	}
}

/// Each mounted workspace reacts independently of backend session lifetimes.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.disasm().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::Cpu, "disasm");
		let block = cx.pane.disasm().expect("a disassembler block");
		Box::new(mount(cx.ui, cx.slots.body, cx.pane.id, block))
	},
	sync:    Some(|app, id| {
		if let Some(block) = app.session.pane(id).and_then(Pane::disasm)
			&& let Some(view) = app.stage.registered_mut::<DisasmView>(id)
		{
			sync_one(&mut app.ui, view, block);
		}
	}),
	detach:  None,
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, DisasmView::holds_focus, DisasmView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Disasm], poll);
}

/// Sessions outlive individual mounts, including while a closed pane saves.
pub(in crate::view) fn sync_provider(app: &mut Tern) {
	#[cfg(not(native))]
	let _ = app;
	#[cfg(native)]
	{
		if app.disasm.sessions.is_empty()
			&& app.stage.registered_views::<DisasmView>().next().is_none()
		{
			return;
		}
		let stale: Vec<_> = app
			.disasm
			.sessions
			.keys()
			.copied()
			.filter(|&id| app.session.pane(id).and_then(Pane::disasm).is_none())
			.collect();
		for id in stale {
			app.disasm.close(id, true);
		}
		for pane in &app.session.panes {
			let Some(block) = pane.disasm() else { continue };
			if app.disasm.sessions.contains_key(&pane.id) {
				continue;
			}
			let opts = OpenOptions {
				path:       block.path.clone(),
				slice_arch: block.slice_arch.clone(),
				backend:    block.backend,
				config:     app.session.settings.disasm.backend_config(),
			};
			let wake = app.service_wake(Capability::Disasm);
			let session = stencil_disasm::supervisor::DisasmSession::start(opts, wake);
			app.disasm.sessions.insert(pane.id, session);
		}
	}
}

fn handle_disasm_action(app: &mut Tern, id: u64, act: &DisasmAct) {
	match act {
		DisasmAct::CycleSidebar => cycle_sidebar(app, id),
		DisasmAct::OpenJump => {
			open_modal(app, id, ActiveModal::Jump { query: String::new(), selected: 0 });
		},
		DisasmAct::SetMode(mode) => set_mode(app, id, *mode),
		DisasmAct::SwitchSlice(arch) => switch_slice(app, id, arch.clone()),
		DisasmAct::ToggleSplit => toggle_split(app, id),
		DisasmAct::ToggleSplitDir => toggle_split_vertical(app, id),
		DisasmAct::SwapPanes => swap_panes(app, id),
		DisasmAct::ToggleInspector => toggle_inspector(app, id),
		DisasmAct::ToggleDrawer => toggle_drawer(app, id, None),
		DisasmAct::SaveDb => save_db(app, id),
		DisasmAct::OpenActionsMenu(x, y) => menus::open_actions_menu(app, id, *x, *y),
		DisasmAct::Close => {
			guard::close(app, guard::Target::Pane(id));
		},
		DisasmAct::ResizeStart { target, node, x, y } => {
			let Some((start_value, split_vertical)) =
				app.session.pane(id).and_then(Pane::disasm).map(|b| {
					let val = match target {
						ResizeTarget::Side => b.side_width.clamp(180.0, 460.0),
						ResizeTarget::Stage => b.clamped_split_ratio(),
						ResizeTarget::Inspector => b.inspector_width.clamp(220.0, 520.0),
						ResizeTarget::Drawer => b.drawer_height.clamp(120.0, 480.0),
					};
					(val, b.split_vertical)
				})
			else {
				return;
			};
			let start_coord = match target {
				ResizeTarget::Drawer => *y,
				ResizeTarget::Stage if split_vertical => *y,
				ResizeTarget::Side | ResizeTarget::Stage | ResizeTarget::Inspector => *x,
			};
			if let Some(view) = app.stage.registered_mut::<DisasmView>(id) {
				view.resize_drag = Some(ResizeDrag { target: *target, start_coord, start_value });
			}
			app.ui.add_class(*node, "is-dragging");
		},
		DisasmAct::ResizeMove { target, x, y } => {
			let Some((drag, stage)) = app.stage.registered::<DisasmView>(id).and_then(|v| {
				let d = v.resize_drag.filter(|d| d.target == *target)?;
				let s = stage_node(&app.ui, v.root)?;
				Some((d, s))
			}) else {
				return;
			};
			let z = app.ui.zoom_of(stage).at_least(0.01);
			let stage_rect = app.ui.rect(stage).raw();
			let updated = if let Some(pane) = app.session.pane_mut(id)
				&& let Some(b) = pane.disasm_mut()
			{
				match target {
					ResizeTarget::Side => {
						b.side_width = (drag.start_value + z.local(*x - drag.start_coord))
							.clamp(180.0, 460.0)
							.round();
					},
					ResizeTarget::Stage => {
						let (extent, diff) = if b.split_vertical {
							(stage_rect.h, *y - drag.start_coord)
						} else {
							(stage_rect.w, *x - drag.start_coord)
						};
						if extent > 1.0 {
							let sign = if b.split_swapped { -1.0 } else { 1.0 };
							let delta = sign * diff / extent;
							b.split_ratio = (drag.start_value + delta).clamp(0.2, 0.8);
						}
					},
					ResizeTarget::Inspector => {
						b.inspector_width = (drag.start_value + z.local(drag.start_coord - *x))
							.clamp(220.0, 520.0)
							.round();
					},
					ResizeTarget::Drawer => {
						b.drawer_height = (drag.start_value + z.local(drag.start_coord - *y))
							.clamp(120.0, 480.0)
							.round();
					},
				}
				Some(b.clone())
			} else {
				None
			};
			if let Some(block) = updated
				&& let Some(view) = app.stage.registered::<DisasmView>(id)
			{
				apply_panel_sizes(&mut app.ui, view, &block);
			}
		},
		DisasmAct::ResizeEnd { target, node } => {
			let ended = app
				.stage
				.registered_mut::<DisasmView>(id)
				.and_then(|v| v.resize_drag.take_if(|d| d.target == *target))
				.is_some();
			if ended {
				app.ui.remove_class(*node, "is-dragging");
				app.ui.release_pointer_capture();
				app.render();
			}
		},
		DisasmAct::ResizeReset(target) => {
			if let Some(pane) = app.session.pane_mut(id)
				&& let Some(b) = pane.disasm_mut()
			{
				match target {
					ResizeTarget::Side => b.side_width = DEFAULT_SIDE_WIDTH,
					ResizeTarget::Stage => b.split_ratio = DEFAULT_SPLIT_RATIO,
					ResizeTarget::Inspector => b.inspector_width = DEFAULT_INSPECTOR_WIDTH,
					ResizeTarget::Drawer => b.drawer_height = DEFAULT_DRAWER_HEIGHT,
				}
			}
			app.render();
		},
	}
}

/// Applies flex ratios and explicit widths/heights to the resizable workspace
/// panels (`sidebar`, `primary_slot`/`split_slot`, `inspector`, `drawer`).
fn apply_panel_sizes(ui: &mut Document, view: &DisasmView, block: &DisasmBlock) {
	let Some((primary_slot, split_slot)) = stage_slots(ui, view.root) else {
		return;
	};
	let (primary_grow, split_grow) = if block.split_open {
		let r = block.clamped_split_ratio();
		(r, 1.0 - r)
	} else {
		(1.0, 1.0)
	};
	ui.set_style(
		primary_slot,
		InlineStyle::new()
			.with(Property::FlexGrow, Value::Number(primary_grow))
			.with(Property::FlexShrink, Value::Number(1.0))
			.with(Property::FlexBasis, Length::Px(0.0)),
	);
	ui.set_style(
		split_slot,
		InlineStyle::new()
			.with(Property::FlexGrow, Value::Number(split_grow))
			.with(Property::FlexShrink, Value::Number(1.0))
			.with(Property::FlexBasis, Length::Px(0.0)),
	);

	if let Some(side_root) = view.sidebar.root {
		ui.toggle_class(side_root, "hidden", block.side_hidden);
		let w = if block.side_collapsed {
			44.0
		} else {
			block.side_width.clamp(180.0, 460.0)
		};
		ui.set_style(side_root, InlineStyle::new().with(Property::Width, Length::Px(w)));
	}
	if let Some(insp_root) = view.inspector.root {
		ui.toggle_class(insp_root, "hidden", !block.inspector_open);
		ui.set_style(
			insp_root,
			InlineStyle::new()
				.with(Property::Width, Length::Px(block.inspector_width.clamp(220.0, 520.0))),
		);
	}
	if let Some(drawer_root) = view.drawer.root {
		ui.toggle_class(drawer_root, "hidden", !block.drawer_open);
		ui.set_style(
			drawer_root,
			InlineStyle::new()
				.with(Property::Height, Length::Px(block.drawer_height.clamp(120.0, 480.0))),
		);
	}
}

/// Synchronizes a single mounted [`DisasmView`] against its persisted
/// [`DisasmBlock`].
fn sync_one(ui: &mut Document, view: &mut DisasmView, block: &DisasmBlock) {
	let (status_text, is_busy, is_ready, is_warn) = match &view.phase {
		BackendPhase::Starting => (String::from("Starting…"), true, false, false),
		BackendPhase::Working(p) => {
			let pct = p.percent.map_or_else(String::new, |v| format!(" {v}%"));
			(format!("{}{pct}", p.phase), true, false, false)
		},
		BackendPhase::Ready => {
			let label = if view.meta.backend_label.is_empty() {
				view
					.active_backend
					.map_or("Ready", BackendId::label)
					.to_owned()
			} else {
				view.meta.backend_label.clone()
			};
			(label, false, true, false)
		},
		BackendPhase::Fallback(_) => (String::from("Static"), false, false, true),
	};

	let crumb_seg = view
		.sidebar
		.segments
		.iter()
		.find(|s| view.cursor_ea >= s.start_ea && view.cursor_ea < s.end_ea)
		.map(|s| s.name.as_str())
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	let crumb_sym = view
		.inspector
		.ea_info
		.as_ref()
		.and_then(|i| i.func_name.as_deref().or(i.name.as_deref()))
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.or_else(|| {
			view
				.current_func_ea
				.or_else(|| view.find_func_containing(view.cursor_ea))
				.and_then(|fea| {
					view.sidebar.function(fea).map(|f| {
						if block.demangle {
							f.demangled.as_deref().unwrap_or(f.name.as_str()).to_owned()
						} else {
							f.name.clone()
						}
					})
				})
		})
		.or_else(|| (view.cursor_ea != 0).then(|| view.fmt_ea(view.cursor_ea)))
		.unwrap_or_else(|| block.name().to_owned());
	let crumb_tip = if view.cursor_ea != 0 {
		format!("{} · {} — Jump anywhere  G", view.fmt_ea(view.cursor_ea), crumb_sym)
	} else {
		format!("{} — Jump anywhere  G", block.path.display())
	};

	let slices = view
		.meta
		.fat
		.as_ref()
		.map(|fat| {
			fat.slices
				.iter()
				.map(|s| SliceItem { arch: s.arch.clone(), active: s.arch == fat.slice.arch })
				.collect()
		})
		.unwrap_or_default();

	let primary = block.primary_surface;
	let split = block.split_surface;
	let show_split = block.split_open && !primary.same_widget(split);
	let (show_linear, show_graph, show_pseudo, show_hex) = block.visible_surfaces();

	if primary == StageSurface::CallGraph || (show_split && split == StageSurface::CallGraph) {
		view.graph.show_proximity = true;
	} else if primary == StageSurface::Graph || (show_split && split == StageSurface::Graph) {
		view.graph.show_proximity = false;
	}

	let props = DisasmPaneProps {
		mode: block.primary_surface.to_primary_mode(),
		crumb_seg,
		crumb_sym,
		crumb_tip,
		slices,
		status_text,
		is_busy,
		is_ready,
		is_warn,
		dirty: view.dirty,
		side_collapsed: block.side_collapsed,
		side_hidden: block.side_hidden,
		show_split,
		split_vertical: block.split_vertical,
		split_swapped: block.split_swapped,
		inspector_open: block.inspector_open,
		drawer_open: block.drawer_open,
		dragging: view.resize_drag.map(|d| d.target),
	};
	ui.patch_component::<DisasmPane>(view.root, props);
	ui.provide(view.root, keys::KeyScope::of(view, block));

	// Dynamically reparent surface roots into primary_slot / split_slot only
	// when the slot assignment actually changes.
	if let Some((primary_slot, split_slot)) = stage_slots(ui, view.root) {
		if let Some(p_node) = surface_root(ui, view, primary)
			&& ui.parent(p_node) != Some(primary_slot)
		{
			ui.append(primary_slot, p_node);
		}
		if show_split
			&& let Some(s_node) = surface_root(ui, view, split)
			&& ui.parent(s_node) != Some(split_slot)
		{
			ui.append(split_slot, s_node);
		}
	}

	// Hide unused surface widgets and keep active slots visible
	if let Some(n) = stage_surface_node(ui, view.root, "da-linear") {
		ui.toggle_class(n, "hidden", !show_linear);
	}
	if let Some(n) = view.graph.root {
		ui.toggle_class(n, "hidden", !show_graph);
	}
	if let Some(n) = view.pseudo.root {
		ui.toggle_class(n, "hidden", !show_pseudo);
	}
	if let Some(n) = view.hex.root {
		ui.toggle_class(n, "hidden", !show_hex);
	}

	apply_panel_sizes(ui, view, block);

	// Sync each specialized subview
	navband::sync(ui, view);
	sidebar::sync(ui, view, block);
	linear::sync(ui, view, block);
	graph::sync(ui, view, block);
	pseudo::sync(ui, view, block);
	hex::sync(ui, view, block);
	inspector::sync(ui, view, block);
	drawer::sync(ui, view, block);
	modals::sync(ui, view, block);
}

/// Returns the mounted root DOM node for a given [`StageSurface`].
fn surface_root(ui: &Document, view: &DisasmView, surface: StageSurface) -> Option<NodeId> {
	match surface {
		StageSurface::Linear => stage_surface_node(ui, view.root, "da-linear"),
		StageSurface::Graph | StageSurface::CallGraph => view.graph.root,
		StageSurface::Pseudo => view.pseudo.root,
		StageSurface::Hex => view.hex.root,
	}
}

/// Polls all running disassembler worker sessions for events (called from
/// Tern's poll table).
pub fn poll(app: &mut Tern) {
	#[cfg(not(native))]
	{
		let _ = app;
	}
	#[cfg(native)]
	{
		let ids: Vec<u64> = app.disasm.sessions.keys().copied().collect();
		let mut changed = false;
		for id in ids {
			let mut events = Vec::new();
			if let Some(session) = app.disasm.sessions.get(&id) {
				while let Some(ev) = session.try_recv() {
					events.push(ev);
				}
			}
			for ev in events {
				changed = true;
				handle_event(app, id, ev);
			}
		}
		if changed {
			app.render();
		}
	}
}

#[cfg(native)]
fn handle_event(app: &mut Tern, id: u64, ev: DisasmEvent) {
	match ev {
		DisasmEvent::Progress(p) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.push_log(format!("[{}] {}", p.phase, p.detail));
				view.phase = BackendPhase::Working(p);
			}
		},
		DisasmEvent::Opened { meta, dirty } => {
			let initial_ea = if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.active_backend = meta.backend;
				view.meta = meta.clone();
				view.dirty = dirty;
				view.phase = BackendPhase::Ready;
				view.linear.invalidate();
				if view.cursor_ea == 0 || view.cursor_ea < meta.min_ea || view.cursor_ea >= meta.max_ea
				{
					view.cursor_ea = if meta.entry_ea != 0 {
						meta.entry_ea
					} else {
						meta.min_ea
					};
				}
				view.push_log(format!(
					"Backend {} ready: {} funcs, {} strings, {} types, {} imports, {} exports",
					meta.backend_label,
					meta.counts.functions,
					meta.counts.strings,
					meta.counts.types,
					meta.counts.imports,
					meta.counts.exports
				));
				view.cursor_ea
			} else {
				return;
			};
			// Kick off initial workspace hydration in parallel on the worker
			// queue!
			submit_op(app, id, DisasmOp::NavBand { buckets: 512 }, PendingKind::NavBand);
			submit_op(app, id, DisasmOp::LinearMetrics, PendingKind::LinearMetrics);
			submit_op(app, id, DisasmOp::ListSegments, PendingKind::Segments);
			for tab in [
				SideTab::Functions,
				SideTab::Strings,
				SideTab::Types,
				SideTab::Imports,
				SideTab::Exports,
				SideTab::Names,
				SideTab::Problems,
			] {
				pages::restart(app, id, tab);
			}
			pages::refresh_folders(app, id);
			if meta.capabilities.type_libs {
				submit_op(app, id, DisasmOp::ListTypeLibs, PendingKind::TypeLibs);
			}
			if meta.capabilities.signatures {
				submit_op(app, id, DisasmOp::ListSignatures, PendingKind::Signatures);
			}
			submit_op(app, id, DisasmOp::PatchedBytes, PendingKind::PatchedBytes);
			jump_to(app, id, initial_ea);
		},
		DisasmEvent::OpenFailed { message } => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.push_log(format!("Backend fallback: {message}"));
				view.phase = BackendPhase::Fallback(message.clone());
			}
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&format!("Disassembler running in static mode: {message}"),
				"",
			);
		},
		DisasmEvent::AutoSaved { path } => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.dirty = false;
				view.push_log(format!("Auto-saved database to {path}"));
			}
		},
		DisasmEvent::WorkerExited { message } => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.sidebar.loading.clear();
				view.push_log(format!("Worker exited: {message}"));
				view.phase = BackendPhase::Fallback(message);
			}
			// The one table the static snapshot pages: its rows are the worker's.
			pages::restart(app, id, SideTab::Names);
		},
		DisasmEvent::Reply { ticket, result, dirty } => {
			let kind = app
				.disasm
				.pending
				.get_mut(&id)
				.and_then(|m| m.remove(&ticket));
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.dirty = dirty;
			}
			let Some(kind) = kind else {
				return;
			};
			match result {
				Ok(reply) => apply_reply(app, id, kind, reply),
				Err(err) => {
					match &kind {
						PendingKind::Mutation | PendingKind::FolderMutation => {
							// The worker's own words, without its exception class.
							let message = match &err {
								DisasmError::Rpc { message, .. } => message.clone(),
								err => err.to_string(),
							};
							stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &message, "");
							if matches!(kind, PendingKind::FolderMutation) {
								// An edit that could not be undone whole leaves some of
								// it.
								invalidate_scopes(app, id, &[InvalidationScope::Folders]);
							}
						},
						PendingKind::Page { key, offset } => {
							pages::answered(app, id, key, *offset, None);
						},
						PendingKind::EaInfo(ea) => function_resolved(app, id, *ea, None),
						_ => {},
					}
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.push_log(format!("Error: {err}"));
						if matches!(kind, PendingKind::Decompile { .. }) {
							view.pseudo.loading_ea = None;
						}
						if let PendingKind::LinearPage(p) = kind {
							view.linear.inflight.remove(&p);
						}
						if let PendingKind::ReplExec { code } = kind {
							view.drawer.entries.push(ReplEntry {
								code,
								output: String::new(),
								value: None,
								error: Some(err.to_string()),
							});
							view.drawer.rev = view.drawer.rev.wrapping_add(1);
						}
					}
				},
			}
		},
	}
}

fn apply_reply(app: &mut Tern, id: u64, kind: PendingKind, reply: DisasmReply) {
	match (kind, reply) {
		(PendingKind::NavBand, DisasmReply::NavBand(band)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.nav_band = band;
			}
		},
		(PendingKind::LinearMetrics, DisasmReply::LinearMetrics(metrics)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.linear.metrics = metrics;
			}
			request_linear_page(app, id, 0);
		},
		(PendingKind::LinearPage(page_idx), DisasmReply::LinearSlice(slice)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				if slice.total_rows > 0 {
					view.linear.metrics.total_rows = slice.total_rows;
				}
				view.linear.insert_page(page_idx, slice.rows);
			}
		},
		(PendingKind::LinearLocate { ea: _, center }, DisasmReply::LinearLocate(Some(row_idx))) => {
			let page = row_idx / LINEAR_PAGE_ROWS;
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				linear::scroll_to_row(&mut app.ui, view, row_idx, center);
			}
			request_linear_page(app, id, page);
			if page > 0 {
				request_linear_page(app, id, page - 1);
			}
			request_linear_page(app, id, page + 1);
		},
		(PendingKind::Cfg(_), DisasmReply::Cfg(cfg)) => {
			let layout = layout_cfg(&cfg, &LayoutMetrics::default());
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				let target_ea = view.cursor_ea;
				view.graph.cfg = Some(cfg.into());
				view.graph.layout = layout.into();
				view.graph.show_proximity = false;
				graph::focus_ea(view, target_ea);
			}
		},
		(PendingKind::CallGraph(_), DisasmReply::CallGraph(prox)) => {
			let layout = layout_proximity(&prox, &LayoutMetrics::default());
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.graph.proximity = Some(prox.into());
				view.graph.prox_layout = layout.into();
				view.graph.show_proximity = true;
				graph::fit_graph(view);
			}
		},
		(PendingKind::Decompile { .. }, DisasmReply::Decompile(func)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.pseudo.loading_ea = None;
				let ea = view.cursor_ea;
				view.pseudo.func = Some(func);
				pseudo::update_synced_lines(&mut view.pseudo, ea);
				view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
			}
		},
		(PendingKind::Page { key, offset }, reply) => {
			pages::answered(app, id, &key, offset, Some(reply));
		},
		(PendingKind::FunctionFolders, DisasmReply::FunctionFolders(folders)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				pages::apply_folders(view, folders);
			}
		},
		(PendingKind::Segments, DisasmReply::Segments(segs)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.sidebar.segments = segs;
				view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
			}
		},
		(PendingKind::TypeDetail(_), DisasmReply::TypeDetail(detail)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.sidebar.selected_type = Some(detail);
				view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
			}
		},
		(PendingKind::Xrefs { ea, open_modal: open_m }, DisasmReply::Xrefs(xrefs)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.inspector.xrefs = Some(xrefs);
				view.inspector.rev = view.inspector.rev.wrapping_add(1);
				if open_m {
					view.modal =
						ActiveModal::Xrefs { ea, show_from: false, filter: String::new(), selected: 0 };
					view.modal_rev = view.modal_rev.wrapping_add(1);
				}
			}
		},
		(PendingKind::HexBytes { .. }, DisasmReply::Bytes(chunk)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.hex.base_ea = chunk.ea;
				view.hex.chunk = chunk;
				view.hex.rev = view.hex.rev.wrapping_add(1);
			}
		},
		(PendingKind::EaInfo(ea), DisasmReply::EaInfo(info)) => {
			let func_ea = info.func_ea;
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.inspector.ea_info = Some(info);
				view.inspector.rev = view.inspector.rev.wrapping_add(1);
			}
			function_resolved(app, id, ea, func_ea);
		},
		(PendingKind::Search { .. }, DisasmReply::Search(hits)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
				&& let ActiveModal::Search { hits: dst, searching, selected, .. } = &mut view.modal
			{
				*dst = hits;
				*searching = false;
				*selected = 0;
				view.modal_rev = view.modal_rev.wrapping_add(1);
			}
		},
		(PendingKind::PatchedBytes, DisasmReply::PatchedBytes(patches)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.drawer.patches = patches;
				view.drawer.rev = view.drawer.rev.wrapping_add(1);
			}
		},
		(PendingKind::Mutation | PendingKind::FolderMutation, DisasmReply::Mutation(res)) => {
			if !res.summary.is_empty() {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::disasm::DisasmView>(id)
				{
					view.push_undo_entry(res.summary.clone());
				}
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, &res.summary, "");
			}
			invalidate_scopes(app, id, &res.invalidated);
		},
		(PendingKind::ReplExec { code }, DisasmReply::Exec(res)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.drawer.entries.push(ReplEntry {
					code,
					output: res.output,
					value: res.value,
					error: res.error,
				});
				view.drawer.rev = view.drawer.rev.wrapping_add(1);
			}
			invalidate_scopes(app, id, &res.invalidated);
		},
		(PendingKind::ScriptFile { path }, DisasmReply::Exec(res)) => {
			let err_msg = res.error.clone();
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.push_log(format!("Ran script: {path}"));
				view.drawer.entries.push(ReplEntry {
					code:   format!("# script: {path}"),
					output: res.output,
					value:  res.value,
					error:  res.error,
				});
				view.drawer.rev = view.drawer.rev.wrapping_add(1);
			}
			if let Some(err) = err_msg {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, "Script error", &err);
			} else {
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, "Script completed", &path);
			}
			invalidate_scopes(app, id, &res.invalidated);
		},
		(PendingKind::Save, DisasmReply::Saved { path }) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.dirty = false;
				view.push_log(format!("Saved database to {path}"));
			}
			stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, "Database saved", "");
		},
		(PendingKind::StackFrame(func_ea), DisasmReply::StackFrame(sf)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.stack_frame_ea = Some(func_ea);
				view.stack_frame = Some(sf);
				view.inspector.rev = view.inspector.rev.wrapping_add(1);
			}
		},
		(PendingKind::TypeLibs, DisasmReply::TypeLibs(libs)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.type_libs = libs;
				view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
			}
		},
		(PendingKind::Signatures, DisasmReply::Signatures(sigs)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.signatures = sigs;
				view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
			}
		},
		(PendingKind::XrefTree { ea: _, dir }, DisasmReply::XrefTree(tree)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.xref_tree_dir = dir;
				view.xref_tree = Some(tree);
				view.inspector.rev = view.inspector.rev.wrapping_add(1);
			}
		},
		(PendingKind::FindNext | PendingKind::FindRegAccess, DisasmReply::FoundEa(opt)) => {
			if let Some(ea) = opt {
				jump_to(app, id, ea);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Info,
					"Not found",
					"No matching address in this direction",
				);
			}
		},
		(PendingKind::EvalExpr { expr }, DisasmReply::EvalExpr(res)) => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				let summary = if res.ok {
					if res.dec.is_empty() {
						res.hex.clone()
					} else {
						format!("{} ({})", res.hex, res.dec)
					}
				} else {
					res.error
						.clone()
						.unwrap_or_else(|| String::from("Evaluation error"))
				};
				view.calc_history.push((expr, summary));
				if view.calc_history.len() > 100 {
					view.calc_history.drain(0..25);
				}
				view.calc_result = Some(res);
				view.modal_rev = view.modal_rev.wrapping_add(1);
				view.drawer.rev = view.drawer.rev.wrapping_add(1);
			}
		},
		(PendingKind::Assemble { ea: _, patch }, DisasmReply::Assemble(res)) => {
			let ok = res.ok;
			let hex = res.hex.clone();
			let err = res.error.clone();
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.assemble_preview = Some(res);
				view.modal_rev = view.modal_rev.wrapping_add(1);
			}
			if patch {
				if ok {
					stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Success,
						"Assembled & patched",
						&hex,
					);
					invalidate_scopes(app, id, &[
						InvalidationScope::Disasm,
						InvalidationScope::Cfg,
						InvalidationScope::Pseudo,
						InvalidationScope::Bytes,
					]);
				} else {
					stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Error,
						"Assemble failed",
						err.as_deref().unwrap_or(""),
					);
				}
			}
		},
		(PendingKind::Export { .. }, DisasmReply::Export(res)) => {
			if res.ok {
				let sub = format!("{} ({} bytes)", res.path, res.bytes_written);
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, "Exported file", &sub);
			} else {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					"Export failed",
					res.message.as_deref().unwrap_or(&res.path),
				);
			}
		},
		_ => {},
	}
}

/// Refreshes cached views affected by a mutation or Python REPL execution.
fn invalidate_scopes(app: &mut Tern, id: u64, scopes: &[InvalidationScope]) {
	let all = scopes.is_empty() || scopes.contains(&InvalidationScope::All);
	let cur_ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	let func_ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| v.current_func_ea);

	if all || scopes.contains(&InvalidationScope::Disasm) {
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::disasm::DisasmView>(id)
		{
			view.linear.invalidate();
		}
		submit_op(app, id, DisasmOp::LinearMetrics, PendingKind::LinearMetrics);
		submit_op(app, id, DisasmOp::LinearLocate { ea: cur_ea }, PendingKind::LinearLocate {
			ea:     cur_ea,
			center: false,
		});
	}
	if (all || scopes.contains(&InvalidationScope::Cfg))
		&& let Some(fea) = func_ea
	{
		request_cfg(app, id, fea);
	}
	if (all || scopes.contains(&InvalidationScope::Pseudo))
		&& let Some(fea) = func_ea
	{
		let il = app
			.session
			.pane(id)
			.and_then(Pane::disasm)
			.and_then(|b| b.il_level.clone());
		request_decompile(app, id, fea, il);
	}
	let functions = all || scopes.contains(&InvalidationScope::Functions);
	let tables = all || scopes.contains(&InvalidationScope::Tables);
	if functions || scopes.contains(&InvalidationScope::Folders) {
		pages::refresh_folders(app, id);
		pages::refresh(app, id, SideTab::Functions);
	}
	if functions || tables {
		pages::refresh(app, id, SideTab::Names);
	}
	if all || scopes.contains(&InvalidationScope::Types) {
		pages::refresh(app, id, SideTab::Types);
	}
	if tables {
		submit_op(app, id, DisasmOp::ListSegments, PendingKind::Segments);
		pages::refresh(app, id, SideTab::Problems);
	}
	if all || scopes.contains(&InvalidationScope::NavBand) {
		submit_op(app, id, DisasmOp::NavBand { buckets: 512 }, PendingKind::NavBand);
	}
	if all || scopes.contains(&InvalidationScope::Bytes) {
		submit_op(app, id, DisasmOp::PatchedBytes, PendingKind::PatchedBytes);
		submit_op(
			app,
			id,
			DisasmOp::ReadBytes { ea: cur_ea & !0xf, size: 1024 },
			PendingKind::HexBytes { ea: cur_ea & !0xf },
		);
	}
	if let Some(fea) = func_ea
		&& app
			.stage
			.registered::<crate::view::disasm::DisasmView>(id)
			.is_some_and(|v| v.stack_frame_ea.is_some())
	{
		request_stack_frame(app, id, fea);
	}
	submit_op(app, id, DisasmOp::EaInfo { ea: cur_ea }, PendingKind::EaInfo(cur_ea));
	submit_op(app, id, DisasmOp::Xrefs { ea: cur_ea }, PendingKind::Xrefs {
		ea:         cur_ea,
		open_modal: false,
	});
}

// ---------------------------------------------------------------------------
// Public Action API (called by all submodules, keys, menus, and palette)
// ---------------------------------------------------------------------------

/// Submits an operation to block `id`'s worker session with an explicit
/// [`PendingKind`].
pub fn submit_op(app: &mut Tern, id: u64, op: DisasmOp, kind: PendingKind) {
	app.disasm.submit(id, op, kind);
}

/// Submits any [`DisasmOp`] to block `id`'s worker session, automatically
/// inferring the matching [`PendingKind`].
pub fn send_op(app: &mut Tern, id: u64, op: DisasmOp) {
	let kind = match &op {
		DisasmOp::NavBand { .. } => PendingKind::NavBand,
		DisasmOp::LinearMetrics => PendingKind::LinearMetrics,
		DisasmOp::LinearSlice { start_row, .. } => {
			PendingKind::LinearPage(*start_row / LINEAR_PAGE_ROWS)
		},
		DisasmOp::LinearLocate { ea } => PendingKind::LinearLocate { ea: *ea, center: true },
		DisasmOp::Cfg { func_ea } => PendingKind::Cfg(*func_ea),
		DisasmOp::CallGraph { ea, .. } => PendingKind::CallGraph(*ea),
		DisasmOp::Decompile { func_ea, il_level }
		| DisasmOp::DecompileEx { func_ea, il_level, .. } => {
			PendingKind::Decompile { func_ea: *func_ea, il_level: il_level.clone() }
		},
		DisasmOp::ListSegments => PendingKind::Segments,
		DisasmOp::TypeDetail { name } => PendingKind::TypeDetail(name.clone()),
		DisasmOp::Xrefs { ea } => PendingKind::Xrefs { ea: *ea, open_modal: false },
		DisasmOp::ReadBytes { ea, .. } => PendingKind::HexBytes { ea: *ea },
		DisasmOp::EaInfo { ea } => PendingKind::EaInfo(*ea),
		DisasmOp::Search { .. } => PendingKind::Search { seq: 0 },
		DisasmOp::PatchedBytes => PendingKind::PatchedBytes,
		DisasmOp::Exec { code } => PendingKind::ReplExec { code: code.clone() },
		DisasmOp::Save => PendingKind::Save,
		DisasmOp::GetStackFrame { func_ea } => PendingKind::StackFrame(*func_ea),
		DisasmOp::ListTypeLibs => PendingKind::TypeLibs,
		DisasmOp::ListSignatures => PendingKind::Signatures,
		DisasmOp::XrefTree { ea, dir, .. } => PendingKind::XrefTree { ea: *ea, dir: dir.clone() },
		DisasmOp::FindNext { .. } => PendingKind::FindNext,
		DisasmOp::FindRegAccess { .. } => PendingKind::FindRegAccess,
		DisasmOp::EvalExpr { expr, .. } => PendingKind::EvalExpr { expr: expr.clone() },
		DisasmOp::Assemble { ea, patch, .. } => PendingKind::Assemble { ea: *ea, patch: *patch },
		DisasmOp::ExportFile { kind, .. } => PendingKind::Export { kind: *kind },
		DisasmOp::RunScriptFile { path } => PendingKind::ScriptFile { path: path.clone() },
		DisasmOp::CreateFunctionFolder { .. }
		| DisasmOp::RenameFunctionFolder { .. }
		| DisasmOp::DeleteFunctionFolder { .. }
		| DisasmOp::MoveFunctions { .. } => PendingKind::FolderMutation,
		_ => PendingKind::Mutation,
	};
	submit_op(app, id, op, kind);
}

/// Jumps to `ea` (recording navigation history) and synchronizes every view.
pub fn jump_to(app: &mut Tern, id: u64, ea: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.record_jump(ea);
	}
	sync_to_ea(app, id, ea, true);
}

/// Synchronizes all views to `ea` without pushing onto navigation history.
pub fn sync_ea(app: &mut Tern, id: u64, ea: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.cursor_ea = ea;
	}
	sync_to_ea(app, id, ea, false);
}

fn sync_to_ea(app: &mut Tern, id: u64, ea: u64, center_linear: bool) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.cursor_ea = ea;
	}

	let show_hex = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_some_and(|b| b.visible_surfaces().3);

	let (is_ready, resolved) = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		let ready = view.phase == BackendPhase::Ready;
		let func = view.find_func_containing(ea);
		if func.is_some() {
			view.current_func_ea = func;
		}
		view.unresolved_ea = (ready && func.is_none()).then_some(ea);
		pseudo::update_synced_lines(&mut view.pseudo, ea);
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
		(ready, view.unresolved_ea.is_none())
	} else {
		return;
	};

	if is_ready {
		submit_op(app, id, DisasmOp::LinearLocate { ea }, PendingKind::LinearLocate {
			ea,
			center: center_linear,
		});
		submit_op(app, id, DisasmOp::EaInfo { ea }, PendingKind::EaInfo(ea));
		submit_op(app, id, DisasmOp::Xrefs { ea }, PendingKind::Xrefs { ea, open_modal: false });
	}
	if resolved {
		show_function(app, id);
	}
	if is_ready && show_hex {
		let aligned = ea & !0xff;
		submit_op(app, id, DisasmOp::ReadBytes { ea: aligned, size: 2048 }, PendingKind::HexBytes {
			ea: aligned,
		});
	}
	app.render();
}

/// Takes the worker's word for the function holding `ea` (`None`: it is in
/// none), which the loaded rows may lack: it can be in a closed folder or on a
/// page not loaded yet.
fn function_resolved(app: &mut Tern, id: u64, ea: u64, func_ea: Option<u64>) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		.filter(|view| view.cursor_ea == ea)
	else {
		return;
	};
	let waited = view.unresolved_ea.take().is_some();
	let moved = func_ea.is_some() && func_ea != view.current_func_ea;
	if moved {
		view.current_func_ea = func_ea;
	}
	if waited || moved {
		show_function(app, id);
	}
}

/// Loads the current function's graph and pseudocode where they show and are
/// another function's.
fn show_function(app: &mut Tern, id: u64) {
	let Some((show_graph, show_call_graph, show_pseudo, il_level)) =
		app.session.pane(id).and_then(Pane::disasm).map(|b| {
			let (_, graph, pseudo, _) = b.visible_surfaces();
			let calls = b.primary_surface == StageSurface::CallGraph
				|| (b.split_open && b.split_surface == StageSurface::CallGraph);
			(graph && !calls, calls, pseudo, b.il_level.clone())
		})
	else {
		return;
	};
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	else {
		return;
	};
	let func_ea = view.current_func_ea;
	let need_cfg =
		show_graph && func_ea.is_some_and(|f| view.graph.cfg.as_ref().is_none_or(|c| c.func_ea != f));
	if show_graph && !need_cfg {
		graph::focus_ea(view, view.cursor_ea);
	}
	let Some(func_ea) = func_ea.filter(|_| view.phase == BackendPhase::Ready) else {
		return;
	};
	let need_calls = show_call_graph
		&& view
			.graph
			.proximity
			.as_ref()
			.is_none_or(|p| p.center_ea != func_ea);
	let need_pseudo = show_pseudo
		&& view
			.pseudo
			.func
			.as_ref()
			.is_none_or(|p| p.func_ea != func_ea)
		&& view.pseudo.loading_ea != Some(func_ea);
	if need_cfg {
		request_cfg(app, id, func_ea);
	}
	if need_calls {
		request_call_graph(app, id, func_ea, 2, "both");
	}
	if need_pseudo {
		request_decompile(app, id, func_ea, il_level);
	}
}

/// Navigates backward in the EA history stack (`Esc` / `⌘[`).
pub fn nav_back(app: &mut Tern, id: u64) -> bool {
	let Some(prev) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		.and_then(DisasmView::go_back)
	else {
		return false;
	};
	sync_to_ea(app, id, prev, true);
	true
}

/// Navigates forward in the EA history stack (`⌘]`).
pub fn nav_forward(app: &mut Tern, id: u64) -> bool {
	let Some(next) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
		.and_then(DisasmView::go_forward)
	else {
		return false;
	};
	sync_to_ea(app, id, next, true);
	true
}

/// Requests a linear disassembly page if not already cached or in flight.
pub fn request_linear_page(app: &mut Tern, id: u64, page_idx: u64) {
	let (should_fetch, is_ready) = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		if view.linear.pages.contains_key(&page_idx) || view.linear.inflight.contains(&page_idx) {
			return;
		}
		let start_row = page_idx * LINEAR_PAGE_ROWS;
		if view.linear.metrics.total_rows > 0 && start_row >= view.linear.metrics.total_rows {
			return;
		}
		if view.phase != BackendPhase::Ready {
			// Synthesize immediately from Tier-0 static snapshot if available!
			if let (Some(snap), Some(bytes)) = (&view.static_snap, &view.raw_bytes) {
				let slice = static_linear_slice(snap, bytes, start_row, LINEAR_PAGE_ROWS as usize);
				view.linear.insert_page(page_idx, slice.rows);
			}
			return;
		}
		view.linear.inflight.insert(page_idx);
		(true, true)
	} else {
		(false, false)
	};
	if should_fetch && is_ready {
		submit_op(
			app,
			id,
			DisasmOp::LinearSlice {
				start_row: page_idx * LINEAR_PAGE_ROWS,
				count:     LINEAR_PAGE_ROWS as u32,
			},
			PendingKind::LinearPage(page_idx),
		);
	}
}

/// Requests CFG for function `func_ea`.
pub fn request_cfg(app: &mut Tern, id: u64, func_ea: u64) {
	submit_op(app, id, DisasmOp::Cfg { func_ea }, PendingKind::Cfg(func_ea));
}

/// Requests a Call Graph / Xrefs Proximity Graph around `ea`.
pub fn request_call_graph(app: &mut Tern, id: u64, ea: u64, depth: u32, dir: &str) {
	submit_op(
		app,
		id,
		DisasmOp::CallGraph { ea, depth, dir: dir.to_owned() },
		PendingKind::CallGraph(ea),
	);
}

/// Requests decompilation of function `func_ea` using the current
/// [`DecompileOptions`] (`DecompileEx`).
pub fn request_decompile(app: &mut Tern, id: u64, func_ea: u64, il_level: Option<String>) {
	let options = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.pseudo.loading_ea = Some(func_ea);
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
		view.decompile_opts
	} else {
		DecompileOptions::default()
	};
	submit_op(
		app,
		id,
		DisasmOp::DecompileEx { func_ea, il_level: il_level.clone(), options },
		PendingKind::Decompile { func_ea, il_level },
	);
}

/// Requests decompilation of the current function (optionally bypassing the
/// decompiler cache).
pub fn request_decompile_current(app: &mut Tern, id: u64, no_cache: bool) {
	let Some(func_ea) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.current_func_ea
				.or_else(|| (v.cursor_ea != 0).then_some(v.cursor_ea))
		})
	else {
		return;
	};
	let il_level = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.and_then(|b| b.il_level.clone());
	let options = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.pseudo.loading_ea = Some(func_ea);
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
		DecompileOptions { no_cache, ..view.decompile_opts }
	} else {
		DecompileOptions { no_cache, ..Default::default() }
	};
	submit_op(
		app,
		id,
		DisasmOp::DecompileEx { func_ea, il_level: il_level.clone(), options },
		PendingKind::Decompile { func_ea, il_level },
	);
	app.render();
}

/// Toggles hiding explicit C type casts in decompiled pseudocode (`\`) and
/// refreshes the active function.
pub fn toggle_hide_casts(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.decompile_opts.hide_casts = !view.decompile_opts.hide_casts;
		let state = if view.decompile_opts.hide_casts {
			"hidden"
		} else {
			"shown"
		};
		stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, &format!("Casts {state}"), "");
	}
	request_decompile_current(app, id, false);
}

/// Toggles collapsing local variable declarations in decompiled pseudocode and
/// refreshes the active function.
pub fn toggle_collapse_decls(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.decompile_opts.collapse_decls = !view.decompile_opts.collapse_decls;
		let state = if view.decompile_opts.collapse_decls {
			"collapsed"
		} else {
			"expanded"
		};
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&format!("Local declarations {state}"),
			"",
		);
	}
	request_decompile_current(app, id, false);
}

/// Cycles data width `1 -> 2 -> 4 -> 8 -> 1` bytes when pressing `D` repeatedly
/// at the same address `ea`.
pub fn make_data_cycle(app: &mut Tern, id: u64, ea: u64) {
	let next_size = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		let size = if view.data_cycle_ea == Some(ea) {
			match view.data_cycle_size {
				1 => 2,
				2 => 4,
				4 => 8,
				_ => 1,
			}
		} else {
			1
		};
		view.data_cycle_ea = Some(ea);
		view.data_cycle_size = size;
		size
	} else {
		1
	};
	submit_op(app, id, DisasmOp::MakeData { ea, size: next_size }, PendingKind::Mutation);
}

/// Requests the stack frame layout of function `func_ea` (`Ctrl+K`).
pub fn request_stack_frame(app: &mut Tern, id: u64, func_ea: u64) {
	submit_op(app, id, DisasmOp::GetStackFrame { func_ea }, PendingKind::StackFrame(func_ea));
}

/// Opens the Inspector Sheet and loads the stack frame for the enclosing
/// function (`Ctrl+K` / `Alt+K`).
pub fn open_stack_frame(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.inspector_open = true;
	}
	let func_ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.current_func_ea
				.or_else(|| (v.cursor_ea != 0).then_some(v.cursor_ea))
		});
	if let Some(fea) = func_ea {
		request_stack_frame(app, id, fea);
	}
	app.render();
}

/// Requests a recursive cross-references tree rooted at `ea` (`dir`: `"to"` or
/// `"from"`).
pub fn request_xref_tree(app: &mut Tern, id: u64, ea: u64, dir: &str) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.xref_tree_dir = dir.to_owned();
	}
	submit_op(
		app,
		id,
		DisasmOp::XrefTree { ea, dir: dir.to_owned(), depth: 3 },
		PendingKind::XrefTree { ea, dir: dir.to_owned() },
	);
}

/// Opens the Inspector Sheet and loads the recursive Xrefs Tree at `ea`
/// (`Shift+X`).
pub fn open_xrefs_tree(app: &mut Tern, id: u64, ea: u64, dir: &str) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.inspector_open = true;
	}
	request_xref_tree(app, id, ea, dir);
	app.render();
}

/// Finds the next/previous item matching `kind` from the current cursor EA.
pub fn find_next(app: &mut Tern, id: u64, kind: FindNextKind, backward: bool) {
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.search_backward = backward;
	}
	submit_op(app, id, DisasmOp::FindNext { ea, kind, backward }, PendingKind::FindNext);
}

/// Finds the next/previous definition (`find_def = true`) or use
/// (`find_def = false`) of register `reg` from the current cursor EA.
pub fn find_reg_access(app: &mut Tern, id: u64, reg: String, find_def: bool, backward: bool) {
	if reg.is_empty() {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			"Select a register first",
			"Click a register token before searching defs/uses",
		);
		return;
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	submit_op(
		app,
		id,
		DisasmOp::FindRegAccess { ea, reg, find_def, backward },
		PendingKind::FindRegAccess,
	);
}

/// Evaluates an expression in the calculator (`?`), updating `view.calc_expr`
/// and dispatching [`DisasmOp::EvalExpr`].
pub fn eval_calculator(app: &mut Tern, id: u64, expr: String) {
	let trimmed = expr.trim().to_owned();
	if trimmed.is_empty() {
		return;
	}
	let ea = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.calc_expr = trimmed.clone();
		view.cursor_ea
	} else {
		0
	};
	submit_op(
		app,
		id,
		DisasmOp::EvalExpr { expr: trimmed.clone(), ea: (ea != 0).then_some(ea) },
		PendingKind::EvalExpr { expr: trimmed },
	);
	app.render();
}

/// Applies operand display representation `repr` to the currently hovered
/// operand (or operand 0) at `ea`.
pub fn set_operand_repr(app: &mut Tern, id: u64, ea: u64, repr: OperandRepr) {
	let op_index = u32::from(
		app.stage
			.registered::<crate::view::disasm::DisasmView>(id)
			.and_then(|v| v.hovered_op_index)
			.unwrap_or(0),
	);
	submit_op(app, id, DisasmOp::SetOperandRepr { ea, op_index, repr }, PendingKind::Mutation);
}

/// Repeats the last binary search query (`Ctrl+T`), or opens the Search modal
/// if no query has been run yet.
pub fn repeat_last_search(app: &mut Tern, id: u64, backward: bool) {
	let (kind, query) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or((SearchKind::Text, String::new()), |v| {
			(v.last_search_kind, v.last_search_query.clone())
		});
	if query.is_empty() {
		open_search_modal(app, id, kind);
		return;
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.search_backward = backward;
		view.modal = ActiveModal::Search {
			kind,
			query: query.clone(),
			hits: Vec::new(),
			selected: 0,
			searching: true,
		};
		view.modal_rev = view.modal_rev.wrapping_add(1);
	}
	submit_op(app, id, DisasmOp::Search { kind, query, limit: 200 }, PendingKind::Search { seq: 0 });
	app.render();
}

/// Searches for the next or previous occurrence of the currently highlighted
/// token (`Alt+Up` / `Alt+Down`).
pub fn search_highlight(app: &mut Tern, id: u64, backward: bool) {
	let hl = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.linear
				.highlight
				.clone()
				.or_else(|| v.pseudo.highlight.clone())
		});
	let Some(ident) = hl else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			"No highlighted token",
			"Click an identifier or register first",
		);
		return;
	};
	if let Some(reg) = ident.strip_prefix("reg:") {
		find_reg_access(app, id, reg.to_owned(), false, backward);
	} else {
		let query = ident
			.split_once(':')
			.map_or(ident.as_str(), |(_, rhs)| rhs)
			.to_owned();
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::disasm::DisasmView>(id)
		{
			view.last_search_kind = SearchKind::Text;
			view.last_search_query = query.clone();
			view.search_backward = backward;
		}
		repeat_last_search(app, id, backward);
	}
}

/// Opens the Search modal initialized to `kind` (`⌘F`, `Alt+T`, `Alt+B`,
/// `Alt+I`).
pub fn open_search_modal(app: &mut Tern, id: u64, kind: SearchKind) {
	let prev_query = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.filter(|v| v.last_search_kind == kind)
		.map(|v| v.last_search_query.clone())
		.unwrap_or_default();
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.last_search_kind = kind;
	}
	open_modal(app, id, ActiveModal::Search {
		kind,
		query: prev_query,
		hits: Vec::new(),
		selected: 0,
		searching: false,
	});
}

/// Opens the Rename modal (`N`), targeting the selected local variable in
/// Pseudocode when active, or the symbol at `ea`.
pub fn open_rename_modal(app: &mut Tern, id: u64, ea: u64) {
	if let Some((func_ea, lvar)) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			let name = v.selected_lvar.clone()?;
			let fea = v
				.pseudo
				.func
				.as_ref()
				.map(|f| f.func_ea)
				.or(v.current_func_ea)?;
			Some((fea, name))
		}) {
		open_modal(app, id, ActiveModal::Rename {
			target:    lvar.clone(),
			lvar_func: Some(func_ea),
			old_name:  lvar.clone(),
			value:     lvar,
		});
		return;
	}
	let (target, old_name) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (format!("0x{ea:x}"), String::new()),
			|v| (v.fmt_ea(ea), v.symbol_at(ea).unwrap_or_default()),
		);
	open_modal(app, id, ActiveModal::Rename {
		target,
		lvar_func: None,
		old_name: old_name.clone(),
		value: old_name,
	});
}

/// Opens the Set Type modal (`Y`), targeting the selected local variable when
/// active (`SetLvarType`) or the symbol/function at `ea` (`SetType`).
pub fn open_set_type_modal(app: &mut Tern, id: u64, ea: u64) {
	if let Some((func_ea, name, decl)) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			let lvar_name = v.selected_lvar.clone()?;
			let func = v.pseudo.func.as_ref()?;
			let ty = func
				.lvars
				.iter()
				.find(|lv| lv.name == lvar_name)
				.map(|lv| lv.ty.clone())
				.unwrap_or_default();
			Some((func.func_ea, lvar_name, ty))
		}) {
		open_modal(app, id, ActiveModal::SetLvarType { func_ea, name, decl });
		return;
	}
	let (target, value) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (format!("0x{ea:x}"), String::new()),
			|v| {
				let cur_ty = v
					.inspector
					.ea_info
					.as_ref()
					.filter(|i| i.ea == ea)
					.and_then(|i| i.ty.clone())
					.unwrap_or_default();
				(v.fmt_ea(ea), cur_ty)
			},
		);
	open_modal(app, id, ActiveModal::SetType { target, is_local_type: false, value });
}

/// Opens the Comment modal for `ea` with explicit `kind` (`"regular"`,
/// `"repeatable"`, `"anterior"`, `"posterior"`, `"pseudo"`).
pub fn open_comment_modal(app: &mut Tern, id: u64, ea: u64, kind: &str) {
	let repeatable = kind == "repeatable";
	let value = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| v.inspector.ea_info.as_ref().filter(|i| i.ea == ea))
		.and_then(|i| match kind {
			"repeatable" => i.rpt_comment.clone(),
			"anterior" => i.anterior.clone(),
			"posterior" => i.posterior.clone(),
			_ => i.comment.clone(),
		})
		.unwrap_or_default();
	open_modal(app, id, ActiveModal::Comment { ea, repeatable, kind: Some(kind.to_owned()), value });
}

/// Opens the Edit Function modal (`Alt+P`) prefilled from cached metadata.
pub fn open_edit_function_modal(app: &mut Tern, id: u64, func_ea: u64) {
	let (start_hex, end_hex, noreturn, library, thunk) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (format!("0x{func_ea:x}"), String::new(), false, false, false),
			|v| {
				let f = v.sidebar.function(func_ea);
				let start = v.fmt_ea(func_ea);
				let end = f.map_or_else(String::new, |f| {
					let e = if f.end_ea > f.ea {
						f.end_ea
					} else {
						f.ea.saturating_add(f.size)
					};
					v.fmt_ea(e)
				});
				let nr = f.is_some_and(|f| f.flags.iter().any(|fl| fl == "noreturn"));
				let lib = f.is_some_and(|f| f.flags.iter().any(|fl| fl == "lib"));
				let thk = f.is_some_and(|f| f.flags.iter().any(|fl| fl == "thunk"));
				(start, end, nr, lib, thk)
			},
		);
	open_modal(app, id, ActiveModal::EditFunction {
		ea: func_ea,
		start_hex,
		end_hex,
		noreturn,
		library,
		thunk,
	});
}

/// Opens the Edit Segment modal prefilled from the segment containing `ea`.
pub fn open_edit_segment_modal(app: &mut Tern, id: u64, ea: u64) {
	let (name, class, perms) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.sidebar
				.segments
				.iter()
				.find(|s| ea >= s.start_ea && ea < s.end_ea)
				.map(|s| (s.name.clone(), s.class.clone(), s.perm.clone()))
		})
		.unwrap_or_default();
	open_modal(app, id, ActiveModal::EditSegment { ea, name, class, perms });
}

/// Requests detailed layout for local type `name`.
pub fn request_type_detail(app: &mut Tern, id: u64, name: String) {
	submit_op(app, id, DisasmOp::TypeDetail { name: name.clone() }, PendingKind::TypeDetail(name));
}

/// Places `surface` in the primary stage slot (swapping with the split slot if
/// already shown there).
pub fn set_primary_surface(app: &mut Tern, id: u64, surface: StageSurface) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.set_primary_surface(surface);
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	sync_to_ea(app, id, ea, true);
}

/// Opens the companion split and places `surface` in the split stage slot.
pub fn set_split_surface(app: &mut Tern, id: u64, surface: StageSurface) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.set_split_surface(surface);
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	sync_to_ea(app, id, ea, false);
}

/// Applies a named stage [`LayoutPreset`].
pub fn apply_layout_preset(app: &mut Tern, id: u64, preset: LayoutPreset) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.apply_preset(preset);
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	sync_to_ea(app, id, ea, true);
}

/// Toggles horizontal (left/right) vs vertical (top/bottom) split orientation.
pub fn toggle_split_vertical(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		if !b.split_open {
			b.split_open = true;
		}
		b.toggle_split_vertical();
	}
	app.render();
}

/// Cycles the left navigator sidebar through `Full -> Rail -> Hidden -> Full`.
pub fn cycle_sidebar(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.cycle_sidebar();
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
	}
	app.render();
}

/// Switches primary stage mode (e.g. `Space` toggles Linear ↔ Graph).
pub fn set_mode(app: &mut Tern, id: u64, mode: PrimaryMode) {
	set_primary_surface(app, id, StageSurface::from(mode));
}

/// Toggles Linear Disassembly ↔ CFG Graph Mode (`Space`).
pub fn toggle_graph_mode(app: &mut Tern, id: u64) {
	let cur = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or(StageSurface::Linear, |b| b.primary_surface);
	let next = if matches!(cur, StageSurface::Graph | StageSurface::CallGraph) {
		StageSurface::Linear
	} else {
		StageSurface::Graph
	};
	set_primary_surface(app, id, next);
}

/// Toggles the synchronized companion split (`◫`).
pub fn toggle_split(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.split_open = !b.split_open;
		if b.split_open && b.primary_surface.same_widget(b.split_surface) {
			let fallback = if matches!(b.primary_surface, StageSurface::Pseudo) {
				StageSurface::Linear
			} else {
				StageSurface::Pseudo
			};
			b.set_split_surface(fallback);
		}
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	sync_to_ea(app, id, ea, false);
}

/// Swaps the primary and split companion panes.
pub fn swap_panes(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.split_swapped = !b.split_swapped;
	}
	app.render();
}

/// Closes the companion split, leaving the single primary surface at 100%.
pub fn close_split(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.split_open = false;
	}
	app.render();
}

/// Switches to `mode` and closes the split so that single view fills 100% of
/// `.da-stage`.
pub fn maximize_view(app: &mut Tern, id: u64, mode: PrimaryMode) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.set_primary_surface(StageSurface::from(mode));
		b.split_open = false;
	}
	let ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	sync_to_ea(app, id, ea, true);
}

/// Target surface accepted by [`set_secondary_mode`] (accepts a
/// [`SplitCompanion`], [`PrimaryMode`], or [`StageSurface`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecondaryTarget {
	/// Companion view (`Pseudo`, `Hex`, `CallGraph`).
	Companion(SplitCompanion),
	/// Primary view mode to show alongside the active view in split mode.
	Mode(PrimaryMode),
	/// Any arbitrary [`StageSurface`].
	Surface(StageSurface),
}

impl From<SplitCompanion> for SecondaryTarget {
	fn from(value: SplitCompanion) -> Self {
		Self::Companion(value)
	}
}

impl From<PrimaryMode> for SecondaryTarget {
	fn from(value: PrimaryMode) -> Self {
		Self::Mode(value)
	}
}

impl From<StageSurface> for SecondaryTarget {
	fn from(value: StageSurface) -> Self {
		Self::Surface(value)
	}
}

/// Opens the companion split with `target` (`SplitCompanion`, `PrimaryMode`, or
/// `StageSurface`).
pub fn set_secondary_mode(app: &mut Tern, id: u64, target: impl Into<SecondaryTarget>) {
	let surface = match target.into() {
		SecondaryTarget::Companion(c) => StageSurface::from(c),
		SecondaryTarget::Mode(m) => StageSurface::from(m),
		SecondaryTarget::Surface(s) => s,
	};
	set_split_surface(app, id, surface);
}

/// Sets the companion split view kind (alias for [`set_secondary_mode`]).
pub fn set_split_companion(app: &mut Tern, id: u64, companion: SplitCompanion) {
	set_secondary_mode(app, id, companion);
}

/// Toggles display of raw opcode bytes in Linear Disassembly.
pub fn toggle_show_bytes(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.show_bytes = !b.show_bytes;
	}
	app.render();
}

/// Toggles demangled symbol names across sidebar, inspector, and views.
pub fn toggle_demangle(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.demangle = !b.demangle;
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
		view.inspector.rev = view.inspector.rev.wrapping_add(1);
	}
	app.render();
}

/// Toggles an IDA-style locked token highlight for `ident`.
pub fn toggle_lock_highlight(app: &mut Tern, id: u64, ident: String) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		if let Some(idx) = view
			.linear
			.locked_highlights
			.iter()
			.position(|h| h == &ident)
		{
			view.linear.locked_highlights.remove(idx);
		} else {
			view.linear.locked_highlights.push(ident);
		}
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
	}
	app.render();
}

/// Clears active and locked token highlights across Linear, Graph, and
/// Pseudocode.
pub fn clear_all_highlights(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.linear.highlight = None;
		view.linear.locked_highlights.clear();
		view.pseudo.highlight = None;
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
	}
	app.render();
}

/// Switches left sidebar navigator tab (expanding the sidebar if collapsed or
/// hidden) and triggers lazy data loads for backend-backed tabs.
pub fn set_side_tab(app: &mut Tern, id: u64, tab: SideTab) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.side_tab = tab;
		b.side_collapsed = false;
		b.side_hidden = false;
	}
	let mut no_libs = (false, false);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.selected_idx = 0;
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
		if tab == SideTab::Libs && view.phase == BackendPhase::Ready {
			no_libs = (view.type_libs.is_empty(), view.signatures.is_empty());
		}
	}
	if no_libs.0 {
		submit_op(app, id, DisasmOp::ListTypeLibs, PendingKind::TypeLibs);
	}
	if no_libs.1 {
		submit_op(app, id, DisasmOp::ListSignatures, PendingKind::Signatures);
	}
	pages::shown(app, id, tab);
	app.render();
}

/// Cycles left navigator sidebar visibility (`[`: Full -> Rail -> Hidden ->
/// Full).
pub fn toggle_sidebar(app: &mut Tern, id: u64) {
	cycle_sidebar(app, id);
}

/// Toggles right EA inspector sheet (`]`).
pub fn toggle_inspector(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.inspector_open = !b.inspector_open;
	}
	app.render();
}

/// Toggles bottom REPL / Output / Patches drawer (`⌘J`).
pub fn toggle_drawer(app: &mut Tern, id: u64, tab: Option<DrawerTab>) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		if let Some(t) = tab {
			if b.drawer_open && b.drawer_tab == t {
				b.drawer_open = false;
			} else {
				b.drawer_open = true;
				b.drawer_tab = t;
			}
		} else {
			b.drawer_open = !b.drawer_open;
		}
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.drawer.rev = view.drawer.rev.wrapping_add(1);
	}
	app.render();
}

/// Updates the active token highlight identifier across Linear, Graph, and
/// Pseudocode.
pub fn set_highlight(app: &mut Tern, id: u64, ident: Option<String>) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.linear.highlight = ident.clone();
		view.pseudo.highlight = ident;
		view.pseudo.rev = view.pseudo.rev.wrapping_add(1);
	}
	app.render();
}

/// Opens a floating glass modal in block `id`.
pub fn open_modal(app: &mut Tern, id: u64, modal: ActiveModal) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.modal = modal;
		view.modal_rev = view.modal_rev.wrapping_add(1);
	}
	app.render();
}

/// Opens the Xrefs modal (`X` / `Ctrl+X`), refreshing xrefs for `ea` first.
pub fn open_xrefs_modal(app: &mut Tern, id: u64, ea: u64, show_from: bool) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.modal = ActiveModal::Xrefs { ea, show_from, filter: String::new(), selected: 0 };
		view.modal_rev = view.modal_rev.wrapping_add(1);
	}
	submit_op(app, id, DisasmOp::Xrefs { ea }, PendingKind::Xrefs { ea, open_modal: false });
	app.render();
}

/// Closes any open floating modal in block `id` and restores keyboard focus.
pub fn close_modal(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.modal = ActiveModal::None;
		view.modal_rev = view.modal_rev.wrapping_add(1);
		app.ui.focus(view.root);
	}
	app.render();
}

/// Toggles a bookmark at `ea`.
pub fn toggle_bookmark(app: &mut Tern, id: u64, ea: u64) {
	let label = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| v.inspector.ea_info.as_ref().and_then(|i| i.name.clone()))
		.unwrap_or_else(|| format!("0x{ea:x}"));
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		if let Some(idx) = b.bookmarks.iter().position(|m| m.ea == ea) {
			b.bookmarks.remove(idx);
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&format!("Removed bookmark at 0x{ea:x}"),
				"",
			);
		} else {
			b.bookmarks.push(Bookmark { ea, note: label });
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&format!("Bookmarked 0x{ea:x}"),
				"",
			);
		}
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
	}
	app.render();
}

/// Saves the open backend database (`⌘S`).
pub fn save_db(app: &mut Tern, id: u64) {
	submit_op(app, id, DisasmOp::Save, PendingKind::Save);
}

/// Undoes the last database mutation (`⌘Z`).
pub fn undo(app: &mut Tern, id: u64) {
	submit_op(app, id, DisasmOp::Undo, PendingKind::Mutation);
}

/// Redoes the last undone database mutation (`⇧⌘Z`).
pub fn redo(app: &mut Tern, id: u64) {
	submit_op(app, id, DisasmOp::Redo, PendingKind::Mutation);
}

/// Switches a universal Mach-O block to another architecture slice.
pub fn switch_slice(app: &mut Tern, id: u64, arch: String) {
	let path = if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.slice_arch = Some(arch.clone());
		b.path.clone()
	} else {
		return;
	};
	app.disasm.close(id, true);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.phase = BackendPhase::Starting;
		view.sidebar.loading.clear();
		view.linear.invalidate();
		seed_static_snapshot(view, &path, Some(&arch));
	}
	pages::restart(app, id, SideTab::Names);
	app.render();
}

/// Opens the underlying file in Tern's plain File block (Hex / Metadata Card).
pub fn open_raw_file(app: &mut Tern, id: u64) {
	let Some(path) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map(|b| b.path.clone())
	else {
		return;
	};
	let host = hosts::host_of(id);
	super::file::open_source(app, Open {
		file: FileRef { host, path },
		how:  Where::Beside,
		line: None,
		col:  None,
	});
}

/// Whether the focused pane is a `DisasmBlock`.
pub fn focused(app: &Tern) -> Option<u64> {
	let id = app.session.focus_id()?;
	app.session.pane(id)?.disasm().map(|_| id)
}

/// Whether keyboard focus is currently inside a text input or editable field.
fn input_focused(app: &Tern) -> bool {
	app.ui.focused().is_some_and(|f| {
		app.ui
			.closest(f, "input,textarea,[contenteditable]")
			.is_some()
	})
}

/// Returns a sensible default output path for `ExportFile` based on the open
/// binary path and `kind`.
pub fn default_export_path(app: &Tern, id: u64, kind: ExportKind) -> String {
	let ext = match kind {
		ExportKind::Asm => "asm",
		ExportKind::Lst => "lst",
		ExportKind::C => "c",
		ExportKind::Header => "h",
		ExportKind::Map => "map",
		ExportKind::PatchedExe => "patched",
	};
	app.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(|| format!("output.{ext}"), |v| format!("{}.{ext}", v.path.display()))
}

/// Opens the modal corresponding to a modal-based [`DisasmChord`], returning
/// `true` if `chord` opened a modal.
pub fn open_modal_for_chord(app: &mut Tern, id: u64, chord: DisasmChord) -> bool {
	let (ea, func_ea, op_index, calc_expr, sel_lvar) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or((0, None, 0, String::new(), None), |v| {
			(
				v.cursor_ea,
				v.current_func_ea,
				u32::from(v.hovered_op_index.unwrap_or(0)),
				v.calc_expr.clone(),
				v.selected_lvar.clone(),
			)
		});
	match chord {
		DisasmChord::Jump => {
			open_modal(app, id, ActiveModal::Jump { query: String::new(), selected: 0 });
		},
		DisasmChord::XrefsTo => open_xrefs_modal(app, id, ea, false),
		DisasmChord::XrefsFrom => open_xrefs_modal(app, id, ea, true),
		DisasmChord::SearchText => open_search_modal(app, id, SearchKind::Text),
		DisasmChord::SearchBytes => open_search_modal(app, id, SearchKind::Bytes),
		DisasmChord::SearchImmediate => open_search_modal(app, id, SearchKind::Immediate),
		DisasmChord::Calculator => {
			open_modal(app, id, ActiveModal::Calculator { expr: calc_expr });
		},
		DisasmChord::JumpBookmark => {
			open_modal(app, id, ActiveModal::JumpBookmark { query: String::new(), selected: 0 });
		},
		DisasmChord::Rename => open_rename_modal(app, id, ea),
		DisasmChord::SetType => open_set_type_modal(app, id, ea),
		DisasmChord::Comment => open_comment_modal(app, id, ea, "regular"),
		DisasmChord::RepeatableComment => open_comment_modal(app, id, ea, "repeatable"),
		DisasmChord::AnteriorComment => open_comment_modal(app, id, ea, "anterior"),
		DisasmChord::PosteriorComment => open_comment_modal(app, id, ea, "posterior"),
		DisasmChord::MakeArray => {
			open_modal(app, id, ActiveModal::MakeArray { ea, count_str: String::from("16") });
		},
		DisasmChord::EditFunction => open_edit_function_modal(app, id, func_ea.unwrap_or(ea)),
		DisasmChord::DeclareStructVar => {
			open_modal(app, id, ActiveModal::DeclareStruct { ea, query: String::new(), selected: 0 });
		},
		DisasmChord::OpStructOffset => {
			open_modal(app, id, ActiveModal::StructOffset {
				ea,
				op_index,
				query: String::new(),
				selected: 0,
				delta: 0,
			});
		},
		DisasmChord::OpEnum => {
			open_modal(app, id, ActiveModal::EnumPicker {
				ea,
				op_index,
				query: String::new(),
				selected: 0,
			});
		},
		DisasmChord::MapLvar => {
			let fea = func_ea.unwrap_or(ea);
			let src_name = sel_lvar
				.or_else(|| {
					app.stage
						.registered::<crate::view::disasm::DisasmView>(id)
						.and_then(|v| v.pseudo.func.as_ref())
						.and_then(|f| f.lvars.first().map(|lv| lv.name.clone()))
				})
				.unwrap_or_default();
			open_modal(app, id, ActiveModal::MapLvar { func_ea: fea, src_name, selected: 0 });
		},
		DisasmChord::PatchBytes => {
			open_modal(app, id, ActiveModal::PatchBytes { ea, hex_input: String::new() });
		},
		DisasmChord::Assemble => {
			open_modal(app, id, ActiveModal::Assemble { ea, text: String::new() });
		},
		DisasmChord::RebaseProgram => {
			open_modal(app, id, ActiveModal::RebaseProgram { delta_hex: String::from("0x0") });
		},
		DisasmChord::LoadHeader => {
			open_modal(app, id, ActiveModal::LoadHeader { path: String::new() });
		},
		DisasmChord::ExportFile => {
			let path = default_export_path(app, id, ExportKind::C);
			open_modal(app, id, ActiveModal::ExportFile { kind: ExportKind::C, path });
		},
		DisasmChord::RunScript => {
			open_modal(app, id, ActiveModal::RunScript { path: String::new() });
		},
		_ => return false,
	}
	true
}

/// Whether `chord` applies to the currently focused disassembler block (called
/// by `view::keys` before global keymap dispatch).
pub fn applies(app: &Tern, chord: DisasmChord) -> bool {
	let Some(id) = focused(app) else {
		return false;
	};
	let Some(view) = app.stage.registered::<crate::view::disasm::DisasmView>(id) else {
		return false;
	};
	if !matches!(view.modal, ActiveModal::None) {
		return false;
	}
	if input_focused(app)
		&& !matches!(chord, DisasmChord::Save | DisasmChord::SearchText | DisasmChord::ToggleRepl)
	{
		return false;
	}
	match chord {
		DisasmChord::Back => !view.nav_back.is_empty(),
		DisasmChord::Forward => !view.nav_forward.is_empty(),
		_ => true,
	}
}

/// Executes a [`DisasmChord`] in the focused disassembler block (from keymap
/// dispatch or the Command Palette).
pub fn run_chord(app: &mut Tern, chord: DisasmChord) {
	let Some(id) = focused(app) else {
		return;
	};
	run_chord_in(app, id, chord);
}

/// Executes a [`DisasmChord`] on disassembler block `id`.
pub fn run_chord_in(app: &mut Tern, id: u64, chord: DisasmChord) {
	if open_modal_for_chord(app, id, chord) {
		return;
	}

	let (ea, func_ea, entry_ea, backward, item_size) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or((0, None, 0, false, 1), |v| {
			let sz = v
				.linear
				.row(v.linear.selected_row)
				.filter(|r| r.ea == v.cursor_ea && r.size > 0)
				.map_or(1, |r| r.size);
			(v.cursor_ea, v.current_func_ea, v.meta.entry_ea, v.search_backward, sz)
		});

	match chord {
		// Navigation
		DisasmChord::Back => {
			nav_back(app, id);
		},
		DisasmChord::Forward => {
			nav_forward(app, id);
		},
		DisasmChord::XrefsTree => open_xrefs_tree(app, id, ea, "to"),
		DisasmChord::CallGraph => {
			let target = func_ea.unwrap_or(ea);
			set_primary_surface(app, id, StageSurface::CallGraph);
			if target != 0 {
				request_call_graph(app, id, target, 2, "both");
			}
		},
		DisasmChord::EntryPoint => {
			if entry_ea != 0 {
				jump_to(app, id, entry_ea);
			}
		},
		DisasmChord::FindNext => repeat_last_search(app, id, backward),
		DisasmChord::FindNextCode => find_next(app, id, FindNextKind::Code, backward),
		DisasmChord::FindNextData => find_next(app, id, FindNextKind::Data, backward),
		DisasmChord::FindNextUnexplored => find_next(app, id, FindNextKind::Unexplored, backward),
		DisasmChord::Bookmark => toggle_bookmark(app, id, ea),

		// Editing & Definition
		DisasmChord::MakeCode => {
			submit_op(app, id, DisasmOp::MakeCode { ea }, PendingKind::Mutation);
		},
		DisasmChord::MakeData => make_data_cycle(app, id, ea),
		DisasmChord::MakeString => {
			submit_op(app, id, DisasmOp::MakeString { ea }, PendingKind::Mutation);
		},
		DisasmChord::MakeFunction => {
			submit_op(app, id, DisasmOp::MakeFunction { ea }, PendingKind::Mutation);
		},
		DisasmChord::DeleteFunction => {
			submit_op(
				app,
				id,
				DisasmOp::DeleteFunction { ea: func_ea.unwrap_or(ea) },
				PendingKind::Mutation,
			);
		},
		DisasmChord::Undefine => {
			submit_op(app, id, DisasmOp::Undefine { ea }, PendingKind::Mutation);
		},
		DisasmChord::StackFrame => open_stack_frame(app, id),
		DisasmChord::OpHex => set_operand_repr(app, id, ea, OperandRepr::Hex),
		DisasmChord::OpDecimal => set_operand_repr(app, id, ea, OperandRepr::Decimal),
		DisasmChord::OpBinary => set_operand_repr(app, id, ea, OperandRepr::Binary),
		DisasmChord::OpChar => set_operand_repr(app, id, ea, OperandRepr::Char),
		DisasmChord::OpOffset => set_operand_repr(app, id, ea, OperandRepr::Offset),
		DisasmChord::OpStackVar => set_operand_repr(app, id, ea, OperandRepr::StackVar),
		DisasmChord::OpNegate => set_operand_repr(app, id, ea, OperandRepr::Negate),
		DisasmChord::OpInvert => set_operand_repr(app, id, ea, OperandRepr::Invert),

		// Decompiler
		DisasmChord::Decompile => {
			let already_pseudo = app
				.session
				.pane(id)
				.and_then(Pane::disasm)
				.is_some_and(|b| b.split_open && b.split_surface == StageSurface::Pseudo);
			if already_pseudo {
				toggle_split(app, id);
			} else {
				set_split_surface(app, id, StageSurface::Pseudo);
				request_decompile_current(app, id, false);
			}
		},
		DisasmChord::ToggleHideCasts => toggle_hide_casts(app, id),
		DisasmChord::ResetDecompiler => {
			let fea = func_ea.unwrap_or(ea);
			if fea != 0 {
				submit_op(app, id, DisasmOp::ResetDecompiler { func_ea: fea }, PendingKind::Mutation);
				request_decompile_current(app, id, true);
			}
		},
		DisasmChord::CopyPseudoComments => {
			let fea = func_ea.unwrap_or(ea);
			if fea != 0 {
				submit_op(
					app,
					id,
					DisasmOp::CopyPseudoComments { func_ea: fea },
					PendingKind::Mutation,
				);
			}
		},

		// Patching & Analysis
		DisasmChord::RevertPatch => {
			submit_op(app, id, DisasmOp::RevertPatch { ea, size: item_size }, PendingKind::Mutation);
		},
		DisasmChord::PatchedBytes => toggle_drawer(app, id, Some(DrawerTab::Patches)),
		DisasmChord::Reanalyze => {
			submit_op(
				app,
				id,
				DisasmOp::Reanalyze { start_ea: None, end_ea: None },
				PendingKind::Mutation,
			);
		},
		DisasmChord::Save => save_db(app, id),
		DisasmChord::Undo => undo(app, id),
		DisasmChord::Redo => redo(app, id),

		// View & Layout
		DisasmChord::ToggleGraph => toggle_graph_mode(app, id),
		DisasmChord::ToggleSplit => toggle_split(app, id),
		DisasmChord::ToggleSplitDirection => toggle_split_vertical(app, id),
		DisasmChord::SwapPanes => swap_panes(app, id),
		DisasmChord::ToggleSidebar => toggle_sidebar(app, id),
		DisasmChord::ToggleInspector => toggle_inspector(app, id),
		DisasmChord::ToggleRepl => toggle_drawer(app, id, Some(DrawerTab::Repl)),
		DisasmChord::ShowLinear => set_primary_surface(app, id, StageSurface::Linear),
		DisasmChord::ShowGraph => set_primary_surface(app, id, StageSurface::Graph),
		DisasmChord::ShowPseudo => set_primary_surface(app, id, StageSurface::Pseudo),
		DisasmChord::ShowHex => set_primary_surface(app, id, StageSurface::Hex),
		DisasmChord::OpenNames => set_side_tab(app, id, SideTab::Names),
		DisasmChord::OpenStrings => set_side_tab(app, id, SideTab::Strings),
		DisasmChord::OpenTypes => set_side_tab(app, id, SideTab::Types),
		DisasmChord::OpenSegments => set_side_tab(app, id, SideTab::Segments),
		DisasmChord::OpenProblems => set_side_tab(app, id, SideTab::Problems),

		// Modal chords are handled above in `open_modal_for_chord`.
		DisasmChord::Jump
		| DisasmChord::XrefsTo
		| DisasmChord::XrefsFrom
		| DisasmChord::SearchText
		| DisasmChord::SearchBytes
		| DisasmChord::SearchImmediate
		| DisasmChord::Calculator
		| DisasmChord::JumpBookmark
		| DisasmChord::Rename
		| DisasmChord::SetType
		| DisasmChord::Comment
		| DisasmChord::RepeatableComment
		| DisasmChord::AnteriorComment
		| DisasmChord::PosteriorComment
		| DisasmChord::MakeArray
		| DisasmChord::EditFunction
		| DisasmChord::DeclareStructVar
		| DisasmChord::OpStructOffset
		| DisasmChord::OpEnum
		| DisasmChord::MapLvar
		| DisasmChord::PatchBytes
		| DisasmChord::Assemble
		| DisasmChord::RebaseProgram
		| DisasmChord::LoadHeader
		| DisasmChord::ExportFile
		| DisasmChord::RunScript => {},
	}
}

/// The chords the Command Palette lists while a disassembler block has focus.
pub fn palette_chords(app: &Tern) -> Vec<DisasmChord> {
	if focused(app).is_some() {
		DisasmChord::ALL.to_vec()
	} else {
		Vec::new()
	}
}

/// Focuses the block's sidebar filter (called by `⌘F` fallback when not handled
/// locally).
pub fn focus_filter(app: &mut Tern) -> bool {
	let Some(id) = focused(app) else {
		return false;
	};
	let Some(view) = app.stage.registered::<crate::view::disasm::DisasmView>(id) else {
		return false;
	};
	sidebar::focus_filter(&mut app.ui, view)
}

/// Returns a structured summary of the DisasmBlock (for `view/read.rs`).
pub fn read(app: &Tern, id: u64) -> serde_json::Value {
	use serde_json::json;
	let Some(view) = app.stage.registered::<crate::view::disasm::DisasmView>(id) else {
		let path = app
			.session
			.pane(id)
			.and_then(Pane::disasm)
			.map(|b| b.path.display().to_string());
		return json!({ "path": path, "phase": "unmounted" });
	};
	let cursor = view.fmt_ea(view.cursor_ea);
	json!({
		"module": view.meta.module,
		"path": view.path.display().to_string(),
		"format": view.meta.format,
		"arch": view.meta.arch,
		"bitness": view.meta.bitness,
		"backend": view.meta.backend_label,
		"cursor_ea": cursor,
		"functions": view.meta.counts.functions.max(view.sidebar.functions_total),
		"strings": view.meta.counts.strings.max(view.sidebar.strings_total),
		"types": view.meta.counts.types.max(view.sidebar.types_total),
		"dirty": view.dirty,
	})
}

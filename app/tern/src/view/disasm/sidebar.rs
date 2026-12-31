//! Left docked Navigator sidebar for `DisasmBlock`.
//!
//! Follows Tern's Files pane and Git Ref Digest design grammar: a clean 32px
//! section picker header (`.da-side-head`) opening the 10-section menu
//! (`Functions · Names · Strings · Types · Imports · Exports · Segments ·
//! Bookmarks · Problems · Libraries`), a flat hairline filter row
//! (`.da-side-filter-row`), 24px single-line dense rows (`.da-row.da-srow`),
//! a collapsible 40px icon rail (`.da-side-rail`), live server-side or static
//! filtering, multi-key sorting, function folders, tables that load as they
//! scroll (`pages`), keyboard navigation,
//! an inline Type Layout Inspector + C Declaration editor, Type Library /
//! FLIRT Signature controls, and persistent address bookmarks.

use std::{borrow::Cow, cell::OnceCell, fmt::Write as _, rc::Rc};

use stencil_disasm::{
	DisasmOp, ExportInfo, FunctionFolder, FunctionInfo, FunctionLink, ImportInfo, ListSort,
	NameInfo, PagedList, ProblemInfo, SegmentInfo, StringInfo, TypeDetail, TypeKind, TypeSummary,
	static_list_names,
};
use stencil_kit::{LISTBOX_PAGE, TreeNav, TreeNavAction, TreeNavRow};
use stencil_ui::{
	Document, ItemSelection, Key, NodeId, PointerButton, RetainedComponent, ScrollBlock, Tag,
	css::Length, ui,
};
use tern_icons::Icon;

use super::{
	ActiveModal, BackendPhase, DisasmView, PendingKind, SidebarState, pages, state::fmt_ea,
};
use crate::{
	session::{
		Pane,
		disasm::{DisasmBlock, SideTab},
	},
	view::Tern,
};

/// Row height and the indent per folder level, in the sheet's px (`.da-srow`).
const ROW_H: f32 = 24.0;
const ROW_PAD: f32 = 8.0;
const INDENT: f32 = 14.0;
/// Rows past the viewport a table's unloaded end is asked for at.
const ROWS_AHEAD: usize = 100;

#[derive(Clone)]
enum SideAct {
	RailTab(SideTab),
	FilterInput(String),
	FilterEscape(NodeId),
	StepSelection(i32),
	JumpSelected,
	/// A key pressed in the empty filter while folders show.
	TreeKey(Key),
	OpenTabMenu(NodeId),
	AddLocalType,
	AddBookmark,
	RefreshLibs,
	CycleSort,
	CycleSidebar,
	Jump(u64),
	FunctionMenu {
		row:  NodeId,
		link: FunctionLink,
		name: String,
		x:    f32,
		y:    f32,
	},
	NameMenu {
		ea:   u64,
		name: String,
		x:    f32,
		y:    f32,
	},
	StringMenu {
		ea:   u64,
		text: String,
		x:    f32,
		y:    f32,
	},
	RequestTypeDetail(String),
	TypeMenu {
		name:   String,
		c_decl: Option<String>,
		x:      f32,
		y:      f32,
	},
	SymbolMenu {
		ea:   u64,
		name: String,
		x:    f32,
		y:    f32,
	},
	SegmentMenu {
		start: u64,
		name:  String,
		x:     f32,
		y:     f32,
	},
	BookmarkMenu {
		ea:   u64,
		note: String,
		x:    f32,
		y:    f32,
	},
	EditBookmark {
		ea:   u64,
		note: String,
	},
	ToggleBookmark(u64),
	ProblemMenu {
		ea:   u64,
		kind: String,
		desc: String,
		x:    f32,
		y:    f32,
	},
	LoadTypeLib(String),
	FocusTilInput(NodeId),
	TypeLibMenu {
		name:   String,
		is_sig: bool,
		loaded: bool,
		x:      f32,
		y:      f32,
	},
	ApplySig(String),
	EditType {
		name:   String,
		c_decl: String,
	},
	CloseTypeDetail,
	LoadMore(SideTab, Option<String>),
	ToggleNamedOnly,
	NewFolder(NodeId),
	ToggleFolder(String),
	FolderMenu {
		row:  NodeId,
		path: String,
		x:    f32,
		y:    f32,
	},
	OpenRebase,
	FocusRoot,
}

#[derive(Clone)]
enum SideLeadData {
	Dot { is_lib: bool, is_thunk: bool, is_noreturn: bool },
	Icon { icon: Icon, cls: &'static str },
	TypeGlyph { glyph: &'static str, kind: TypeKind },
	Folder { open: bool },
	Loading,
}

#[derive(Clone)]
enum SideRowClick {
	Jump(u64),
	TypeDetail(String),
	Folder(String),
	/// Rows not loaded yet, of the table or of one folder.
	Unloaded(Option<String>),
}

#[derive(Clone)]
enum SideRowContext {
	Function { link: FunctionLink, name: String },
	Name { ea: u64, name: String },
	String { ea: u64, text: String },
	Type { name: String, c_decl: Option<String> },
	Symbol { ea: u64, name: String },
	Segment { start: u64, name: String },
	Bookmark { ea: u64, note: String },
	Problem { ea: u64, kind: String, desc: String },
	Folder(String),
	None,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct SideSelection {
	cursor:   u64,
	function: Option<u64>,
	filtered: Option<usize>,
	/// Key of the row the arrow keys are on in a tree.
	row:      Option<u64>,
}

#[derive(Clone, Copy)]
enum SideTarget {
	Address(u64),
	Function(u64),
	Segment(u64, u64),
	Type(bool),
	None,
}

impl SideTarget {
	/// Whether the view is at what the row stands for.
	fn current(self, selection: SideSelection) -> bool {
		match self {
			Self::Address(ea) => ea == selection.cursor,
			Self::Function(ea) => Some(ea) == selection.function,
			Self::Segment(start, end) => (start..end).contains(&selection.cursor),
			Self::Type(active) => active,
			Self::None => false,
		}
	}
}

/// What the text of every row depends on besides its item.
#[derive(Clone, Copy, Default)]
struct RowFormat {
	demangle: bool,
	bitness:  u32,
}

/// What a row stands for.
enum SideItem {
	Function(Rc<FunctionInfo>),
	Name(Rc<NameInfo>),
	Text(Rc<StringInfo>),
	/// A type and, once its details are loaded, its C declaration.
	Type(Rc<TypeSummary>, Option<String>),
	Import(Rc<ImportInfo>),
	Export(Rc<ExportInfo>),
	Problem(Rc<ProblemInfo>),
	/// A row of a table short enough to format whole, or not of an item.
	Formatted(SideRowData),
}

/// A row of a table. Tables run to hundreds of thousands of rows, so one is
/// formatted when it first shows.
struct SideRow {
	key:       u64,
	/// Folders around the row.
	depth:     u16,
	target:    SideTarget,
	item:      SideItem,
	formatted: OnceCell<SideRowData>,
}

impl SideRow {
	const fn new(key: u64, target: SideTarget, item: SideItem) -> Self {
		Self { key, depth: 0, target, item, formatted: OnceCell::new() }
	}

	/// What the row shows and does.
	fn data(&self, format: RowFormat) -> &SideRowData {
		let make = |make: &dyn Fn() -> SideRowData| self.formatted.get_or_init(make);
		match &self.item {
			SideItem::Formatted(data) => data,
			SideItem::Function(f) => make(&|| function_data(f, format)),
			SideItem::Name(n) => make(&|| name_data(n, format)),
			SideItem::Text(s) => make(&|| string_data(s, format)),
			SideItem::Type(t, c_decl) => make(&|| type_data(t, c_decl.clone())),
			SideItem::Import(i) => make(&|| import_data(i, format)),
			SideItem::Export(e) => make(&|| export_data(e, format)),
			SideItem::Problem(p) => make(&|| problem_data(p, format)),
		}
	}

	/// Whether the row is an open folder; `None` for any other row.
	const fn folder_open(&self) -> Option<bool> {
		match &self.item {
			SideItem::Formatted(SideRowData { lead: SideLeadData::Folder { open }, .. }) => {
				Some(*open)
			},
			_ => None,
		}
	}

	/// The list whose rows not loaded yet the row stands for.
	const fn unloaded(&self) -> Option<&Option<String>> {
		match &self.item {
			SideItem::Formatted(SideRowData { click: SideRowClick::Unloaded(folder), .. }) => {
				Some(folder)
			},
			_ => None,
		}
	}

	/// How the row at `index` is marked. A tree has one selection, the row the
	/// arrow keys are on; until they are on one, what the view is at stands out.
	fn mark(&self, selection: SideSelection, index: usize) -> RowMark {
		let current = self.target.current(selection);
		let on = match selection.row {
			Some(key) => key == self.key,
			None => current || selection.filtered == Some(index),
		};
		RowMark { on, current, selected: selection.row == Some(self.key) }
	}
}

#[derive(Clone, Copy, Hash)]
struct RowMark {
	/// Stands out.
	on:       bool,
	/// The view is at it.
	current:  bool,
	/// The arrow keys are on it.
	selected: bool,
}

#[derive(Clone)]
struct SideRowData {
	tip:     String,
	lead:    SideLeadData,
	label:   String,
	is_str:  bool,
	meta:    String,
	bm_edit: Option<(u64, String)>,
	click:   SideRowClick,
	context: SideRowContext,
}

#[derive(Clone)]
struct SideFooterData {
	shown:       usize,
	total:       u64,
	show_rebase: bool,
}

#[derive(Clone)]
struct TilRowData {
	name:     String,
	loaded:   bool,
	tip:      String,
	meta_lbl: String,
}

#[derive(Clone)]
struct SigRowData {
	name:     String,
	applied:  bool,
	tip:      String,
	meta_lbl: String,
}

#[derive(Clone)]
struct TypeMemberRow {
	off_str: String,
	ty:      String,
	name:    String,
	sz_str:  String,
	tip:     String,
}

#[derive(Clone)]
struct TypeDetailData {
	kind_lbl:  &'static str,
	name:      String,
	size_meta: String,
	c_decl:    String,
	members:   Vec<TypeMemberRow>,
}

#[derive(Clone)]
enum SideBodyData {
	Standard {
		empty:  Option<Cow<'static, str>>,
		rows:   Rc<Vec<SideRow>>,
		footer: Option<SideFooterData>,
	},
	Libs {
		tils_total: usize,
		tils:       Rc<Vec<TilRowData>>,
		sigs_total: usize,
		sigs:       Rc<Vec<SigRowData>>,
	},
}

impl Default for SideBodyData {
	fn default() -> Self {
		Self::Standard { empty: None, rows: Rc::new(Vec::new()), footer: None }
	}
}

#[derive(Clone, Default)]
struct SidebarProps {
	revision:      (u64, SideTab, bool, bool, u32),
	tab:           SideTab,
	collapsed:     bool,
	hidden:        bool,
	rail:          Vec<(SideTab, &'static str, u64)>,
	picker_tip:    String,
	tab_title:     &'static str,
	tab_count_str: String,
	sort_tip:      String,
	/// Changes with the filter and sort: the list starts again at its top.
	query:         u64,
	named_only:    bool,
	can_folder:    bool,
	/// The rows are folders and what they hold.
	tree:          bool,
	format:        RowFormat,
	body:          SideBodyData,
	type_detail:   Option<TypeDetailData>,
}

struct SidebarPaneState {
	selection:    SideSelection,
	props:        SidebarProps,
	filter_input: NodeId,
	til_input:    Option<NodeId>,
	/// The rows of a table and what scrolls them.
	list:         Option<NodeId>,
	scroller:     Option<NodeId>,
}

struct SidebarPane;

impl SidebarPane {
	/// Asks for the unloaded rows that show, or soon will.
	fn scrolled(doc: &mut Document, root: NodeId) {
		let Some(state) = doc.component_state::<Self>(root) else {
			return;
		};
		let (Some(list), Some(scroller)) = (state.list, state.scroller) else {
			return;
		};
		let SideBodyData::Standard { rows, .. } = &state.props.body else {
			return;
		};
		let visible = stencil_kit::rows::visible(doc, list, scroller);
		let end = (visible.end + ROWS_AHEAD).min(rows.len());
		let unloaded: Vec<Option<String>> = rows[visible.start.min(end)..end]
			.iter()
			.filter_map(|row| row.unloaded().cloned())
			.collect();
		let tab = state.props.tab;
		for folder in unloaded {
			doc.emit(root, SideAct::LoadMore(tab, folder));
		}
	}
}

impl RetainedComponent for SidebarPane {
	type Action = std::convert::Infallible;
	type Props<'a> = SidebarProps;
	type State = SidebarPaneState;

	fn mount(doc: &mut Document, parent: NodeId, props: SidebarProps) -> (NodeId, SidebarPaneState) {
		let root = doc.create(Tag::Aside);
		doc.append(parent, root);
		(root, SidebarPaneState {
			props,
			selection: SideSelection::default(),
			filter_input: NodeId::default(),
			til_input: None,
			list: None,
			scroller: None,
		})
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut SidebarPaneState, props: SidebarProps) {
		state.props = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut SidebarPaneState) {
		state.til_input = None;
		state.list = None;
		state.scroller = None;
		let stride = doc.zoom_of(root).factor() * ROW_H;
		let p = &state.props;
		let selection = state.selection;
		let (tree, format) = (p.tree, p.format);
		// What the rows are drawn from, besides their place and the selection.
		let filled = (p.revision.0, p.revision.2, p.revision.3, p.revision.4);
		let table = match &p.body {
			SideBodyData::Standard { rows, .. } => Rc::clone(rows),
			SideBodyData::Libs { .. } => Rc::default(),
		};
		let filter_ref = &mut state.filter_input;
		let til_ref = &mut state.til_input;
		let list_ref = &mut state.list;
		let scroller_ref = &mut state.scroller;

		ui!(patch doc, root =>
			<aside class="da-side" aria-label={stencil_i18n::tr!("disasm.navigator")}>
				<div class="da-side-rail" class:hidden={!p.collapsed} hidden={!p.collapsed}
					role="tablist" aria-label={stencil_i18n::tr!("disasm.navigator_sections")}>
					for (tab, title, count) in p.rail.iter().copied(), key = tab as u8 {
						<button class="da-rail-btn" class:on={tab == p.tab}
							title={format!("{title} ({count})")} aria-label={title}
							on:click={SideAct::RailTab(tab)}>
							<i:{tab_icon(tab)}/>
						</button>
					}
				</div>
				<div class="da-side-expanded" class:hidden={p.collapsed} hidden={p.collapsed}>
					<div class="da-side-head">
						<button class="da-side-picker" aria-haspopup="menu" title={p.picker_tip.clone()}
							on:pointerdown={|doc, ev| {
								if ev.button == PointerButton::Primary {
									ev.stop();
									ev.prevent();
									doc.emit(ev.current, SideAct::OpenTabMenu(ev.current));
								}
							}}>
							<span class="da-side-picker-ico" aria-hidden="true"><i:{tab_icon(p.tab)}/></span>
							<span class="da-side-picker-lbl">{p.tab_title}</span>
							<span class="da-side-picker-cnt">{p.tab_count_str.clone()}</span>
							<span class="da-side-picker-chev" aria-hidden="true"><i:chev/></span>
						</button>
						<div class="da-side-acts">
							<span class="da-side-extra">
								match p.tab {
									SideTab::Functions if p.can_folder => <button class="da-ic-btn" title={stencil_i18n::tr!("disasm.new_folder")} aria-label={stencil_i18n::tr!("disasm.new_folder")}
										on:click={|doc, ev| {
											doc.emit(ev.current, SideAct::NewFolder(ev.current));
										}}><i:folder-plus/></button>,
									SideTab::Types => <button class="da-ic-btn" title="New local type…" aria-label="New local type"
										on:click={SideAct::AddLocalType}><i:plus/></button>,
									SideTab::Bookmarks => <button class="da-ic-btn" title={stencil_i18n::tr!("disasm.add_or_edit_bookmark_at_current_address_alt_m", shortcut = crate::view::keymap::chord_label("alt+m"))} aria-label={stencil_i18n::tr!("disasm.add_bookmark")}
										on:click={SideAct::AddBookmark}><i:plus/></button>,
									SideTab::Libs => <button class="da-ic-btn" title="Refresh type libraries & signatures" aria-label="Refresh type libraries and signatures"
										on:click={SideAct::RefreshLibs}><i:refresh/></button>,
									_ => {},
								}
							</span>
							<button class="da-ic-btn" title={p.sort_tip.clone()} aria-label={p.sort_tip.clone()}
								on:click={SideAct::CycleSort}><i:list-ordered/></button>
							<button class="da-ic-btn" title={stencil_i18n::tr!("disasm.cycle_sidebar_full_rail_hidden")} aria-label={stencil_i18n::tr!("disasm.cycle_sidebar_visibility")}
								on:click={SideAct::CycleSidebar}><i:sidebar/></button>
						</div>
					</div>
					<div class="da-side-filter-row">
						<i:search/>
						<input ref={filter_ref} class="da-side-filter" autocomplete="off" spellcheck="false"
							placeholder={stencil_i18n::tr!("files_carly.explorer.filter")} aria-label={stencil_i18n::tr!("disasm.filter_navigator")}
							aria-activedescendant={selection.row.map(|key| row_id(root, key))}
							on:input={|doc, ev| {
								let q = doc.input_value(ev.current).to_owned();
								doc.emit(ev.current, SideAct::FilterInput(q));
							}}
							on:keydown={move |doc, ev| {
								let Some(key_ev) = ev.as_key() else {
									return;
								};
								let held = key_ev.mods.primary || key_ev.mods.alt || key_ev.mods.secondary || key_ev.mods.shift;
								match key_ev.key {
									Key::Escape => {
										ev.stop();
										ev.prevent();
										doc.emit(ev.current, SideAct::FilterEscape(ev.current));
									},
									// An empty field has no use for the caret keys.
									key @ (Key::Up | Key::Down | Key::Left | Key::Right | Key::Home | Key::End
										| Key::PageUp | Key::PageDown | Key::Enter)
										if !held && doc.input_value(ev.current).is_empty()
											&& doc.component_state::<Self>(root).is_some_and(|pane| pane.props.tree) =>
									{
										ev.stop();
										ev.prevent();
										doc.emit(ev.current, SideAct::TreeKey(key));
									},
									Key::Down => {
										ev.stop();
										ev.prevent();
										doc.emit(ev.current, SideAct::StepSelection(1));
									},
									Key::Up => {
										ev.stop();
										ev.prevent();
										doc.emit(ev.current, SideAct::StepSelection(-1));
									},
									Key::Enter => {
										ev.stop();
										ev.prevent();
										doc.emit(ev.current, SideAct::JumpSelected);
									},
									_ => {
										if !key_ev.mods.primary && !key_ev.mods.alt && !key_ev.mods.secondary {
											ev.stop();
										}
									},
								}
							}}/>
						if p.tab == SideTab::Functions {
							<button class="da-ic-btn" aria-pressed={if p.named_only { "true" } else { "false" }}
								title={stencil_i18n::tr!("disasm.named_only")} aria-label={stencil_i18n::tr!("disasm.named_only")}
								on:click={SideAct::ToggleNamedOnly}><i:funnel/></button>
						}
					</div>
					if !p.collapsed && !p.hidden {
						for (query, data) in [((p.tab as u8, p.query), Rc::clone(&table))], key = query {
						<div class="da-side-list" ref={&mut *scroller_ref} role={p.tree.then_some("tree")}
							aria-label={p.tree.then_some(p.tab_title)} on:scroll={move |doc, _| Self::scrolled(doc, root)}>
							match &p.body {
								SideBodyData::Standard { empty: Some(msg), .. } => <div class="da-side-empty">{msg.as_ref()}</div>,
								SideBodyData::Standard { rows, .. } => {
									<VirtualList ref={&mut *list_ref} class="da-side-rows" selection={ItemSelection::Widget}
										rows={rows.iter().enumerate().map(|(i, row)| (row.key, stencil_hash::hash((filled, i, row.mark(selection, i)))))}
										estimate={move |_, _| stride}>
										|i, _key| <div class="da-row da-srow" class:on={data[i].mark(selection, i).on}
											class:is-current={tree && data[i].mark(selection, i).current}
											id={tree.then(|| row_id(root, data[i].key))}
											role={tree.then_some("treeitem")}
											aria-level={tree.then(|| (data[i].depth + 1).to_string())}
											aria-selected={tree.then(|| if data[i].mark(selection, i).selected { "true" } else { "false" })}
											aria-current={(tree && data[i].mark(selection, i).current).then_some("true")}
											class:da-srow-folder={data[i].folder_open().is_some()}
											style:padding-left={Length::Px(ROW_PAD + INDENT * f32::from(data[i].depth))}
											aria-expanded={data[i].folder_open().map(|open| if open { "true" } else { "false" })}
											title={data[i].data(format).tip.clone()}
											on:click={move |doc, _| {
												if let Some(st) = doc.component_state::<Self>(root)
													&& let SideBodyData::Standard { rows, .. } = &st.props.body
													&& let Some(r) = rows.get(i)
												{
													let act = match &r.data(st.props.format).click {
														SideRowClick::Jump(ea) => SideAct::Jump(*ea),
														SideRowClick::TypeDetail(name) => SideAct::RequestTypeDetail(name.clone()),
														SideRowClick::Folder(path) => SideAct::ToggleFolder(path.clone()),
														SideRowClick::Unloaded(folder) => SideAct::LoadMore(st.props.tab, folder.clone()),
													};
													doc.emit(root, act);
												}
											}}
											on:pointerdown={move |doc, ev| {
												if ev.button != PointerButton::Secondary {
													return;
												}
												ev.stop();
												ev.prevent();
												if let Some(st) = doc.component_state::<Self>(root)
													&& let SideBodyData::Standard { rows, .. } = &st.props.body
													&& let Some(r) = rows.get(i)
												{
													let act = match &r.data(st.props.format).context {
														SideRowContext::Function { link, name } => SideAct::FunctionMenu { row: ev.current, link: link.clone(), name: name.clone(), x: ev.x, y: ev.y },
														SideRowContext::Name { ea, name } => SideAct::NameMenu { ea: *ea, name: name.clone(), x: ev.x, y: ev.y },
														SideRowContext::String { ea, text } => SideAct::StringMenu { ea: *ea, text: text.clone(), x: ev.x, y: ev.y },
														SideRowContext::Type { name, c_decl } => SideAct::TypeMenu { name: name.clone(), c_decl: c_decl.clone(), x: ev.x, y: ev.y },
														SideRowContext::Symbol { ea, name } => SideAct::SymbolMenu { ea: *ea, name: name.clone(), x: ev.x, y: ev.y },
														SideRowContext::Segment { start, name } => SideAct::SegmentMenu { start: *start, name: name.clone(), x: ev.x, y: ev.y },
														SideRowContext::Bookmark { ea, note } => SideAct::BookmarkMenu { ea: *ea, note: note.clone(), x: ev.x, y: ev.y },
														SideRowContext::Problem { ea, kind, desc } => SideAct::ProblemMenu { ea: *ea, kind: kind.clone(), desc: desc.clone(), x: ev.x, y: ev.y },
														SideRowContext::Folder(path) => SideAct::FolderMenu { row: ev.current, path: path.clone(), x: ev.x, y: ev.y },
														SideRowContext::None => return,
													};
													doc.emit(root, act);
												}
											}}>
											match data[i].data(format).lead {
												SideLeadData::Dot { is_lib, is_thunk, is_noreturn } => {
													<span class="da-srow-ico" aria-hidden="true">
														<span class="da-srow-dot" class:is-lib={is_lib} class:is-thunk={is_thunk}
															class:is-noreturn={is_noreturn}/>
													</span>
												},
												SideLeadData::Icon { icon, cls } => {
													<span class={if cls.is_empty() { String::from("da-srow-ico") } else { format!("da-srow-ico {cls}") }}
														aria-hidden="true"><i:{icon}/></span>
												},
												SideLeadData::TypeGlyph { glyph, kind } => {
													<span class="da-srow-ico da-srow-kind"
														class:is-struct={kind == TypeKind::Struct}
														class:is-union={kind == TypeKind::Union}
														class:is-enum={kind == TypeKind::Enum}
														class:is-typedef={kind == TypeKind::Typedef}
														aria-hidden="true">{glyph}</span>
												},
												SideLeadData::Folder { open } => {
													<span class="da-srow-ico da-srow-fold" class:open={open} aria-hidden="true"><i:chev-r/></span>
													<span class="da-srow-ico" aria-hidden="true"><i:folder/></span>
												},
												SideLeadData::Loading => {
													<span class="da-srow-ico" aria-hidden="true"/>
												},
											}
											<span class={if data[i].data(format).is_str { "da-srow-lbl da-srow-str" } else { "da-srow-lbl" }}>{data[i].data(format).label.clone()}</span>
											if data[i].data(format).bm_edit.is_some() {
												<span class="da-srow-acts">
													<button class="da-row-del" title={stencil_i18n::tr!("disasm.edit_bookmark_note")} aria-label={stencil_i18n::tr!("disasm.edit_bookmark_note")}
														on:click={move |doc, ev| {
															ev.stop();
															if let Some(st) = doc.component_state::<Self>(root)
																&& let SideBodyData::Standard { rows, .. } = &st.props.body
																&& let Some((ea, note)) = rows.get(i).and_then(|r| r.data(st.props.format).bm_edit.as_ref())
															{
																doc.emit(root, SideAct::EditBookmark { ea: *ea, note: note.clone() });
															}
														}}><i:pen/></button>
													<button class="da-row-del" title={stencil_i18n::tr!("disasm.remove_bookmark")} aria-label={stencil_i18n::tr!("disasm.remove_bookmark")}
														on:click={move |doc, ev| {
															ev.stop();
															if let Some(st) = doc.component_state::<Self>(root)
																&& let SideBodyData::Standard { rows, .. } = &st.props.body
																&& let Some((ea, _)) = rows.get(i).and_then(|r| r.data(st.props.format).bm_edit.as_ref())
															{
																doc.emit(root, SideAct::ToggleBookmark(*ea));
															}
														}}><i:x/></button>
												</span>
											}
											<span class="da-srow-meta">{data[i].data(format).meta.clone()}</span>
										</div>
									</VirtualList>
								},
								SideBodyData::Libs { tils_total, tils, sigs_total, sigs } => <div class="da-side-list-inner">
									<div class="da-side-sec">
										<span class="da-side-sec-lbl">{"Type libraries"}</span>
										<span class="da-side-sec-cnt">{format_compact_count(*tils_total as u64)}</span>
									</div>
									<div class="da-side-til-row">
										<input ref={til_ref} class="da-side-filter" autocomplete="off" spellcheck="false"
											placeholder="Load type library (e.g. gnulnx_x64)…" aria-label="Load type library"
											on:keydown={|doc, ev| {
												let Some(key_ev) = ev.as_key() else {
													return;
												};
												match key_ev.key {
													Key::Enter => {
														ev.stop();
														ev.prevent();
														let name = doc.input_value(ev.current).trim().to_owned();
														if !name.is_empty() {
															doc.set_input_value(ev.current, "");
															doc.emit(ev.current, SideAct::LoadTypeLib(name));
														}
													},
													Key::Escape => {
														ev.stop();
														ev.prevent();
														doc.emit(ev.current, SideAct::FocusRoot);
													},
													_ => {
														if !key_ev.mods.primary && !key_ev.mods.alt && !key_ev.mods.secondary {
															ev.stop();
														}
													},
												}
											}}/>
										<button class="da-ic-btn" title="Load type library by name" aria-label="Load type library"
											on:click={move |doc, ev| {
												if let Some(til_in) = doc.component_state::<SidebarPane>(root).and_then(|s| s.til_input) {
													let name = doc.input_value(til_in).trim().to_owned();
													if name.is_empty() {
														doc.emit(ev.current, SideAct::FocusTilInput(til_in));
													} else {
														doc.set_input_value(til_in, "");
														doc.emit(ev.current, SideAct::LoadTypeLib(name));
													}
												}
											}}><i:plus/></button>
									</div>
									if tils.is_empty() {
										<div class="da-side-empty">{"No type libraries listed."}</div>
									} else {
										for (i, tl, tl_name) in tils.iter().enumerate().map(|(i, tl)| (i, tl, tl.name.clone())), key = tl.name.clone() {
											<div class="da-row da-srow" class:on={tl.loaded} title={tl.tip.clone()}
												on:pointerdown={move |doc, ev| {
													if ev.button == PointerButton::Secondary {
														ev.stop();
														ev.prevent();
														if let Some(st) = doc.component_state::<SidebarPane>(root)
															&& let SideBodyData::Libs { tils, .. } = &st.props.body
															&& let Some(t) = tils.get(i)
														{
															doc.emit(root, SideAct::TypeLibMenu {
																name: t.name.clone(),
																is_sig: false,
																loaded: t.loaded,
																x: ev.x,
																y: ev.y,
															});
														}
													}
												}}>
												<span class="da-srow-ico" class:is-loaded={tl.loaded} aria-hidden="true">
													<i:database/>
												</span>
												<span class="da-srow-lbl">{tl.name.clone()}</span>
												<span class="da-srow-acts">
													if !tl.loaded {
														<button class="da-srow-act" title="Load this type library"
															on:click={move |doc, ev| {
																ev.stop();
																doc.emit(ev.current, SideAct::LoadTypeLib(tl_name.clone()));
															}}>{stencil_i18n::tr!("disasm.load")}</button>
													}
												</span>
												<span class="da-srow-meta">{tl.meta_lbl.clone()}</span>
											</div>
										}
									}
									<div class="da-side-sec">
										<span class="da-side-sec-lbl">{"Signatures"}</span>
										<span class="da-side-sec-cnt">{format_compact_count(*sigs_total as u64)}</span>
									</div>
									if sigs.is_empty() {
										<div class="da-side-empty">{"No signatures listed."}</div>
									} else {
										for (i, sig, sig_name) in sigs.iter().enumerate().map(|(i, sig)| (i, sig, sig.name.clone())), key = sig.name.clone() {
											<div class="da-row da-srow" class:on={sig.applied} title={sig.tip.clone()}
												on:pointerdown={move |doc, ev| {
													if ev.button == PointerButton::Secondary {
														ev.stop();
														ev.prevent();
														if let Some(st) = doc.component_state::<SidebarPane>(root)
															&& let SideBodyData::Libs { sigs, .. } = &st.props.body
															&& let Some(s) = sigs.get(i)
														{
															doc.emit(root, SideAct::TypeLibMenu {
																name: s.name.clone(),
																is_sig: true,
																loaded: s.applied,
																x: ev.x,
																y: ev.y,
															});
														}
													}
												}}>
												<span class="da-srow-ico" class:is-loaded={sig.applied} aria-hidden="true">
													<i:shield/>
												</span>
												<span class="da-srow-lbl">{sig.name.clone()}</span>
												<span class="da-srow-acts">
													<button class="da-srow-act" title="Apply FLIRT signature"
														on:click={move |doc, ev| {
															ev.stop();
															doc.emit(ev.current, SideAct::ApplySig(sig_name.clone()));
														}}>{stencil_i18n::tr!("files_carly.files_phone_branches.apply")}</button>
												</span>
												<span class="da-srow-meta">{sig.meta_lbl.clone()}</span>
											</div>
										}
									}
								</div>,
							}
						</div>
						}
						if let SideBodyData::Standard { footer: Some(foot), .. } = &p.body {
							<div class="da-side-foot">
								<span>{format!("{} of {}", foot.shown, foot.total)}</span>
								if foot.show_rebase {
									<span class="da-side-foot-acts">
										<button class="btn sm quiet" title="Rebase loaded program by signed delta"
											on:click={SideAct::OpenRebase}>{"Rebase…"}</button>
									</span>
								}
							</div>
						}
						<div class="da-type-detail" class:hidden={p.type_detail.is_none()} hidden={p.type_detail.is_none()}>
							if let Some(ref td) = p.type_detail {
								<div class="da-td-head">
									<div class="da-td-title-wrap">
										<span class="da-chip da-type-kind">{td.kind_lbl}</span>
										<span class="da-td-title" title={td.name.clone()}>{td.name.clone()}</span>
										<span class="da-td-size">{td.size_meta.clone()}</span>
									</div>
									<div class="da-td-acts">
										<button class="btn sm quiet" title="Edit C declaration"
											on:click={SideAct::EditType {
												name: td.name.clone(),
												c_decl: td.c_decl.clone(),
											}}>{stencil_i18n::tr!("disasm.edit")}</button>
										<button class="da-ic-btn" title="Close type layout" aria-label="Close type layout"
											on:click={SideAct::CloseTypeDetail}><i:x/></button>
									</div>
								</div>
								<div class="da-td-members">
									for (i, m) in td.members.iter().enumerate(), key = i {
										<div class="da-td-member" title={m.tip.clone()}>
											<span class="da-td-off da-mono">{m.off_str.clone()}</span>
											<span class="da-td-ty da-mono">{m.ty.clone()}</span>
											<span class="da-td-name">{m.name.clone()}</span>
											<span class="da-td-msz">{m.sz_str.clone()}</span>
										</div>
									}
								</div>
								<div class="da-td-cdecl-wrap">
									if !td.c_decl.is_empty() {
										<pre class="da-type-cdecl da-mono">{td.c_decl.clone()}</pre>
									}
								</div>
							}
						</div>
					}
				</div>
			</aside>
		);
	}
}

/// Id of the tree row with `key` in the sidebar at `root`.
fn row_id(root: NodeId, key: u64) -> String {
	format!("da-row-{root:?}-{key:x}")
}

/// Mounts the docked navigator sidebar inside `parent` and stores handles in
/// `state`.
pub fn mount(ui: &mut Document, parent: NodeId, id: u64, state: &mut SidebarState) {
	let root = ui.mount_component::<SidebarPane>(parent, SidebarProps::default());

	ui.on_action::<SideAct>(root, move |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_action(app, id, &act));
		true
	});

	state.root = Some(root);
	state.rev = 1;
}

fn handle_action(app: &mut Tern, id: u64, act: &SideAct) {
	match act {
		SideAct::RailTab(tab) => super::set_side_tab(app, id, *tab),
		SideAct::FilterInput(q) => on_filter_changed(app, id, q.clone()),
		SideAct::FilterEscape(filter_node) => {
			let cur = app.ui.input_value(*filter_node).to_owned();
			if !cur.is_empty() {
				app.ui.set_input_value(*filter_node, "");
				on_filter_changed(app, id, String::new());
			} else if let Some(view) = app.stage.registered_mut::<DisasmView>(id) {
				view.sidebar.tree_row = None;
				app.ui.focus(view.root);
				app.render();
			}
		},
		SideAct::TreeKey(key) => tree_key(app, id, *key),
		SideAct::StepSelection(delta) => step_selection(app, id, *delta),
		SideAct::JumpSelected => jump_selected_match(app, id),
		SideAct::OpenTabMenu(btn) => {
			let rect = app.ui.rect(*btn).raw();
			super::menus::open_sidebar_tabs_menu(app, id, rect.x, rect.y + rect.h);
		},
		SideAct::AddLocalType => {
			super::open_modal(app, id, ActiveModal::SetType {
				target:        String::new(),
				is_local_type: true,
				value:         String::from("struct NewStruct {\n\tuint64_t field0;\n};"),
			});
		},
		SideAct::AddBookmark => {
			let cur_ea = app
				.stage
				.registered::<DisasmView>(id)
				.map_or(0, |v| v.cursor_ea);
			let cur_note = app
				.session
				.pane(id)
				.and_then(Pane::disasm)
				.and_then(|b| b.bookmarks.iter().find(|bm| bm.ea == cur_ea))
				.map(|bm| bm.note.clone())
				.or_else(|| {
					app.stage
						.registered::<DisasmView>(id)
						.and_then(|v| v.symbol_at(cur_ea))
				})
				.unwrap_or_default();
			super::open_modal(app, id, ActiveModal::BookmarkNote { ea: cur_ea, note: cur_note });
		},
		SideAct::RefreshLibs => {
			super::submit_op(app, id, DisasmOp::ListTypeLibs, PendingKind::TypeLibs);
			super::submit_op(app, id, DisasmOp::ListSignatures, PendingKind::Signatures);
		},
		SideAct::CycleSort => cycle_sort(app, id),
		SideAct::CycleSidebar => super::cycle_sidebar(app, id),
		SideAct::Jump(ea) => super::jump_to(app, id, *ea),
		SideAct::FunctionMenu { row, link, name, x, y } => {
			super::menus::function_row(app, id, *row, *x, *y, link.clone(), name.clone());
		},
		SideAct::NameMenu { ea, name, x, y } => {
			super::menus::name_row(app, id, *x, *y, *ea, name.clone());
		},
		SideAct::StringMenu { ea, text, x, y } => {
			super::menus::string_row(app, id, *x, *y, *ea, text.clone());
		},
		SideAct::RequestTypeDetail(name) => super::request_type_detail(app, id, name.clone()),
		SideAct::TypeMenu { name, c_decl, x, y } => {
			super::menus::type_row(app, id, *x, *y, name.clone(), c_decl.clone());
		},
		SideAct::SymbolMenu { ea, name, x, y } => {
			super::menus::symbol_row(app, id, *x, *y, *ea, name.clone());
		},
		SideAct::SegmentMenu { start, name, x, y } => {
			super::menus::segment_row(app, id, *x, *y, *start, name.clone());
		},
		SideAct::BookmarkMenu { ea, note, x, y } => {
			super::menus::bookmark_row(app, id, *x, *y, *ea, note.clone());
		},
		SideAct::EditBookmark { ea, note } => {
			super::open_modal(app, id, ActiveModal::BookmarkNote { ea: *ea, note: note.clone() });
		},
		SideAct::ToggleBookmark(ea) => super::toggle_bookmark(app, id, *ea),
		SideAct::ProblemMenu { ea, kind, desc, x, y } => {
			super::menus::problem_row(app, id, *x, *y, *ea, kind.clone(), desc.clone());
		},
		SideAct::LoadTypeLib(name) => {
			super::submit_op(
				app,
				id,
				DisasmOp::LoadTypeLib { name: name.clone() },
				PendingKind::Mutation,
			);
			super::submit_op(app, id, DisasmOp::ListTypeLibs, PendingKind::TypeLibs);
		},
		SideAct::FocusTilInput(node) => app.ui.focus(*node),
		SideAct::TypeLibMenu { name, is_sig, loaded, x, y } => {
			super::menus::typelib_row(app, id, *x, *y, name.clone(), *is_sig, *loaded);
		},
		SideAct::ApplySig(name) => {
			super::submit_op(
				app,
				id,
				DisasmOp::ApplySignature { name: name.clone() },
				PendingKind::Mutation,
			);
			super::submit_op(app, id, DisasmOp::ListSignatures, PendingKind::Signatures);
		},
		SideAct::EditType { name, c_decl } => {
			super::open_modal(app, id, ActiveModal::SetType {
				target:        name.clone(),
				is_local_type: true,
				value:         c_decl.clone(),
			});
		},
		SideAct::CloseTypeDetail => {
			if let Some(view) = app.stage.registered_mut::<DisasmView>(id) {
				view.sidebar.selected_type = None;
				view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
			}
			app.render();
		},
		SideAct::LoadMore(tab, folder) => pages::more(app, id, *tab, folder.clone()),
		SideAct::ToggleNamedOnly => {
			if let Some(view) = app.stage.registered_mut::<DisasmView>(id) {
				view.sidebar.named_only = !view.sidebar.named_only;
				view.sidebar.query_changed();
			}
			pages::refresh_folders(app, id);
			pages::restart(app, id, SideTab::Functions);
			app.render();
		},
		SideAct::NewFolder(button) => super::menus::new_folder(app, id, *button, "/", Vec::new()),
		SideAct::ToggleFolder(path) => pages::toggle_folder(app, id, path),
		SideAct::FolderMenu { row, path, x, y } => {
			super::menus::folder_row(app, id, *row, *x, *y, path);
		},
		SideAct::OpenRebase => {
			super::open_modal(app, id, ActiveModal::RebaseProgram { delta_hex: String::from("0x0") });
		},
		SideAct::FocusRoot => {
			if let Some(v) = app.stage.registered::<DisasmView>(id) {
				app.ui.focus(v.root);
			}
		},
	}
}

/// Focuses the sidebar filter input if mounted.
pub fn focus_filter(ui: &mut Document, view: &DisasmView) -> bool {
	let Some(input) = view
		.sidebar
		.root
		.and_then(|root| ui.component_state::<SidebarPane>(root))
		.map(|pane| pane.filter_input)
	else {
		return false;
	};
	ui.focus(input);
	true
}

/// Synchronizes the sidebar DOM against `view.sidebar` and `block`.
pub fn sync(ui: &mut Document, view: &mut DisasmView, block: &DisasmBlock) {
	let Some(root) = view.sidebar.root else {
		return;
	};

	if block.side_tab == SideTab::Names
		&& view.phase != BackendPhase::Ready
		&& view.names.items.is_empty()
		&& let Some(snap) = &view.static_snap
	{
		let filter = (!view.sidebar.filter.trim().is_empty()).then_some(view.sidebar.filter.trim());
		let page = static_list_names(snap, 0, pages::PAGE as u32, filter, view.sidebar.sort);
		view.names = PagedList {
			total:  page.total,
			offset: 0,
			items:  page.items.into_iter().map(Rc::new).collect(),
		};
	}

	let revision = (
		view.sidebar.rev,
		block.side_tab,
		block.demangle,
		view.phase == BackendPhase::Ready,
		view.meta.bitness,
	);
	let counts = SideTab::ALL.map(|tab| tab_count(view, block, tab));
	ui.memo::<SidebarPane, _>(
		root,
		(revision, counts, block.side_collapsed, block.side_hidden),
		|ui, root| {
			let props = sidebar_props(view, block, revision, counts);
			ui.patch_component::<SidebarPane>(root, props);
		},
	);
	let selection = SideSelection {
		cursor:   view.cursor_ea,
		function: view.current_func_ea,
		filtered: (!view.sidebar.filter.trim().is_empty()).then_some(view.sidebar.selected_idx),
		row:      view
			.sidebar
			.tree_row
			.filter(|_| shows_tree(view, block.side_tab)),
	};
	ui.memo::<SideSelection, _>(root, selection, |ui, root| {
		let list = ui.update_component::<SidebarPane, _>(root, |_, pane| {
			let was = std::mem::replace(&mut pane.selection, selection);
			let at = if was.row == selection.row {
				selection
					.filtered
					.filter(|_| was.filtered != selection.filtered)
			} else {
				selection.row.and_then(|key| {
					let SideBodyData::Standard { rows, .. } = &pane.props.body else {
						return None;
					};
					rows.iter().position(|row| row.key == key)
				})
			};
			pane.list.zip(at)
		});
		if let Some((list, at)) = list.flatten() {
			ui.reveal_item(list, at, ScrollBlock::Nearest);
		}
	});
}

fn sidebar_props(
	view: &DisasmView,
	block: &DisasmBlock,
	revision: (u64, SideTab, bool, bool, u32),
	counts: [u64; SideTab::ALL.len()],
) -> SidebarProps {
	let tab = block.side_tab;
	let rail = SideTab::ALL
		.into_iter()
		.zip(counts)
		.map(|(t, count)| (t, tab_title(t), count))
		.collect();
	let count = tab_count(view, block, tab);
	let picker_tip = format!("Switch navigator section ({} · {count})", tab_title(tab));
	let sort_tip = format!("Sort: {}", sort_tooltip_label(view.sidebar.sort));

	let (body, type_detail) = if block.side_collapsed || block.side_hidden {
		(SideBodyData::default(), None)
	} else {
		let body = match tab {
			SideTab::Functions => build_functions(view),
			SideTab::Names => build_names(view),
			SideTab::Strings => build_strings(view),
			SideTab::Types => build_types(view),
			SideTab::Imports => build_imports(view),
			SideTab::Exports => build_exports(view),
			SideTab::Segments => build_segments(view),
			SideTab::Bookmarks => build_bookmarks(view, block),
			SideTab::Problems => build_problems(view),
			SideTab::Libs => build_libs(view),
		};
		let type_detail = if tab == SideTab::Types {
			view.sidebar.selected_type.as_ref().map(build_type_detail)
		} else {
			None
		};
		(body, type_detail)
	};

	SidebarProps {
		revision,
		tab,
		collapsed: block.side_collapsed,
		hidden: block.side_hidden,
		rail,
		picker_tip,
		tab_title: tab_title(tab),
		tab_count_str: format_compact_count(count),
		sort_tip,
		query: view
			.sidebar
			.rows_query(tab, view.phase == BackendPhase::Ready),
		named_only: view.sidebar.named_only,
		can_folder: view.phase == BackendPhase::Ready && view.meta.capabilities.function_folders,
		tree: shows_tree(view, tab),
		format: RowFormat { demangle: block.demangle, bitness: view.meta.bitness },
		body,
		type_detail,
	}
}

/// Whether the rows of `tab` are folders and what they hold.
fn shows_tree(view: &DisasmView, tab: SideTab) -> bool {
	tab == SideTab::Functions && view.phase == BackendPhase::Ready && view.sidebar.shows_folders()
}

const fn tab_icon(tab: SideTab) -> Icon {
	match tab {
		SideTab::Functions => Icon::Code,
		SideTab::Names => Icon::Tag,
		SideTab::Strings => Icon::TextQuote,
		SideTab::Types => Icon::Box,
		SideTab::Imports => Icon::LogIn,
		SideTab::Exports => Icon::LogOut,
		SideTab::Segments => Icon::Layers,
		SideTab::Bookmarks => Icon::Star,
		SideTab::Problems => Icon::Warn,
		SideTab::Libs => Icon::Database,
	}
}

const fn name_kind_icon(kind: &str) -> Icon {
	if kind.eq_ignore_ascii_case("func") || kind.eq_ignore_ascii_case("function") {
		Icon::Code
	} else if kind.eq_ignore_ascii_case("data") {
		Icon::Binary
	} else if kind.eq_ignore_ascii_case("import") || kind.eq_ignore_ascii_case("imp") {
		Icon::LogIn
	} else if kind.eq_ignore_ascii_case("export") || kind.eq_ignore_ascii_case("exp") {
		Icon::LogOut
	} else if kind.eq_ignore_ascii_case("label") || kind.eq_ignore_ascii_case("lbl") {
		Icon::Hash
	} else {
		Icon::Tag
	}
}

/// The rows of a table that has `total`, the last one standing for those not
/// loaded; `empty` shows when it has none.
fn table(mut rows: Vec<SideRow>, total: u64, empty: &'static str) -> SideBodyData {
	let shown = rows.len();
	if shown == 0 {
		return SideBodyData::Standard {
			empty:  Some(empty.into()),
			rows:   Rc::new(rows),
			footer: None,
		};
	}
	if (shown as u64) < total {
		rows.push(unloaded_row(None, 0));
	}
	SideBodyData::Standard {
		empty:  None,
		rows:   Rc::new(rows),
		footer: Some(SideFooterData { shown, total: total.max(shown as u64), show_rebase: false }),
	}
}

fn build_functions(view: &DisasmView) -> SideBodyData {
	let side = &view.sidebar;
	let mut out = Vec::new();
	let (mut shown, mut total) = (0, 0);
	if view.phase == BackendPhase::Ready {
		if side.shows_folders() {
			push_folders(side, &mut 0, "/", 0, &mut out);
			total = side.folders.iter().map(|f| f.functions).sum();
			shown = side.open_folders.values().map(|l| l.items.len()).sum();
		}
		out.extend(side.functions.iter().map(|f| function_row(f, None, 0)));
		if (side.functions.len() as u64) < side.functions_total {
			out.push(unloaded_row(None, 0));
		}
		shown += side.functions.len();
		total += side.functions_total;
	} else {
		let q = side.filter.trim().to_ascii_lowercase();
		let mut rows: Vec<&Rc<FunctionInfo>> = side
			.functions
			.iter()
			.filter(|f| !side.named_only || f.is_named())
			.filter(|f| {
				q.is_empty()
					|| f.name.to_ascii_lowercase().contains(&q)
					|| f
						.demangled
						.as_deref()
						.is_some_and(|d| d.to_ascii_lowercase().contains(&q))
					|| format!("0x{:x}", f.ea).contains(&q)
			})
			.collect();
		sort_functions(&mut rows, side.sort);
		shown = rows.len();
		total = shown as u64;
		out.extend(rows.into_iter().map(|f| function_row(f, None, 0)));
	}
	if out.is_empty() {
		return SideBodyData::Standard {
			empty:  Some("No matching functions.".into()),
			rows:   Rc::new(out),
			footer: None,
		};
	}
	SideBodyData::Standard {
		empty:  None,
		rows:   Rc::new(out),
		footer: Some(SideFooterData { shown, total, show_rebase: false }),
	}
}

/// Adds the folders directly inside `parent`, from `at` on, each with what it
/// holds when open: its folders, then its functions.
fn push_folders(
	side: &SidebarState,
	at: &mut usize,
	parent: &str,
	depth: u16,
	out: &mut Vec<SideRow>,
) {
	while let Some(folder) = side.folders.get(*at)
		&& FunctionFolder::parent(&folder.path) == parent
	{
		*at += 1;
		let open = side.open_folders.get(&folder.path);
		let key = stencil_hash::hash(("folder", &folder.path));
		let data = SideRowData {
			tip:     folder.path.trim_start_matches('/').to_owned(),
			lead:    SideLeadData::Folder { open: open.is_some() },
			label:   folder.name().to_owned(),
			is_str:  false,
			meta:    folder.functions.to_string(),
			bm_edit: None,
			click:   SideRowClick::Folder(folder.path.clone()),
			context: SideRowContext::Folder(folder.path.clone()),
		};
		out.push(SideRow { depth, ..SideRow::new(key, SideTarget::None, SideItem::Formatted(data)) });
		if let Some(list) = open {
			push_folders(side, at, &folder.path, depth + 1, out);
			out.extend(
				list
					.items
					.iter()
					.map(|f| function_row(f, Some(&folder.path), depth + 1)),
			);
			if (list.items.len() as u64) < list.total
				|| (list.items.is_empty() && side.is_loading(SideTab::Functions, Some(&folder.path)))
			{
				out.push(unloaded_row(Some(&folder.path), depth + 1));
			}
		} else {
			while side.folders.get(*at).is_some_and(|inner| {
				inner
					.path
					.strip_prefix(&folder.path)
					.is_some_and(|rest| rest.starts_with('/'))
			}) {
				*at += 1;
			}
		}
	}
}

/// The row standing for the rest of the table, or of `folder`.
fn unloaded_row(folder: Option<&str>, depth: u16) -> SideRow {
	let key = stencil_hash::hash(("unloaded", folder));
	let data = SideRowData {
		tip:     String::new(),
		lead:    SideLeadData::Loading,
		label:   stencil_i18n::tr!("disasm.loading").to_string(),
		is_str:  false,
		meta:    String::new(),
		bm_edit: None,
		click:   SideRowClick::Unloaded(folder.map(str::to_owned)),
		context: SideRowContext::None,
	};
	SideRow { depth, ..SideRow::new(key, SideTarget::None, SideItem::Formatted(data)) }
}

/// The row of a function in the list of `folder` (`None`: the table's own). A
/// function in several folders has one in each.
fn function_row(f: &Rc<FunctionInfo>, folder: Option<&str>, depth: u16) -> SideRow {
	let key = folder.map_or(f.ea, |folder| stencil_hash::hash((folder, f.ea)));
	let item = SideItem::Function(Rc::clone(f));
	SideRow { depth, ..SideRow::new(key, SideTarget::Function(f.ea), item) }
}

fn function_data(f: &FunctionInfo, format: RowFormat) -> SideRowData {
	let display = if format.demangle {
		f.demangled.as_deref().unwrap_or(&f.name)
	} else {
		f.name.as_str()
	};
	let size_str = format_bytes(f.size);
	let mut tip = format!("{display} · {} · {size_str}", fmt_ea(format.bitness, f.ea));
	if f.xrefs > 0 {
		let _ = write!(tip, " · {} xrefs", f.xrefs);
	}
	if !f.flags.is_empty() {
		let _ = write!(tip, " · {}", f.flags.join(", "));
	}
	if let Some(folder) = &f.folder {
		let _ = write!(tip, " · {}", folder.trim_start_matches('/'));
	}
	let flagged = |flag: &str| f.flags.iter().any(|fl| fl == flag);
	let folder = f.folder.clone().unwrap_or_else(|| String::from("/"));
	SideRowData {
		tip,
		lead: SideLeadData::Dot {
			is_lib:      flagged("lib"),
			is_thunk:    flagged("thunk"),
			is_noreturn: flagged("noreturn"),
		},
		label: display.to_owned(),
		is_str: false,
		meta: size_str,
		bm_edit: None,
		click: SideRowClick::Jump(f.ea),
		context: SideRowContext::Function {
			link: FunctionLink { ea: f.ea, folder },
			name: f.name.clone(),
		},
	}
}

/// The names loaded, which the filter was applied to where they came from: the
/// worker or the static snapshot.
fn build_names(view: &DisasmView) -> SideBodyData {
	let rows = view
		.names
		.items
		.iter()
		.map(|n| {
			let key = stencil_hash::hash((n.ea, &n.name));
			SideRow::new(key, SideTarget::Address(n.ea), SideItem::Name(Rc::clone(n)))
		})
		.collect();
	table(rows, view.names.total, "No matching names.")
}

fn name_data(n: &NameInfo, format: RowFormat) -> SideRowData {
	let display = if format.demangle {
		n.demangled
			.as_deref()
			.filter(|d| !d.is_empty())
			.unwrap_or(&n.name)
	} else {
		n.name.as_str()
	};
	let ea_str = fmt_ea(format.bitness, n.ea);
	let mut tip = if display != n.name {
		format!("{display} ({}) · {ea_str}", n.name)
	} else {
		format!("{display} · {ea_str}")
	};
	if !n.seg.is_empty() {
		let _ = write!(tip, " · {}", n.seg);
	}
	if !n.kind.is_empty() {
		let _ = write!(tip, " · {}", n.kind);
	}
	SideRowData {
		tip,
		lead: SideLeadData::Icon { icon: name_kind_icon(&n.kind), cls: "" },
		label: display.to_owned(),
		is_str: false,
		meta: ea_str,
		bm_edit: None,
		click: SideRowClick::Jump(n.ea),
		context: SideRowContext::Name { ea: n.ea, name: n.name.clone() },
	}
}

fn build_strings(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let client_filter = !q.is_empty() && view.phase != BackendPhase::Ready;

	let mut rows: Vec<&Rc<StringInfo>> = view
		.sidebar
		.strings
		.iter()
		.filter(|s| {
			if !client_filter {
				return true;
			}
			s.text.to_ascii_lowercase().contains(&q) || format!("0x{:x}", s.ea).contains(&q)
		})
		.collect();

	if view.phase != BackendPhase::Ready {
		sort_strings(&mut rows, view.sidebar.sort);
	}

	let total = if client_filter {
		0
	} else {
		view.sidebar.strings_total
	};
	let rows = rows
		.into_iter()
		.map(|s| SideRow::new(s.ea, SideTarget::Address(s.ea), SideItem::Text(Rc::clone(s))))
		.collect();
	table(rows, total, "No matching strings.")
}

fn string_data(s: &StringInfo, format: RowFormat) -> SideRowData {
	let ea_str = fmt_ea(format.bitness, s.ea);
	let enc = if s.encoding.is_empty() {
		"ascii"
	} else {
		s.encoding.as_str()
	};
	let mut tip = format!("{} · {ea_str} · {enc}", s.text);
	if s.len > 0 {
		let _ = write!(tip, " · {}", format_bytes(u64::from(s.len)));
	}
	if s.xrefs > 0 {
		let _ = write!(tip, " · {} xrefs", s.xrefs);
	}
	SideRowData {
		tip,
		lead: SideLeadData::Icon { icon: Icon::TextQuote, cls: "" },
		label: escape_string_preview(&s.text, 96),
		is_str: true,
		meta: if s.len > 0 {
			format_bytes(u64::from(s.len))
		} else {
			ea_str
		},
		bm_edit: None,
		click: SideRowClick::Jump(s.ea),
		context: SideRowContext::String { ea: s.ea, text: s.text.clone() },
	}
}

fn build_types(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let client_filter = !q.is_empty() && view.phase != BackendPhase::Ready;

	let mut rows: Vec<&Rc<TypeSummary>> = view
		.sidebar
		.types
		.iter()
		.filter(|t| !client_filter || t.name.to_ascii_lowercase().contains(&q))
		.collect();

	match view.sidebar.sort {
		ListSort::Name => rows.sort_by(|a, b| a.name.cmp(&b.name)),
		ListSort::SizeDesc => rows.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name))),
		ListSort::Address | ListSort::XrefsDesc => {},
	}

	let total = if client_filter {
		0
	} else {
		view.sidebar.types_total
	};
	let selected = view.sidebar.selected_type.as_ref();
	let rows = rows
		.into_iter()
		.map(|t| {
			let c_decl = selected
				.filter(|d| d.name == t.name)
				.map(|d| d.c_decl.clone());
			let target = SideTarget::Type(c_decl.is_some());
			SideRow::new(stencil_hash::hash(&t.name), target, SideItem::Type(Rc::clone(t), c_decl))
		})
		.collect();
	table(rows, total, "No local types loaded.")
}

fn type_data(t: &TypeSummary, c_decl: Option<String>) -> SideRowData {
	let size_str = format_bytes(t.size);
	let mut tip = format!("{} {} · {size_str}", type_kind_label(t.kind), t.name);
	if t.member_count > 0 {
		let _ = write!(tip, " · {} fields", t.member_count);
	}
	if t.align > 0 {
		let _ = write!(tip, " · align {}", t.align);
	}
	SideRowData {
		tip,
		lead: SideLeadData::TypeGlyph { glyph: type_kind_glyph(t.kind), kind: t.kind },
		label: t.name.clone(),
		is_str: false,
		meta: size_str,
		bm_edit: None,
		click: SideRowClick::TypeDetail(t.name.clone()),
		context: SideRowContext::Type { name: t.name.clone(), c_decl },
	}
}

fn build_type_detail(detail: &TypeDetail) -> TypeDetailData {
	let is_enum = detail.kind == TypeKind::Enum;
	let members = detail
		.members
		.iter()
		.map(|m| TypeMemberRow {
			off_str: if is_enum {
				format!("= 0x{:x}", m.offset)
			} else {
				format!("+0x{:02x}", m.offset)
			},
			ty:      m.ty.clone(),
			name:    m.name.clone(),
			sz_str:  if m.size > 0 {
				format_bytes(m.size)
			} else {
				String::new()
			},
			tip:     m
				.comment
				.clone()
				.unwrap_or_else(|| format!("{} {}", m.ty, m.name)),
		})
		.collect();
	TypeDetailData {
		kind_lbl: type_kind_label(detail.kind),
		name: detail.name.clone(),
		size_meta: format!("{} (align {})", format_bytes(detail.size), detail.align.max(1)),
		c_decl: detail.c_decl.clone(),
		members,
	}
}

fn build_imports(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let client_filter = !q.is_empty() && view.phase != BackendPhase::Ready;

	let mut rows: Vec<&Rc<ImportInfo>> = view
		.sidebar
		.imports
		.iter()
		.filter(|imp| {
			if !client_filter {
				return true;
			}
			imp.name.to_ascii_lowercase().contains(&q)
				|| imp.module.to_ascii_lowercase().contains(&q)
				|| format!("0x{:x}", imp.ea).contains(&q)
		})
		.collect();

	match view.sidebar.sort {
		ListSort::Address => rows.sort_by_key(|i| i.ea),
		ListSort::Name => rows.sort_by(|a, b| a.module.cmp(&b.module).then(a.name.cmp(&b.name))),
		ListSort::XrefsDesc | ListSort::SizeDesc => {
			rows.sort_by(|a, b| b.xrefs.cmp(&a.xrefs).then(a.ea.cmp(&b.ea)));
		},
	}

	let total = if client_filter {
		0
	} else {
		view.sidebar.imports_total
	};
	let rows = rows
		.into_iter()
		.map(|imp| {
			let key = stencil_hash::hash((imp.ea, &imp.module, &imp.name));
			SideRow::new(key, SideTarget::Address(imp.ea), SideItem::Import(Rc::clone(imp)))
		})
		.collect();
	table(rows, total, "No matching imports.")
}

fn import_data(imp: &ImportInfo, format: RowFormat) -> SideRowData {
	let ea_str = fmt_ea(format.bitness, imp.ea);
	let mut tip = if imp.module.is_empty() {
		format!("{} · {ea_str}", imp.name)
	} else {
		format!("{}!{} · {ea_str}", imp.module, imp.name)
	};
	if imp.xrefs > 0 {
		let _ = write!(tip, " · {} xrefs", imp.xrefs);
	}
	SideRowData {
		tip,
		lead: SideLeadData::Icon { icon: Icon::LogIn, cls: "" },
		label: imp.name.clone(),
		is_str: false,
		meta: if imp.module.is_empty() {
			ea_str
		} else {
			imp.module.clone()
		},
		bm_edit: None,
		click: SideRowClick::Jump(imp.ea),
		context: SideRowContext::Symbol { ea: imp.ea, name: imp.name.clone() },
	}
}

fn build_exports(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let client_filter = !q.is_empty() && view.phase != BackendPhase::Ready;

	let mut rows: Vec<&Rc<ExportInfo>> = view
		.sidebar
		.exports
		.iter()
		.filter(|exp| {
			if !client_filter {
				return true;
			}
			exp.name.to_ascii_lowercase().contains(&q)
				|| exp
					.forwarder
					.as_deref()
					.is_some_and(|f| f.to_ascii_lowercase().contains(&q))
				|| format!("0x{:x}", exp.ea).contains(&q)
		})
		.collect();

	match view.sidebar.sort {
		ListSort::Address | ListSort::SizeDesc | ListSort::XrefsDesc => {
			rows.sort_by_key(|e| e.ea);
		},
		ListSort::Name => rows.sort_by(|a, b| a.name.cmp(&b.name)),
	}

	let total = if client_filter {
		0
	} else {
		view.sidebar.exports_total
	};
	let rows = rows
		.into_iter()
		.map(|exp| {
			let key = stencil_hash::hash((exp.ea, &exp.name, exp.ordinal));
			SideRow::new(key, SideTarget::Address(exp.ea), SideItem::Export(Rc::clone(exp)))
		})
		.collect();
	table(rows, total, "No matching exports.")
}

fn export_data(exp: &ExportInfo, format: RowFormat) -> SideRowData {
	let ea_str = fmt_ea(format.bitness, exp.ea);
	let mut tip = format!("{} · {ea_str}", exp.name);
	if let Some(ord) = exp.ordinal {
		let _ = write!(tip, " · #{ord}");
	}
	if let Some(fwd) = &exp.forwarder {
		let _ = write!(tip, " → {fwd}");
	}
	SideRowData {
		tip,
		lead: SideLeadData::Icon { icon: Icon::LogOut, cls: "" },
		label: exp.name.clone(),
		is_str: false,
		meta: ea_str,
		bm_edit: None,
		click: SideRowClick::Jump(exp.ea),
		context: SideRowContext::Symbol { ea: exp.ea, name: exp.name.clone() },
	}
}

fn build_segments(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let mut rows: Vec<&SegmentInfo> = view
		.sidebar
		.segments
		.iter()
		.filter(|s| {
			q.is_empty()
				|| s.name.to_ascii_lowercase().contains(&q)
				|| s.class.to_ascii_lowercase().contains(&q)
				|| s.perm.to_ascii_lowercase().contains(&q)
				|| format!("0x{:x}", s.start_ea).contains(&q)
		})
		.collect();

	match view.sidebar.sort {
		ListSort::Address | ListSort::XrefsDesc => rows.sort_by_key(|s| s.start_ea),
		ListSort::Name => rows.sort_by(|a, b| a.name.cmp(&b.name)),
		ListSort::SizeDesc => {
			rows.sort_by(|a, b| {
				b.end_ea
					.saturating_sub(b.start_ea)
					.cmp(&a.end_ea.saturating_sub(a.start_ea))
			});
		},
	}

	let total = rows.len() as u64;
	let shown = rows.len();
	let empty = (shown == 0).then_some("No matching segments.".into());
	let out: Vec<SideRow> = rows
		.into_iter()
		.map(|seg| {
			let range = format!("{}..{}", view.fmt_ea(seg.start_ea), view.fmt_ea(seg.end_ea));
			let perm = if seg.perm.is_empty() {
				"---"
			} else {
				seg.perm.as_str()
			};
			let seg_size = seg.end_ea.saturating_sub(seg.start_ea);
			let size_str = format_bytes(seg_size);
			let meta_str = format!("{perm} · {size_str}");
			let is_exec = perm.contains('x');
			let is_write = !is_exec && perm.contains('w');
			let mut tip = format!("{} ({range}) · {perm} · {size_str}", seg.name);
			if !seg.class.is_empty() {
				let _ = write!(tip, " · {}", seg.class);
			}
			let cls = if is_exec {
				"is-exec"
			} else if is_write {
				"is-write"
			} else {
				""
			};
			let data = SideRowData {
				tip,
				lead: SideLeadData::Icon { icon: Icon::Layers, cls },
				label: seg.name.clone(),
				is_str: false,
				meta: meta_str,
				bm_edit: None,
				click: SideRowClick::Jump(seg.start_ea),
				context: SideRowContext::Segment { start: seg.start_ea, name: seg.name.clone() },
			};
			let key = stencil_hash::hash((seg.start_ea, &seg.name));
			let target = SideTarget::Segment(seg.start_ea, seg.end_ea);
			SideRow::new(key, target, SideItem::Formatted(data))
		})
		.collect();

	SideBodyData::Standard {
		empty,
		rows: Rc::new(out),
		footer: Some(SideFooterData { shown, total, show_rebase: true }),
	}
}

fn build_bookmarks(view: &DisasmView, block: &DisasmBlock) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let rows: Vec<_> = block
		.bookmarks
		.iter()
		.filter(|b| {
			q.is_empty()
				|| b.note.to_ascii_lowercase().contains(&q)
				|| format!("0x{:x}", b.ea).contains(&q)
		})
		.collect();

	let total = rows.len() as u64;
	let shown = rows.len();
	if shown == 0 {
		return SideBodyData::Standard {
			empty:  Some(
				format!(
					"No bookmarks yet. Press M or {} to bookmark the current address.",
					crate::view::keymap::chord_label("alt+m")
				)
				.into(),
			),
			rows:   Rc::new(Vec::new()),
			footer: None,
		};
	}

	let out: Vec<SideRow> = rows
		.into_iter()
		.map(|bm| {
			let ea = bm.ea;
			let ea_str = view.fmt_ea(ea);
			let label = if !bm.note.is_empty() {
				bm.note.clone()
			} else {
				view.symbol_at(ea).unwrap_or_else(|| ea_str.clone())
			};
			let tip = format!("{label} · {ea_str}");
			let data = SideRowData {
				tip,
				lead: SideLeadData::Icon { icon: Icon::Star, cls: "" },
				label,
				is_str: false,
				meta: ea_str,
				bm_edit: Some((ea, bm.note.clone())),
				click: SideRowClick::Jump(ea),
				context: SideRowContext::Bookmark { ea, note: bm.note.clone() },
			};
			SideRow::new(ea, SideTarget::Address(ea), SideItem::Formatted(data))
		})
		.collect();

	SideBodyData::Standard {
		empty:  None,
		rows:   Rc::new(out),
		footer: Some(SideFooterData { shown, total, show_rebase: false }),
	}
}

fn build_problems(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let client_filter = !q.is_empty();

	let rows: Vec<&Rc<ProblemInfo>> = view
		.problems
		.items
		.iter()
		.filter(|p| {
			if !client_filter {
				return true;
			}
			p.kind.to_ascii_lowercase().contains(&q)
				|| p.description.to_ascii_lowercase().contains(&q)
				|| p.seg.to_ascii_lowercase().contains(&q)
				|| format!("0x{:x}", p.ea).contains(&q)
		})
		.collect();

	let total = if client_filter {
		0
	} else {
		view.problems.total
	};
	let rows = rows
		.into_iter()
		.map(|p| {
			let key = stencil_hash::hash((p.ea, &p.kind, &p.description));
			SideRow::new(key, SideTarget::Address(p.ea), SideItem::Problem(Rc::clone(p)))
		})
		.collect();
	table(rows, total, "No analysis problems reported.")
}

fn problem_data(p: &ProblemInfo, format: RowFormat) -> SideRowData {
	let kind_lbl = if p.kind.is_empty() {
		"problem"
	} else {
		p.kind.as_str()
	};
	let desc = if p.description.is_empty() {
		kind_lbl
	} else {
		p.description.as_str()
	};
	let mut tip = format!("[{kind_lbl}] {desc} · {}", fmt_ea(format.bitness, p.ea));
	if !p.seg.is_empty() {
		let _ = write!(tip, " · {}", p.seg);
	}
	SideRowData {
		tip,
		lead: SideLeadData::Icon { icon: Icon::Warn, cls: "is-warn" },
		label: desc.to_owned(),
		is_str: false,
		meta: kind_lbl.to_owned(),
		bm_edit: None,
		click: SideRowClick::Jump(p.ea),
		context: SideRowContext::Problem { ea: p.ea, kind: p.kind.clone(), desc: desc.to_owned() },
	}
}

fn build_libs(view: &DisasmView) -> SideBodyData {
	let q = view.sidebar.filter.trim().to_ascii_lowercase();
	let tils: Vec<TilRowData> = view
		.type_libs
		.iter()
		.filter(|tl| {
			q.is_empty()
				|| tl.name.to_ascii_lowercase().contains(&q)
				|| tl.description.to_ascii_lowercase().contains(&q)
		})
		.map(|tl| {
			let count_lbl = format_compact_count(tl.types_count);
			let meta_lbl = if tl.loaded {
				format!("✓ {count_lbl}")
			} else {
				count_lbl
			};
			let mut tip = if tl.description.is_empty() {
				tl.name.clone()
			} else {
				format!("{} — {}", tl.name, tl.description)
			};
			let _ = write!(tip, " · {} types", tl.types_count);
			if tl.loaded {
				tip.push_str(" · loaded");
			}
			TilRowData { name: tl.name.clone(), loaded: tl.loaded, tip, meta_lbl }
		})
		.collect();

	let sigs: Vec<SigRowData> = view
		.signatures
		.iter()
		.filter(|sig| {
			q.is_empty()
				|| sig.name.to_ascii_lowercase().contains(&q)
				|| sig.library.to_ascii_lowercase().contains(&q)
				|| sig.state.to_ascii_lowercase().contains(&q)
		})
		.map(|sig| {
			let applied = sig.state.eq_ignore_ascii_case("applied");
			let state_lbl = if sig.state.is_empty() {
				"available"
			} else {
				sig.state.as_str()
			};
			let meta_lbl = if applied {
				format!("✓ {}", sig.matches)
			} else {
				sig.matches.to_string()
			};
			let mut tip = if sig.library.is_empty() {
				sig.name.clone()
			} else {
				format!("{} — {}", sig.name, sig.library)
			};
			let _ = write!(tip, " · {state_lbl} · {} matches", sig.matches);
			SigRowData { name: sig.name.clone(), applied, tip, meta_lbl }
		})
		.collect();

	SideBodyData::Libs {
		tils_total: view.type_libs.len(),
		tils:       Rc::new(tils),
		sigs_total: view.signatures.len(),
		sigs:       Rc::new(sigs),
	}
}

/// Searches the table showing for `q`; blank shows all of it.
pub fn on_filter_changed(app: &mut Tern, id: u64, q: String) {
	let tab = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or(SideTab::Functions, |b| b.side_tab);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.filter = q;
		view.sidebar.query_changed();
	}
	pages::restart(app, id, tab);
	app.render();
}

fn cycle_sort(app: &mut Tern, id: u64) {
	let tab = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or(SideTab::Functions, |b| b.side_tab);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.sidebar.sort = match view.sidebar.sort {
			ListSort::Address => ListSort::Name,
			ListSort::Name => ListSort::SizeDesc,
			ListSort::SizeDesc => ListSort::XrefsDesc,
			ListSort::XrefsDesc => ListSort::Address,
		};
		view.sidebar.query_changed();
	}
	pages::restart(app, id, tab);
	app.render();
}

/// Moves through the folder tree, opens and closes its folders and jumps to
/// its functions, as every tree's keys do.
fn tree_key(app: &mut Tern, id: u64, key: Key) {
	let Some(view) = app.stage.registered_mut::<DisasmView>(id) else {
		return;
	};
	let Some((SideBodyData::Standard { rows, .. }, format)) = view
		.sidebar
		.root
		.and_then(|root| app.ui.component_state::<SidebarPane>(root))
		.map(|pane| (&pane.props.body, pane.props.format))
	else {
		return;
	};
	let rows: Vec<&SideRow> = rows.iter().filter(|row| row.unloaded().is_none()).collect();
	let Some(at) = view
		.sidebar
		.tree_row
		.and_then(|key| rows.iter().position(|row| row.key == key))
	else {
		if key == Key::Enter {
			jump_selected_match(app, id);
		} else {
			view.sidebar.tree_row = rows.first().map(|row| row.key);
			app.render();
		}
		return;
	};
	let nav: Vec<TreeNavRow<'_>> = rows
		.iter()
		.map(|row| TreeNavRow {
			depth:        usize::from(row.depth),
			has_children: row.folder_open().is_some(),
			open:         row.folder_open() == Some(true),
			// For typing ahead, which the filter's field has no use for.
			label:        "",
		})
		.collect();
	match TreeNav::default().key(key, &nav, Some(at), LISTBOX_PAGE, 0.0) {
		TreeNavAction::Move(to) => {
			view.sidebar.tree_row = Some(rows[to].key);
			app.render();
		},
		TreeNavAction::Fold(_) | TreeNavAction::Activate => match rows[at].data(format).click.clone()
		{
			SideRowClick::Folder(path) => pages::toggle_folder(app, id, &path),
			SideRowClick::Jump(ea) => super::jump_to(app, id, ea),
			SideRowClick::TypeDetail(_) | SideRowClick::Unloaded(_) => {},
		},
		TreeNavAction::Handled | TreeNavAction::Ignored => {},
	}
}

/// Key and label of every loaded row of the sidebar at `root`, on screen or
/// not, for tests.
#[cfg(native)]
pub fn rows(ui: &Document, root: NodeId) -> Vec<(u64, String)> {
	let Some(props) = ui
		.component_state::<SidebarPane>(root)
		.map(|pane| &pane.props)
	else {
		return Vec::new();
	};
	let SideBodyData::Standard { rows, .. } = &props.body else {
		return Vec::new();
	};
	rows
		.iter()
		.filter(|row| row.unloaded().is_none())
		.map(|row| (row.key, row.data(props.format).label.clone()))
		.collect()
}

/// How many loaded rows of the sidebar at `root` have been formatted, for
/// tests.
#[cfg(native)]
pub fn formatted_rows(ui: &Document, root: NodeId) -> usize {
	match ui
		.component_state::<SidebarPane>(root)
		.map(|pane| &pane.props.body)
	{
		Some(SideBodyData::Standard { rows, .. }) => rows
			.iter()
			.filter(|row| row.formatted.get().is_some())
			.count(),
		_ => 0,
	}
}

fn step_selection(app: &mut Tern, id: u64, delta: i32) {
	let Some((tab, bookmark_len)) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map(|b| (b.side_tab, b.bookmarks.len()))
	else {
		return;
	};
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	else {
		return;
	};
	let len = match tab {
		SideTab::Functions => view.sidebar.functions.len(),
		SideTab::Names => view.names.items.len(),
		SideTab::Strings => view.sidebar.strings.len(),
		SideTab::Types => view.sidebar.types.len(),
		SideTab::Imports => view.sidebar.imports.len(),
		SideTab::Exports => view.sidebar.exports.len(),
		SideTab::Segments => view.sidebar.segments.len(),
		SideTab::Bookmarks => bookmark_len,
		SideTab::Problems => view.problems.items.len(),
		SideTab::Libs => 0,
	};
	if len == 0 {
		return;
	}
	let cur = view.sidebar.selected_idx as i64;
	let next = (cur + i64::from(delta)).clamp(0, (len - 1) as i64) as usize;
	if next != view.sidebar.selected_idx {
		view.sidebar.selected_idx = next;
		app.render();
	}
}

fn jump_selected_match(app: &mut Tern, id: u64) {
	let Some(block) = app.session.pane(id).and_then(Pane::disasm).cloned() else {
		return;
	};
	if block.side_tab == SideTab::Types {
		let type_name = app
			.stage
			.registered::<crate::view::disasm::DisasmView>(id)
			.and_then(|view| {
				let q = view.sidebar.filter.trim().to_ascii_lowercase();
				let sel = view.sidebar.selected_idx;
				let mut it = view
					.sidebar
					.types
					.iter()
					.filter(|t| q.is_empty() || t.name.to_ascii_lowercase().contains(&q));
				it.clone()
					.nth(sel)
					.or_else(|| it.next())
					.map(|t| t.name.clone())
			});
		if let Some(name) = type_name {
			super::request_type_detail(app, id, name);
		}
		return;
	}

	let target = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|view| {
			let q = view.sidebar.filter.trim().to_ascii_lowercase();
			let sel = view.sidebar.selected_idx;
			match block.side_tab {
				SideTab::Functions => {
					let mut it = view.sidebar.functions.iter().filter(|f| {
						q.is_empty()
							|| f.name.to_ascii_lowercase().contains(&q)
							|| f
								.demangled
								.as_deref()
								.is_some_and(|d| d.to_ascii_lowercase().contains(&q))
					});
					it.clone().nth(sel).or_else(|| it.next()).map(|f| f.ea)
				},
				SideTab::Names => {
					let mut it = view.names.items.iter().filter(|n| {
						q.is_empty()
							|| n.name.to_ascii_lowercase().contains(&q)
							|| n
								.demangled
								.as_deref()
								.is_some_and(|d| d.to_ascii_lowercase().contains(&q))
					});
					it.clone().nth(sel).or_else(|| it.next()).map(|n| n.ea)
				},
				SideTab::Strings => {
					let mut it = view
						.sidebar
						.strings
						.iter()
						.filter(|s| q.is_empty() || s.text.to_ascii_lowercase().contains(&q));
					it.clone().nth(sel).or_else(|| it.next()).map(|s| s.ea)
				},
				SideTab::Imports => {
					let mut it = view.sidebar.imports.iter().filter(|i| {
						q.is_empty()
							|| i.name.to_ascii_lowercase().contains(&q)
							|| i.module.to_ascii_lowercase().contains(&q)
					});
					it.clone().nth(sel).or_else(|| it.next()).map(|i| i.ea)
				},
				SideTab::Exports => {
					let mut it = view
						.sidebar
						.exports
						.iter()
						.filter(|e| q.is_empty() || e.name.to_ascii_lowercase().contains(&q));
					it.clone().nth(sel).or_else(|| it.next()).map(|e| e.ea)
				},
				SideTab::Segments => {
					let mut it = view
						.sidebar
						.segments
						.iter()
						.filter(|s| q.is_empty() || s.name.to_ascii_lowercase().contains(&q));
					it.clone()
						.nth(sel)
						.or_else(|| it.next())
						.map(|s| s.start_ea)
				},
				SideTab::Bookmarks => {
					let mut it = block
						.bookmarks
						.iter()
						.filter(|b| q.is_empty() || b.note.to_ascii_lowercase().contains(&q));
					it.clone().nth(sel).or_else(|| it.next()).map(|b| b.ea)
				},
				SideTab::Problems => {
					let mut it = view.problems.items.iter().filter(|p| {
						q.is_empty()
							|| p.kind.to_ascii_lowercase().contains(&q)
							|| p.description.to_ascii_lowercase().contains(&q)
					});
					it.clone().nth(sel).or_else(|| it.next()).map(|p| p.ea)
				},
				SideTab::Types | SideTab::Libs => None,
			}
		});
	if let Some(ea) = target {
		super::jump_to(app, id, ea);
	}
}

fn tab_count(view: &DisasmView, block: &DisasmBlock, tab: SideTab) -> u64 {
	match tab {
		SideTab::Functions => view.meta.counts.functions.max(view.sidebar.functions_total),
		SideTab::Names => {
			let cached = view
				.meta
				.counts
				.names
				.max(view.names.total)
				.max(view.names.items.len() as u64);
			if cached > 0 {
				cached
			} else {
				view
					.static_snap
					.as_ref()
					.map_or(0, |s| (s.functions.len() + s.exports.len() + s.imports.len()) as u64)
			}
		},
		SideTab::Strings => view.meta.counts.strings.max(view.sidebar.strings_total),
		SideTab::Types => view.meta.counts.types.max(view.sidebar.types_total),
		SideTab::Imports => view.meta.counts.imports.max(view.sidebar.imports_total),
		SideTab::Exports => view.meta.counts.exports.max(view.sidebar.exports_total),
		SideTab::Segments => view
			.meta
			.counts
			.segments
			.max(view.sidebar.segments.len() as u64),
		SideTab::Bookmarks => block.bookmarks.len() as u64,
		SideTab::Problems => view
			.meta
			.counts
			.problems
			.max(view.problems.total)
			.max(view.problems.items.len() as u64),
		SideTab::Libs => (view.type_libs.len() + view.signatures.len()) as u64,
	}
}

const fn tab_title(tab: SideTab) -> &'static str {
	match tab {
		SideTab::Functions => "Functions",
		SideTab::Names => "Names",
		SideTab::Strings => "Strings",
		SideTab::Types => "Types",
		SideTab::Imports => "Imports",
		SideTab::Exports => "Exports",
		SideTab::Segments => "Segments",
		SideTab::Bookmarks => "Bookmarks",
		SideTab::Problems => "Problems",
		SideTab::Libs => "Libraries",
	}
}

const fn sort_tooltip_label(sort: ListSort) -> &'static str {
	match sort {
		ListSort::Address => "Address",
		ListSort::Name => "Name",
		ListSort::SizeDesc => "Size",
		ListSort::XrefsDesc => "Xrefs",
	}
}

const fn type_kind_glyph(kind: TypeKind) -> &'static str {
	match kind {
		TypeKind::Struct => "S",
		TypeKind::Union => "U",
		TypeKind::Enum => "E",
		TypeKind::Typedef => "T",
	}
}

const fn type_kind_label(kind: TypeKind) -> &'static str {
	match kind {
		TypeKind::Struct => "struct",
		TypeKind::Union => "union",
		TypeKind::Enum => "enum",
		TypeKind::Typedef => "typedef",
	}
}

fn sort_functions(rows: &mut [&Rc<FunctionInfo>], sort: ListSort) {
	match sort {
		ListSort::Address => rows.sort_by_key(|f| f.ea),
		ListSort::Name => rows.sort_by(|a, b| a.name.cmp(&b.name)),
		ListSort::SizeDesc => rows.sort_by(|a, b| b.size.cmp(&a.size).then(a.ea.cmp(&b.ea))),
		ListSort::XrefsDesc => rows.sort_by(|a, b| b.xrefs.cmp(&a.xrefs).then(a.ea.cmp(&b.ea))),
	}
}

fn sort_strings(rows: &mut [&Rc<StringInfo>], sort: ListSort) {
	match sort {
		ListSort::Address => rows.sort_by_key(|s| s.ea),
		ListSort::Name => rows.sort_by(|a, b| a.text.cmp(&b.text)),
		ListSort::SizeDesc => rows.sort_by(|a, b| b.len.cmp(&a.len).then(a.ea.cmp(&b.ea))),
		ListSort::XrefsDesc => rows.sort_by(|a, b| b.xrefs.cmp(&a.xrefs).then(a.ea.cmp(&b.ea))),
	}
}

fn format_bytes(bytes: u64) -> String {
	if bytes >= 10 * 1024 * 1024 {
		format!("{}M", bytes / (1024 * 1024))
	} else if bytes >= 1024 * 1024 {
		format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
	} else if bytes >= 10 * 1024 {
		format!("{}K", bytes / 1024)
	} else if bytes >= 1024 {
		format!("{:.1}K", bytes as f64 / 1024.0)
	} else {
		format!("{bytes}B")
	}
}

fn format_compact_count(n: u64) -> String {
	if n >= 1_000_000 {
		format!("{:.1}M", n as f64 / 1_000_000.0)
	} else if n >= 10_000 {
		format!("{}K", n / 1_000)
	} else {
		n.to_string()
	}
}

fn escape_string_preview(s: &str, max_chars: usize) -> String {
	let mut out = String::with_capacity(s.len().min(max_chars) + 2);
	out.push('"');
	let mut count = 0;
	for ch in s.chars() {
		if count >= max_chars {
			out.push('…');
			break;
		}
		match ch {
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			'\0' => out.push_str("\\0"),
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			c if c.is_control() => {
				let _ = write!(out, "\\x{:02x}", c as u32);
			},
			c => out.push(c),
		}
		count += 1;
	}
	out.push('"');
	out
}

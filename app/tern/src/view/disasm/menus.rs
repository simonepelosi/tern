//! IDA Pro 9.5 top-bar dropdown menus and cascading right-click context menus
//! for Tern's `DisasmBlock`.
//!
//! Exposes the 6 top-level menubar dropdowns (`File`, `Edit`, `Jump`, `Search`,
//! `View`, `Decompiler`) via [`open_top_menu`] and full contextual menus for
//! every interactive surface inside a disassembler block: linear/graph
//! disassembly rows, decompiled pseudocode lines (Hex-Rays `hx:*`), hex dump
//! bytes, every navigator sidebar tab (functions, names, strings, local types,
//! imports/exports, segments, problems, type libraries & signatures,
//! bookmarks), and the address-space navigation band.

use stencil_disasm::{
	DataKind, DisasmOp, ExportKind, FindNextKind, FunctionLink, LocalVarInfo, OperandRepr,
	SearchKind, StringEncoding, TokenKind,
};
use stencil_kit::{MenuChild, MenuItem, ToastLevel};
use stencil_ui::{Document, NodeId};
use tern_icons::Icon;

use super::{ActiveModal, FolderEdit, PendingKind, TopMenuKind, chord_label};
use crate::{
	session::{
		Pane,
		disasm::{
			DisasmBlock, DrawerTab, LayoutPreset, SideTab, SidebarMode, SplitCompanion, StageSurface,
		},
	},
	view::{
		Tern,
		keymap::{Action, DisasmChord},
		menus as view_menus,
	},
};

fn chord_sub(chord: DisasmChord) -> MenuChild {
	view_menus::action(&Action::Disasm(chord))
}

/// Curated IDA-style instruction highlight color presets (`0xRRGGBB`).
const COLOR_PRESETS: [(&str, u32); 5] = [
	("Amber", 0x00f5_9e0b),
	("Blue", 0x003b_82f6),
	("Green", 0x0022_c55e),
	("Red", 0x00ef_4444),
	("Purple", 0x00a8_55f7),
];

/// Copies `text` to the system clipboard and displays a confirmation toast.
pub fn copy_text(app: &mut Tern, text: &str, label: &str) {
	if text.is_empty() {
		return;
	}
	app.ui.copy(text.to_owned());
	let preview = truncate_preview(text, 48);
	stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, &format!("Copied {label}"), &preview);
}

// ---------------------------------------------------------------------------
// Unified Actions Menu, Sidebar View Switcher & Top Menubar Dropdowns
// ---------------------------------------------------------------------------

/// Opens the unified cascading Actions & Menus popover anchored at `(x, y)`
/// from the header's `⋯` button, housing quick top-level tools plus all 6
/// IDA-style menu categories (`File`, `Edit`, `Jump`, `Search`,
/// `View & Layout`, `Decompiler`) as submenus.
pub fn open_actions_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	let calc_expr = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map(|v| v.calc_expr.clone())
		.unwrap_or_default();

	let items = vec![
		MenuItem::new(stencil_i18n::tr!("disasm.jump_to_address"))
			.lead(Icon::Compass)
			.keys("G")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::Jump {
						query:    String::new(),
						selected: 0,
					});
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.search"))
			.lead(Icon::Search)
			.sub(chord_sub(DisasmChord::SearchText))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_search_modal(app, id, SearchKind::Text))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.calculator"))
			.lead(Icon::Sigma)
			.keys("?")
			.on_click(move |doc: &mut Document| {
				let calc_expr = calc_expr.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::Calculator { expr: calc_expr.clone() });
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.open_raw_file_beside"))
			.lead(Icon::Open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_raw_file(app, id))
			}),
		MenuItem::separator(),
		MenuItem::submenu(stencil_i18n::tr!("disasm.file"), build_file_top_menu(app, id))
			.lead(Icon::File),
		MenuItem::submenu(stencil_i18n::tr!("disasm.edit"), build_edit_top_menu(app, id))
			.lead(Icon::Pen),
		MenuItem::submenu(stencil_i18n::tr!("disasm.jump"), build_jump_top_menu(app, id))
			.lead(Icon::Compass),
		MenuItem::submenu(stencil_i18n::tr!("disasm.search_menu"), build_search_top_menu(app, id))
			.lead(Icon::Search),
		MenuItem::submenu(stencil_i18n::tr!("disasm.view_and_layout"), build_view_top_menu(app, id))
			.lead(Icon::Columns),
		MenuItem::submenu("Decompiler", build_decompiler_top_menu(app, id)).lead(Icon::Code),
	];

	view_menus::open_at(app, x, y, items);
}

/// Opens the sidebar section picker menu anchored at `(x, y)` listing all 10
/// [`SideTab`] navigator tables with matching icons, clean labels,
/// right-aligned item counts, and a check mark on the active tab.
pub fn open_sidebar_tabs_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	let block = app.session.pane(id).and_then(Pane::disasm);
	let active_tab = block.map_or(SideTab::Functions, |b| b.side_tab);
	let bookmarks_count = block.map_or(0u64, |b| b.bookmarks.len() as u64);
	let view = app.stage.registered::<crate::view::disasm::DisasmView>(id);

	let count_for = |tab: SideTab| -> u64 {
		let Some(v) = view else {
			return if tab == SideTab::Bookmarks {
				bookmarks_count
			} else {
				0
			};
		};
		match tab {
			SideTab::Functions => v.meta.counts.functions.max(v.sidebar.functions_total),
			SideTab::Names => {
				let cached = v
					.meta
					.counts
					.names
					.max(v.names.total)
					.max(v.names.items.len() as u64);
				if cached > 0 {
					cached
				} else {
					v.static_snap
						.as_ref()
						.map_or(0, |s| (s.functions.len() + s.exports.len() + s.imports.len()) as u64)
				}
			},
			SideTab::Strings => v.meta.counts.strings.max(v.sidebar.strings_total),
			SideTab::Types => v.meta.counts.types.max(v.sidebar.types_total),
			SideTab::Imports => v.meta.counts.imports.max(v.sidebar.imports_total),
			SideTab::Exports => v.meta.counts.exports.max(v.sidebar.exports_total),
			SideTab::Segments => v.meta.counts.segments.max(v.sidebar.segments.len() as u64),
			SideTab::Bookmarks => bookmarks_count,
			SideTab::Problems => v
				.meta
				.counts
				.problems
				.max(v.problems.total)
				.max(v.problems.items.len() as u64),
			SideTab::Libs => (v.type_libs.len() + v.signatures.len()) as u64,
		}
	};

	let entries: [(SideTab, &str, Icon); 10] = [
		(SideTab::Functions, "Functions", Icon::Code),
		(SideTab::Names, "Names", Icon::Tag),
		(SideTab::Strings, "Strings", Icon::TextQuote),
		(SideTab::Types, "Local Types", Icon::Box),
		(SideTab::Imports, "Imports", Icon::LogIn),
		(SideTab::Exports, "Exports", Icon::LogOut),
		(SideTab::Segments, "Segments", Icon::Layers),
		(SideTab::Bookmarks, "Bookmarks", Icon::Star),
		(SideTab::Problems, "Problems", Icon::Warn),
		(SideTab::Libs, "Type Libs & Signatures", Icon::Database),
	];

	let items: Vec<MenuItem> = entries
		.into_iter()
		.map(|(tab, label, icon)| {
			let count = count_for(tab);
			MenuItem::new(label)
				.lead(icon)
				.sub(count.to_string())
				.checked(active_tab == tab)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::set_side_tab(app, id, tab))
				})
		})
		.collect();

	view_menus::open_at(app, x, y, items);
}

/// Opens one of the 6 IDA Pro 9.5 top-bar dropdown menus anchored at `(x, y)`.
pub fn open_top_menu(app: &mut Tern, id: u64, kind: TopMenuKind, x: f32, y: f32) {
	let items = match kind {
		TopMenuKind::File => build_file_top_menu(app, id),
		TopMenuKind::Edit => build_edit_top_menu(app, id),
		TopMenuKind::Jump => build_jump_top_menu(app, id),
		TopMenuKind::Search => build_search_top_menu(app, id),
		TopMenuKind::View => build_view_top_menu(app, id),
		TopMenuKind::Decompiler => build_decompiler_top_menu(app, id),
	};
	view_menus::open_at(app, x, y, items);
}

fn build_file_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	let dirty = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.is_some_and(|v| v.dirty);
	let save_label = if dirty {
		stencil_i18n::tr!("disasm.save_database_dirty")
	} else {
		stencil_i18n::tr!("disasm.save_database")
	};

	vec![
		MenuItem::new("Load C header…")
			.lead(Icon::FilePlus)
			.sub(chord_sub(DisasmChord::LoadHeader))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::LoadHeader { path: String::new() });
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.run_script_file"))
			.lead(Icon::Play)
			.sub(chord_sub(DisasmChord::RunScript))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::RunScript { path: String::new() });
				});
			}),
		MenuItem::separator(),
		build_produce_file_submenu(app, id),
		MenuItem::separator(),
		MenuItem::new(save_label)
			.lead(Icon::Save)
			.sub(chord_sub(DisasmChord::Save))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::save_db(app, id))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.open_raw_file_beside_file_menu"))
			.lead(Icon::Open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_raw_file(app, id))
			}),
		MenuItem::separator(),
		MenuItem::new("Reanalyze program")
			.lead(Icon::Refresh)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::Reanalyze { start_ea: None, end_ea: None });
				});
			}),
	]
}

fn build_edit_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	let (ea, func_ea, op_index, arch, bytes_hex, item_size) = current_edit_context(app, id);
	let reg_hint = highlighted_reg(app, id);

	vec![
		MenuItem::new(stencil_i18n::tr!("files_carly.file_phone.undo"))
			.lead(Icon::Undo)
			.sub(chord_sub(DisasmChord::Undo))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::undo(app, id))
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.file_phone.redo"))
			.lead(Icon::Redo)
			.sub(chord_sub(DisasmChord::Redo))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::redo(app, id))
			}),
		MenuItem::separator(),
		build_convert_submenu(id, ea),
		build_operand_submenu(id, ea, op_index),
		build_comments_submenu(id, ea),
		MenuItem::separator(),
		build_functions_submenu(id, ea, func_ea, reg_hint),
		build_segments_submenu(id, ea),
		build_patch_submenu(app, id, ea, &arch, bytes_hex, item_size),
		build_color_submenu(app, id, ea),
	]
}

fn build_jump_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	let (ea, func_ea, entry_ea, has_back, has_forward) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or((0, None, 0, false, false), |v| {
			(
				v.cursor_ea,
				v.current_func_ea,
				v.meta.entry_ea,
				!v.nav_back.is_empty(),
				!v.nav_forward.is_empty(),
			)
		});
	let bookmarked = is_bookmarked(app, id, ea);
	let cg_ea = func_ea.unwrap_or(ea);

	vec![
		MenuItem::new(stencil_i18n::tr!("disasm.jump_to_address"))
			.lead(Icon::Compass)
			.keys("G")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::Jump {
						query:    String::new(),
						selected: 0,
					});
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.jump_back"))
			.lead(Icon::Back)
			.sub(chord_sub(DisasmChord::Back))
			.disabled(!has_back)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::nav_back(app, id);
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.jump_forward"))
			.lead(Icon::ChevR)
			.sub(chord_sub(DisasmChord::Forward))
			.disabled(!has_forward)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::nav_forward(app, id);
				});
			}),
		MenuItem::new("Jump to entry point")
			.lead(Icon::ArrowRight)
			.disabled(entry_ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, entry_ea))
			}),
		MenuItem::separator(),
		MenuItem::new("Xrefs to…")
			.lead(Icon::ArrowLeft)
			.keys("X")
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs from…")
			.lead(Icon::ArrowRight)
			.sub(chord_sub(DisasmChord::XrefsFrom))
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, true))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::new("Call graph")
			.lead(Icon::Diagram)
			.disabled(cg_ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, cg_ea, "both"))
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.bookmark_position"))
			.lead(Icon::Star)
			.sub(view_menus::spelled("alt+m"))
			.checked(bookmarked)
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_bookmark_note(app, id, ea))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.jump_to_bookmark"))
			.lead(Icon::List)
			.sub(chord_sub(DisasmChord::JumpBookmark))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::JumpBookmark {
						query:    String::new(),
						selected: 0,
					});
				});
			}),
	]
}

fn build_search_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	build_search_items(app, id, highlighted_reg(app, id))
}

fn build_view_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	let (split_open, split_vertical, insp_open, show_bytes, demangle) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((false, false, false, true, true), |b| {
			(b.split_open, b.split_vertical, b.inspector_open, b.show_bytes, b.demangle)
		});
	let calc_expr = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map(|v| v.calc_expr.clone())
		.unwrap_or_default();
	let split_dir_label = if split_vertical {
		stencil_i18n::tr!("disasm.split_vertical_top_bottom")
	} else {
		stencil_i18n::tr!("disasm.split_horizontal_left_right")
	};
	let split_dir_icon = if split_vertical {
		Icon::SplitDown
	} else {
		Icon::Split
	};

	vec![
		build_layout_presets_submenu(app, id),
		build_primary_surface_submenu(app, id),
		build_split_surface_submenu(app, id),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_split"))
			.lead(Icon::Split)
			.checked(split_open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_split(app, id))
			}),
		MenuItem::new(split_dir_label)
			.lead(split_dir_icon)
			.checked(split_vertical)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_split_vertical(app, id))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.swap_panes"))
			.lead(Icon::Swap)
			.disabled(!split_open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::swap_panes(app, id))
			}),
		MenuItem::separator(),
		MenuItem::new("Show raw opcode bytes")
			.checked(show_bytes)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_show_bytes(app, id))
			}),
		MenuItem::new("Demangle symbol names")
			.checked(demangle)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_demangle(app, id))
			}),
		MenuItem::separator(),
		build_subviews_submenu(app, id),
		MenuItem::separator(),
		build_sidebar_mode_submenu(app, id),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_inspector_view_menu"))
			.lead(Icon::DockRight)
			.keys("]")
			.checked(insp_open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_inspector(app, id))
			}),
		build_drawer_submenu(app, id),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.calculator"))
			.lead(Icon::Sigma)
			.keys("?")
			.on_click(move |doc: &mut Document| {
				let calc_expr = calc_expr.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::Calculator { expr: calc_expr.clone() });
				});
			}),
	]
}

fn build_decompiler_top_menu(app: &Tern, id: u64) -> Vec<MenuItem> {
	let (ea, func_ea, hide_casts, collapse_decls, sel_lvar, lvars, il_levels, active_il) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (0, None, false, false, None, Vec::new(), Vec::new(), String::new()),
			|v| {
				let block_il = app
					.session
					.pane(id)
					.and_then(Pane::disasm)
					.and_then(|b| b.il_level.clone());
				let func = v.pseudo.func.as_ref();
				let fea = func.map(|f| f.func_ea).or(v.current_func_ea);
				let levels = v.meta.capabilities.il_levels.clone();
				let active = func
					.map(|f| f.il_level.clone())
					.filter(|s| !s.is_empty())
					.or(block_il)
					.or_else(|| levels.first().cloned())
					.unwrap_or_default();
				let lv = func.map(|f| f.lvars.clone()).unwrap_or_default();
				(
					v.cursor_ea,
					fea,
					v.decompile_opts.hide_casts,
					v.decompile_opts.collapse_decls,
					v.selected_lvar.clone(),
					lv,
					levels,
					active,
				)
			},
		);

	let active_lvar_name = sel_lvar.or_else(|| lvars.first().map(|lv| lv.name.clone()));
	let active_lvar_info = active_lvar_name
		.as_deref()
		.and_then(|name| lvars.iter().find(|lv| lv.name == name))
		.cloned();
	let has_lvar = func_ea.is_some() && active_lvar_name.is_some();
	let target_fea = func_ea.unwrap_or(ea);

	let lvar_for_rename = active_lvar_name.clone();
	let lvar_for_type = active_lvar_name.clone();
	let lvar_ty_prefill = active_lvar_info
		.as_ref()
		.map(|lv| lv.ty.clone())
		.unwrap_or_default();
	let lvar_for_comment = active_lvar_name.clone();
	let lvar_comment_prefill = active_lvar_info
		.as_ref()
		.and_then(|lv| lv.comment.clone())
		.unwrap_or_default();
	let lvar_for_map = active_lvar_name.clone();
	let lvar_for_unmap = active_lvar_name;
	let unmap_label = active_lvar_info
		.as_ref()
		.and_then(|lv| lv.mapped_to.as_deref())
		.map_or_else(|| String::from("Unmap variable"), |dst| format!("Unmap variable (from {dst})"));

	let mut items = vec![
		MenuItem::new("Decompile function")
			.lead(Icon::Code)
			.keys("F5")
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_decompile_at(app, id, target_fea, false))
			}),
		MenuItem::new("Force re-decompile (no cache)")
			.lead(Icon::Refresh)
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_decompile_at(app, id, target_fea, true))
			}),
		MenuItem::separator(),
		MenuItem::new("Hide casts")
			.lead(Icon::EyeOff)
			.keys("\\")
			.checked(hide_casts)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_hide_casts(app, id))
			}),
		MenuItem::new("Collapse declarations")
			.lead(Icon::Layers)
			.checked(collapse_decls)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_collapse_decls(app, id))
			}),
		MenuItem::separator(),
		MenuItem::new("Rename local variable…")
			.lead(Icon::Pen)
			.keys("N")
			.disabled(!has_lvar)
			.on_click(move |doc: &mut Document| {
				let lvar_for_rename = lvar_for_rename.clone();
				crate::view::defer(doc, move |app| {
					if let (Some(fea), Some(name)) = (func_ea, lvar_for_rename.clone()) {
						super::open_modal(app, id, ActiveModal::Rename {
							target:    name.clone(),
							lvar_func: Some(fea),
							old_name:  name.clone(),
							value:     name,
						});
					}
				});
			}),
		MenuItem::new("Set local variable type…")
			.lead(Icon::Type)
			.keys("Y")
			.disabled(!has_lvar)
			.on_click(move |doc: &mut Document| {
				let lvar_for_type = lvar_for_type.clone();
				let lvar_ty_prefill = lvar_ty_prefill.clone();
				crate::view::defer(doc, move |app| {
					if let (Some(fea), Some(name)) = (func_ea, lvar_for_type.clone()) {
						super::open_modal(app, id, ActiveModal::SetLvarType {
							func_ea: fea,
							name,
							decl: lvar_ty_prefill.clone(),
						});
					}
				});
			}),
		MenuItem::new("Set local variable comment…")
			.lead(Icon::Message)
			.disabled(!has_lvar)
			.on_click(move |doc: &mut Document| {
				let lvar_comment_prefill = lvar_comment_prefill.clone();
				let lvar_for_comment = lvar_for_comment.clone();
				crate::view::defer(doc, move |app| {
					if let (Some(fea), Some(name)) = (func_ea, lvar_for_comment.clone()) {
						super::open_modal(app, id, ActiveModal::SetLvarComment {
							func_ea: fea,
							name,
							text: lvar_comment_prefill.clone(),
						});
					}
				});
			}),
		MenuItem::new("Map to another variable…")
			.lead(Icon::Link)
			.keys("=")
			.disabled(!has_lvar)
			.on_click(move |doc: &mut Document| {
				let lvar_for_map = lvar_for_map.clone();
				crate::view::defer(doc, move |app| {
					if let (Some(fea), Some(src_name)) = (func_ea, lvar_for_map.clone()) {
						super::open_modal(app, id, ActiveModal::MapLvar {
							func_ea: fea,
							src_name,
							selected: 0,
						});
					}
				});
			}),
		MenuItem::new(unmap_label)
			.lead(Icon::Eraser)
			.disabled(!has_lvar)
			.on_click(move |doc: &mut Document| {
				let lvar_for_unmap = lvar_for_unmap.clone();
				crate::view::defer(doc, move |app| {
					if let (Some(fea), Some(name)) = (func_ea, lvar_for_unmap.clone()) {
						super::send_op(app, id, DisasmOp::UnmapLvar { func_ea: fea, name });
					}
				});
			}),
		MenuItem::separator(),
		MenuItem::new("Force call type…")
			.lead(Icon::Braces)
			.disabled(target_fea == 0 || ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::ForceCallType {
						func_ea: target_fea,
						call_ea: ea,
						decl:    String::new(),
					});
				});
			}),
		MenuItem::new("Copy pseudocode comments to disassembly")
			.lead(Icon::Copy)
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::CopyPseudoComments { func_ea: target_fea });
				});
			}),
		MenuItem::new("Reset decompiler info")
			.lead(Icon::Revert)
			.danger()
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::ResetDecompiler { func_ea: target_fea });
					super::request_decompile_current(app, id, true);
				});
			}),
	];

	if !il_levels.is_empty() {
		items.push(MenuItem::separator());
		items.push(build_il_submenu(id, target_fea, il_levels, &active_il));
	}

	items
}

// ---------------------------------------------------------------------------
// Surface Context Menus (Disasm/Graph, Pseudocode, Hex, NavBand, Sidebar)
// ---------------------------------------------------------------------------

/// Opens the right-click context menu for a Linear or CFG Graph disassembly row
/// at effective address `ea`.
pub fn disasm_row(
	app: &mut Tern,
	id: u64,
	x: f32,
	y: f32,
	ea: u64,
	line_text: &str,
	bytes_hex: &str,
	token_text: Option<&str>,
	token_target: Option<u64>,
	token_ident: Option<&str>,
) {
	let ea_str = fmt_ea(app, id, ea);
	let target_ea = token_target.unwrap_or(ea);
	let line_owned = line_text.to_owned();
	let bytes_owned = bytes_hex.to_owned();
	let token_owned = token_text.map(str::to_owned);
	let ident_owned = token_ident.map(str::to_owned);
	let (arch, op_index, func_ea, item_size, has_highlights, is_ident_locked) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (String::new(), 0u32, None, count_hex_bytes(bytes_hex) as u32, false, false),
			|v| {
				let op_idx = u32::from(v.hovered_op_index.unwrap_or(0));
				let fea = v.find_func_containing(ea).or(v.current_func_ea);
				let sz = v
					.linear
					.row(v.linear.selected_row)
					.filter(|r| r.ea == ea && r.size > 0)
					.map_or_else(|| count_hex_bytes(bytes_hex) as u32, |r| r.size);
				let has_hl = v.linear.highlight.is_some() || !v.linear.locked_highlights.is_empty();
				let locked = token_ident
					.is_some_and(|ident| v.linear.locked_highlights.iter().any(|l| l == ident));
				(v.meta.arch.clone(), op_idx, fea, sz, has_hl, locked)
			},
		);
	let reg_hint = token_ident
		.and_then(|ident| ident.strip_prefix("reg:"))
		.map(str::to_owned)
		.or_else(|| highlighted_reg(app, id));

	let mut items = Vec::with_capacity(24);

	items.push(build_disasm_copy_submenu(
		ea_str,
		line_owned,
		bytes_owned.clone(),
		token_owned.clone(),
	));

	let rename_fallback = token_target.and(token_owned);
	items.push(
		MenuItem::new(stencil_i18n::tr!("disasm.rename"))
			.lead(Icon::Pen)
			.keys("N")
			.on_click(move |doc: &mut Document| {
				let rename_fallback = rename_fallback.clone();
				crate::view::defer(doc, move |app| {
					open_rename_for_ea(app, id, target_ea, rename_fallback.clone());
				});
			}),
	);
	items.push(
		MenuItem::new("Set type…")
			.lead(Icon::Type)
			.keys("Y")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					open_set_type_for_ea(app, id, target_ea, None);
				});
			}),
	);

	items.push(MenuItem::separator());

	if let Some(dst) = token_target {
		let dst_str = fmt_ea(app, id, dst);
		items.push(
			MenuItem::new(format!("Jump to operand ({dst_str})"))
				.lead(Icon::ArrowRight)
				.keys("enter")
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::jump_to(app, id, dst))
				}),
		);
		items.push(
			MenuItem::new("Jump in split pane")
				.lead(Icon::Split)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						jump_in_split_pane(app, id, dst);
					});
				}),
		);
	}
	items.push(
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					show_in_hex(app, id, ea);
				});
			}),
	);
	items.push(
		MenuItem::new("Jump to Pseudocode")
			.lead(Icon::Code)
			.keys("F5")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					open_decompile_at(app, id, ea, false);
				});
			}),
	);
	items.push(build_xrefs_submenu(id, ea, target_ea));
	// The row's address as a bookmark; jumping anywhere, search and the
	// layout are the ⋯ menu's (and their keys).
	items.push(
		MenuItem::new(stencil_i18n::tr!("disasm.bookmark"))
			.lead(Icon::Star)
			.sub(view_menus::spelled("alt+m"))
			.checked(is_bookmarked(app, id, ea))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_bookmark_note(app, id, ea))
			}),
	);

	items.push(MenuItem::separator());

	items.push(build_convert_submenu(id, ea));
	items.push(build_operand_submenu(id, ea, op_index));
	items.push(build_comments_submenu(id, ea));
	items.push(build_functions_submenu(id, ea, func_ea, reg_hint));
	items.push(build_patch_submenu(app, id, ea, &arch, bytes_owned, item_size));
	items.push(build_color_submenu(app, id, ea));

	let ident = ident_owned.filter(|s| !s.is_empty());
	if ident.is_some() || has_highlights {
		items.push(MenuItem::separator());
	}
	if let Some(ident) = ident {
		let (label, icon) = if is_ident_locked {
			("Unlock highlight", Icon::Unlock)
		} else {
			("Lock highlight", Icon::Lock)
		};
		items.push(
			MenuItem::new(label)
				.lead(icon)
				.on_click(move |doc: &mut Document| {
					let ident = ident.clone();
					crate::view::defer(doc, move |app| {
						super::toggle_lock_highlight(app, id, ident.clone());
					});
				}),
		);
	}
	if has_highlights {
		items.push(
			MenuItem::new(stencil_i18n::tr!("disasm.clear_all_highlights"))
				.lead(Icon::X)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::clear_all_highlights(app, id))
				}),
		);
	}

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a Pseudocode / Decompiler line
/// (full Hex-Rays `hx:*` parity).
pub fn pseudo_line(
	app: &mut Tern,
	id: u64,
	x: f32,
	y: f32,
	ea: Option<u64>,
	token_text: Option<&str>,
	token_kind: Option<TokenKind>,
	token_target: Option<u64>,
) {
	let (
		func_ea,
		func_name,
		func_sig,
		cursor_ea,
		il_levels,
		active_il,
		has_func,
		hide_casts,
		collapse_decls,
		selected_lvar,
		lvars,
		active_line_text,
	) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| {
				(
					None,
					String::new(),
					String::new(),
					0,
					Vec::new(),
					String::new(),
					false,
					false,
					false,
					None,
					Vec::new(),
					None,
				)
			},
			|v| {
				let block_il = app
					.session
					.pane(id)
					.and_then(Pane::disasm)
					.and_then(|b| b.il_level.clone());
				let func = v.pseudo.func.as_ref();
				let fea = func.map(|f| f.func_ea).or(v.current_func_ea);
				let fname = func.map(|f| f.func_name.clone()).unwrap_or_default();
				let fsig = func.map(|f| f.signature.clone()).unwrap_or_default();
				let levels = v.meta.capabilities.il_levels.clone();
				let active = func
					.map(|f| f.il_level.clone())
					.filter(|s| !s.is_empty())
					.or(block_il)
					.or_else(|| levels.first().cloned())
					.unwrap_or_default();
				let lvars = func.map(|f| f.lvars.clone()).unwrap_or_default();
				let line_text = func.and_then(|f| {
					let target_line = v.pseudo.active_line?;
					let line = f
						.lines
						.iter()
						.find(|l| l.line == target_line)
						.or_else(|| f.lines.get(target_line as usize))?;
					let mut s = String::new();
					for t in &line.tokens {
						s.push_str(&t.text);
					}
					(!s.trim().is_empty()).then_some(s)
				});
				(
					fea,
					fname,
					fsig,
					v.cursor_ea,
					levels,
					active,
					func.is_some(),
					v.decompile_opts.hide_casts,
					v.decompile_opts.collapse_decls,
					v.selected_lvar.clone(),
					lvars,
					line_text,
				)
			},
		);

	let eff_ea = ea.or(token_target).or(func_ea).unwrap_or(cursor_ea);
	let clean_tok = token_text
		.filter(|s| !s.trim().is_empty())
		.map(str::to_owned);
	let clicked_lvar = if token_kind == Some(TokenKind::Variable) {
		clean_tok.clone()
	} else {
		clean_tok.as_ref().and_then(|tok| {
			lvars
				.iter()
				.find(|lv| lv.name == *tok)
				.map(|lv| lv.name.clone())
		})
	};
	let active_lvar = clicked_lvar.or(selected_lvar);
	let active_lvar_info: Option<LocalVarInfo> = active_lvar
		.as_deref()
		.and_then(|name| lvars.iter().find(|lv| lv.name == name))
		.cloned();

	let mut items = Vec::with_capacity(24);

	if let (Some(fea), Some(lvar_name)) = (func_ea, active_lvar) {
		let preview = truncate_preview(&lvar_name, 24);
		let lv_rename = lvar_name.clone();
		let lv_type = lvar_name.clone();
		let lv_type_prefill = active_lvar_info
			.as_ref()
			.map(|lv| lv.ty.clone())
			.unwrap_or_default();
		let lv_comment = lvar_name.clone();
		let lv_comment_prefill = active_lvar_info
			.as_ref()
			.and_then(|lv| lv.comment.clone())
			.unwrap_or_default();
		let lv_map = lvar_name.clone();
		let lv_unmap = lvar_name;
		let unmap_label = active_lvar_info
			.as_ref()
			.and_then(|lv| lv.mapped_to.as_deref())
			.map_or_else(
				|| format!("Unmap \"{preview}\""),
				|dst| format!("Unmap \"{preview}\" (from {dst})"),
			);

		items.push(
			MenuItem::new(format!("Rename variable \"{preview}\"…"))
				.lead(Icon::Pen)
				.keys("N")
				.on_click(move |doc: &mut Document| {
					let lv_rename = lv_rename.clone();
					crate::view::defer(doc, move |app| {
						super::open_modal(app, id, ActiveModal::Rename {
							target:    lv_rename.clone(),
							lvar_func: Some(fea),
							old_name:  lv_rename.clone(),
							value:     lv_rename.clone(),
						});
					});
				}),
		);
		items.push(
			MenuItem::new(format!("Set type of \"{preview}\"…"))
				.lead(Icon::Type)
				.keys("Y")
				.on_click(move |doc: &mut Document| {
					let lv_type = lv_type.clone();
					let lv_type_prefill = lv_type_prefill.clone();
					crate::view::defer(doc, move |app| {
						super::open_modal(app, id, ActiveModal::SetLvarType {
							func_ea: fea,
							name:    lv_type.clone(),
							decl:    lv_type_prefill.clone(),
						});
					});
				}),
		);
		items.push(
			MenuItem::new(format!("Set comment on \"{preview}\"…"))
				.lead(Icon::Message)
				.on_click(move |doc: &mut Document| {
					let lv_comment = lv_comment.clone();
					let lv_comment_prefill = lv_comment_prefill.clone();
					crate::view::defer(doc, move |app| {
						super::open_modal(app, id, ActiveModal::SetLvarComment {
							func_ea: fea,
							name:    lv_comment.clone(),
							text:    lv_comment_prefill.clone(),
						});
					});
				}),
		);
		items.push(
			MenuItem::new("Map to another variable…")
				.lead(Icon::Link)
				.keys("=")
				.on_click(move |doc: &mut Document| {
					let lv_map = lv_map.clone();
					crate::view::defer(doc, move |app| {
						super::open_modal(app, id, ActiveModal::MapLvar {
							func_ea:  fea,
							src_name: lv_map.clone(),
							selected: 0,
						});
					});
				}),
		);
		items.push(MenuItem::new(unmap_label).lead(Icon::Eraser).on_click(
			move |doc: &mut Document| {
				let lv_unmap = lv_unmap.clone();
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::UnmapLvar {
						func_ea: fea,
						name:    lv_unmap.clone(),
					});
				});
			},
		));
	} else {
		let tok_for_rename = clean_tok.clone();
		let fname_for_rename = func_name;
		items.push(
			MenuItem::new("Rename symbol / function…")
				.lead(Icon::Pen)
				.keys("N")
				.on_click(move |doc: &mut Document| {
					let fname_for_rename = fname_for_rename.clone();
					let tok_for_rename = tok_for_rename.clone();
					crate::view::defer(doc, move |app| {
						if let Some(dst) = token_target {
							open_rename_for_ea(app, id, dst, tok_for_rename.clone());
						} else if let Some(fea) = func_ea {
							let fallback =
								(!fname_for_rename.is_empty()).then(|| fname_for_rename.clone());
							open_rename_for_ea(app, id, fea, fallback);
						} else {
							open_rename_for_ea(app, id, eff_ea, tok_for_rename.clone());
						}
					});
				}),
		);

		let ty_ea = token_target.or(func_ea).unwrap_or(eff_ea);
		let ty_fallback = (token_target.is_none() && !func_sig.is_empty()).then_some(func_sig);
		items.push(
			MenuItem::new("Set type…")
				.lead(Icon::Type)
				.keys("Y")
				.on_click(move |doc: &mut Document| {
					let ty_fallback = ty_fallback.clone();
					crate::view::defer(doc, move |app| {
						open_set_type_for_ea(app, id, ty_ea, ty_fallback.clone());
					});
				}),
		);
	}

	// Rows needing an address or a function the line has none of are left
	// out; the layout is the ⋯ menu's.
	items.push(MenuItem::separator());
	let group = items.len();

	let force_fea = func_ea.unwrap_or(eff_ea);
	if eff_ea != 0 {
		items.push(
			MenuItem::new("Add / edit pseudocode comment…")
				.lead(Icon::Message)
				.keys("/")
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						super::open_comment_modal(app, id, eff_ea, "pseudo");
					});
				}),
		);
		items.push(
			MenuItem::new("Force call type…")
				.lead(Icon::Braces)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						super::open_modal(app, id, ActiveModal::ForceCallType {
							func_ea: force_fea,
							call_ea: eff_ea,
							decl:    String::new(),
						});
					});
				}),
		);
	}

	if let Some(dst) = token_target {
		let dst_str = fmt_ea(app, id, dst);
		items.push(
			MenuItem::new(format!("Jump to definition ({dst_str})"))
				.lead(Icon::ArrowRight)
				.keys("enter")
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::jump_to(app, id, dst))
				}),
		);
	}

	let xref_ea = token_target.or(ea).or(func_ea).unwrap_or(eff_ea);
	if xref_ea != 0 {
		items.push(
			MenuItem::new("Jump to xrefs…")
				.lead(Icon::Link)
				.keys("X")
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, xref_ea, false))
				}),
		);
		items.push(
			MenuItem::new("Xrefs tree")
				.lead(Icon::Tree)
				.keys(&chord_label(DisasmChord::XrefsTree))
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, xref_ea, "to"))
				}),
		);
	}
	if eff_ea != 0 {
		items.push(
			MenuItem::new("Sync in Disassembly")
				.lead(Icon::Code)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| sync_in_disasm(app, id, eff_ea))
				}),
		);
	}
	if items.len() > group {
		items.push(MenuItem::separator());
	}

	let mut copy_items = Vec::with_capacity(4);
	if let Some(tok) = clean_tok {
		let preview = truncate_preview(&tok, 24);
		copy_items.push(
			MenuItem::new(format!("Copy token \"{preview}\""))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let tok = tok.clone();
					crate::view::defer(doc, move |app| copy_text(app, &tok, "token"));
				}),
		);
	}
	if let Some(line_str) = active_line_text {
		copy_items.push(
			MenuItem::new(stencil_i18n::tr!("disasm.copy_line"))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let line_str = line_str.clone();
					crate::view::defer(doc, move |app| copy_text(app, &line_str, "pseudocode line"));
				}),
		);
	}
	if has_func {
		copy_items.push(
			MenuItem::new("Copy entire pseudocode")
				.lead(Icon::FileCode)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						if let Some(text) = collect_full_pseudocode(app, id) {
							copy_text(app, &text, "pseudocode");
						}
					});
				}),
		);
	}
	if eff_ea != 0 {
		let ea_str = fmt_ea(app, id, eff_ea);
		copy_items.push(
			MenuItem::new(format!("Copy address ({ea_str})"))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let ea_str = ea_str.clone();
					crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
				}),
		);
	}
	if !copy_items.is_empty() {
		items.push(MenuItem::submenu("Copy", copy_items).lead(Icon::Copy));
		items.push(MenuItem::separator());
	}

	items.push(
		MenuItem::new("Hide casts")
			.lead(Icon::EyeOff)
			.keys("\\")
			.checked(hide_casts)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_hide_casts(app, id))
			}),
	);
	items.push(
		MenuItem::new("Collapse declarations")
			.lead(Icon::Layers)
			.checked(collapse_decls)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_collapse_decls(app, id))
			}),
	);
	if !il_levels.is_empty() {
		items.push(build_il_submenu(id, force_fea, il_levels, &active_il));
	}
	if force_fea != 0 {
		items.extend([
			MenuItem::new("Copy pseudocode comments to disassembly")
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						super::send_op(app, id, DisasmOp::CopyPseudoComments { func_ea: force_fea });
					});
				}),
			MenuItem::new("Force re-decompile")
				.lead(Icon::Refresh)
				.keys("F5")
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| open_decompile_at(app, id, force_fea, true))
				}),
			MenuItem::separator(),
			MenuItem::new("Reset decompiler info")
				.lead(Icon::Revert)
				.danger()
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						super::send_op(app, id, DisasmOp::ResetDecompiler { func_ea: force_fea });
						super::request_decompile_current(app, id, true);
					});
				}),
		]);
	}

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a byte cell in the synchronized Hex
/// View.
pub fn hex_byte(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, hex_sel: &str, ascii_sel: &str) {
	let ea_str = fmt_ea(app, id, ea);
	let (file_offsets, hex_cols, hex_group, hex_big_endian, hex_editing, sel_len) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or((false, 16u8, 1u8, false, false, 1u32), |v| {
			let len = match v.hex.selection {
				Some((s, e)) if e >= s => (e - s + 1).min(4096) as u32,
				_ => count_hex_bytes(hex_sel) as u32,
			};
			(v.hex.file_offsets, v.hex_cols, v.hex_group, v.hex_big_endian, v.hex_editing, len.max(1))
		});

	let has_hex = !hex_sel.trim().is_empty();
	let has_ascii = !ascii_sel.is_empty();
	let hex_owned = hex_sel.to_owned();
	let ascii_owned = ascii_sel.to_owned();
	let patch_prefill = hex_owned.clone();

	let col_items: Vec<MenuItem> = [8u8, 16, 32]
		.into_iter()
		.map(|cols| {
			MenuItem::new(format!("{cols} bytes / row"))
				.checked(hex_cols == cols)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						if let Some(view) = app
							.stage
							.registered_mut::<crate::view::disasm::DisasmView>(id)
						{
							view.hex_cols = cols;
							view.hex.rev = view.hex.rev.wrapping_add(1);
						}
						app.render();
					});
				})
		})
		.collect();

	let group_items: Vec<MenuItem> =
		[(1u8, "1B (Byte)"), (2, "2B (Word)"), (4, "4B (Dword)"), (8, "8B (Qword)")]
			.into_iter()
			.map(|(grp, label)| {
				MenuItem::new(label)
					.checked(hex_group == grp)
					.on_click(move |doc: &mut Document| {
						crate::view::defer(doc, move |app| {
							if let Some(view) = app
								.stage
								.registered_mut::<crate::view::disasm::DisasmView>(id)
							{
								view.hex_group = grp;
								view.hex.rev = view.hex.rev.wrapping_add(1);
							}
							app.render();
						});
					})
			})
			.collect();

	let endian_items = vec![
		MenuItem::new("Little-endian")
			.checked(!hex_big_endian)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.hex_big_endian = false;
						view.hex.rev = view.hex.rev.wrapping_add(1);
					}
					app.render();
				});
			}),
		MenuItem::new("Big-endian")
			.checked(hex_big_endian)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.hex_big_endian = true;
						view.hex.rev = view.hex.rev.wrapping_add(1);
					}
					app.render();
				});
			}),
	];

	// The byte's own actions and the hex view's settings; jumping, search,
	// export and the layout are the ⋯ menu's.
	let mut items = vec![
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	];
	if has_hex {
		items.push(MenuItem::new("Copy hex bytes").lead(Icon::Binary).on_click(
			move |doc: &mut Document| {
				let hex_owned = hex_owned.clone();
				crate::view::defer(doc, move |app| copy_text(app, &hex_owned, "hex bytes"));
			},
		));
	}
	if has_ascii {
		items.push(MenuItem::new("Copy ASCII").lead(Icon::TextQuote).on_click(
			move |doc: &mut Document| {
				let ascii_owned = ascii_owned.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ascii_owned, "ASCII"));
			},
		));
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new("Follow in Disassembly")
			.lead(Icon::Code)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| sync_in_disasm(app, id, ea))
			}),
		MenuItem::new("Inline edit mode")
			.lead(Icon::Pen)
			.keys("F2")
			.checked(hex_editing)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.hex_editing = !view.hex_editing;
						view.hex_edit_nibble = None;
						view.hex.rev = view.hex.rev.wrapping_add(1);
					}
					app.render();
				});
			}),
		MenuItem::new("Patch bytes…")
			.lead(Icon::Wrench)
			.on_click(move |doc: &mut Document| {
				let patch_prefill = patch_prefill.clone();
				crate::view::defer(doc, move |app| {
					open_patch_modal(app, id, ea, patch_prefill.clone())
				});
			}),
		MenuItem::new(format!("Revert patch ({sel_len}B)"))
			.lead(Icon::Revert)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::RevertPatch { ea, size: sel_len });
				});
			}),
		MenuItem::separator(),
		MenuItem::submenu("Column width", col_items).lead(Icon::Grid),
		MenuItem::submenu("Word grouping", group_items).lead(Icon::Table),
		MenuItem::submenu("Endianness", endian_items).lead(Icon::Swap),
		MenuItem::new("Toggle VA / File Offset")
			.lead(Icon::Sliders)
			.checked(file_offsets)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.hex.file_offsets = !view.hex.file_offsets;
						view.hex.rev = view.hex.rev.wrapping_add(1);
					}
					app.render();
				});
			}),
	]);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a function row in the Navigator
/// sidebar.
pub fn function_row(
	app: &mut Tern,
	id: u64,
	row: NodeId,
	x: f32,
	y: f32,
	link: FunctionLink,
	name: String,
) {
	let ea = link.ea;
	let ea_str = fmt_ea(app, id, ea);
	let bookmarked = is_bookmarked(app, id, ea);
	let name_for_rename = name.clone();
	let name_for_copy = name;

	let copy_items = vec![
		MenuItem::new(stencil_i18n::tr!("disasm.name"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let name_for_copy = name_for_copy.clone();
				crate::view::defer(doc, move |app| copy_text(app, &name_for_copy, "function name"));
			}),
		MenuItem::new(format!("Address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	];

	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Decompile")
			.lead(Icon::Code)
			.keys("F5")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::jump_to(app, id, ea);
					open_decompile_at(app, id, ea, false);
				});
			}),
		MenuItem::new("Show CFG Graph")
			.lead(Icon::Flow)
			.keys("space")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::jump_to(app, id, ea);
					super::set_primary_surface(app, id, StageSurface::Graph);
					super::request_cfg(app, id, ea);
				});
			}),
		MenuItem::new("Show Call Graph")
			.lead(Icon::Diagram)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, ea, "both"))
			}),
		MenuItem::separator(),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("List xrefs from…")
			.lead(Icon::ArrowRight)
			.sub(chord_sub(DisasmChord::XrefsFrom))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, true))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.rename"))
			.lead(Icon::Pen)
			.keys("N")
			.on_click(move |doc: &mut Document| {
				let name_for_rename = name_for_rename.clone();
				crate::view::defer(doc, move |app| {
					open_rename_for_ea(app, id, ea, Some(name_for_rename.clone()));
				});
			}),
		MenuItem::new("Set type…")
			.lead(Icon::Type)
			.keys("Y")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_set_type_for_ea(app, id, ea, None))
			}),
		MenuItem::new("Edit…")
			.lead(Icon::Sliders)
			.sub(chord_sub(DisasmChord::EditFunction))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_edit_function_modal(app, id, ea))
			}),
		MenuItem::new("Stack frame…")
			.lead(Icon::Stack)
			.sub(chord_sub(DisasmChord::StackFrame))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::jump_to(app, id, ea);
					super::open_stack_frame(app, id);
				});
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_bookmark"))
			.lead(Icon::Star)
			.keys("M")
			.checked(bookmarked)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::submenu("Copy", copy_items).lead(Icon::Copy),
		MenuItem::separator(),
		MenuItem::new("Delete")
			.lead(Icon::Trash)
			.danger()
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::DeleteFunction { ea });
				});
			}),
	];

	if let Some(folders) = build_folder_submenu(app, id, row, link) {
		// Beside the other edits, before Copy and Delete.
		items.insert(items.len() - 4, folders);
	}

	view_menus::open_at(app, x, y, items);
}

/// "Move to folder" for one entry of a function, where the backend has folders.
fn build_folder_submenu(app: &Tern, id: u64, row: NodeId, link: FunctionLink) -> Option<MenuItem> {
	let view = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)?;
	if !view.meta.capabilities.function_folders {
		return None;
	}
	let current = link.folder.clone();
	let moved = link.clone();
	let move_to = |item: MenuItem, folder: String| {
		let op = DisasmOp::MoveFunctions { functions: vec![moved.clone()], folder };
		item.on_click(move |doc: &mut Document| {
			let op = op.clone();
			crate::view::defer(doc, move |app| super::send_op(app, id, op));
		})
	};
	let mut items = vec![
		MenuItem::new(stencil_i18n::tr!("disasm.new_folder"))
			.lead(Icon::FolderPlus)
			.on_click(move |doc: &mut Document| {
				let link = link.clone();
				crate::view::defer(doc, move |app| new_folder(app, id, row, "/", vec![link]));
			}),
	];
	if current != "/" {
		items.push(move_to(
			MenuItem::new(stencil_i18n::tr!("disasm.remove_from_folder")).lead(Icon::FolderMinus),
			String::from("/"),
		));
	}
	if !view.sidebar.folders.is_empty() {
		items.push(MenuItem::separator());
	}
	for folder in &view.sidebar.folders {
		items.push(move_to(
			MenuItem::new(folder.path.trim_start_matches('/'))
				.lead(Icon::Folder)
				.checked(current == folder.path),
			folder.path.clone(),
		));
	}
	Some(MenuItem::submenu(stencil_i18n::tr!("disasm.move_to_folder"), items).lead(Icon::Folder))
}

/// Asks, under `anchor`, for the name of a new folder inside `parent`, moving
/// `functions` into it.
pub fn new_folder(
	app: &mut Tern,
	id: u64,
	anchor: NodeId,
	parent: &str,
	functions: Vec<FunctionLink>,
) {
	let edit = FolderEdit::Create { parent: parent.to_owned(), functions };
	view_menus::name_function_folder(app, id, anchor, edit);
}

/// Context menu for the folder at `row` in the Functions navigator.
pub fn folder_row(app: &mut Tern, id: u64, row: NodeId, x: f32, y: f32, path: &str) {
	let (inside, renamed, deleted) = (path.to_owned(), path.to_owned(), path.to_owned());
	let items = vec![
		MenuItem::new(stencil_i18n::tr!("disasm.new_folder_inside"))
			.lead(Icon::FolderPlus)
			.on_click(move |doc: &mut Document| {
				let inside = inside.clone();
				crate::view::defer(doc, move |app| new_folder(app, id, row, &inside, Vec::new()));
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.rename"))
			.lead(Icon::Pen)
			.on_click(move |doc: &mut Document| {
				let path = renamed.clone();
				crate::view::defer(doc, move |app| {
					view_menus::name_function_folder(app, id, row, FolderEdit::Rename { path });
				});
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.delete_folder_keep_functions"))
			.lead(Icon::Trash)
			.danger()
			.on_click(move |doc: &mut Document| {
				let path = deleted.clone();
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::DeleteFunctionFolder { path });
				});
			}),
	];
	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a row in the Names sidebar tab
/// (`Shift+F4`).
pub fn name_row(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, name: String) {
	let ea_str = fmt_ea(app, id, ea);
	let bookmarked = is_bookmarked(app, id, ea);
	let name_for_rename = name.clone();
	let name_for_copy = name;

	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Decompile")
			.lead(Icon::Code)
			.keys("F5")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::jump_to(app, id, ea);
					open_decompile_at(app, id, ea, false);
				});
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("List xrefs from…")
			.lead(Icon::ArrowRight)
			.sub(chord_sub(DisasmChord::XrefsFrom))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, true))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::new("Show Call Graph")
			.lead(Icon::Diagram)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, ea, "both"))
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.rename"))
			.lead(Icon::Pen)
			.keys("N")
			.on_click(move |doc: &mut Document| {
				let name_for_rename = name_for_rename.clone();
				crate::view::defer(doc, move |app| {
					open_rename_for_ea(app, id, ea, Some(name_for_rename.clone()));
				});
			}),
		MenuItem::new("Set type…")
			.lead(Icon::Type)
			.keys("Y")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_set_type_for_ea(app, id, ea, None))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_bookmark"))
			.lead(Icon::Star)
			.keys("M")
			.checked(bookmarked)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
			}),
		MenuItem::separator(),
	];
	if !name_for_copy.is_empty() {
		items.push(MenuItem::new("Copy name").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let name_for_copy = name_for_copy.clone();
				crate::view::defer(doc, move |app| copy_text(app, &name_for_copy, "name"));
			},
		));
	}
	items.push(
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for an analysis Problem row in the
/// Problems sidebar tab.
pub fn problem_row(
	app: &mut Tern,
	id: u64,
	x: f32,
	y: f32,
	ea: u64,
	kind: String,
	description: String,
) {
	let ea_str = fmt_ea(app, id, ea);
	let detail = if kind.is_empty() {
		description.clone()
	} else if description.is_empty() {
		kind
	} else {
		format!("{kind}: {description}")
	};

	// Reanalyze program is the File menu's: it is not this problem's.
	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::separator(),
		MenuItem::new("Convert to Code")
			.lead(Icon::Code)
			.keys("C")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeCode { ea });
				});
			}),
		MenuItem::separator(),
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	];
	if !detail.is_empty() {
		items.push(MenuItem::new("Copy description").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let detail = detail.clone();
				crate::view::defer(doc, move |app| copy_text(app, &detail, "problem"));
			},
		));
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new("Undefine")
			.lead(Icon::Eraser)
			.keys("U")
			.danger()
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::Undefine { ea });
				});
			}),
	]);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a Segment row in the Segments sidebar
/// tab (`Shift+F7`).
pub fn segment_row(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, name: String) {
	let ea_str = fmt_ea(app, id, ea);
	let seg_range = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.sidebar
				.segments
				.iter()
				.find(|s| ea >= s.start_ea && ea < s.end_ea)
				.map(|s| (s.start_ea, s.end_ea))
		});
	let name_for_copy = name;

	// Rebase program is the Edit menu's (Segments): it is not this segment's.
	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::new("Edit…")
			.lead(Icon::Pen)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_edit_segment_modal(app, id, ea))
			}),
		MenuItem::new("Reanalyze")
			.lead(Icon::Refresh)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					let (start_ea, end_ea) = seg_range.map_or((None, None), |(s, e)| (Some(s), Some(e)));
					super::send_op(app, id, DisasmOp::Reanalyze { start_ea, end_ea });
				});
			}),
		MenuItem::separator(),
	];
	if !name_for_copy.is_empty() {
		items.push(MenuItem::new("Copy name").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let name_for_copy = name_for_copy.clone();
				crate::view::defer(doc, move |app| copy_text(app, &name_for_copy, "segment name"));
			},
		));
	}
	items.push(
		MenuItem::new(format!("Copy start address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a Type Library (`.til`) or FLIRT
/// Signature row in the Libs sidebar tab (`Shift+F11` / `Shift+F5`).
pub fn typelib_row(
	app: &mut Tern,
	id: u64,
	x: f32,
	y: f32,
	name: String,
	is_signature: bool,
	loaded: bool,
) {
	let name_for_action = name.clone();
	let name_for_copy = name;

	let primary_item = if is_signature {
		let label = if loaded {
			"Re-apply FLIRT signature"
		} else {
			"Apply FLIRT signature"
		};
		MenuItem::new(label)
			.lead(Icon::Shield)
			.checked(loaded)
			.on_click(move |doc: &mut Document| {
				let name_for_action = name_for_action.clone();
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::ApplySignature { name: name_for_action.clone() });
				});
			})
	} else {
		let label = if loaded {
			"Reload type library"
		} else {
			"Load type library"
		};
		MenuItem::new(label)
			.lead(Icon::Database)
			.checked(loaded)
			.on_click(move |doc: &mut Document| {
				let name_for_action = name_for_action.clone();
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::LoadTypeLib { name: name_for_action.clone() });
				});
			})
	};

	// Load C header file… is the File menu's: it is not this library's.
	let mut items = vec![
		primary_item,
		MenuItem::separator(),
		MenuItem::new("Refresh type libraries & signatures")
			.lead(Icon::Refresh)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::ListTypeLibs);
					super::send_op(app, id, DisasmOp::ListSignatures);
				});
			}),
	];
	if !name_for_copy.is_empty() {
		items.extend([
			MenuItem::separator(),
			MenuItem::new("Copy name")
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let name_for_copy = name_for_copy.clone();
					crate::view::defer(doc, move |app| copy_text(app, &name_for_copy, "library name"));
				}),
		]);
	}

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a string literal row in the
/// Navigator sidebar.
pub fn string_row(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, text: String) {
	let ea_str = fmt_ea(app, id, ea);
	let bookmarked = is_bookmarked(app, id, ea);

	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::separator(),
		build_strings_submenu(id, ea),
		MenuItem::new("Rename symbol…")
			.lead(Icon::Pen)
			.keys("N")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_rename_for_ea(app, id, ea, None))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_bookmark"))
			.lead(Icon::Star)
			.keys("M")
			.checked(bookmarked)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
			}),
		MenuItem::separator(),
	];
	if !text.is_empty() {
		items.push(MenuItem::new("Copy text").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let text = text.clone();
				crate::view::defer(doc, move |app| copy_text(app, &text, "string"));
			},
		));
	}
	items.push(
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a local type row in the Navigator
/// sidebar.
pub fn type_row(app: &mut Tern, id: u64, x: f32, y: f32, name: String, c_decl: Option<String>) {
	let cursor_ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(0, |v| v.cursor_ea);
	let cursor_str = fmt_ea(app, id, cursor_ea);
	let resolved_decl = c_decl.filter(|s| !s.trim().is_empty()).or_else(|| {
		app.stage
			.registered::<crate::view::disasm::DisasmView>(id)
			.and_then(|v| v.sidebar.selected_type.as_ref())
			.filter(|d| d.name == name && !d.c_decl.trim().is_empty())
			.map(|d| d.c_decl.clone())
	});

	let name_inspect = name.clone();
	let name_apply = name.clone();
	let name_struct = name.clone();
	let name_edit = name.clone();
	let name_copy = name.clone();
	let name_delete = name;

	let edit_decl = resolved_decl
		.clone()
		.unwrap_or_else(|| format!("struct {name_edit} {{\n\n}};"));

	// New local type… is the Types tab's +, Load C header file… the File
	// menu's: neither is this type's. Applying needs a cursor address.
	let mut items =
		vec![
			MenuItem::new("Inspect layout")
				.lead(Icon::Eye)
				.on_click(move |doc: &mut Document| {
					let name_inspect = name_inspect.clone();
					crate::view::defer(doc, move |app| {
						super::request_type_detail(app, id, name_inspect.clone());
					});
				}),
		];
	if cursor_ea != 0 {
		items.extend([
			MenuItem::new(format!("Apply type at {cursor_str}"))
				.lead(Icon::Type)
				.on_click(move |doc: &mut Document| {
					let name_apply = name_apply.clone();
					crate::view::defer(doc, move |app| {
						let target = fmt_ea(app, id, cursor_ea);
						super::send_op(app, id, DisasmOp::SetType { target, decl: name_apply.clone() });
					});
				}),
			MenuItem::new(format!("Declare struct variable at {cursor_str}"))
				.lead(Icon::Box)
				.on_click(move |doc: &mut Document| {
					let name_struct = name_struct.clone();
					crate::view::defer(doc, move |app| {
						super::send_op(app, id, DisasmOp::MakeDataEx {
							ea:          cursor_ea,
							kind:        DataKind::Struct,
							struct_name: Some(name_struct.clone()),
							count:       None,
						});
					});
				}),
		]);
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new("Edit C declaration…")
			.lead(Icon::Pen)
			.keys("Y")
			.on_click(move |doc: &mut Document| {
				let edit_decl = edit_decl.clone();
				let name_edit = name_edit.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::SetType {
						target:        name_edit.clone(),
						is_local_type: true,
						value:         edit_decl.clone(),
					});
				});
			}),
		MenuItem::separator(),
		MenuItem::new("Copy name")
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let name_copy = name_copy.clone();
				crate::view::defer(doc, move |app| copy_text(app, &name_copy, "type name"));
			}),
	]);

	if let Some(decl) = resolved_decl {
		items.push(
			MenuItem::new("Copy C declaration")
				.lead(Icon::FileCode)
				.on_click(move |doc: &mut Document| {
					let decl = decl.clone();
					crate::view::defer(doc, move |app| copy_text(app, &decl, "C declaration"));
				}),
		);
	}

	items.push(MenuItem::separator());
	items.push(MenuItem::new("Delete").lead(Icon::Trash).danger().on_click(
		move |doc: &mut Document| {
			let name_delete = name_delete.clone();
			crate::view::defer(doc, move |app| {
				super::send_op(app, id, DisasmOp::DeleteType { name: name_delete.clone() });
			});
		},
	));

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for an Import, Export, or generic symbol
/// row in the Navigator sidebar.
pub fn symbol_row(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, name: String) {
	let ea_str = fmt_ea(app, id, ea);
	let bookmarked = is_bookmarked(app, id, ea);
	let name_for_rename = name.clone();
	let name_for_copy = name;

	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Decompile")
			.lead(Icon::Code)
			.keys("F5")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::jump_to(app, id, ea);
					open_decompile_at(app, id, ea, false);
				});
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::new("Show Call Graph")
			.lead(Icon::Diagram)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, ea, "both"))
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("disasm.rename"))
			.lead(Icon::Pen)
			.keys("N")
			.on_click(move |doc: &mut Document| {
				let name_for_rename = name_for_rename.clone();
				crate::view::defer(doc, move |app| {
					open_rename_for_ea(app, id, ea, Some(name_for_rename.clone()));
				});
			}),
		MenuItem::new("Set type…")
			.lead(Icon::Type)
			.keys("Y")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_set_type_for_ea(app, id, ea, None))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_bookmark"))
			.lead(Icon::Star)
			.keys("M")
			.checked(bookmarked)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
			}),
		MenuItem::separator(),
	];
	if !name_for_copy.is_empty() {
		items.push(MenuItem::new("Copy name").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let name_for_copy = name_for_copy.clone();
				crate::view::defer(doc, move |app| copy_text(app, &name_for_copy, "symbol name"));
			},
		));
	}
	items.push(
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	);

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for a saved Bookmark row in the
/// Navigator sidebar.
pub fn bookmark_row(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64, note: String) {
	let ea_str = fmt_ea(app, id, ea);
	let note_for_edit = note.clone();

	let mut items = vec![
		MenuItem::new("Jump to")
			.lead(Icon::ArrowRight)
			.keys("enter")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::separator(),
		MenuItem::new("Edit note…")
			.lead(Icon::Pen)
			.sub(view_menus::spelled("alt+m"))
			.on_click(move |doc: &mut Document| {
				let note_for_edit = note_for_edit.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::BookmarkNote {
						ea,
						note: note_for_edit.clone(),
					});
				});
			}),
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	];

	if !note.trim().is_empty() {
		items.push(MenuItem::new("Copy note").lead(Icon::Copy).on_click(
			move |doc: &mut Document| {
				let note = note.clone();
				crate::view::defer(doc, move |app| copy_text(app, &note, "bookmark note"));
			},
		));
	}

	items.push(MenuItem::separator());
	items.push(MenuItem::new("Remove").lead(Icon::Trash).danger().on_click(
		move |doc: &mut Document| {
			crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
		},
	));

	view_menus::open_at(app, x, y, items);
}

/// Opens the right-click context menu for the horizontal address-space
/// Navigation Band at `ea`.
pub fn navband(app: &mut Tern, id: u64, x: f32, y: f32, ea: u64) {
	let ea_str = fmt_ea(app, id, ea);
	let bookmarked = is_bookmarked(app, id, ea);

	// The pressed address's actions; the entry point and Jump anywhere are
	// the ⋯ menu's Jump (and G).
	let items = vec![
		MenuItem::new(format!("Jump to {ea_str}"))
			.lead(Icon::ArrowRight)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::jump_to(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::new("List xrefs to…")
			.lead(Icon::Link)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, false))
			}),
		MenuItem::new("Xrefs tree")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "to"))
			}),
		MenuItem::new("Jump in Hex view")
			.lead(Icon::Binary)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_in_hex(app, id, ea))
			}),
		MenuItem::new(stencil_i18n::tr!("disasm.toggle_bookmark"))
			.lead(Icon::Star)
			.keys("M")
			.checked(bookmarked)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_bookmark(app, id, ea))
			}),
		MenuItem::separator(),
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
		MenuItem::new("Refresh navigation band")
			.lead(Icon::Refresh)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::submit_op(app, id, DisasmOp::NavBand { buckets: 512 }, PendingKind::NavBand);
				});
			}),
	];

	view_menus::open_at(app, x, y, items);
}

// ---------------------------------------------------------------------------
// Shared Submenu Builders
// ---------------------------------------------------------------------------

fn build_produce_file_submenu(app: &Tern, id: u64) -> MenuItem {
	let export_item = |label: &str, icon: Icon, kind: ExportKind| {
		let path = super::default_export_path(app, id, kind);
		MenuItem::new(label)
			.lead(icon)
			.on_click(move |doc: &mut Document| {
				let path = path.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::ExportFile { kind, path: path.clone() });
				});
			})
	};

	let items = vec![
		export_item("Export .asm file…", Icon::FileCode, ExportKind::Asm),
		export_item("Export .lst listing…", Icon::File, ExportKind::Lst),
		export_item("Export decompiled .c…", Icon::Code, ExportKind::C),
		export_item("Export C header .h…", Icon::Braces, ExportKind::Header),
		export_item("Export .map file…", Icon::Map, ExportKind::Map),
		MenuItem::separator(),
		export_item("Apply patches to executable…", Icon::Wrench, ExportKind::PatchedExe),
	];
	MenuItem::submenu("Produce file", items).lead(Icon::Download)
}

fn build_disasm_copy_submenu(
	ea_str: String,
	line_text: String,
	bytes_hex: String,
	token_text: Option<String>,
) -> MenuItem {
	let mut copy_items = Vec::with_capacity(4);
	copy_items.push(
		MenuItem::new(format!("Copy address ({ea_str})"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let ea_str = ea_str.clone();
				crate::view::defer(doc, move |app| copy_text(app, &ea_str, "address"));
			}),
	);
	if let Some(tok) = token_text.filter(|s| !s.trim().is_empty()) {
		let preview = truncate_preview(&tok, 24);
		copy_items.push(
			MenuItem::new(format!("Copy highlight/token \"{preview}\""))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let tok = tok.clone();
					crate::view::defer(doc, move |app| copy_text(app, &tok, "token"));
				}),
		);
	}
	if !line_text.trim().is_empty() {
		copy_items.push(
			MenuItem::new(stencil_i18n::tr!("disasm.copy_line"))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					let line_text = line_text.clone();
					crate::view::defer(doc, move |app| copy_text(app, &line_text, "line"));
				}),
		);
	}
	if !bytes_hex.trim().is_empty() {
		copy_items.push(MenuItem::new("Copy raw bytes").lead(Icon::Binary).on_click(
			move |doc: &mut Document| {
				let bytes_hex = bytes_hex.clone();
				crate::view::defer(doc, move |app| copy_text(app, &bytes_hex, "raw bytes"));
			},
		));
	}
	MenuItem::submenu("Copy", copy_items).lead(Icon::Copy)
}

fn build_xrefs_submenu(id: u64, ea: u64, target_ea: u64) -> MenuItem {
	let items = vec![
		MenuItem::new("List xrefs to…")
			.lead(Icon::ArrowLeft)
			.keys("X")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, target_ea, false))
			}),
		MenuItem::new("List xrefs from…")
			.lead(Icon::ArrowRight)
			.sub(chord_sub(DisasmChord::XrefsFrom))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_modal(app, id, ea, true))
			}),
		MenuItem::new("Xrefs tree (to)")
			.lead(Icon::Tree)
			.keys(&chord_label(DisasmChord::XrefsTree))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, target_ea, "to"))
			}),
		MenuItem::new("Xrefs tree (from)")
			.lead(Icon::Tree)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_xrefs_tree(app, id, ea, "from"))
			}),
		MenuItem::separator(),
		MenuItem::new("Call graph (callers & callees)")
			.lead(Icon::Diagram)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, target_ea, "both"))
			}),
		MenuItem::new("Callers graph")
			.lead(Icon::ArrowLeft)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, target_ea, "callers"))
			}),
		MenuItem::new("Callees graph")
			.lead(Icon::ArrowRight)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| open_call_graph(app, id, target_ea, "callees"))
			}),
	];
	MenuItem::submenu("Cross-references", items).lead(Icon::Link)
}

fn build_strings_submenu(id: u64, ea: u64) -> MenuItem {
	let encodings: [(&str, Option<&str>, StringEncoding); 9] = [
		("C / UTF-8 string", Some("A"), StringEncoding::C),
		("UTF-16 LE (Unicode)", None, StringEncoding::Utf16Le),
		("UTF-16 BE", None, StringEncoding::Utf16Be),
		("UTF-32 LE", None, StringEncoding::Utf32Le),
		("UTF-32 BE", None, StringEncoding::Utf32Be),
		("Pascal (1-byte length)", None, StringEncoding::Pascal1),
		("Pascal (2-byte length)", None, StringEncoding::Pascal2),
		("Pascal (4-byte length)", None, StringEncoding::Pascal4),
		("Delphi string", None, StringEncoding::Delphi),
	];

	let items: Vec<MenuItem> = encodings
		.into_iter()
		.map(|(label, key, encoding)| {
			let mut item = MenuItem::new(label).on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeStringEx { ea, encoding, length: None });
				});
			});
			if let Some(k) = key {
				item = item.keys(k);
			}
			item
		})
		.collect();

	MenuItem::submenu("Strings", items).lead(Icon::TextQuote)
}

fn build_convert_submenu(id: u64, ea: u64) -> MenuItem {
	let data_item = |label: &str, kind: DataKind| {
		MenuItem::new(label)
			.lead(Icon::Hash)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeDataEx {
						ea,
						kind,
						struct_name: None,
						count: None,
					});
				});
			})
	};

	let mut array_items = Vec::with_capacity(8);
	array_items.push(
		MenuItem::new("Custom array…")
			.lead(Icon::Bracket)
			.keys("*")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::MakeArray {
						ea,
						count_str: String::from("16"),
					});
				});
			}),
	);
	array_items.push(MenuItem::separator());
	for count in [4u32, 8, 16, 32, 64, 256] {
		array_items.push(MenuItem::new(format!("{count} elements")).on_click(
			move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeArray { ea, count });
				});
			},
		));
	}

	let items = vec![
		MenuItem::new("Code")
			.lead(Icon::Code)
			.keys("C")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeCode { ea });
				});
			}),
		MenuItem::new("Data cycle (1/2/4/8B)")
			.lead(Icon::Hash)
			.keys("D")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::make_data_cycle(app, id, ea))
			}),
		MenuItem::separator(),
		data_item("Byte (db)", DataKind::Byte),
		data_item("Word (dw)", DataKind::Word),
		data_item("Dword (dd)", DataKind::Dword),
		data_item("Qword (dq)", DataKind::Qword),
		data_item("Oword (xmmword)", DataKind::Oword),
		data_item("Float (32-bit)", DataKind::Float),
		data_item("Double (64-bit)", DataKind::Double),
		data_item("Align directive", DataKind::Align),
		MenuItem::new("Declare struct variable…")
			.lead(Icon::Box)
			.sub(chord_sub(DisasmChord::DeclareStructVar))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::DeclareStruct {
						ea,
						query: String::new(),
						selected: 0,
					});
				});
			}),
		MenuItem::separator(),
		build_strings_submenu(id, ea),
		MenuItem::submenu("Make array", array_items).lead(Icon::List),
		MenuItem::separator(),
		MenuItem::new("Undefine")
			.lead(Icon::Eraser)
			.keys("U")
			.danger()
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::Undefine { ea });
				});
			}),
	];
	MenuItem::submenu("Convert / Define", items).lead(Icon::Cpu)
}

fn build_operand_submenu(id: u64, ea: u64, op_index: u32) -> MenuItem {
	let op_item = |label: &str, key: Option<&str>, repr: OperandRepr| {
		let mut m = MenuItem::new(label).on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				super::send_op(app, id, DisasmOp::SetOperandReprEx {
					ea,
					op_index,
					repr,
					target: None,
					delta: None,
				});
			});
		});
		if let Some(k) = key {
			m = m.keys(k);
		}
		m
	};

	let items = vec![
		op_item("Hexadecimal", Some("Q"), OperandRepr::Hex),
		op_item("Decimal", Some("H"), OperandRepr::Decimal),
		op_item("Octal", None, OperandRepr::Octal),
		op_item("Binary", Some("B"), OperandRepr::Binary),
		op_item("Float", None, OperandRepr::Float),
		op_item("Character", Some("R"), OperandRepr::Char),
		MenuItem::separator(),
		op_item("Offset", Some("O"), OperandRepr::Offset),
		MenuItem::new("Struct offset…")
			.lead(Icon::Box)
			.keys("T")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::StructOffset {
						ea,
						op_index,
						query: String::new(),
						selected: 0,
						delta: 0,
					});
				});
			}),
		MenuItem::new("Enum constant…")
			.lead(Icon::List)
			.keys("M")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::EnumPicker {
						ea,
						op_index,
						query: String::new(),
						selected: 0,
					});
				});
			}),
		op_item("Stack variable", Some("K"), OperandRepr::StackVar),
		MenuItem::separator(),
		op_item("Toggle leading zeroes", Some("0"), OperandRepr::LeadingZeroes),
		op_item("Invert sign", Some("_"), OperandRepr::Negate),
		op_item("Bitwise NOT", Some("~"), OperandRepr::Invert),
		MenuItem::separator(),
		MenuItem::new("Manual operand…")
			.lead(Icon::Pen)
			.sub(view_menus::spelled("alt+f1"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::ManualOperand {
						ea,
						op_index,
						text: String::new(),
					});
				});
			}),
		op_item("Reset default", None, OperandRepr::Clear),
	];
	MenuItem::submenu("Operand type", items).lead(Icon::Sliders)
}

fn build_comments_submenu(id: u64, ea: u64) -> MenuItem {
	let items = vec![
		MenuItem::new("Regular comment…")
			.lead(Icon::Message)
			.keys(":")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_comment_modal(app, id, ea, "regular"))
			}),
		MenuItem::new("Repeatable comment…")
			.lead(Icon::Repeat)
			.keys(";")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_comment_modal(app, id, ea, "repeatable"))
			}),
		MenuItem::separator(),
		MenuItem::new("Anterior line…")
			.lead(Icon::ArrowUp)
			.keys("I")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_comment_modal(app, id, ea, "anterior"))
			}),
		MenuItem::new("Posterior line…")
			.lead(Icon::ArrowDown)
			.keys(&chord_label(DisasmChord::PosteriorComment))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_comment_modal(app, id, ea, "posterior"))
			}),
	];
	MenuItem::submenu("Comments", items).lead(Icon::Message)
}

fn build_functions_submenu(
	id: u64,
	ea: u64,
	func_ea: Option<u64>,
	reg_hint: Option<String>,
) -> MenuItem {
	let target_fea = func_ea.unwrap_or(ea);
	let reg_prefill = reg_hint.unwrap_or_default();

	let items = vec![
		MenuItem::new("Create function")
			.lead(Icon::Braces)
			.keys("P")
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::MakeFunction { ea });
				});
			}),
		MenuItem::new("Edit function…")
			.lead(Icon::Sliders)
			.sub(chord_sub(DisasmChord::EditFunction))
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_edit_function_modal(app, id, target_fea))
			}),
		MenuItem::new("Set function end")
			.lead(Icon::ArrowDown)
			.keys("E")
			.disabled(target_fea == 0 || ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::SetFuncEnd { ea: target_fea, end_ea: ea });
				});
			}),
		MenuItem::new("Delete function")
			.lead(Icon::Trash)
			.danger()
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::DeleteFunction { ea: target_fea });
				});
			}),
		MenuItem::separator(),
		MenuItem::new("Stack frame…")
			.lead(Icon::Stack)
			.sub(chord_sub(DisasmChord::StackFrame))
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_stack_frame(app, id))
			}),
		MenuItem::new("Rename register…")
			.lead(Icon::Tag)
			.keys("V")
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				let reg_prefill = reg_prefill.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::RenameRegister {
						func_ea: target_fea,
						reg:     reg_prefill.clone(),
						name:    String::new(),
					});
				});
			}),
		MenuItem::new("Set SP delta…")
			.lead(Icon::Hash)
			.disabled(target_fea == 0 || ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::SetSpDelta {
						func_ea: target_fea,
						ea,
						delta_str: String::from("0"),
					});
				});
			}),
		MenuItem::new("Set type…")
			.lead(Icon::Type)
			.keys("Y")
			.disabled(target_fea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_set_type_modal(app, id, target_fea))
			}),
	];
	MenuItem::submenu("Functions", items).lead(Icon::Braces)
}

fn build_segments_submenu(id: u64, ea: u64) -> MenuItem {
	let items = vec![
		MenuItem::new("Edit segment…")
			.lead(Icon::Pen)
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_edit_segment_modal(app, id, ea))
			}),
		MenuItem::new("Rebase program…")
			.lead(Icon::Rebase)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::RebaseProgram {
						delta_hex: String::from("0x0"),
					});
				});
			}),
	];
	MenuItem::submenu("Segments", items).lead(Icon::Layers)
}

fn build_patch_submenu(
	app: &Tern,
	id: u64,
	ea: u64,
	arch: &str,
	bytes_hex: String,
	revert_size: u32,
) -> MenuItem {
	let nops = nop_bytes_for_arch(arch, count_hex_bytes(&bytes_hex));
	let nop_label = if is_arm64_arch(arch) {
		"NOP instruction (ARM64)"
	} else {
		"NOP instruction (0x90)"
	};
	let apply_path = super::default_export_path(app, id, ExportKind::PatchedExe);
	let size = revert_size.max(1);

	let items = vec![
		MenuItem::new("Patch bytes…")
			.lead(Icon::Pen)
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				let bytes_hex = bytes_hex.clone();
				crate::view::defer(doc, move |app| open_patch_modal(app, id, ea, bytes_hex.clone()));
			}),
		MenuItem::new("Assemble instruction…")
			.lead(Icon::Cpu)
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::Assemble { ea, text: String::new() });
				});
			}),
		MenuItem::new(nop_label)
			.lead(Icon::Eraser)
			.danger()
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				let nops = nops.clone();
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::PatchBytes { ea, bytes: nops.clone() });
				});
			}),
		MenuItem::new(format!("Revert patch ({size}B)"))
			.lead(Icon::Revert)
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::RevertPatch { ea, size });
				});
			}),
		MenuItem::separator(),
		MenuItem::new("View patched bytes")
			.lead(Icon::List)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| show_drawer_tab(app, id, DrawerTab::Patches))
			}),
		MenuItem::new("Apply patches to file…")
			.lead(Icon::Download)
			.on_click(move |doc: &mut Document| {
				let apply_path = apply_path.clone();
				crate::view::defer(doc, move |app| {
					super::open_modal(app, id, ActiveModal::ExportFile {
						kind: ExportKind::PatchedExe,
						path: apply_path.clone(),
					});
				});
			}),
	];
	MenuItem::submenu("Patch program", items).lead(Icon::Wrench)
}

fn build_color_submenu(app: &Tern, id: u64, ea: u64) -> MenuItem {
	let cur_color = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| v.inspector.ea_info.as_ref().filter(|i| i.ea == ea))
		.and_then(|i| i.item_color);

	let mut items = Vec::with_capacity(COLOR_PRESETS.len() + 2);
	items.push(
		MenuItem::new("Clear color")
			.lead(Icon::Eraser)
			.checked(cur_color.is_none())
			.disabled(ea == 0)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::send_op(app, id, DisasmOp::SetItemColor { ea, color: None });
				});
			}),
	);
	items.push(MenuItem::separator());
	for (label, rgb) in COLOR_PRESETS {
		items.push(
			MenuItem::new(label)
				.lead(Icon::Palette)
				.checked(cur_color == Some(rgb))
				.disabled(ea == 0)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						super::send_op(app, id, DisasmOp::SetItemColor { ea, color: Some(rgb) });
					});
				}),
		);
	}
	MenuItem::submenu("Color instruction", items).lead(Icon::Palette)
}

fn build_search_items(app: &Tern, id: u64, reg_hint: Option<String>) -> Vec<MenuItem> {
	let backward = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.is_some_and(|v| v.search_backward);
	let dir_label = if backward {
		"Search direction: Up (backward)"
	} else {
		"Search direction: Down (forward)"
	};
	let reg_def = reg_hint.clone().unwrap_or_default();
	let reg_use = reg_hint.unwrap_or_default();

	vec![
		MenuItem::new("Text…")
			.lead(Icon::Search)
			.sub(chord_sub(DisasmChord::SearchText))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_search_modal(app, id, SearchKind::Text))
			}),
		MenuItem::new("Sequence of bytes…")
			.lead(Icon::Binary)
			.sub(chord_sub(DisasmChord::SearchBytes))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::open_search_modal(app, id, SearchKind::Bytes))
			}),
		MenuItem::new("Immediate value…")
			.lead(Icon::Hash)
			.sub(chord_sub(DisasmChord::SearchImmediate))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::open_search_modal(app, id, SearchKind::Immediate)
				})
			}),
		MenuItem::new("Repeat last search")
			.lead(Icon::Repeat)
			.sub(chord_sub(DisasmChord::FindNext))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::repeat_last_search(app, id, backward))
			}),
		MenuItem::separator(),
		MenuItem::new("Next code")
			.lead(Icon::Code)
			.sub(chord_sub(DisasmChord::FindNextCode))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Code, backward)
				})
			}),
		MenuItem::new("Next data")
			.lead(Icon::Hash)
			.sub(chord_sub(DisasmChord::FindNextData))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Data, backward)
				})
			}),
		MenuItem::new("Next explored")
			.lead(Icon::Eye)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Explored, backward);
				});
			}),
		MenuItem::new("Next unexplored")
			.lead(Icon::EyeOff)
			.sub(chord_sub(DisasmChord::FindNextUnexplored))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Unexplored, backward);
				});
			}),
		MenuItem::new("Next not-function")
			.lead(Icon::Braces)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::NotFunction, backward);
				});
			}),
		MenuItem::new("Next error")
			.lead(Icon::Warn)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Error, backward)
				})
			}),
		MenuItem::new("Next suspicious")
			.lead(Icon::Shield)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					super::find_next(app, id, FindNextKind::Suspicious, backward);
				});
			}),
		MenuItem::separator(),
		MenuItem::new(dir_label)
			.lead(if backward {
				Icon::ArrowUp
			} else {
				Icon::ArrowDown
			})
			.checked(backward)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.search_backward = !view.search_backward;
						let msg = if view.search_backward {
							"Search direction: Up (backward)"
						} else {
							"Search direction: Down (forward)"
						};
						stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, msg, "");
					}
					app.render();
				});
			}),
		MenuItem::separator(),
		MenuItem::new("Search highlight up")
			.lead(Icon::ArrowUp)
			.sub(view_menus::spelled("alt+up"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::search_highlight(app, id, true))
			}),
		MenuItem::new("Search highlight down")
			.lead(Icon::ArrowDown)
			.sub(view_menus::spelled("alt+down"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::search_highlight(app, id, false))
			}),
		MenuItem::new("Find register definition")
			.lead(Icon::ArrowUp)
			.sub(view_menus::spelled("shift+alt+up"))
			.on_click(move |doc: &mut Document| {
				let reg_def = reg_def.clone();
				crate::view::defer(doc, move |app| {
					super::find_reg_access(app, id, reg_def.clone(), true, true);
				});
			}),
		MenuItem::new("Find register use")
			.lead(Icon::ArrowDown)
			.sub(view_menus::spelled("shift+alt+down"))
			.on_click(move |doc: &mut Document| {
				let reg_use = reg_use.clone();
				crate::view::defer(doc, move |app| {
					super::find_reg_access(app, id, reg_use.clone(), false, false);
				});
			}),
	]
}

fn build_il_submenu(id: u64, func_ea: u64, il_levels: Vec<String>, active_il: &str) -> MenuItem {
	let il_items: Vec<MenuItem> = il_levels
		.into_iter()
		.map(|level| {
			let is_on = level.eq_ignore_ascii_case(active_il);
			let label = format_il_label(&level);
			MenuItem::new(label)
				.checked(is_on)
				.on_click(move |doc: &mut Document| {
					let level = level.clone();
					crate::view::defer(doc, move |app| {
						switch_il_level(app, id, func_ea, level.clone());
					});
				})
		})
		.collect();
	MenuItem::submenu("Switch IL level", il_items).lead(Icon::Layers)
}

fn build_layout_presets_submenu(app: &Tern, id: u64) -> MenuItem {
	let block = app.session.pane(id).and_then(Pane::disasm);
	let items: Vec<MenuItem> = LayoutPreset::ALL
		.into_iter()
		.map(|preset| {
			let active = block.is_some_and(|b| preset_matches(b, preset));
			MenuItem::new(preset.label())
				.checked(active)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::apply_layout_preset(app, id, preset))
				})
		})
		.collect();
	MenuItem::submenu("Layout presets", items).lead(Icon::Columns)
}

fn build_primary_surface_submenu(app: &Tern, id: u64) -> MenuItem {
	let active_primary = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or(StageSurface::Linear, |b| b.primary_surface);
	let items: Vec<MenuItem> = StageSurface::ALL
		.into_iter()
		.map(|surface| {
			MenuItem::new(surface.label())
				.lead(surface_icon(surface))
				.checked(active_primary == surface)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::set_primary_surface(app, id, surface))
				})
		})
		.collect();
	MenuItem::submenu("Primary surface", items).lead(Icon::Expand)
}

fn build_split_surface_submenu(app: &Tern, id: u64) -> MenuItem {
	let (split_open, active_split) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((false, StageSurface::Pseudo), |b| (b.split_open, b.split_surface));
	let items: Vec<MenuItem> = StageSurface::ALL
		.into_iter()
		.map(|surface| {
			MenuItem::new(surface.label())
				.lead(surface_icon(surface))
				.checked(split_open && active_split == surface)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::set_split_surface(app, id, surface))
				})
		})
		.collect();
	MenuItem::submenu("Split surface", items).lead(Icon::Split)
}

fn build_subviews_submenu(app: &Tern, id: u64) -> MenuItem {
	let (side_hidden, active_tab) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((false, SideTab::Functions), |b| (b.side_hidden, b.side_tab));

	let entries = [
		("Functions", Some(view_menus::spelled("shift+f3")), Icon::Braces, SideTab::Functions),
		("Names", Some(chord_sub(DisasmChord::OpenNames)), Icon::Tag, SideTab::Names),
		("Strings", Some(chord_sub(DisasmChord::OpenStrings)), Icon::TextQuote, SideTab::Strings),
		("Local Types", Some(chord_sub(DisasmChord::OpenTypes)), Icon::Type, SideTab::Types),
		("Imports", None, Icon::ArrowRight, SideTab::Imports),
		("Exports", None, Icon::ArrowLeft, SideTab::Exports),
		("Segments", Some(chord_sub(DisasmChord::OpenSegments)), Icon::Layers, SideTab::Segments),
		("Problems", Some(chord_sub(DisasmChord::OpenProblems)), Icon::Warn, SideTab::Problems),
		(
			"Type Libs & Signatures",
			Some(view_menus::spelled("shift+f11")),
			Icon::Database,
			SideTab::Libs,
		),
		("Bookmarks", None, Icon::Star, SideTab::Bookmarks),
	];

	let items: Vec<MenuItem> = entries
		.into_iter()
		.map(|(label, key, icon, tab)| {
			let mut item = MenuItem::new(label)
				.lead(icon)
				.checked(!side_hidden && active_tab == tab)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::set_side_tab(app, id, tab))
				});
			if let Some(k) = key {
				item = item.sub(k);
			}
			item
		})
		.collect();

	MenuItem::submenu("Open subviews", items).lead(Icon::Puzzle)
}

fn build_sidebar_mode_submenu(app: &Tern, id: u64) -> MenuItem {
	let mode = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or(SidebarMode::Full, DisasmBlock::side_mode);
	let mode_name = match mode {
		SidebarMode::Full => "Full",
		SidebarMode::Rail => "Rail",
		SidebarMode::Hidden => "Hidden",
	};

	let set_mode_item = |label: &str, target: SidebarMode| {
		MenuItem::new(label)
			.checked(mode == target)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(pane) = app.session.pane_mut(id)
						&& let Some(b) = pane.disasm_mut()
					{
						b.set_side_mode(target);
					}
					if let Some(view) = app
						.stage
						.registered_mut::<crate::view::disasm::DisasmView>(id)
					{
						view.sidebar.rev = view.sidebar.rev.wrapping_add(1);
					}
					app.render();
				});
			})
	};

	let items = vec![
		set_mode_item("Full sidebar", SidebarMode::Full),
		set_mode_item("Compact icon rail", SidebarMode::Rail),
		set_mode_item("Hidden", SidebarMode::Hidden),
		MenuItem::separator(),
		MenuItem::new("Cycle sidebar mode")
			.lead(Icon::DockLeft)
			.keys("[")
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::cycle_sidebar(app, id))
			}),
	];

	MenuItem::submenu(format!("Sidebar ({mode_name})"), items).lead(Icon::DockLeft)
}

fn build_drawer_submenu(app: &Tern, id: u64) -> MenuItem {
	let (drawer_open, active_tab) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((false, DrawerTab::Repl), |b| (b.drawer_open, b.drawer_tab));

	let tab_entries: [(&str, Icon, DrawerTab); 5] = [
		("REPL", Icon::Terminal, DrawerTab::Repl),
		("Output Log", Icon::List, DrawerTab::Log),
		("Patched Bytes", Icon::Wrench, DrawerTab::Patches),
		("Calculator", Icon::Sigma, DrawerTab::Calculator),
		("History", Icon::History, DrawerTab::History),
	];

	let mut items = Vec::with_capacity(7);
	items.push(
		MenuItem::new("Toggle bottom drawer")
			.lead(Icon::DockDown)
			.sub(view_menus::spelled("cmd+j"))
			.checked(drawer_open)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| super::toggle_drawer(app, id, None))
			}),
	);
	items.push(MenuItem::separator());
	for (label, icon, tab) in tab_entries {
		items.push(
			MenuItem::new(label)
				.lead(icon)
				.checked(drawer_open && active_tab == tab)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| show_drawer_tab(app, id, tab))
				}),
		);
	}

	MenuItem::submenu("Bottom drawer", items).lead(Icon::DockDown)
}

// ---------------------------------------------------------------------------
// Action & Formatting Helpers
// ---------------------------------------------------------------------------

fn current_edit_context(app: &Tern, id: u64) -> (u64, Option<u64>, u32, String, String, u32) {
	app.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(
			|| (0, None, 0, String::new(), String::new(), 1),
			|v| {
				let ea = v.cursor_ea;
				let row = v.linear.row(v.linear.selected_row).filter(|r| r.ea == ea);
				let bytes = row.map(|r| r.bytes.clone()).unwrap_or_default();
				let size = row
					.and_then(|r| (r.size > 0).then_some(r.size))
					.unwrap_or_else(|| count_hex_bytes(&bytes) as u32);
				let op_index = u32::from(v.hovered_op_index.unwrap_or(0));
				(ea, v.current_func_ea, op_index, v.meta.arch.clone(), bytes, size.max(1))
			},
		)
}

fn highlighted_reg(app: &Tern, id: u64) -> Option<String> {
	app.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.linear
				.highlight
				.as_deref()
				.and_then(|h| h.strip_prefix("reg:"))
				.map(str::to_owned)
		})
}

const fn surface_icon(surface: StageSurface) -> Icon {
	match surface {
		StageSurface::Linear => Icon::List,
		StageSurface::Graph => Icon::Flow,
		StageSurface::CallGraph => Icon::Diagram,
		StageSurface::Pseudo => Icon::Code,
		StageSurface::Hex => Icon::Binary,
	}
}

fn preset_matches(b: &DisasmBlock, preset: LayoutPreset) -> bool {
	match preset {
		LayoutPreset::Default => {
			b.primary_surface == StageSurface::Linear
				&& b.split_open
				&& b.split_surface == StageSurface::Pseudo
				&& !b.split_vertical
				&& !b.split_swapped
		},
		LayoutPreset::DisasmOnly => b.primary_surface == StageSurface::Linear && !b.split_open,
		LayoutPreset::GraphPseudo => {
			b.primary_surface == StageSurface::Graph
				&& b.split_open
				&& b.split_surface == StageSurface::Pseudo
				&& !b.split_vertical
				&& !b.split_swapped
		},
		LayoutPreset::PseudoOnly => b.primary_surface == StageSurface::Pseudo && !b.split_open,
		LayoutPreset::DisasmHex => {
			b.primary_surface == StageSurface::Linear
				&& b.split_open
				&& b.split_surface == StageSurface::Hex
				&& !b.split_vertical
				&& !b.split_swapped
		},
		LayoutPreset::GraphOnly => b.primary_surface == StageSurface::Graph && !b.split_open,
		LayoutPreset::HexOnly => b.primary_surface == StageSurface::Hex && !b.split_open,
	}
}

fn fmt_ea(app: &Tern, id: u64, ea: u64) -> String {
	app.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or_else(|| format!("0x{ea:x}"), |v| v.fmt_ea(ea))
}

fn is_bookmarked(app: &Tern, id: u64, ea: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_some_and(|b| b.bookmarks.iter().any(|m| m.ea == ea))
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
	let mut out = String::new();
	let mut count = 0usize;
	let mut prev_space = true;
	for ch in raw.chars() {
		let is_ws = ch.is_whitespace();
		if is_ws {
			if prev_space {
				continue;
			}
			prev_space = true;
		} else {
			prev_space = false;
		}
		if count >= max_chars {
			out.push('…');
			break;
		}
		out.push(if is_ws { ' ' } else { ch });
		count += 1;
	}
	out.trim_end().to_owned()
}

fn open_bookmark_note(app: &mut Tern, id: u64, ea: u64) {
	let existing = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.and_then(|b| {
			b.bookmarks
				.iter()
				.find(|m| m.ea == ea)
				.map(|m| m.note.clone())
		})
		.or_else(|| {
			app.stage
				.registered::<crate::view::disasm::DisasmView>(id)
				.and_then(|v| v.symbol_at(ea))
		})
		.unwrap_or_default();
	super::open_modal(app, id, ActiveModal::BookmarkNote { ea, note: existing });
}

fn open_rename_for_ea(app: &mut Tern, id: u64, ea: u64, fallback_name: Option<String>) {
	let (target, old_name) = match app.stage.registered::<crate::view::disasm::DisasmView>(id) {
		Some(v) => {
			let existing = v.symbol_at(ea).or(fallback_name).unwrap_or_default();
			(v.fmt_ea(ea), existing)
		},
		None => (format!("0x{ea:x}"), fallback_name.unwrap_or_default()),
	};
	super::open_modal(app, id, ActiveModal::Rename {
		target,
		lvar_func: None,
		old_name: old_name.clone(),
		value: old_name,
	});
}

fn open_set_type_for_ea(app: &mut Tern, id: u64, ea: u64, fallback_decl: Option<String>) {
	let (target, value) = match app.stage.registered::<crate::view::disasm::DisasmView>(id) {
		Some(v) => {
			let cur_ty = v
				.inspector
				.ea_info
				.as_ref()
				.filter(|i| i.ea == ea)
				.and_then(|i| i.ty.clone())
				.or(fallback_decl)
				.unwrap_or_default();
			(v.fmt_ea(ea), cur_ty)
		},
		None => (format!("0x{ea:x}"), fallback_decl.unwrap_or_default()),
	};
	super::open_modal(app, id, ActiveModal::SetType { target, is_local_type: false, value });
}

fn open_patch_modal(app: &mut Tern, id: u64, ea: u64, hex_input: String) {
	super::open_modal(app, id, ActiveModal::PatchBytes { ea, hex_input });
}

fn open_call_graph(app: &mut Tern, id: u64, ea: u64, dir: &str) {
	super::set_split_companion(app, id, SplitCompanion::CallGraph);
	super::request_call_graph(app, id, ea, 2, dir);
}

fn open_decompile_at(app: &mut Tern, id: u64, ea: u64, force_refresh: bool) {
	let (primary_surface, split_open, split_surface, il_level) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((StageSurface::Linear, false, StageSurface::Pseudo, None), |b| {
			(b.primary_surface, b.split_open, b.split_surface, b.il_level.clone())
		});
	let pseudo_visible = primary_surface == StageSurface::Pseudo
		|| (split_open && split_surface == StageSurface::Pseudo);
	if !pseudo_visible {
		super::set_split_surface(app, id, StageSurface::Pseudo);
	}
	let func_ea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map_or(ea, |v| {
			v.find_func_containing(ea)
				.or(v.current_func_ea)
				.unwrap_or(ea)
		});
	if func_ea != 0 && (force_refresh || !pseudo_visible) {
		if force_refresh {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::disasm::DisasmView>(id)
			{
				view.current_func_ea = Some(func_ea);
			}
			super::request_decompile_current(app, id, true);
		} else {
			super::request_decompile(app, id, func_ea, il_level);
			app.render();
		}
	}
}

fn switch_il_level(app: &mut Tern, id: u64, fallback_ea: u64, level: String) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.il_level = Some(level.clone());
	}
	let fea = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			v.pseudo
				.func
				.as_ref()
				.map(|f| f.func_ea)
				.or(v.current_func_ea)
				.or(Some(v.cursor_ea))
		})
		.unwrap_or(fallback_ea);
	if fea != 0 {
		super::request_decompile(app, id, fea, Some(level));
		app.render();
	}
}

fn show_in_hex(app: &mut Tern, id: u64, ea: u64) {
	let hex_visible = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_some_and(|b| b.visible_surfaces().3);
	if !hex_visible {
		super::set_split_surface(app, id, StageSurface::Hex);
	}
	super::jump_to(app, id, ea);
}

fn sync_in_disasm(app: &mut Tern, id: u64, ea: u64) {
	let disasm_visible = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_some_and(|b| {
			let (l, g, ..) = b.visible_surfaces();
			l || g
		});
	if !disasm_visible {
		super::set_split_surface(app, id, StageSurface::Linear);
	}
	super::sync_ea(app, id, ea);
}

fn jump_in_split_pane(app: &mut Tern, id: u64, target_ea: u64) {
	let (primary, split_open) = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.map_or((StageSurface::Linear, false), |b| (b.primary_surface, b.split_open));
	if !split_open {
		let companion = if primary == StageSurface::Pseudo {
			StageSurface::Linear
		} else {
			StageSurface::Pseudo
		};
		super::set_split_surface(app, id, companion);
	}
	super::jump_to(app, id, target_ea);
}

fn show_drawer_tab(app: &mut Tern, id: u64, tab: DrawerTab) {
	if let Some(pane) = app.session.pane_mut(id)
		&& let Some(b) = pane.disasm_mut()
	{
		b.drawer_open = true;
		b.drawer_tab = tab;
	}
	if tab == DrawerTab::Patches {
		super::submit_op(app, id, DisasmOp::PatchedBytes, PendingKind::PatchedBytes);
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		view.drawer.rev = view.drawer.rev.wrapping_add(1);
	}
	app.render();
}

fn collect_full_pseudocode(app: &Tern, id: u64) -> Option<String> {
	let func = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)?
		.pseudo
		.func
		.as_ref()?;
	let mut out = String::new();
	for (idx, line) in func.lines.iter().enumerate() {
		if idx > 0 {
			out.push('\n');
		}
		for tok in &line.tokens {
			out.push_str(&tok.text);
		}
	}
	(!out.is_empty()).then_some(out)
}

fn count_hex_bytes(bytes_hex: &str) -> usize {
	let nibbles = bytes_hex.bytes().filter(u8::is_ascii_hexdigit).count();
	(nibbles / 2).clamp(1, 16)
}

fn is_arm64_arch(arch: &str) -> bool {
	let lower = arch.to_ascii_lowercase();
	lower.contains("arm64") || lower.contains("aarch64")
}

fn nop_bytes_for_arch(arch: &str, byte_len: usize) -> Vec<u8> {
	if is_arm64_arch(arch) {
		let insns = (byte_len / 4).max(1);
		let mut out = Vec::with_capacity(insns * 4);
		for _ in 0..insns {
			out.extend_from_slice(&[0x1f, 0x20, 0x03, 0xd5]);
		}
		out
	} else {
		vec![0x90; byte_len.max(1)]
	}
}

fn format_il_label(raw: &str) -> String {
	match raw.to_ascii_lowercase().as_str() {
		"pseudocode" => String::from("Pseudocode"),
		"microcode" => String::from("Microcode"),
		"hlil" => String::from("HLIL"),
		"mlil" => String::from("MLIL"),
		"llil" => String::from("LLIL"),
		"decompiler" => String::from("Decompiler"),
		other => {
			let mut chars = other.chars();
			chars.next().map_or_else(String::new, |first| {
				format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
			})
		},
	}
}

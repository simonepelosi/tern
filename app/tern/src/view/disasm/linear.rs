//! Infinite-scroll Linear Disassembly surface for Tern's `DisasmBlock`.
//!
//! Renders a virtualized viewport over millions of virtual rows
//! (`LinearMetrics::total_rows`) by mounting only the visible slice
//! (`~(viewport_h / row_height) + 2` rows) inside a sub-row translated
//! `.da-linear-rows` layer, paired with kit's shared overlay scrollbar
//! ([`stencil_kit::Scrollbar`]). Supports per-operand click targeting,
//! Shift+Click / Shift+Arrow multi-line range selection with `⌘C` copy, user
//! item color tinting, and a breadcrumb pane header.

use std::{
	fmt::Write as _,
	hash::{Hash as _, Hasher as _},
	rc::Rc,
};

use stencil_color::Rgba;
use stencil_disasm::{DisasmLine, LinearRowKind, TokenKind};
use stencil_kit::{MenuItem, Scrollbar, ToastLevel};
use stencil_ui::{
	Document, EventKind, Key, NodeId, PointerButton, RetainedComponent, Tag, css::Transform, ui,
};
use tern_icons::Icon;

use super::{ActiveModal, DisasmView, LINEAR_PAGE_ROWS, LinearState};
use crate::{
	session::{
		Pane,
		disasm::{DisasmBlock, StageSurface},
	},
	view::{Tern, menus as view_menus},
};

/// Default row height in local CSS px when none is configured.
const DEFAULT_ROW_HEIGHT: f32 = 21.0;
/// Fallback viewport height in local CSS px before the first layout pass.
const DEFAULT_VIEWPORT_H: f32 = 520.0;
/// Extra rows rendered past the bottom edge for smooth sub-row gliding.
const OVERSCAN_ROWS: usize = 2;
/// Multiplier applied to discrete mouse-wheel deltas to match ~3 rows/notch.
const DISCRETE_WHEEL_SCALE: f64 = 1.4;

#[derive(Clone)]
enum LinearAct {
	SurfacePicker(NodeId),
	ToggleBytes,
	CloseSplit,
	XrefClick(u64),
	RowClick {
		row_idx: u64,
		row_ea:  u64,
		extend:  bool,
	},
	RowContext {
		row_idx: u64,
		row_ea:  u64,
		x:       f32,
		y:       f32,
	},
	Jump(u64),
	TokenClick {
		row_idx:  u64,
		row_ea:   u64,
		ident:    Option<String>,
		op_index: Option<u8>,
		extend:   bool,
	},
	TokenContext {
		row_idx:  u64,
		row_ea:   u64,
		ident:    Option<String>,
		op_index: Option<u8>,
		tok_text: String,
		target:   Option<u64>,
		x:        f32,
		y:        f32,
	},
}

#[derive(Clone)]
struct TokenData {
	op_index:  Option<u8>,
	text:      String,
	kind_cls:  &'static str,
	is_hl:     bool,
	is_lock:   bool,
	target:    Option<u64>,
	ident:     Option<String>,
	title:     Option<String>,
	clickable: bool,
}

#[derive(Clone)]
struct LineRowData {
	row_idx:       u64,
	ea:            u64,
	stamp:         u64,
	kind_cls:      &'static str,
	addr_kind_cls: &'static str,
	seg_prefix:    String,
	ea_hex:        String,
	in_sel:        bool,
	is_cur:        bool,
	patched:       bool,
	tint:          Option<Rgba>,
	bytes:         String,
	show_bytes:    bool,
	flow:          FlowIndicator,
	tokens:        Vec<TokenData>,
	comment:       Option<String>,
	xref:          Option<(String, String)>,
	target_ea:     Option<u64>,
}

#[derive(Clone)]
struct LoadingRowData {
	row_idx:    u64,
	stamp:      u64,
	seg_prefix: String,
	show_bytes: bool,
}

#[derive(Clone)]
enum LinearRowData {
	Line(LineRowData),
	Loading(LoadingRowData),
}

impl LinearRowData {
	fn project(&self) -> (u64, Option<u64>, Option<&LineRowData>, &Self) {
		match self {
			Self::Line(l) => (l.row_idx, Some(l.ea), Some(l), self),
			Self::Loading(l) => (l.row_idx, None, None, self),
		}
	}

	fn stamp(&self) -> u64 {
		match self {
			Self::Line(l) => l.stamp,
			Self::Loading(l) => l.stamp,
		}
	}
}

#[derive(Clone, Default)]
struct LinearProps {
	is_split:   bool,
	title_lbl:  String,
	title_tip:  String,
	show_bytes: bool,
	row_h:      f32,
	rows_y:     f32,
	total_rows: u64,
	rows:       Rc<Vec<LinearRowData>>,
}

struct LinearPane;

impl RetainedComponent for LinearPane {
	type Action = std::convert::Infallible;
	type Props<'a> = LinearProps;
	type State = LinearProps;

	fn mount(doc: &mut Document, parent: NodeId, props: LinearProps) -> (NodeId, LinearProps) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "da-linear");
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut LinearProps, props: LinearProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, p: &mut LinearProps) {
		ui!(patch doc, root =>
			<div class="da-linear" tabindex="0" aria-label="Linear Disassembly">
				<header class="da-pane-head" class:is-split={p.is_split} role="toolbar" aria-label="Disassembly controls">
					<button
						class="da-pane-title da-pane-switcher"
						class:is-switch={p.is_split}
						aria-haspopup={p.is_split.then_some("menu")}
						title={p.title_tip.clone()}
						on:pointerdown={|doc, ev| {
							if ev.button == PointerButton::Primary {
								doc.emit(ev.current, LinearAct::SurfacePicker(ev.current));
							}
						}}
					>
						<span class="da-pane-title-lbl">{p.title_lbl.clone()}</span>
						<span class="da-pane-chev" class:hidden={!p.is_split} aria-hidden="true">{"▾"}</span>
					</button>
					<span class="da-pane-spacer"/>
					<button
						class="btn sm quiet da-pane-act da-pane-toggle"
						class:on={p.show_bytes}
						aria-pressed={if p.show_bytes { "true" } else { "false" }}
						aria-label="Toggle raw instruction bytes"
						title="Toggle raw instruction bytes"
						on:click={LinearAct::ToggleBytes}
					><i:binary/></button>
					<button
						class="btn sm quiet da-pane-act da-pane-close"
						class:hidden={!p.is_split}
						aria-label={stencil_i18n::tr!("disasm.close_split_view")}
						title={stencil_i18n::tr!("disasm.close_split_view")}
						on:click={LinearAct::CloseSplit}
					><i:x/></button>
				</header>
				<div class="da-linear-body">
					<div class="da-linear-list">
						<div class="da-linear-rows" style:transform={Transform::translate_y(p.rows_y)}>
							if p.total_rows == 0 {
								<div class="da-linear-empty">{"No disassembly rows available"}</div>
							} else {
								for (row_idx, ea, line, row) in p.rows.iter().map(LinearRowData::project), key = row_idx {
									<div class={line.map_or_else(|| "da-row da-row-loading".to_owned(), |l| format!("da-row {}", l.kind_cls))}
										class:is-selected={line.is_some_and(|l| l.in_sel)}
										class:is-cur={line.is_some_and(|l| l.is_cur)}
										class:is-patched={line.is_some_and(|l| l.patched)}
										memo={(row.stamp(), ea, p.row_h.to_bits())}
										style:height={p.row_h} style:background-color={line.and_then(|l| l.tint)}
										on:click={move |doc, ev| {
											if let Some(row_ea) = ea {
												doc.emit(ev.current, LinearAct::RowClick { row_idx, row_ea, extend: ev.mods.shift });
											}
										}}
										on:pointerdown={move |doc, ev| {
											if ev.button == PointerButton::Secondary && let Some(row_ea) = ea {
												ev.stop();
												ev.prevent();
												doc.emit(ev.current, LinearAct::RowContext { row_idx, row_ea, x: ev.x, y: ev.y });
											}
										}}
										on:dblclick={move |doc, ev| {
											let target = line_at(doc, root, row_idx).and_then(|l| l.target_ea);
											if let Some(target) = target {
												doc.emit(ev.current, LinearAct::Jump(target));
											}
										}}>
										match row {
											LinearRowData::Loading(l) => {
												<span class="da-addr">
													<span class="da-addr-seg">{l.seg_prefix.clone()}</span>
													{"0x…"}
												</span>
												<span class="da-bytes" class:hidden={!l.show_bytes}/>
												<span class="da-flow"/>
												<span class="da-code"><span class="da-tok da-tok-comment">{stencil_i18n::tr!("disasm.loading")}</span></span>
												<span class="da-row-tail"/>
											},
											LinearRowData::Line(l) => {
												<span class={format!("da-addr {}", l.addr_kind_cls)}>
													<span class="da-addr-seg">{l.seg_prefix.clone()}</span>
													{l.ea_hex.clone()}
												</span>
												<span class="da-bytes" class:is-patched={l.patched} class:hidden={!l.show_bytes}>
													{if l.show_bytes { l.bytes.clone() } else { String::new() }}
												</span>
												<span
													class="da-flow"
													class:is-call={l.flow.is_call}
													class:is-cond={l.flow.is_cond}
													class:is-down={l.flow.is_down}
													class:is-up={l.flow.is_up}
													class:is-loop={l.flow.is_loop}
													class:is-target={l.flow.is_target}
												>{l.flow.glyph}</span>
												<span class="da-code">
													for (t_idx, tok, row_ea) in l.tokens.iter().enumerate().map(|(i, tok)| (i, tok, l.ea)), key = t_idx {
														<span
															class={format!("da-tok {}", tok.kind_cls)}
															class:is-hl={tok.is_hl}
															class:is-hl-lock={tok.is_lock}
															class:is-target={tok.target.is_some()}
															data-op-idx={tok.op_index.map(|i| i.to_string())}
															title={tok.title.clone()}
															on:click={move |doc, ev| {
																if let Some(tok) = line_at(doc, root, row_idx)
																	.and_then(|line| line.tokens.get(t_idx))
																	.filter(|t| t.clickable)
																{
																	ev.stop();
																	doc.emit(ev.current, LinearAct::TokenClick {
																		row_idx,
																		row_ea,
																		ident: tok.ident.clone(),
																		op_index: tok.op_index,
																		extend: ev.mods.shift,
																	});
																}
															}}
															on:pointerdown={move |doc, ev| {
																if ev.button == PointerButton::Secondary {
																	ev.stop();
																	ev.prevent();
																	if let Some(tok) = line_at(doc, root, row_idx)
																		.and_then(|line| line.tokens.get(t_idx))
																	{
																		doc.emit(ev.current, LinearAct::TokenContext {
																			row_idx,
																			row_ea,
																			ident: tok.ident.clone(),
																			op_index: tok.op_index,
																			tok_text: tok.text.clone(),
																			target: tok.target,
																			x: ev.x,
																			y: ev.y,
																		});
																	}
																}
															}}
															on:dblclick={move |doc, ev| {
																if let Some(target_ea) = line_at(doc, root, row_idx)
																	.and_then(|line| line.tokens.get(t_idx))
																	.and_then(|t| t.target)
																{
																	ev.stop();
																	doc.emit(ev.current, LinearAct::Jump(target_ea));
																}
															}}
														>{tok.text.clone()}</span>
													}
												</span>
												<span class="da-row-tail">
													if let Some(cmt) = &l.comment {
														<span class="da-comment">{cmt.clone()}</span>
													}
													if let Some((label, tip)) = &l.xref {
														<button class="da-xref-badge" title={tip.clone()} aria-label={tip.clone()}
															on:click={move |doc, ev| {
																ev.stop();
																if let Some(row_ea) = ea {
																	doc.emit(ev.current, LinearAct::XrefClick(row_ea));
																}
															}}>{label.clone()}</button>
													}
												</span>
											},
										}
									</div>
								}
							}
						</div>
					</div>
					<div class="kit-bar-host"/>
				</div>
			</div>
		);
	}
}

fn child_with_class(doc: &Document, parent: NodeId, class: &str) -> Option<NodeId> {
	doc.children(parent)
		.iter()
		.copied()
		.find(|&n| doc.has_class(n, class))
}

fn linear_root(doc: &Document, view: &DisasmView) -> Option<NodeId> {
	super::stage_surface_node(doc, view.root, "da-linear")
}

fn linear_parts(doc: &Document, root: NodeId) -> Option<(NodeId, NodeId)> {
	let body = child_with_class(doc, root, "da-linear-body")?;
	let list = child_with_class(doc, body, "da-linear-list")?;
	let bar_host = child_with_class(doc, body, "kit-bar-host")?;
	Some((list, bar_host))
}

fn line_at(doc: &Document, root: NodeId, row_idx: u64) -> Option<&LineRowData> {
	doc.component_state::<LinearPane>(root)?
		.rows
		.iter()
		.find_map(|r| match r {
			LinearRowData::Line(line) if line.row_idx == row_idx => Some(line),
			_ => None,
		})
}

/// Mounts the infinite-scroll linear disassembly surface under `parent`.
pub fn mount(ui: &mut Document, parent: NodeId, id: u64, state: &mut LinearState) {
	let root = ui.mount_component::<LinearPane>(parent, LinearProps::default());
	let (_, bar_host) = linear_parts(ui, root).expect("mounted linear pane");
	let bar = Scrollbar::mount(ui, bar_host).on_drag(ui, move |doc, top_row| {
		crate::view::defer(doc, move |app| on_rail_scroll(app, id, top_row));
	});
	state.scrollbar = Some(bar);

	if state.row_height <= 4.0 {
		state.row_height = DEFAULT_ROW_HEIGHT;
	}

	ui.on_action::<LinearAct>(root, move |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| match &act {
			LinearAct::SurfacePicker(btn) => {
				let is_split = app
					.session
					.pane(id)
					.and_then(Pane::disasm)
					.is_some_and(|b| b.split_open);
				if is_split {
					let rect = app.ui.rect(*btn).raw();
					open_surface_picker(app, id, rect.x, rect.y + rect.h);
				}
			},
			LinearAct::ToggleBytes => super::toggle_show_bytes(app, id),
			LinearAct::CloseSplit => super::close_split(app, id),
			LinearAct::XrefClick(ea) => super::open_xrefs_modal(app, id, *ea, false),
			LinearAct::RowClick { row_idx, row_ea, extend } => {
				select_row_and_sync(app, id, *row_idx, *row_ea, None, None, true, *extend, false);
			},
			LinearAct::RowContext { row_idx, row_ea, x, y } => {
				select_row_and_sync(app, id, *row_idx, *row_ea, None, None, false, false, true);
				let (line_text, bytes_hex, row_target) = app
					.stage
					.registered::<DisasmView>(id)
					.and_then(|v| {
						v.linear.row(*row_idx).map(|line| {
							let target = line
								.branch_to
								.or_else(|| line.tokens.iter().find_map(|t| t.target));
							(format_line_text(line, v), line.bytes.clone(), target)
						})
					})
					.unwrap_or_default();
				super::menus::disasm_row(
					app, id, *x, *y, *row_ea, &line_text, &bytes_hex, None, row_target, None,
				);
			},
			LinearAct::Jump(ea) => super::jump_to(app, id, *ea),
			LinearAct::TokenClick { row_idx, row_ea, ident, op_index, extend } => {
				select_row_and_sync(
					app,
					id,
					*row_idx,
					*row_ea,
					ident.clone(),
					*op_index,
					ident.is_none(),
					*extend,
					false,
				);
			},
			LinearAct::TokenContext { row_idx, row_ea, ident, op_index, tok_text, target, x, y } => {
				select_row_and_sync(
					app,
					id,
					*row_idx,
					*row_ea,
					ident.clone(),
					*op_index,
					false,
					false,
					true,
				);
				let (line_text, bytes_hex) = app
					.stage
					.registered::<DisasmView>(id)
					.and_then(|v| {
						v.linear
							.row(*row_idx)
							.map(|line| (format_line_text(line, v), line.bytes.clone()))
					})
					.unwrap_or_default();
				super::menus::disasm_row(
					app,
					id,
					*x,
					*y,
					*row_ea,
					&line_text,
					&bytes_hex,
					Some(tok_text.as_str()),
					*target,
					ident.as_deref(),
				);
			},
		});
		true
	});

	// Surface-local keyboard shortcuts (⌘C multi-line copy, Enter follow
	// label/data ref).
	ui.on(root, EventKind::KeyDown, move |doc, ev| {
		let Some(key_ev) = ev.as_key() else {
			return;
		};
		let mods = key_ev.mods;
		let key = key_ev.key.lowercase();
		if mods.primary && !mods.alt && !mods.secondary && !mods.shift && key == Key::Char('c') {
			ev.stop();
			ev.prevent();
			crate::view::defer(doc, move |app| {
				if app
					.stage
					.registered::<crate::view::disasm::DisasmView>(id)
					.is_some_and(|v| !matches!(v.modal, ActiveModal::None))
				{
					return;
				}
				copy_selection(app, id);
			});
			return;
		}
		if !mods.primary
			&& !mods.alt
			&& !mods.secondary
			&& !mods.shift
			&& key == Key::Enter
			&& doc
				.context::<super::keys::KeyScope>(ev.current)
				.is_some_and(|s| s.follows())
		{
			ev.stop();
			ev.prevent();
			crate::view::defer(doc, move |app| {
				if app
					.stage
					.registered::<crate::view::disasm::DisasmView>(id)
					.is_some_and(|v| !matches!(v.modal, ActiveModal::None))
				{
					return;
				}
				let _ = follow_row_target(app, id);
			});
		}
	});

	// Smooth vertical wheel scrolling across millions of virtual rows.
	ui.on(root, EventKind::Wheel, move |doc, ev| {
		let dy = ev.delta.y;
		if dy.abs() <= f32::EPSILON {
			return;
		}
		let precise = ev.precise;
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, move |app| on_wheel(app, id, dy, precise));
	});
}

/// Synchronizes the visible virtualized disassembly rows and scrollbar thumb.
pub fn sync(ui: &mut Document, view: &mut DisasmView, block: &DisasmBlock) {
	let Some(root) = linear_root(ui, view) else {
		return;
	};
	let Some((list, _)) = linear_parts(ui, root) else {
		return;
	};

	let row_h = effective_row_height(&view.linear);
	let rect = ui.rect_now(list).raw();
	let zoom = ui.node(list).style().computed.zoom().max(0.1);
	if rect.h > 1.0 {
		view.linear.viewport_h = rect.h / zoom;
		view.linear.viewport_w = rect.w / zoom;
	}
	let viewport_h = effective_viewport_h(&view.linear);
	let total = view.linear.metrics.total_rows;
	let max_top = max_top_row(total);
	view.linear.top_row = view.linear.top_row.clamp(0.0, max_top);
	if total > 0 && view.linear.selected_row >= total {
		view.linear.selected_row = total - 1;
	}

	let crumb = format_breadcrumb(view);
	let title_lbl = if block.split_open {
		String::from("Disassembly")
	} else {
		crumb.clone()
	};
	let title_tip = if block.split_open {
		if crumb == "Disassembly" {
			String::from("Switch surface in this pane")
		} else {
			format!("Switch surface in this pane · {crumb}")
		}
	} else {
		crumb
	};

	let sub_px = (view.linear.top_row.fract() as f32) * row_h;
	let first_row = view.linear.top_row.floor().max(0.0) as u64;
	let visible_count = visible_row_count(viewport_h, row_h);
	let rows = Rc::new(build_visible_rows(view, block, first_row, visible_count));

	ui.patch_component::<LinearPane>(root, LinearProps {
		is_split: block.split_open,
		title_lbl,
		title_tip,
		show_bytes: block.show_bytes,
		row_h,
		rows_y: (-sub_px * 100.0).round_ties_even() / 100.0,
		total_rows: total,
		rows,
	});
	if let Some(bar) = view.linear.scrollbar {
		let vis_rows = f64::from((viewport_h / row_h).max(1.0));
		bar.set_view(ui, vis_rows, total as f64, view.linear.top_row);
	}
}

/// Copies the active multi-line EA selection (or current selected row) as
/// formatted assembly text to the system clipboard with a confirmation toast.
pub fn copy_selection(app: &mut Tern, id: u64) {
	let show_bytes = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_none_or(|b| b.show_bytes);

	let (text, line_count) = {
		let Some(view) = app.stage.registered::<crate::view::disasm::DisasmView>(id) else {
			return;
		};
		let mut rows: Vec<&DisasmLine> = if let Some(anchor) = view.linear_sel_anchor
			&& view.cursor_ea != 0
		{
			let lo = anchor.min(view.cursor_ea);
			let hi = anchor.max(view.cursor_ea);
			let mut matched: Vec<&DisasmLine> = view
				.linear
				.pages
				.values()
				.flat_map(|page| page.iter())
				.filter(|r| r.ea != 0 && r.ea >= lo && r.ea <= hi)
				.collect();
			matched.sort_by_key(|r| r.row_idx);
			matched.dedup_by_key(|r| r.row_idx);
			matched
		} else {
			Vec::new()
		};

		if rows.is_empty() {
			if let Some(cur) = view.linear.row(view.linear.selected_row) {
				rows.push(cur);
			} else if view.cursor_ea != 0
				&& let Some(cur) = view
					.linear
					.pages
					.values()
					.flat_map(|page| page.iter())
					.find(|r| r.ea == view.cursor_ea)
			{
				rows.push(cur);
			}
		}

		if rows.is_empty() {
			return;
		}

		let mut out = String::new();
		for (i, line) in rows.iter().enumerate() {
			if i > 0 {
				out.push('\n');
			}
			let addr = format_row_addr(&line.seg, line.ea, view.meta.bitness);
			let body = format_line_text(line, view);
			if show_bytes && !line.bytes.is_empty() {
				let _ = write!(out, "{addr}  {:<24}  {body}", line.bytes);
			} else if !body.is_empty() {
				let _ = write!(out, "{addr}  {body}");
			} else {
				out.push_str(&addr);
			}
		}
		(out, rows.len())
	};

	if text.is_empty() {
		return;
	}
	let first_line = text.lines().next().unwrap_or("");
	let preview = if first_line.chars().count() > 48 {
		let s: String = first_line.chars().take(47).collect();
		format!("{s}…")
	} else {
		first_line.to_owned()
	};
	let title = if line_count == 1 {
		String::from("Copied assembly line")
	} else {
		format!("Copied {line_count} assembly lines")
	};
	app.ui.copy(text);
	stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, &title, &preview);
}

/// Scrolls the linear viewport so `row_idx` is selected and visible (or
/// centered).
pub fn scroll_to_row(ui: &mut Document, view: &mut DisasmView, row_idx: u64, center: bool) {
	if let Some((list, ..)) = linear_root(ui, view).and_then(|root| linear_parts(ui, root)) {
		let rect = ui.rect_now(list).raw();
		let zoom = ui.node(list).style().computed.zoom().max(0.1);
		if rect.h > 1.0 {
			view.linear.viewport_h = rect.h / zoom;
			view.linear.viewport_w = rect.w / zoom;
		}
	}

	let total = view.linear.metrics.total_rows;
	if total == 0 {
		view.linear.selected_row = 0;
		view.linear.top_row = 0.0;
		return;
	}

	let clamped = row_idx.min(total - 1);
	view.linear.selected_row = clamped;

	let row_h = effective_row_height(&view.linear);
	let viewport_h = effective_viewport_h(&view.linear);
	let vis = f64::from((viewport_h / row_h).max(1.0));
	let max_top = max_top_row(total);

	if center {
		let target = (clamped as f64 - (vis - 1.0) * 0.5).clamp(0.0, max_top);
		view.linear.top_row = target;
	} else {
		let r = clamped as f64;
		if r < view.linear.top_row {
			view.linear.top_row = r;
		} else if r >= view.linear.top_row + (vis - 1.0).max(1.0) {
			view.linear.top_row = (r - (vis - 2.0).max(1.0)).clamp(0.0, max_top);
		}
	}
	view.linear.top_row = view.linear.top_row.clamp(0.0, max_top);
}

/// Moves the linear disassembly row selection by `delta` rows and synchronizes
/// EA.
pub fn step_row(app: &mut Tern, id: u64, delta: i64) {
	let target_ea = {
		let Some(view) = app
			.stage
			.registered_mut::<crate::view::disasm::DisasmView>(id)
		else {
			return;
		};
		let total = view.linear.metrics.total_rows;
		if total == 0 {
			return;
		}
		let max_row = total - 1;
		let next = if delta >= 0 {
			view
				.linear
				.selected_row
				.saturating_add(delta as u64)
				.min(max_row)
		} else {
			view
				.linear
				.selected_row
				.saturating_sub(delta.unsigned_abs())
		};
		scroll_to_row(&mut app.ui, view, next, false);
		view.linear.row(next).map(|r| r.ea).filter(|&ea| ea != 0)
	};

	ensure_visible_pages(app, id);

	if let Some(ea) = target_ea {
		super::sync_ea(app, id, ea);
	} else {
		app.render();
	}
}

// ---------------------------------------------------------------------------
// Input handlers & page prefetching
// ---------------------------------------------------------------------------

fn follow_row_target(app: &mut Tern, id: u64) -> bool {
	let target = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.and_then(|v| {
			let line = v.linear.row(v.linear.selected_row)?;
			line
				.branch_to
				.or_else(|| line.tokens.iter().find_map(|t| t.target))
		});
	let Some(dst) = target else {
		return false;
	};
	super::jump_to(app, id, dst);
	true
}

fn on_wheel(app: &mut Tern, id: u64, delta_y: f32, precise: bool) {
	let list_node = app
		.stage
		.registered::<DisasmView>(id)
		.and_then(|v| linear_root(&app.ui, v))
		.and_then(|root| linear_parts(&app.ui, root))
		.map(|(list, ..)| list);
	let zoom = list_node.map_or(1.0, |n| app.ui.zoom_of(n).at_least(0.1).factor());

	let changed = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		if let Some(list) = list_node {
			let rect = app.ui.rect_now(list).raw();
			if rect.h > 1.0 {
				view.linear.viewport_h = rect.h / zoom;
				view.linear.viewport_w = rect.w / zoom;
			}
		}
		let total = view.linear.metrics.total_rows;
		if total <= 1 {
			false
		} else {
			let row_px = f64::from(effective_row_height(&view.linear) * zoom).max(1.0);
			let scale = if precise { 1.0 } else { DISCRETE_WHEEL_SCALE };
			let delta_rows = f64::from(delta_y) / row_px * scale;
			let max_top = max_top_row(total);
			let next = (view.linear.top_row + delta_rows).clamp(0.0, max_top);
			let moved = (next - view.linear.top_row).abs() > 1e-6;
			view.linear.top_row = next;
			moved
		}
	} else {
		false
	};

	if changed {
		if let Some(bar) = app
			.stage
			.registered::<DisasmView>(id)
			.and_then(|v| v.linear.scrollbar)
		{
			bar.flash(&mut app.ui);
		}
		ensure_visible_pages(app, id);
		app.render();
	}
}

fn on_rail_scroll(app: &mut Tern, id: u64, top_row: f64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		let max_top = max_top_row(view.linear.metrics.total_rows);
		view.linear.top_row = top_row.clamp(0.0, max_top);
	}
	ensure_visible_pages(app, id);
	app.render();
}

/// Requests all pages overlapping the visible viewport plus one prefetch page
/// above & below.
fn ensure_visible_pages(app: &mut Tern, id: u64) {
	let Some((first_page, last_page, total_rows)) = app
		.stage
		.registered::<crate::view::disasm::DisasmView>(id)
		.map(|v| {
			let row_h = effective_row_height(&v.linear);
			let vp_h = effective_viewport_h(&v.linear);
			let first_row = v.linear.top_row.floor().max(0.0) as u64;
			let vis = visible_row_count(vp_h, row_h) as u64;
			let fp = first_row / LINEAR_PAGE_ROWS;
			let lp = first_row.saturating_add(vis) / LINEAR_PAGE_ROWS;
			(fp, lp, v.linear.metrics.total_rows)
		})
	else {
		return;
	};
	if total_rows == 0 {
		return;
	}
	let max_page = (total_rows - 1) / LINEAR_PAGE_ROWS;
	let start_page = first_page.saturating_sub(1);
	let end_page = last_page.saturating_add(1).min(max_page);
	for page in start_page..=end_page {
		super::request_linear_page(app, id, page);
	}
}

// ---------------------------------------------------------------------------
// Virtualized row rendering
// ---------------------------------------------------------------------------

fn build_visible_rows(
	view: &DisasmView,
	block: &DisasmBlock,
	first_row: u64,
	visible_count: usize,
) -> Vec<LinearRowData> {
	let total = view.linear.metrics.total_rows;
	if total == 0 {
		return Vec::new();
	}
	let end_row = first_row.saturating_add(visible_count as u64).min(total);
	let show_bytes = block.show_bytes;
	let mut out = Vec::with_capacity((end_row - first_row) as usize);
	for row_idx in first_row..end_row {
		if let Some(line) = view.linear.row(row_idx) {
			out.push(LinearRowData::Line(build_line_row(row_idx, line, view, show_bytes)));
		} else {
			out.push(LinearRowData::Loading(build_loading_row(row_idx, view, show_bytes)));
		}
	}
	out
}

fn build_line_row(
	row_idx: u64,
	line: &DisasmLine,
	view: &DisasmView,
	show_bytes: bool,
) -> LineRowData {
	let in_sel = if let Some(anchor) = view.linear_sel_anchor
		&& line.ea != 0
		&& view.cursor_ea != 0
	{
		let lo = anchor.min(view.cursor_ea);
		let hi = anchor.max(view.cursor_ea);
		line.ea >= lo && line.ea <= hi
	} else {
		row_idx == view.linear.selected_row
	};
	let is_cur = line.ea != 0 && line.ea == view.cursor_ea;
	let kind_cls = row_kind_class(line.kind);
	let addr_kind_cls = addr_kind_class(line.kind);
	let (seg_prefix, ea_hex) = split_row_addr(&line.seg, line.ea, view.meta.bitness);
	let flow = flow_indicator(line);

	let mut tokens = Vec::new();
	if !line.tokens.is_empty() {
		for tok in &line.tokens {
			let is_active_hl = tok
				.ident
				.as_deref()
				.is_some_and(|ident| view.linear.highlight.as_deref() == Some(ident));
			let is_locked_hl = tok
				.ident
				.as_deref()
				.is_some_and(|ident| view.linear.locked_highlights.iter().any(|l| l == ident));
			let title = tok
				.target
				.map(|target_ea| format!("Double-click to jump to {}", view.fmt_ea(target_ea)));
			let clickable =
				tok.ident.is_some() || tok.op_index.is_some() || !tok.text.trim().is_empty();
			tokens.push(TokenData {
				op_index: tok.op_index,
				text: tok.text.clone(),
				kind_cls: token_kind_class(tok.kind),
				is_hl: is_active_hl || is_locked_hl,
				is_lock: is_locked_hl,
				target: tok.target,
				ident: tok.ident.clone(),
				title,
				clickable,
			});
		}
	} else {
		build_fallback_tokens(line, view, &mut tokens);
	}

	let comment = line.comment.as_ref().filter(|c| !c.is_empty()).map(|c| {
		if c.starts_with(';') {
			c.clone()
		} else {
			format!("; {c}")
		}
	});

	let xref = (line.xref_count > 0).then(|| {
		let label = format!("← {}", line.xref_count);
		let tip = if line.xref_count == 1 {
			String::from("1 cross-reference (X)")
		} else {
			format!("{} cross-references (X)", line.xref_count)
		};
		(label, tip)
	});

	let target_ea = line
		.branch_to
		.or_else(|| line.tokens.iter().find_map(|t| t.target));

	let mut h = stencil_hash::hasher();
	row_idx.hash(&mut h);
	line.ea.hash(&mut h);
	in_sel.hash(&mut h);
	is_cur.hash(&mut h);
	line.patched.hash(&mut h);
	line.color.hash(&mut h);
	show_bytes.hash(&mut h);
	view.meta.bitness.hash(&mut h);
	line.bytes.hash(&mut h);
	comment.hash(&mut h);
	line.xref_count.hash(&mut h);
	view.linear.highlight.hash(&mut h);
	view.linear.locked_highlights.hash(&mut h);
	tokens.len().hash(&mut h);
	for t in &tokens {
		t.text.hash(&mut h);
		t.is_hl.hash(&mut h);
		t.is_lock.hash(&mut h);
		t.target.hash(&mut h);
	}
	let stamp = h.finish();

	LineRowData {
		row_idx,
		ea: line.ea,
		stamp,
		kind_cls,
		addr_kind_cls,
		seg_prefix,
		ea_hex,
		in_sel,
		is_cur,
		patched: line.patched,
		tint: line.color.map(|rgb| Rgba::from_u32(rgb).with_alpha(0.14)),
		bytes: line.bytes.clone(),
		show_bytes,
		flow,
		tokens,
		comment,
		xref,
		target_ea,
	}
}

fn build_fallback_tokens(line: &DisasmLine, view: &DisasmView, out: &mut Vec<TokenData>) {
	let (kind_cls, text) = match line.kind {
		LinearRowKind::SegmentHeader => {
			let range = view
				.linear
				.metrics
				.segments
				.iter()
				.find(|s| s.name == line.seg)
				.map_or_else(
					|| {
						if line.seg.is_empty() {
							view.fmt_ea(line.ea)
						} else {
							format!("{}  {}", line.seg, view.fmt_ea(line.ea))
						}
					},
					|s| format!("{}  {}..{}", s.name, view.fmt_ea(s.start_ea), view.fmt_ea(s.end_ea)),
				);
			("da-tok-dir", range)
		},
		LinearRowKind::FunctionHeader => {
			let name = line
				.label
				.clone()
				.unwrap_or_else(|| format!("sub_{:x}", line.ea));
			("da-tok-sym", name)
		},
		LinearRowKind::Label => {
			let label = match &line.label {
				Some(lbl) if lbl.ends_with(':') => lbl.clone(),
				Some(lbl) => format!("{lbl}:"),
				None => format!("loc_{:x}:", line.ea),
			};
			("da-tok-label", label)
		},
		LinearRowKind::Folded => ("da-tok-comment", format!("… 0x{:x} bytes unexplored", line.size)),
		LinearRowKind::Blank => return,
		LinearRowKind::Anterior
		| LinearRowKind::Posterior
		| LinearRowKind::Instruction
		| LinearRowKind::Data => match &line.label {
			Some(lbl) => ("da-tok-plain", lbl.clone()),
			None => return,
		},
	};
	out.push(TokenData {
		op_index: None,
		text,
		kind_cls,
		is_hl: false,
		is_lock: false,
		target: None,
		ident: None,
		title: None,
		clickable: false,
	});
}

fn build_loading_row(row_idx: u64, view: &DisasmView, show_bytes: bool) -> LoadingRowData {
	let seg_prefix = view
		.linear
		.metrics
		.segments
		.iter()
		.find(|s| row_idx >= s.start_row && row_idx < s.start_row.saturating_add(s.row_count))
		.map_or_else(String::new, |s| format!("{}:", s.name));
	let stamp = stencil_hash::hash(("loading", row_idx, &seg_prefix, show_bytes));
	LoadingRowData { row_idx, stamp, seg_prefix, show_bytes }
}

#[allow(clippy::too_many_arguments)]
fn select_row_and_sync(
	app: &mut Tern,
	id: u64,
	row_idx: u64,
	row_ea: u64,
	highlight_ident: Option<String>,
	op_index: Option<u8>,
	clear_if_none: bool,
	extend_sel: bool,
	preserve_sel_if_inside: bool,
) {
	let should_clear = if let Some(view) = app
		.stage
		.registered_mut::<crate::view::disasm::DisasmView>(id)
	{
		let prev_ea = view.cursor_ea;
		view.linear.selected_row = row_idx;
		view.hovered_op_index = op_index;

		if extend_sel {
			if view.linear_sel_anchor.is_none() {
				let anchor = if prev_ea != 0 { prev_ea } else { row_ea };
				if anchor != 0 {
					view.linear_sel_anchor = Some(anchor);
				}
			}
		} else if preserve_sel_if_inside {
			let in_existing = view.linear_sel_anchor.is_some_and(|anchor| {
				row_ea != 0
					&& prev_ea != 0
					&& row_ea >= anchor.min(prev_ea)
					&& row_ea <= anchor.max(prev_ea)
			});
			if !in_existing {
				view.linear_sel_anchor = None;
			}
		} else {
			view.linear_sel_anchor = None;
		}

		let focus_target = linear_root(&app.ui, view).unwrap_or(view.root);
		let had_hl = view.linear.highlight.is_some();
		app.ui.focus(focus_target);
		clear_if_none && had_hl
	} else {
		return;
	};

	if let Some(ident) = highlight_ident {
		super::set_highlight(app, id, Some(ident));
	} else if should_clear {
		super::set_highlight(app, id, None);
	}

	if row_ea != 0 {
		super::sync_ea(app, id, row_ea);
	} else {
		app.render();
	}
}

// ---------------------------------------------------------------------------
// Scrollbar, breadcrumb, hashing, and formatting helpers
// ---------------------------------------------------------------------------

fn open_surface_picker(app: &mut Tern, id: u64, x: f32, y: f32) {
	let in_split_slot = app
		.session
		.pane(id)
		.and_then(Pane::disasm)
		.is_some_and(|b| b.split_open && b.split_surface == StageSurface::Linear);
	let items: Vec<MenuItem> = StageSurface::ALL
		.into_iter()
		.map(|surface| {
			let is_cur = surface == StageSurface::Linear;
			let mut item = MenuItem::new(surface.label()).checked(is_cur);
			item = item.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if in_split_slot {
						super::set_split_surface(app, id, surface);
					} else {
						super::set_primary_surface(app, id, surface);
					}
				});
			});
			item
		})
		.collect();
	view_menus::open_at(app, x, y, items);
}

fn format_breadcrumb(view: &DisasmView) -> String {
	let seg = view
		.sidebar
		.segments
		.iter()
		.find(|s| view.cursor_ea >= s.start_ea && view.cursor_ea < s.end_ea)
		.map(|s| s.name.as_str())
		.filter(|s| !s.is_empty());
	let func = view
		.inspector
		.ea_info
		.as_ref()
		.and_then(|i| i.func_name.as_deref())
		.filter(|s| !s.is_empty())
		.or_else(|| {
			view.current_func_ea.and_then(|fea| {
				view
					.sidebar
					.functions
					.iter()
					.find(|f| f.ea == fea)
					.map(|f| f.name.as_str())
			})
		});
	match (seg, func) {
		(Some(s), Some(f)) => format!("{s} › {f}"),
		(Some(s), None) => s.to_owned(),
		(None, Some(f)) => f.to_owned(),
		(None, None) => String::from("Disassembly"),
	}
}

const fn row_kind_class(kind: LinearRowKind) -> &'static str {
	match kind {
		LinearRowKind::SegmentHeader => "da-row-seg",
		LinearRowKind::FunctionHeader => "da-row-func",
		LinearRowKind::Anterior | LinearRowKind::Posterior => "da-row-comment",
		LinearRowKind::Label => "da-row-label",
		LinearRowKind::Instruction => "da-row-insn",
		LinearRowKind::Data => "da-row-data",
		LinearRowKind::Folded => "da-row-folded",
		LinearRowKind::Blank => "da-row-blank",
	}
}

const fn addr_kind_class(kind: LinearRowKind) -> &'static str {
	match kind {
		LinearRowKind::Instruction | LinearRowKind::FunctionHeader => "da-addr-code",
		LinearRowKind::Data | LinearRowKind::Folded => "da-addr-data",
		LinearRowKind::Label
		| LinearRowKind::SegmentHeader
		| LinearRowKind::Anterior
		| LinearRowKind::Posterior
		| LinearRowKind::Blank => "da-addr-label",
	}
}

const fn token_kind_class(kind: TokenKind) -> &'static str {
	match kind {
		TokenKind::Plain => "da-tok-plain",
		TokenKind::Mnemonic => "da-tok-mnemonic",
		TokenKind::BranchMnemonic => "da-tok-branch",
		TokenKind::Register => "da-tok-reg",
		TokenKind::Immediate => "da-tok-imm",
		TokenKind::Address => "da-tok-addr",
		TokenKind::Symbol => "da-tok-sym",
		TokenKind::Import => "da-tok-import",
		TokenKind::StringLit => "da-tok-str",
		TokenKind::Variable => "da-tok-var",
		TokenKind::Keyword => "da-tok-kw",
		TokenKind::TypeName => "da-tok-type",
		TokenKind::Field => "da-tok-field",
		TokenKind::Comment => "da-tok-comment",
		TokenKind::Label => "da-tok-label",
		TokenKind::Directive => "da-tok-dir",
		TokenKind::Punctuation => "da-tok-punct",
	}
}

#[derive(Clone, Copy)]
struct FlowIndicator {
	glyph:     &'static str,
	is_call:   bool,
	is_cond:   bool,
	is_down:   bool,
	is_up:     bool,
	is_loop:   bool,
	is_target: bool,
}

impl FlowIndicator {
	const EMPTY: Self = Self {
		glyph:     "",
		is_call:   false,
		is_cond:   false,
		is_down:   false,
		is_up:     false,
		is_loop:   false,
		is_target: false,
	};
}

const fn flow_indicator(line: &DisasmLine) -> FlowIndicator {
	if line.is_call {
		return FlowIndicator { glyph: "→", is_call: true, ..FlowIndicator::EMPTY };
	}
	if let Some(target) = line.branch_to {
		return if target > line.ea {
			FlowIndicator {
				glyph: "↓", is_down: true, is_cond: line.is_cond, ..FlowIndicator::EMPTY
			}
		} else if target < line.ea {
			FlowIndicator { glyph: "↑", is_up: true, is_cond: line.is_cond, ..FlowIndicator::EMPTY }
		} else {
			FlowIndicator { glyph: "↺", is_loop: true, ..FlowIndicator::EMPTY }
		};
	}
	if line.xref_count > 0
		&& matches!(line.kind, LinearRowKind::Label | LinearRowKind::FunctionHeader)
	{
		return FlowIndicator { glyph: "├", is_target: true, ..FlowIndicator::EMPTY };
	}
	FlowIndicator::EMPTY
}

fn format_line_text(line: &DisasmLine, view: &DisasmView) -> String {
	let mut out = String::new();
	if !line.tokens.is_empty() {
		for tok in &line.tokens {
			out.push_str(&tok.text);
		}
	} else {
		match line.kind {
			LinearRowKind::SegmentHeader => {
				if line.seg.is_empty() {
					out.push_str(&view.fmt_ea(line.ea));
				} else {
					out.push_str(&format!("{} {}", line.seg, view.fmt_ea(line.ea)));
				}
			},
			LinearRowKind::FunctionHeader => {
				if let Some(lbl) = &line.label {
					out.push_str(lbl);
				} else {
					out.push_str(&format!("sub_{:x}", line.ea));
				}
			},
			LinearRowKind::Label => {
				if let Some(lbl) = &line.label {
					out.push_str(lbl);
				} else {
					out.push_str(&format!("loc_{:x}:", line.ea));
				}
			},
			LinearRowKind::Folded => {
				out.push_str(&format!("… 0x{:x} bytes unexplored", line.size));
			},
			_ => {
				if let Some(lbl) = &line.label {
					out.push_str(lbl);
				}
			},
		}
	}
	if let Some(comment) = &line.comment
		&& !comment.is_empty()
	{
		if !out.is_empty() {
			out.push(' ');
		}
		if comment.starts_with(';') {
			out.push_str(comment);
		} else {
			out.push_str("; ");
			out.push_str(comment);
		}
	}
	out
}

fn split_row_addr(seg: &str, ea: u64, bitness: u32) -> (String, String) {
	let hex = if bitness > 0 && bitness <= 32 {
		format!("{ea:08x}")
	} else {
		format!("{ea:016x}")
	};
	let prefix = if seg.is_empty() {
		String::new()
	} else {
		format!("{seg}:")
	};
	(prefix, hex)
}

fn format_row_addr(seg: &str, ea: u64, bitness: u32) -> String {
	let (prefix, hex) = split_row_addr(seg, ea, bitness);
	format!("{prefix}{hex}")
}

const fn effective_row_height(state: &LinearState) -> f32 {
	if state.row_height > 4.0 {
		state.row_height
	} else {
		DEFAULT_ROW_HEIGHT
	}
}

const fn effective_viewport_h(state: &LinearState) -> f32 {
	if state.viewport_h > 1.0 {
		state.viewport_h
	} else {
		DEFAULT_VIEWPORT_H
	}
}

const fn max_top_row(total_rows: u64) -> f64 {
	total_rows.saturating_sub(1) as f64
}

fn visible_row_count(viewport_h: f32, row_h: f32) -> usize {
	((viewport_h / row_h).ceil() as usize)
		.saturating_add(OVERSCAN_ROWS)
		.max(8)
}

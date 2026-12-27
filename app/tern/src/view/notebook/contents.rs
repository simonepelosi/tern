//! The Contents sheet: `JupyterLab`'s table of contents. Every ATX heading
//! of the markdown cells (h1–h6), nested by level; a click selects the
//! heading's cell and scrolls to it. The section holding the active cell is
//! highlighted, sections with cells running or queued carry a live dot, and
//! a heading cell's caret collapses its section in the notebook (and here)
//! exactly as the cell's own caret does. Numbering (`1.2.`) is off until
//! the header's toggle turns it on.
//!
//! Keyboard: the tree is one Tab stop (the current heading); ↑↓ Home End
//! `PgUp` `PgDn` move between headings, ⏎ or Space goes to one (focus back to
//! the cells), ← collapses and → expands its section.
//!
//! ```text
//! .nb-pane.nb-toc
//!   .nb-pane-head     Contents  12                              [#]
//!   .nb-toc-list
//!     .nb-toc-row[.cur .live .collapsed] (--d: depth)  › 1.2  Title  ●
//!   .nb-pane-empty    No headings yet
//! ```

use stencil_i18n::tr;
use stencil_kit::{
	Empty, EmptySkin, Selection, TreeDriver, TreeNav, TreeNavAction, TreeNavRow, TreeNodes,
	TreeSelectMode,
};
use stencil_notebook::CellKind;
use stencil_ui::{Document, Event, Key, NodeId, RetainedComponent, ScrollBlock, Tag, ui};
use tern_icons::Icon;

use super::{
	Focus, NotebookView,
	model::{Model, Run},
	ops, sheets,
};
use crate::view::Tern;

/// One heading of a markdown cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
	/// Its level (1–6).
	pub level: u8,
	/// Its text, inline markup dropped.
	pub text:  String,
}

/// The ATX headings of markdown `source`, in order (fenced code skipped).
pub fn headings(source: &str) -> Vec<Heading> {
	let mut out = Vec::new();
	let mut fence: Option<&str> = None;
	for line in source.lines() {
		let trimmed = line.trim_start();
		if line.len() - trimmed.len() > 3 {
			continue;
		}
		for mark in ["```", "~~~"] {
			if trimmed.starts_with(mark) {
				fence = match fence {
					Some(open) if open == mark => None,
					Some(open) => Some(open),
					None => Some(mark),
				};
			}
		}
		if fence.is_some() || trimmed.starts_with("```") || trimmed.starts_with("~~~") {
			continue;
		}
		let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
		if !(1..=6).contains(&hashes) {
			continue;
		}
		let rest = &trimmed[hashes..];
		if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
			continue;
		}
		// A closing run of hashes goes (`## Title ##`).
		let rest = rest.trim();
		let rest = match rest.trim_end_matches('#') {
			r if r.is_empty() || r.ends_with([' ', '\t']) => r.trim_end(),
			_ => rest,
		};
		let text = plain(rest);
		if let Ok(level) = u8::try_from(hashes) {
			out.push(Heading { level, text });
		}
	}
	out
}

/// Heading markdown as plain text: emphasis and code marks dropped, links
/// as their text.
fn plain(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'*' | '_' | '`' => {},
			'[' => {
				let mut label = String::new();
				for c in chars.by_ref() {
					if c == ']' {
						break;
					}
					label.push(c);
				}
				if chars.peek() == Some(&'(') {
					for c in chars.by_ref() {
						if c == ')' {
							break;
						}
					}
				}
				out.push_str(&plain(&label));
			},
			_ => out.push(c),
		}
	}
	out
}

/// A table of contents row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
	/// The cell's key.
	pub cell:      u32,
	/// The heading.
	pub heading:   Heading,
	/// Nesting depth (0: outermost), from the enclosing headings.
	pub depth:     usize,
	/// `1.2.1`: its number among its siblings, per level.
	pub number:    String,
	/// The first heading of its cell, which collapses the cell's section.
	pub caret:     bool,
	/// The section is collapsed in the notebook.
	pub collapsed: bool,
	/// Hidden under a collapsed heading.
	pub hidden:    bool,
	/// The section holds the active cell.
	pub current:   bool,
	/// A cell of its section runs or waits.
	pub live:      bool,
}

/// The entries of `cells` (key, markdown headings, collapsed, running) with
/// `active` the active cell's key: depth from a stack of open levels (a
/// skipped level doesn't indent twice), numbers like `JupyterLab`'s
/// (`1.`, `1.1.`), sections from each heading to the next of its level or
/// higher.
pub fn entries(cells: &[(u32, Vec<Heading>, bool, bool)], active: u32) -> Vec<Entry> {
	let mut out: Vec<Entry> = Vec::new();
	let mut stack: Vec<u8> = Vec::new();
	let mut counters = [0usize; 6];
	// Which entry each cell's section belongs to, for the highlights.
	let mut owner: Option<usize> = None;
	let mut hiding: Option<u8> = None;
	let mut live_cells: Vec<(usize, bool)> = Vec::new();
	for (key, heads, collapsed, live) in cells {
		for (i, h) in heads.iter().enumerate() {
			while stack.pop_if(|l| *l >= h.level).is_some() {}
			let depth = stack.len();
			stack.push(h.level);
			let at = usize::from(h.level.clamp(1, 6)) - 1;
			counters[at] += 1;
			for c in &mut counters[at + 1..] {
				*c = 0;
			}
			let number = counters[..=at]
				.iter()
				.skip_while(|&&n| n == 0)
				.map(ToString::to_string)
				.collect::<Vec<_>>()
				.join(".");
			if hiding.is_some_and(|l| h.level <= l) {
				hiding = None;
			}
			let caret = i == 0;
			out.push(Entry {
				cell: *key,
				heading: h.clone(),
				depth,
				number: format!("{number}."),
				caret,
				collapsed: caret && *collapsed,
				hidden: hiding.is_some(),
				current: false,
				live: false,
			});
			if caret && *collapsed && hiding.is_none() {
				hiding = Some(h.level);
			}
			owner = Some(out.len() - 1);
		}
		if let Some(o) = owner {
			if *key == active {
				out[o].current = true;
			}
			live_cells.push((o, *live));
		}
	}
	// A running cell marks its own section and every enclosing one.
	for (o, live) in live_cells {
		if !live {
			continue;
		}
		let mut level = 7;
		for e in out[..=o].iter_mut().rev() {
			if e.heading.level < level {
				e.live = true;
				level = e.heading.level;
			}
		}
	}
	out
}

/// The entries of `model`.
pub(super) fn model_entries(model: &Model) -> Vec<Entry> {
	let cells: Vec<(u32, Vec<Heading>, bool, bool)> = model
		.cells
		.iter()
		.map(|c| {
			let heads = if c.kind == CellKind::Markdown {
				headings(&c.source())
			} else {
				Vec::new()
			};
			(c.key, heads, c.heading_collapsed(), c.run != Run::Idle)
		})
		.collect();
	entries(&cells, model.selection.active)
}

/// Expands the collapsed headings hiding cell `key`.
pub fn unfold(model: &mut Model, key: u32) {
	loop {
		let folds = ops::folds(model);
		if !folds.hidden.contains(&key) {
			return;
		}
		let Some(index) = model.index(key) else {
			return;
		};
		let Some(owner) = model.cells[..index]
			.iter()
			.rev()
			.find(|c| folds.hides.contains_key(&c.key))
			.map(|c| c.key)
		else {
			return;
		};
		if let Some(cell) = model.get_mut(owner) {
			cell.set_heading_collapsed(false);
		}
		model.touched();
	}
}

/// The mounted pane.
pub struct Pane {
	/// `.nb-toc` (`ContentsPane` root).
	pub root: NodeId,
	/// Numbering on.
	numbered: bool,
}

/// Props passed to [`ContentsPane`].
#[derive(Clone, PartialEq, Eq)]
struct ContentsProps {
	entries:  Vec<Entry>,
	numbered: bool,
}

/// Retained state of [`ContentsPane`].
#[derive(Default)]
struct ContentsState {
	list:  Option<NodeId>,
	props: Option<ContentsProps>,
}

/// Actions emitted by [`ContentsPane`].
#[derive(Clone, Copy, Debug)]
enum ContentsAction {
	ToggleNumbers,
	Go(u32),
	ToggleHeading(u32),
}

/// Table-of-contents sheet pane.
struct ContentsPane;

impl RetainedComponent for ContentsPane {
	type Action = ContentsAction;
	type Props<'a> = ContentsProps;
	type State = ContentsState;

	fn mount(doc: &mut Document, parent: NodeId, props: ContentsProps) -> (NodeId, ContentsState) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		let mut state = ContentsState::default();
		Self::patch(doc, root, &mut state, props);
		if let Some(list) = state.list {
			doc.set_state(list, TreeNav::default());
			doc.set_state(list, Selection::<NodeId>::new());
		}
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut ContentsState, props: ContentsProps) {
		if state.props.as_ref() == Some(&props) {
			return;
		}
		let was = doc
			.focused()
			.and_then(|f| doc.closest(f, ".nb-toc-row"))
			.and_then(|r| {
				doc.attr(r, "data-i")
					.and_then(|v| v.text().map(String::from))
			});
		let list_ref = &mut state.list;
		let count_text = match props.entries.len() {
			0 => String::new(),
			n => tr!("blocks.notebook.heading_count", count = n),
		};
		ui!(patch doc, root =>
			<div class="nb-pane nb-toc" class:none={props.entries.is_empty()}
				role="navigation" aria-label={tr!("blocks.notebook.table_of_contents")}>
				<div class="nb-pane-head">
					<span class="nb-pane-n">{count_text}</span>
					<span class="nb-sp"/>
					<button class="icon-btn nb-hb nb-tg"
						class:on={props.numbered}
						aria-pressed={if props.numbered { "true" } else { "false" }}
						title={tr!("blocks.notebook.number_headings")}
						aria-label={tr!("blocks.notebook.number_headings")}
						on:click={ContentsAction::ToggleNumbers}><i:hash/></button>
				</div>
				<div ref={list_ref} class="nb-toc-list" role="tree"
					aria-label={tr!("blocks.notebook.headings")}
					on:keydown={|doc, ev| list_key(doc, ev)}>
					for (i, e) in props.entries.iter().enumerate().filter(|(_, e)| !e.hidden), key = (e.cell, i) {
						<div class="nb-toc-row" role="treeitem" tabindex="-1"
							class:cur={e.current}
							class:live={e.live}
							class:collapsed={e.collapsed}
							class:caret={e.caret}
							style:--d={e.depth}
							data-level={e.heading.level.to_string()}
							aria-level={(e.depth + 1).to_string()}
							data-i={i.to_string()}
							data-cell={e.cell.to_string()}
							title={e.heading.text.as_str()}
							aria-expanded={e.caret.then_some(if e.collapsed { "false" } else { "true" })}
							on:click={ContentsAction::Go(e.cell)}>
							<button class="nb-toc-caret" tabindex="-1"
								aria-label={if !e.caret || !e.collapsed { tr!("blocks.notebook.collapse_section") } else { tr!("blocks.notebook.expand_section") }}
								title={if !e.caret || !e.collapsed { tr!("blocks.notebook.collapse_section") } else { tr!("blocks.notebook.expand_section") }}
								on:click={|doc, ev| {
									ev.stop();
									if let Some(row) = doc.closest(ev.current, ".nb-toc-row")
										&& let Some(cell) = doc.attr(row, "data-cell").and_then(|v| v.text()?.parse::<u32>().ok())
									{
										doc.emit(ev.current, ContentsAction::ToggleHeading(cell));
									}
								}}><i:chev/></button>
							<span class="nb-toc-num">{if props.numbered { e.number.as_str() } else { "" }}</span>
							<span class="nb-toc-t">{e.heading.text.as_str()}</span>
							<span class="nb-toc-live" role="img" aria-label={tr!("blocks.notebook.running")}/>
						</div>
					}
				</div>
				<Empty icon={Icon::List}
					title={tr!("blocks.notebook.no_headings_yet")}
					body={tr!("blocks.notebook.markdown_headings_title_list_here_nested_by_level")}
					skin={EmptySkin {
						root: "nb-pane-empty",
						icon: "nb-pane-ring",
						title: "nb-pane-empty-t",
						body: "nb-pane-empty-s",
						..Default::default()
					}}/>
			</div>
		);
		if let Some(list) = state.list {
			let children: Vec<NodeId> = doc.children(list).to_vec();
			let refocus = was.and_then(|w| {
				children.iter().copied().find(|&r| {
					doc.attr(r, "data-i").and_then(|v| v.text()).as_deref() == Some(w.as_str())
				})
			});
			let current = children.iter().copied().find(|&r| doc.has_class(r, "cur"));
			sheets::rove_to(doc, list, "nb-toc-row", refocus.or(current));
			if let Some(row) = refocus {
				sheets::focus_row(doc, list, "nb-toc-row", row);
			} else if let Some(row) = current {
				doc.scroll_into_view(row, ScrollBlock::Nearest);
			}
		}
		state.props = Some(props);
	}
}

/// Mounts the pane into `parent`.
pub fn mount(doc: &mut Document, parent: NodeId, id: u64) -> Pane {
	let root = doc.mount_component::<ContentsPane>(parent, ContentsProps {
		entries:  Vec::new(),
		numbered: false,
	});
	doc.on_action::<ContentsAction>(root, move |doc, act| {
		let act = *act;
		crate::view::defer(doc, move |app| match act {
			ContentsAction::ToggleNumbers => toggle_numbers(app, id),
			ContentsAction::Go(cell) => go(app, id, cell),
			ContentsAction::ToggleHeading(cell) => ops::toggle_heading(app, id, cell),
		});
		true
	});
	Pane { root, numbered: false }
}

/// Brings the pane up to date with block `id`'s cells.
pub fn sync(doc: &mut Document, pane: &mut Pane, view: &NotebookView) {
	let entries = view.model.as_ref().map_or_default(model_entries);
	doc.patch_component::<ContentsPane>(pane.root, ContentsProps {
		entries,
		numbered: pane.numbered,
	});
}

/// Keys on a heading of the tree: ↑↓ Home End `PgUp` `PgDn` move,
/// ⏎/Space go to it, ←/→ collapse/expand its section.
fn list_key(doc: &mut Document, ev: &mut Event) {
	let list = ev.current;
	let m = ev.mods;
	if m.primary || m.secondary || m.alt {
		return;
	}
	let Some(row) = doc.closest(ev.target, ".nb-toc-row") else {
		return;
	};
	let Some(cell) = doc
		.attr(row, "data-cell")
		.and_then(|v| v.text()?.parse::<u32>().ok())
	else {
		return;
	};
	let Some(key) = ev.key else { return };
	let nodes: Vec<_> = doc
		.children(list)
		.iter()
		.copied()
		.filter(|&n| doc.has_class(n, "nb-toc-row"))
		.collect();
	let labels: Vec<String> = nodes
		.iter()
		.map(|&n| {
			doc.attr(n, "title")
				.and_then(|v| v.text())
				.map_or_default(|v| v.into_owned())
		})
		.collect();
	let rows: Vec<_> = nodes
		.iter()
		.enumerate()
		.map(|(i, &n)| TreeNavRow {
			depth:        doc
				.attr(n, "data-level")
				.and_then(|v| v.text()?.parse().ok())
				.unwrap_or(1),
			has_children: doc.has_class(n, "caret"),
			open:         !doc.has_class(n, "collapsed"),
			label:        &labels[i],
		})
		.collect();
	let at = nodes.iter().position(|&n| n == row);
	let Some(scroller) = doc.closest(list, ".nb-sheet-body") else {
		return;
	};
	let driver = TreeDriver {
		root: list,
		scroller,
		stride: doc.zoom_of(list).window(27.0),
		nodes: TreeNodes::Roving(&nodes),
		keys: &nodes,
		rows: &rows,
		mode: TreeSelectMode::Cursor,
	};
	let page = driver.page(doc);
	let Some(nav) = doc.state_mut::<TreeNav>(list) else {
		return;
	};
	let action = nav.key(if key == Key::Space { Key::Enter } else { key }, &rows, at, page, ev.time);
	let Some(mut selection) = doc.take_state::<Selection<NodeId>>(list) else {
		return;
	};
	selection.retain(|key| nodes.contains(key));
	selection.set_cursor(row);
	let action = driver.apply(doc, &mut selection, action);
	doc.set_state(list, selection);
	if action == TreeNavAction::Ignored {
		return;
	}
	ev.prevent();
	ev.stop();
	match action {
		TreeNavAction::Fold(_) => {
			doc.emit(list, ContentsAction::ToggleHeading(cell));
		},
		TreeNavAction::Activate => {
			doc.emit(list, ContentsAction::Go(cell));
		},
		TreeNavAction::Move(_) | TreeNavAction::Handled | TreeNavAction::Ignored => {},
	}
}

/// Turns the numbering on or off.
fn toggle_numbers(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	{
		view.sheets.toggle_numbers();
	}
	app.render();
}

/// A click on a heading: its cell becomes the selection (its collapsed
/// parents expand) and scrolls to the top of the notebook.
pub(super) fn go(app: &mut Tern, id: u64, cell: u32) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let Some(model) = &mut view.model else {
		return;
	};
	unfold(model, cell);
	if let Some(index) = model.index(cell) {
		model.select(index);
	}
	view.refocus = Some(Focus::List);
	let root = view.views.get(cell).map(|cv| cv.root);
	app.render();
	if let Some(root) = root {
		app.ui.scroll_into_view(root, ScrollBlock::Start);
	}
}

impl Pane {
	/// Turns the numbering on or off.
	pub const fn toggle_numbers(&mut self) {
		self.numbered = !self.numbered;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn h(level: u8, text: &str) -> Heading {
		Heading { level, text: text.to_owned() }
	}

	#[test]
	fn headings_come_from_atx_lines_outside_fences() {
		let src = "# Title\nText\n```\n# not a heading\n```\n## Part *one* ##\n#hashtag\n### [Link](http://x) `code`";
		assert_eq!(headings(src), [h(1, "Title"), h(2, "Part one"), h(3, "Link code")]);
		assert!(headings("    # indented code").is_empty());
	}

	#[test]
	fn entries_nest_number_and_mark_sections() {
		let cells = vec![
			(1, vec![h(1, "Intro")], false, false),
			(2, vec![], false, false),
			(3, vec![h(3, "Deep"), h(2, "Data")], false, false),
			(4, vec![], false, true),
			(5, vec![h(1, "End")], false, false),
		];
		let e = entries(&cells, 4);
		let shape: Vec<(&str, usize, &str, bool, bool)> = e
			.iter()
			.map(|e| (e.heading.text.as_str(), e.depth, e.number.as_str(), e.current, e.live))
			.collect();
		assert_eq!(shape, [
			("Intro", 0, "1.", false, true),
			// A skipped level indents once, numbered like JupyterLab.
			("Deep", 1, "1.0.1.", false, false),
			("Data", 1, "1.1.", true, true),
			("End", 0, "2.", false, false),
		]);
		assert!(e[1].caret && !e[2].caret, "only a cell's first heading collapses its section");
	}

	#[test]
	fn collapsed_sections_hide_their_subheadings() {
		let cells = vec![
			(1, vec![h(1, "A")], true, false),
			(2, vec![h(2, "A.1")], false, false),
			(3, vec![h(1, "B")], false, false),
		];
		let hidden: Vec<bool> = entries(&cells, 1).iter().map(|e| e.hidden).collect();
		assert_eq!(hidden, [false, true, false]);
	}
}

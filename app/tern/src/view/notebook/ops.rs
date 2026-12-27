//! What the notebook chords do to cells: run, insert, cut/copy/paste,
//! delete, undo, type and heading changes, selection, moves, merge and
//! split, collapsing, line numbers, clearing outputs; and the folds of
//! collapsed markdown headings.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_notebook::{Cell as NbCell, CellKind, MimeBundle, Output};
use stencil_ui::ScrollBehavior;
use stencil_window::grammar::Grammar;

use super::{
	Caret, Focus, NotebookView, code_id, drag, kernel,
	model::{self, Model, Selection},
};
use crate::view::{Tern, keymap::NotebookChord};

/// Where pasted cells go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Place {
	/// Above the selection.
	#[op("above")]
	Above,
	/// Below it.
	#[op("below")]
	Below,
}

/// The cells collapsed markdown headings hide.
#[derive(Debug, Default)]
pub struct Folds {
	/// The hidden cells' keys.
	pub hidden: HashSet<u32>,
	/// How many cells each collapsed heading hides.
	pub hides:  HashMap<u32, usize>,
}

/// The folds of `model`'s collapsed headings: a collapsed heading hides
/// every cell after it up to the next heading of its level or higher.
pub fn folds(model: &Model) -> Folds {
	let mut folds = Folds::default();
	let mut open: Option<(u8, u32)> = None;
	for cell in &model.cells {
		let level = (cell.kind == CellKind::Markdown)
			.then(|| cell.heading())
			.flatten();
		if let Some((at, owner)) = open {
			if level.is_some_and(|l| l <= at) {
				open = None;
			} else {
				folds.hidden.insert(cell.key);
				*folds.hides.entry(owner).or_default() += 1;
				continue;
			}
		}
		if let Some(l) = level
			&& cell.heading_collapsed()
		{
			open = Some((l, cell.key));
		}
	}
	folds
}

/// What a collapsed heading does to one cell.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fold {
	/// A collapsed heading hides it.
	pub hidden: bool,
	/// How many cells it hides, if it is a collapsed heading.
	pub hides:  usize,
}

/// [`folds`] per cell in model order, found again only when the cells'
/// structure, a markdown cell's text or a heading's collapse flag changed.
#[derive(Debug, Default)]
pub struct FoldCache {
	/// What the folds were found from.
	stamp: (u64, u64),
	/// Each cell's fold.
	per:   Vec<Fold>,
}

impl FoldCache {
	/// Each of `model`'s cells' fold, in order.
	pub fn refresh(&mut self, model: &Model) -> &[Fold] {
		let digest = model
			.cells
			.iter()
			.filter(|c| c.kind == CellKind::Markdown)
			.fold(0, |acc, c| {
				model::mix(model::mix(acc, c.doc.borrow().version), u64::from(c.heading_collapsed()))
			});
		let stamp = (model.cells.rev(), digest);
		if self.stamp != stamp {
			self.stamp = stamp;
			let found = folds(model);
			self.per.clear();
			self.per.extend(model.cells.iter().map(|c| Fold {
				hidden: found.hidden.contains(&c.key),
				hides:  found.hides.get(&c.key).copied().unwrap_or(0),
			}));
		}
		&self.per
	}
}

/// What `state` says about `output`.
pub fn output_kind(output: &Output) -> Value {
	let mimes = |data: &MimeBundle| data.0.keys().cloned().collect::<Vec<_>>();
	match output {
		Output::Stream { name, text } => json!({
			"type": "stream",
			"name": match name {
				stencil_notebook::Stream::Stdout => "stdout",
				stencil_notebook::Stream::Stderr => "stderr",
			},
			"lines": xutf::lines_str(text, xutf::LineEnds::Lf).count(),
		}),
		Output::DisplayData { data, .. } => json!({ "type": "display_data", "mimes": mimes(data) }),
		Output::ExecuteResult { count, data, .. } => {
			json!({ "type": "execute_result", "count": count, "mimes": mimes(data) })
		},
		Output::Error { ename, evalue, .. } => {
			json!({ "type": "error", "ename": ename, "evalue": evalue })
		},
	}
}

/// What the cell operations change in a block's view: where focus goes,
/// whether the selection scrolls into view, and the cells.
struct Parts<'a> {
	/// Focus after the next sync.
	refocus: &'a mut Option<Focus>,
	/// Scroll the active cell into view after the next sync.
	reveal:  &'a mut bool,
	/// The cells.
	model:   &'a mut Model,
}

/// Block `id`'s cells and focus requests, once loaded.
fn parts(app: &mut Tern, id: u64) -> Option<Parts<'_>> {
	let NotebookView { model, refocus, reveal, .. } =
		app.stage
			.registered_mut::<crate::view::notebook::NotebookView>(id)?;
	Some(Parts { refocus, reveal, model: model.as_mut()? })
}

/// Runs `chord` (a cell chord) in block `id`.
pub fn chord(app: &mut Tern, id: u64, chord: NotebookChord) {
	let editing = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|v| v.editing(&app.ui));
	match chord {
		NotebookChord::Edit => {
			if let Some(key) = app
				.stage
				.registered::<crate::view::notebook::NotebookView>(id)
				.and_then(|v| v.model.as_ref())
				.map(|m| m.selection.active)
			{
				edit(app, id, key);
			}
		},
		NotebookChord::Command => set_focus(app, id, Focus::List),
		NotebookChord::RunSelectBelow => run_select_below(app, id),
		NotebookChord::Run => {
			run_selected(app, id);
			if editing.is_some() {
				set_focus(app, id, Focus::List);
			}
		},
		NotebookChord::RunInsertBelow => {
			run_selected(app, id);
			insert(app, id, Place::Below, CellKind::Code, true);
		},
		NotebookChord::RunAll => run_range(app, id, |_, _| true),
		NotebookChord::RunAbove => run_range(app, id, |i, active| i < active),
		NotebookChord::RunBelow => run_range(app, id, |i, active| i >= active),
		NotebookChord::InsertAbove => insert(app, id, Place::Above, CellKind::Code, false),
		NotebookChord::InsertBelow => insert(app, id, Place::Below, CellKind::Code, false),
		NotebookChord::Cut => {
			copy(app, id, true);
		},
		NotebookChord::Copy => {
			copy(app, id, false);
		},
		NotebookChord::PasteBelow => ask_paste(app, id, Place::Below),
		NotebookChord::PasteAbove => ask_paste(app, id, Place::Above),
		NotebookChord::Duplicate => duplicate(app, id),
		NotebookChord::Delete => delete(app, id),
		NotebookChord::Undo => {
			if let Some(Parts { reveal, model, .. }) = parts(app, id)
				&& model.undo()
			{
				*reveal = true;
			}
		},
		NotebookChord::Redo => {
			if let Some(Parts { reveal, model, .. }) = parts(app, id)
				&& model.redo()
			{
				*reveal = true;
			}
		},
		NotebookChord::ToCode => set_kind(app, id, CellKind::Code),
		NotebookChord::ToMarkdown => set_kind(app, id, CellKind::Markdown),
		NotebookChord::ToRaw => set_kind(app, id, CellKind::Raw),
		NotebookChord::Heading(level) => heading(app, id, level),
		NotebookChord::SelectAbove => select_step(app, id, -1, false),
		NotebookChord::SelectBelow => select_step(app, id, 1, false),
		NotebookChord::ExtendAbove => select_step(app, id, -1, true),
		NotebookChord::ExtendBelow => select_step(app, id, 1, true),
		NotebookChord::SelectAll => {
			if let Some(Parts { model, .. }) = parts(app, id)
				&& let (Some(first), Some(last)) = (model.cells.first(), model.cells.last())
			{
				model.selection = Selection { active: last.key, anchor: first.key };
			}
		},
		NotebookChord::MoveUp => shift(app, id, -1),
		NotebookChord::MoveDown => shift(app, id, 1),
		NotebookChord::Merge => merge(app, id, 0),
		NotebookChord::MergeAbove => merge(app, id, -1),
		NotebookChord::MergeBelow => merge(app, id, 1),
		NotebookChord::Split => split(app, id),
		NotebookChord::CollapseInput => toggle_selected(app, id, Toggle::Input),
		NotebookChord::CollapseOutput => toggle_selected(app, id, Toggle::Output),
		NotebookChord::ScrollOutput => toggle_selected(app, id, Toggle::Scroll),
		NotebookChord::LineNumbers => toggle_selected(app, id, Toggle::Numbers),
		NotebookChord::AllLineNumbers => {
			let s = &mut app.session.settings.notebook;
			s.line_numbers = !s.line_numbers;
			app.session.save_settings();
			if let Some(Parts { model, .. }) = parts(app, id) {
				for cell in &mut model.cells {
					cell.numbers = None;
				}
			}
		},
		NotebookChord::ClearOutput => {
			if let Some(Parts { model, .. }) = parts(app, id) {
				let keys = model.selected_keys();
				model.clear_outputs(&keys);
			}
		},
		NotebookChord::ClearAll => clear_all(app, id),
		NotebookChord::ScrollDown => scroll_page(app, id, 1.0),
		NotebookChord::ScrollUp => scroll_page(app, id, -1.0),
		_ => {},
	}
}

/// Sends focus to `focus` after the next sync.
fn set_focus(app: &mut Tern, id: u64, focus: Focus) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	{
		view.refocus = Some(focus);
		view.reveal = true;
	}
}

/// Edit mode on cell `key`: a markdown or raw cell shows its editor.
pub fn edit(app: &mut Tern, id: u64, key: u32) {
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let Some(index) = model.index(key) else {
		return;
	};
	model.select(index);
	if let Some(cell) = model.get_mut(key) {
		cell.rendered = false;
	}
	*refocus = Some(Focus::Editor(key, Caret::Keep));
	*reveal = true;
}

/// Runs the selected cells.
fn run_selected(app: &mut Tern, id: u64) {
	let keys = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|v| v.model.as_ref())
		.map_or_default(Model::selected_keys);
	kernel::run(app, id, &keys);
}

/// Runs the cells whose index `pick(index, active index)` takes.
fn run_range(app: &mut Tern, id: u64, pick: impl Fn(usize, usize) -> bool) {
	let keys: Vec<u32> = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|v| v.model.as_ref())
		.map_or_default(|m| {
			let active = m.active().unwrap_or(0);
			m.cells
				.iter()
				.enumerate()
				.filter(|(i, _)| pick(*i, active))
				.map(|(_, c)| c.key)
				.collect()
		});
	kernel::run(app, id, &keys);
}

/// ⇧⏎: runs the selection, then selects the cell below it; past the last
/// cell a new code cell is added and edited.
fn run_select_below(app: &mut Tern, id: u64) {
	run_selected(app, id);
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let end = model.selected().end;
	if end < model.cells.len() {
		model.select(end);
		*refocus = Some(Focus::List);
		*reveal = true;
	} else {
		insert(app, id, Place::Below, CellKind::Code, true);
	}
}

/// Inserts a `kind` cell above or below the selection and selects it
/// (`edit`: in edit mode).
pub fn insert(app: &mut Tern, id: u64, place: Place, kind: CellKind, edit: bool) {
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let range = model.selected();
	let at = match place {
		Place::Above => range.start,
		Place::Below => range.end,
	};
	let saved = model.blank(kind, "");
	let key = saved.key;
	model.insert(at, vec![saved]);
	if edit {
		if let Some(cell) = model.get_mut(key) {
			cell.rendered = false;
		}
		*refocus = Some(Focus::Editor(key, Caret::Start));
	} else {
		*refocus = Some(Focus::List);
	}
	*reveal = true;
}

/// "+ Code" / "+ Markdown" at the notebook's end (and in its empty
/// state): a new cell there, edited.
pub fn append(app: &mut Tern, id: u64, kind: CellKind) {
	app.session.focus(id);
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let saved = model.blank(kind, "");
	let key = saved.key;
	let at = model.cells.len();
	model.insert(at, vec![saved]);
	if let Some(cell) = model.get_mut(key) {
		cell.rendered = false;
	}
	*refocus = Some(Focus::Editor(key, Caret::Start));
	*reveal = true;
	app.render();
}

/// Copies the selected cells (and cuts them with `cut`): to the cell
/// clipboard, and their sources to the system clipboard; whether any.
pub fn copy(app: &mut Tern, id: u64, cut: bool) -> bool {
	let Some(model) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|v| v.model.as_ref())
	else {
		return false;
	};
	let range = model.selected();
	if range.is_empty() {
		return false;
	}
	let cells: Vec<NbCell> = model.cells[range.clone()]
		.iter()
		.map(model::Cell::to_nb)
		.collect();
	let text = cells
		.iter()
		.map(|c| c.source.as_str())
		.collect::<Vec<_>>()
		.join("\n\n");
	app.system.set_clipboard(stencil_window::ClipboardData {
		text: Some(text.clone()),
		..stencil_window::ClipboardData::default()
	});
	app.notebooks.clip = Some((cells, text));
	if cut && let Some(Parts { model, .. }) = parts(app, id) {
		model.delete(range);
	}
	true
}

/// V / ⇧V: reads the clipboard, then pastes `place` ([`paste`]).
const fn ask_paste(app: &mut Tern, id: u64, place: Place) {
	app.notebooks.paste_at = Some((id, place));
	app.input.paste = Some(crate::view::Paste::Pane);
}

/// Pastes clipboard `text` `place` the selection of block `id`: our own
/// cells when the clipboard still holds what we copied, else one code
/// cell holding the text.
pub fn paste(app: &mut Tern, id: u64, text: &str, place: Place) {
	let ours = app
		.notebooks
		.clip
		.as_ref()
		.filter(|(_, t)| t == text)
		.map(|(cells, _)| cells.clone());
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let cells: Vec<model::Saved> = match ours {
		Some(cells) => cells.iter().map(|c| model.copy_of(c)).collect(),
		None => vec![model.blank(CellKind::Code, text.trim_end_matches('\n'))],
	};
	let range = model.selected();
	let at = match place {
		Place::Above => range.start,
		Place::Below => range.end,
	};
	model.insert(at, cells);
	*refocus = Some(Focus::List);
	*reveal = true;
}

/// Duplicates the selected cells below them.
fn duplicate(app: &mut Tern, id: u64) {
	let Some(Parts { reveal, model, .. }) = parts(app, id) else {
		return;
	};
	let range = model.selected();
	let copies: Vec<NbCell> = model.cells[range.clone()]
		.iter()
		.map(model::Cell::to_nb)
		.collect();
	let cells = copies.iter().map(|c| model.copy_of(c)).collect();
	model.insert(range.end, cells);
	*reveal = true;
}

/// Deletes the selected cells.
fn delete(app: &mut Tern, id: u64) {
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let range = model.selected();
	if range.is_empty() {
		return;
	}
	model.delete(range);
	*refocus = Some(Focus::List);
	*reveal = true;
}

/// Turns the selected cells into `kind` (the toolbar's chooser, Y M R).
pub fn set_kind(app: &mut Tern, id: u64, kind: CellKind) {
	if let Some(Parts { refocus, model, .. }) = parts(app, id) {
		let range = model.selected();
		if !range.is_empty() && model.set_kind(range, kind) {
			*refocus = Some(Focus::List);
		}
	}
	app.render();
}

/// 1–6: the selected cells become markdown headings of `level`.
fn heading(app: &mut Tern, id: u64, level: u8) {
	let Some(Parts { model, .. }) = parts(app, id) else {
		return;
	};
	let range = model.selected();
	if range.is_empty() {
		return;
	}
	model.rewrite(range, |_, cell| {
		cell.kind = CellKind::Markdown;
		cell.source = model::with_heading(&cell.source, level);
		cell.outputs.clear();
		cell.execution_count = None;
	});
}

/// J/K and ↑/↓ (`extend`: with ⇧): the next visible cell `dir`.
fn select_step(app: &mut Tern, id: u64, dir: isize, extend: bool) {
	let Some(Parts { reveal, model, .. }) = parts(app, id) else {
		return;
	};
	let hidden = folds(model).hidden;
	let Some(mut at) = model.active() else {
		return;
	};
	loop {
		match at
			.checked_add_signed(dir)
			.filter(|&i| i < model.cells.len())
		{
			Some(next) => {
				at = next;
				if !hidden.contains(&model.cells[at].key) {
					break;
				}
			},
			None => return,
		}
	}
	if extend {
		model.extend(at);
	} else {
		model.select(at);
	}
	*reveal = true;
}

/// Moves the selected cells up (−1) or down (1), gliding into place.
fn shift(app: &mut Tern, id: u64, delta: isize) {
	drag::glide(app, id, |app| {
		let moved = parts(app, id).is_some_and(|Parts { reveal, model, .. }| {
			let range = model.selected();
			let moved = model.shift(range, delta);
			*reveal = moved;
			moved
		});
		if moved {
			app.render();
		}
	});
}

/// ⇧M: the selected cells merge (one selected: with the one below);
/// `dir` −1 / 1: the active cell with the one above / below.
fn merge(app: &mut Tern, id: u64, dir: i8) {
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let Some(active) = model.active() else {
		return;
	};
	let range = match dir {
		-1 if active > 0 => active - 1..active + 1,
		1 => active..active + 2,
		0 => {
			let r = model.selected();
			if r.len() > 1 { r } else { active..active + 2 }
		},
		_ => return,
	};
	if range.end > model.cells.len() {
		return;
	}
	model.merge(range);
	*refocus = Some(Focus::List);
	*reveal = true;
}

/// ⌃⇧−: splits the edited cell at its carets (a selection splits on both
/// ends); the last part keeps editing.
fn split(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let Some(key) = view.editing(&app.ui) else {
		return;
	};
	let Some(code) = view.views.get(key).and_then(|v| v.code) else {
		return;
	};
	let Some(mut at) = code.with_view(&mut app.ui, |_, view| {
		view
			.selections()
			.iter()
			.flat_map(|s| [s.start(), s.end()])
			.collect::<Vec<_>>()
	}) else {
		return;
	};
	at.sort_unstable();
	at.dedup();
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let Some(index) = model.index(key) else {
		return;
	};
	if let Some(last) = model.split(index, &at) {
		*refocus = Some(Focus::Editor(last, Caret::Start));
		*reveal = true;
	}
}

/// What [`toggle_selected`] flips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Toggle {
	/// The input's collapse.
	Input,
	/// The outputs' collapse.
	Output,
	/// Output scrolling.
	Scroll,
	/// Line numbers.
	Numbers,
}

/// Flips `what` on the selected cells, all to the opposite of the active
/// cell's state.
fn toggle_selected(app: &mut Tern, id: u64, what: Toggle) {
	let numbers = app.session.settings.notebook.line_numbers;
	let Some(Parts { model, .. }) = parts(app, id) else {
		return;
	};
	let range = model.selected();
	let Some(active) = model.active().and_then(|i| model.cells.get(i)) else {
		return;
	};
	let on = !match what {
		Toggle::Input => active.input_hidden(),
		Toggle::Output => active.output_hidden(),
		Toggle::Scroll => active.scrolled() == Some(true),
		Toggle::Numbers => active.numbers.unwrap_or(numbers),
	};
	for cell in &mut model.cells[range] {
		match what {
			Toggle::Input => cell.set_input_hidden(on),
			Toggle::Output if cell.kind == CellKind::Code => cell.set_output_hidden(on),
			Toggle::Scroll if cell.kind == CellKind::Code => {
				cell
					.metadata
					.insert(String::from("scrolled"), Value::Bool(on));
			},
			Toggle::Numbers => cell.numbers = Some(on),
			Toggle::Output | Toggle::Scroll => {},
		}
	}
	if what != Toggle::Numbers {
		model.touched();
	}
}

/// A cell's input collapser.
pub fn toggle_input(app: &mut Tern, id: u64, key: u32) {
	if let Some(Parts { model, .. }) = parts(app, id)
		&& let Some(cell) = model.get_mut(key)
	{
		let on = !cell.input_hidden();
		cell.set_input_hidden(on);
		model.touched();
	}
	app.render();
}

/// A cell's output collapser.
pub fn toggle_output(app: &mut Tern, id: u64, key: u32) {
	if let Some(Parts { model, .. }) = parts(app, id)
		&& let Some(cell) = model.get_mut(key)
	{
		let on = !cell.output_hidden();
		cell.set_output_hidden(on);
		model.touched();
	}
	app.render();
}

/// A heading cell's caret: collapses or expands its section (a selection
/// inside the hidden cells moves to the heading).
pub fn toggle_heading(app: &mut Tern, id: u64, key: u32) {
	if let Some(Parts { model, .. }) = parts(app, id)
		&& let Some(cell) = model.get_mut(key)
	{
		let on = !cell.heading_collapsed();
		cell.set_heading_collapsed(on);
		model.touched();
		if on
			&& folds(model).hidden.contains(&model.selection.active)
			&& let Some(index) = model.index(key)
		{
			model.select(index);
		}
	}
	app.render();
}

/// Clears every output of block `id`.
pub fn clear_all(app: &mut Tern, id: u64) {
	if let Some(Parts { model, .. }) = parts(app, id) {
		let keys: Vec<u32> = model.cells.iter().map(|c| c.key).collect();
		model.clear_outputs(&keys);
	}
}

/// Space / ⇧Space: the notebook scrolls a page down (`dir` 1) or up.
fn scroll_page(app: &mut Tern, id: u64, dir: f32) {
	let Some(scroll) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.map(|v| v.scroll(&app.ui))
	else {
		return;
	};
	let height = app.ui.box_size(scroll).h;
	let top = app.ui.node(scroll).scroll[1];
	app.ui
		.scroll_to(scroll, 0.0, dir.mul_add(height * 0.9, top), ScrollBehavior::Smooth);
}

/// ↑ on the first line or ↓ on the last of cell `key`'s editor: the
/// neighbour cell `dir` (skipping folded ones) takes the caret, at its
/// end coming from below and its start from above; a rendered markdown
/// neighbour is selected instead (command mode).
pub fn step_editor(app: &mut Tern, id: u64, key: u32, dir: isize) {
	let Some(Parts { refocus, reveal, model }) = parts(app, id) else {
		return;
	};
	let hidden = folds(model).hidden;
	let Some(mut at) = model.index(key) else {
		return;
	};
	loop {
		match at
			.checked_add_signed(dir)
			.filter(|&i| i < model.cells.len())
		{
			Some(next) => {
				at = next;
				if !hidden.contains(&model.cells[at].key) {
					break;
				}
			},
			None => return,
		}
	}
	model.select(at);
	let cell = &model.cells[at];
	*refocus = Some(if cell.kind == CellKind::Code || !cell.rendered {
		Focus::Editor(cell.key, if dir < 0 { Caret::End } else { Caret::Start })
	} else {
		Focus::List
	});
	*reveal = true;
}

/// The edited markdown cell of block `id` takes `image` as an attachment
/// (`image.png`, numbered when taken), referenced at the caret; whether it
/// did.
pub fn attach_image(app: &mut Tern, id: u64, image: &stencil_window::Image) -> bool {
	let Some(key) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|v| v.editing(&app.ui))
	else {
		return false;
	};
	let mut png = Vec::new();
	if stencil_image::encode_png(image.width, image.height, &image.pixels, &mut png).is_err() {
		return false;
	}
	let data = STANDARD.encode(&png);
	let tx = {
		let Tern { ui, stage, .. } = app;
		let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
			return false;
		};
		let NotebookView { model, views, .. } = view;
		let (Some(model), Some(code)) = (model.as_mut(), views.get_mut(key).and_then(|v| v.code))
		else {
			return false;
		};
		let Some(cell) = model.get_mut(key) else {
			return false;
		};
		let attachments = cell.attachments.get_or_insert_default();
		let mut name = String::from("image.png");
		let mut n = 1;
		while attachments.contains_key(&name) {
			name = format!("image-{n}.png");
			n += 1;
		}
		let mut bundle = MimeBundle::default();
		bundle
			.0
			.insert(String::from(stencil_filetype::mime::IMAGE_PNG), Value::String(data));
		attachments.insert(name.clone(), bundle);
		let text = format!("![{name}](attachment:{name})");
		let mut cell_doc = cell.doc.borrow_mut();
		let tx = code
			.with_data(ui, &mut *cell_doc, |ui, view, doc| view.insert_text(ui, doc, &text))
			.flatten();
		drop(cell_doc);
		model.changed = true;
		tx
	};
	if let Some(tx) = tx {
		super::edited(app, code_id(id, key), &tx);
	}
	app.render();
	true
}

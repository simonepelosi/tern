//! Find & replace across a notebook, as `JupyterLab`'s search does it: ⌘F
//! opens a bar over the cells (⌥⌘F, or its chevron, with the replace row)
//! that searches every cell's source in order and, with "search outputs",
//! the text of code cells' outputs (ANSI stripped).
//!
//! ```text
//! .nb-main
//!   .ed-find.nb-find   › [query]  3 of 12  Aa ab .* Out  ↑ ↓ ×
//!                        [replace]  Replace  All
//!                        regex error (.nb-find-err)
//! ```
//!
//! The bar wears the editor find bar's glass (`.ed-find`). ⏎ / ⇧⏎ and ⌘G /
//! ⇧⌘G step (wrapping), ⌥⌘⏎ replaces all, Esc closes and gives focus back
//! to the current match's cell. The current match selects its cell and
//! scrolls to it; in a source its range is selected in the cell's editor.
//! Markdown and raw cells holding matches show their source while the bar
//! is open (rendered again when it closes); every mounted editor paints the
//! matches with its own find marks
//! ([`stencil_code::CodeView::mark_matches`]). Collapsed headings hiding the
//! current match expand.
//!
//! Replace and Replace all are cell operations: Undo cell operation (Z in
//! command mode) takes a Replace back, and a Replace all, however many
//! cells it changed, in one step. Output matches are found, never replaced.

use std::ops::Range;

use stencil_code::{
	CodePolicy,
	find::{FindAction, FindBar, FindDirection, FindOption, FindSkin, ReplaceScope, thousands},
	keys::Chord as CodeChord,
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_notebook::CellKind;
use stencil_textbuf::{
	Rope, Selection, Selections,
	search::{Matcher, Query},
};
use stencil_ui::{Document, NodeId, ScrollBehavior, ScrollBlock, ui};

use super::{
	Caret, Focus, NotebookView, contents,
	model::{Model, mix},
};
use crate::view::{
	Tern,
	keymap::{self, NotebookChord},
	keys::code_keys,
};

/// The most matches a search keeps.
const CAP: usize = 10_000;

/// Where a match is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
	/// The cell's source.
	Source,
	/// Its outputs' text.
	Output,
}

/// One match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
	/// The cell's key.
	pub cell:  u32,
	/// Source or outputs.
	pub place: Place,
	/// Bytes of the source (or of the outputs' text).
	pub range: Range<usize>,
}

/// The search options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
	/// Match case.
	pub case:    bool,
	/// Whole words.
	pub word:    bool,
	/// Regular expression.
	pub regex:   bool,
	/// Code cells' outputs too.
	pub outputs: bool,
}

/// The query `pattern` with `opts`.
fn query(pattern: &str, opts: Options) -> Query {
	Query {
		pattern: pattern.to_owned(),
		case:    opts.case,
		word:    opts.word,
		regex:   opts.regex,
		within:  None,
	}
}

/// The matcher for `pattern` (`None` while it is empty) or why it can't
/// run (a regex that doesn't compile).
pub fn compile(pattern: &str, opts: Options) -> Result<Option<Matcher>, String> {
	if pattern.is_empty() {
		return Ok(None);
	}
	Matcher::new(&query(pattern, opts)).map(Some).map_err(|e| {
		// The regex crate's message quotes the pattern over several lines
		// and ends with `error: what`: that last part, as a sentence.
		let text = e.to_string();
		let what = text.rsplit("error: ").next().unwrap_or(&text).trim();
		let mut chars = what.chars();
		chars
			.next()
			.map(|c| c.to_uppercase().chain(chars).collect())
			.unwrap_or(text)
	})
}

/// Every non-empty match of `matcher` in `cells` (key, source, outputs'
/// text when searched), in notebook order, at most [`CAP`].
pub fn collect<'a>(
	cells: impl IntoIterator<Item = (u32, &'a Rope, Option<&'a Rope>)>,
	matcher: &Matcher,
) -> Vec<Hit> {
	let mut hits = Vec::new();
	for (cell, source, outputs) in cells {
		for (place, text) in [(Place::Source, Some(source)), (Place::Output, outputs)] {
			let Some(text) = text else {
				continue;
			};
			for range in matcher.matches(text, 0..text.len()) {
				if range.is_empty() {
					continue;
				}
				if hits.len() >= CAP {
					return hits;
				}
				hits.push(Hit { cell, place, range });
			}
		}
	}
	hits
}

/// `text` with `matcher`'s matches replaced by `template` (`$1` expands in
/// regex replacements): every one, or only the one at `only`.
pub fn replaced(
	text: &Rope,
	matcher: &Matcher,
	template: &str,
	only: Option<&Range<usize>>,
) -> String {
	let mut out = String::with_capacity(text.len());
	let mut last = 0;
	for range in matcher.matches(text, 0..text.len()) {
		if range.is_empty() || only.is_some_and(|o| *o != range) {
			continue;
		}
		out.push_str(&text.text(last..range.start));
		matcher.expand(text, range.clone(), template, &mut out);
		last = range.end;
	}
	out.push_str(&text.text(last..text.len()));
	out
}

/// What a search last ran over: the cells' structure revision and a digest
/// of every cell's document version and (when searched) outputs.
type Stamp = (u64, u64);

/// The stamp of `model`'s cells (`outputs`: their outputs count too).
fn stamp(model: &Model, outputs: bool) -> Stamp {
	let digest = model.cells.iter().fold(u64::from(outputs), |acc, c| {
		let outs = if outputs && c.kind == CellKind::Code {
			c.outputs
				.items()
				.iter()
				.fold(c.outputs.items().len() as u64, |acc, i| acc.wrapping_mul(31).wrapping_add(i.rev))
		} else {
			0
		};
		mix(mix(acc, c.doc.borrow().version), outs)
	});
	(model.cells.rev(), digest)
}

/// A block's find & replace.
#[derive(Default)]
pub struct Find {
	/// The bar, once opened.
	bar:       Option<FindBar>,
	/// Open.
	open:      bool,
	/// The options.
	opts:      Options,
	/// The query's matcher (`None`: empty or invalid).
	matcher:   Option<Matcher>,
	/// The query, for the editors' marks.
	query:     Option<Query>,
	/// The regex error.
	error:     Option<String>,
	/// The matches.
	hits:      Vec<Hit>,
	/// The current match.
	current:   Option<usize>,
	/// What the matches were collected from.
	stamp:     Stamp,
	/// The indices of the cells holding source matches (valid while the
	/// stamp holds).
	hit_cells: Vec<usize>,
	/// The query or options changed: collect again.
	stale:     bool,
	/// After collecting again, the current match is the first at or after
	/// this (cell index, place, byte).
	resume:    Option<(usize, Place, usize)>,
	/// Markdown and raw cells showing their source for their matches.
	opened:    HashSet<u32>,
	/// Bumped when the query or options change.
	rev:       u64,
	/// The current match scrolls into view after the next sync.
	reveal:    bool,
	/// The cell whose editor holds the current match selected.
	selected:  Option<u32>,
}

impl Find {
	/// The bar's root while it is open.
	pub fn open_root(&self) -> Option<NodeId> {
		self.bar.as_ref().filter(|_| self.open).map(FindBar::root)
	}

	/// `3 of 12`, `12`, `No results`, `10,000+`; empty without a query.
	fn label(&self) -> String {
		if self.matcher.is_none() {
			return String::new();
		}
		if self.hits.is_empty() {
			return tr!("blocks.notebook.no_results").into_owned();
		}
		let total = if self.hits.len() >= CAP {
			format!("{}+", thousands(CAP))
		} else {
			thousands(self.hits.len())
		};
		match self.current {
			Some(i) => format!("{} of {total}", thousands(i + 1)),
			None => total,
		}
	}

	/// Collects the matches again when the query changed or `model`'s cells
	/// differ from what they were collected from.
	fn refresh(&mut self, model: &Model) {
		if self.stale || self.stamp != stamp(model, self.opts.outputs) {
			self.recollect(model);
		}
	}

	/// Collects the matches again; the current one stays where it was (or
	/// moves to [`Find::resume`]).
	fn recollect(&mut self, model: &Model) {
		let anchor = self.resume.take().or_else(|| {
			let hit = self.hits.get(self.current?)?;
			Some((model.index(hit.cell)?, hit.place, hit.range.start))
		});
		self.stale = false;
		self.stamp = stamp(model, self.opts.outputs);
		self.hit_cells.clear();
		let Some(matcher) = &self.matcher else {
			self.hits.clear();
			self.current = None;
			return;
		};
		let outputs: Vec<Option<Rope>> = model
			.cells
			.iter()
			.map(|c| {
				(self.opts.outputs && c.kind == CellKind::Code && !c.outputs.is_empty())
					.then(|| Rope::from(c.outputs.text()))
			})
			.collect();
		let docs: Vec<_> = model
			.cells
			.iter()
			.map(|c| (c.key, c.doc.borrow()))
			.collect();
		self.hits = collect(
			docs
				.iter()
				.zip(&outputs)
				.map(|((key, doc), o)| (*key, &doc.text, o.as_ref())),
			matcher,
		);
		// Hits come in notebook order: a cell's source hits are adjacent.
		for hit in self.hits.iter().filter(|h| h.place == Place::Source) {
			if let Some(i) = model.index(hit.cell)
				&& self.hit_cells.last() != Some(&i)
			{
				self.hit_cells.push(i);
			}
		}
		self.current = anchor.and_then(|at| self.first_from(model, at));
	}

	/// The first match at or after `at` (cell index, place, byte), wrapping.
	fn first_from(&self, model: &Model, at: (usize, Place, usize)) -> Option<usize> {
		if self.hits.is_empty() {
			return None;
		}
		let pos = |h: &Hit| (model.index(h.cell).unwrap_or(usize::MAX), h.place, h.range.start);
		Some(self.hits.iter().position(|h| pos(h) >= at).unwrap_or(0))
	}
}

/// Opens block `id`'s bar (`replacing`: with the replace row), the query
/// selected; an editor's one-line selection seeds it.
pub fn open(app: &mut Tern, id: u64, replacing: bool) {
	let seed = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.and_then(|view| {
			let key = view.editing(&app.ui)?;
			let doc = view.model.as_ref()?.get(key)?.doc.borrow();
			let sel = view
				.views
				.get(key)?
				.code?
				.view(&app.ui)?
				.selections()
				.primary();
			let text = doc.text.text(sel.range()).into_owned();
			(!text.is_empty() && !text.contains('\n') && text.len() < 256).then_some(text)
		});
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	if view.find.bar.is_none() {
		let scroll = view.scroll(ui);
		let Some(main) = ui.parent(scroll) else {
			return;
		};
		view.find.bar = Some(mount(ui, main, id));
	}
	let find = &mut view.find;
	let was_open = find.open;
	find.open = true;
	if replacing && let Some(bar) = &mut find.bar {
		bar.set_replacing(ui, true);
	}
	find.patch_bar(ui);
	let Some(bar) = &find.bar else {
		return;
	};
	bar.refresh_keys(ui);
	if let Some(seed) = &seed {
		bar.set_query(ui, seed);
	}
	let nodes = bar.nodes();
	let field = if replacing && was_open {
		nodes.replace
	} else {
		nodes.query
	};
	ui.focus(field);
	ui.select_input(field);
	if seed.is_some() || !was_open {
		let model = view.model.as_ref();
		// The search starts at the active cell.
		find.resume = model.and_then(|m| Some((m.active()?, Place::Source, 0)));
		changed_in(ui, view);
	}
}

/// [`super::world::Script::Find`]: opens block `id`'s bar (with the
/// replace row holding `with`) searching for `text` from the active cell.
#[cfg(native)]
pub fn script(app: &mut Tern, id: u64, text: &str, with: Option<&str>) {
	open(app, id, with.is_some());
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let Some(bar) = &view.find.bar else {
		return;
	};
	bar.set_query(ui, text);
	if let Some(with) = with {
		ui.set_input_value(bar.nodes().replace, with);
	}
	ui.focus(bar.nodes().query);
	view.find.current = None;
	view.find.resume = view
		.model
		.as_ref()
		.and_then(|m| Some((m.active()?, Place::Source, 0)));
	changed_in(ui, view);
	app.render();
}

impl Find {
	/// The shared renderer owns both live inputs. Patch only notebook chrome.
	fn patch_bar(&self, doc: &mut Document) {
		let Some(bar) = &self.bar else {
			return;
		};
		let nodes = bar.nodes();
		let error = self.error.as_deref();
		ui!(patch doc, nodes.root =>
			<div class="nb-find" class:on={self.open}
				class:erred={error.is_some()} aria-label={tr!("blocks.notebook.find_in_notebook")}>
				{nodes.row}
				{nodes.replace_row}
				<div class="nb-find-err" role="alert">{error.unwrap_or_default()}</div>
			</div>
		);
		ui!(patch doc, nodes.count =>
			<span class:none={self.matcher.is_some() && self.hits.is_empty()}>{self.label()}</span>
		);
		ui!(patch doc, nodes.query =>
			<input class:bad={error.is_some()} placeholder={tr!("blocks.notebook.find_in_notebook")}
				aria-label={tr!("blocks.notebook.find_in_notebook")}/>
		);
		for (option, on) in [
			(FindOption::Case, self.opts.case),
			(FindOption::Word, self.opts.word),
			(FindOption::Regex, self.opts.regex),
			(FindOption::Within, self.opts.outputs),
		] {
			bar.set_toggle(doc, option, on);
		}
	}
}

/// Mounts the (closed) bar into `parent`.
fn mount(doc: &mut Document, parent: NodeId, id: u64) -> FindBar {
	let find = FindBar::mount(doc, parent, FindSkin::EDITOR, true);
	let nodes = find.nodes();
	doc.provide(nodes.root, CodePolicy {
		keys: |doc, chord| match chord {
			CodeChord::Find(true) => {
				keymap::shown_label(&keymap::Action::Notebook(NotebookChord::FindReplace))
			},
			chord => code_keys(doc, chord),
		},
		..CodePolicy::default()
	});
	doc.remove_attr(nodes.within, "disabled");
	doc.set_attr(nodes.within, "title", tr!("blocks.notebook.search_outputs_too"));
	doc.set_text(nodes.within, &tr!("blocks.notebook.out"));
	doc.on_action::<FindAction>(nodes.root, move |doc, action| {
		let action = *action;
		crate::view::defer(doc, move |app| match action {
			FindAction::Changed => changed(app, id),
			FindAction::Toggle(option) => {
				let index = match option {
					FindOption::Case => 0,
					FindOption::Word => 1,
					FindOption::Regex => 2,
					FindOption::Within => 3,
				};
				toggle(app, id, index);
			},
			FindAction::Step(direction) => step(app, id, direction == FindDirection::Previous),
			FindAction::Close => close(app, id),
			FindAction::Replace(scope) => replace(app, id, scope == ReplaceScope::All),
			FindAction::SubmitGoto => {},
			FindAction::OpenReplace | FindAction::ToggleReplace => toggle_replace(app, id),
		});
		true
	});
	find
}

/// The query or the options changed: a new matcher, the matches again.
fn changed(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	if let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) {
		changed_in(ui, view);
	}
	app.render();
}

/// [`changed`] on `view`: the current match becomes the first from where
/// the last one was (incremental search), revealed.
fn changed_in(doc: &Document, view: &mut NotebookView) {
	let find = &mut view.find;
	let Some(bar) = &find.bar else {
		return;
	};
	let pattern = bar.query(doc);
	find.rev += 1;
	match compile(pattern, find.opts) {
		Ok(matcher) => {
			find.query = matcher.as_ref().map(|_| query(pattern, find.opts));
			find.matcher = matcher;
			find.error = None;
		},
		Err(e) => {
			find.query = None;
			find.matcher = None;
			find.error = Some(e);
		},
	}
	if find.resume.is_none()
		&& let Some(model) = &view.model
	{
		let at = find
			.current
			.and_then(|i| find.hits.get(i))
			.and_then(|h| Some((model.index(h.cell)?, h.place, h.range.start)))
			.or_else(|| Some((model.active()?, Place::Source, 0)));
		find.resume = at;
	}
	find.stale = true;
	find.reveal = true;
}

/// Flips toggle `i` (case, word, regex, outputs) and searches again.
pub fn toggle(app: &mut Tern, id: u64, i: usize) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let o = &mut view.find.opts;
	let flag = match i {
		0 => &mut o.case,
		1 => &mut o.word,
		2 => &mut o.regex,
		_ => &mut o.outputs,
	};
	*flag = !*flag;
	changed_in(ui, view);
	app.render();
}

/// Shows or hides the replace row.
fn toggle_replace(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	if let Some(bar) = &mut view.find.bar {
		bar.toggle_replace(ui);
	}
}

/// The next (`back`: previous) match becomes current, wrapping.
pub fn step(app: &mut Tern, id: u64, back: bool) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let NotebookView { find, model: Some(model), .. } = view else {
		return;
	};
	find.refresh(model);
	let n = find.hits.len();
	if n == 0 {
		return;
	}
	find.current = Some(match find.current {
		Some(i) if back => (i + n - 1) % n,
		Some(i) => (i + 1) % n,
		None => {
			let active = model.active().unwrap_or(0);
			let from = find
				.first_from(model, (active, Place::Source, 0))
				.unwrap_or(0);
			if back { (from + n - 1) % n } else { from }
		},
	});
	find.reveal = true;
	app.render();
}

/// Closes block `id`'s bar: the marks go, markdown opened for its matches
/// renders again, focus goes back to the current match's cell.
pub fn close(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let NotebookView { find, model, views, refocus, .. } = view;
	if !find.open {
		return;
	}
	find.open = false;
	find.patch_bar(ui);
	let editing = views.values().find(|v| v.editing(ui)).map(|v| v.key);
	let current = find.current.and_then(|i| find.hits.get(i)).cloned();
	if let Some(model) = model {
		for key in find.opened.drain() {
			if Some(key) != editing
				&& let Some(cell) = model.get_mut(key)
			{
				cell.rendered = true;
			}
		}
		for (cv, mark) in views.marked_mut() {
			if mark.take().is_some()
				&& let Some(cell) = model.get(cv.key)
				&& let Some(code) = cv.code
			{
				let cell_doc = cell.doc.borrow();
				code.with_view(ui, |ui, v| v.mark_matches(ui, &cell_doc, None, None));
			}
		}
		for cv in views.values() {
			ui.remove_class(cv.root, "nb-found");
		}
		*refocus = Some(match current {
			Some(hit)
				if hit.place == Place::Source
					&& model
						.get(hit.cell)
						.is_some_and(|c| c.kind == CellKind::Code) =>
			{
				Focus::Editor(hit.cell, Caret::Keep)
			},
			_ => Focus::List,
		});
	}
	app.render();
}

/// Replaces the current match (then steps to the next) or, `all`, every
/// source match: one undoable cell operation.
pub fn replace(app: &mut Tern, id: u64, all: bool) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let NotebookView { find, model: Some(model), .. } = view else {
		return;
	};
	let Some(bar) = &find.bar else {
		return;
	};
	let template = bar.replacement(ui).to_owned();
	find.refresh(model);
	let Some(matcher) = &find.matcher else {
		return;
	};
	if all {
		let keys: Vec<u32> = find
			.hits
			.iter()
			.filter(|h| h.place == Place::Source)
			.map(|h| h.cell)
			.collect();
		let indices: Vec<usize> = keys.iter().filter_map(|&k| model.index(k)).collect();
		let (Some(&lo), Some(&hi)) = (indices.iter().min(), indices.iter().max()) else {
			return;
		};
		let sources: HashMap<u32, String> = keys
			.iter()
			.filter_map(|&k| {
				let doc = model.get(k)?.doc.borrow();
				Some((k, replaced(&doc.text, matcher, &template, None)))
			})
			.collect();
		model.rewrite(lo..hi + 1, |key, cell| {
			if let Some(source) = sources.get(&key) {
				cell.source.clone_from(source);
			}
		});
		find.current = None;
	} else {
		let Some(hit) = find
			.current
			.and_then(|i| find.hits.get(i))
			.filter(|h| h.place == Place::Source)
			.cloned()
		else {
			// No current source match yet: the first one becomes current.
			let at = model.active().unwrap_or(0);
			find.current = find
				.first_from(model, (at, Place::Source, 0))
				.and_then(|i| {
					find.hits[i..]
						.iter()
						.position(|h| h.place == Place::Source)
						.map(|p| i + p)
				});
			find.reveal = true;
			app.render();
			return;
		};
		let Some(index) = model.index(hit.cell) else {
			return;
		};
		let (source, grown) = {
			let text = &model.cells[index].doc.borrow().text;
			let source = replaced(text, matcher, &template, Some(&hit.range));
			let grown = source.len() + hit.range.end - text.len();
			(source, grown)
		};
		model.rewrite(index..index + 1, |_, cell| cell.source.clone_from(&source));
		// The next match is the first after the replacement.
		find.resume = Some((index, Place::Source, grown.max(hit.range.start + 1)));
		find.stale = true;
	}
	find.reveal = true;
	app.render();
}

/// Before the cells sync: the matches collected again when the cells
/// changed, the current match's cell selected (its collapsed headings
/// expanded) and markdown or raw cells holding matches showing their
/// source.
pub fn prepare(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let NotebookView { find, model: Some(model), .. } = view else {
		return;
	};
	if !find.open {
		return;
	}
	find.refresh(model);
	if find.reveal
		&& let Some(hit) = find.current.and_then(|i| find.hits.get(i))
		&& let Some(index) = model.index(hit.cell)
	{
		contents::unfold(model, hit.cell);
		if model.selection.active != hit.cell {
			model.select(index);
		}
	}
	for &i in &find.hit_cells {
		if let Some(cell) = model.cells.get_mut(i)
			&& cell.kind != CellKind::Code
			&& cell.rendered
		{
			cell.rendered = false;
			find.opened.insert(cell.key);
		}
	}
}

/// After the cells synced: the bar's count and error, every mounted
/// editor's marks, and the current match revealed.
pub fn sync(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let scroll = view.scroll(ui);
	let NotebookView { find, model: Some(model), views, .. } = view else {
		return;
	};
	if !find.open {
		return;
	}
	find.patch_bar(ui);
	let current = find.current.and_then(|i| find.hits.get(i)).cloned();
	let rev = find.rev;
	// The provider reconciles the keyed rows before projecting search marks.
	for (cell, (cv, mark)) in model.cells.iter().zip(views.marked_mut()) {
		ui.toggle_class(
			cv.root,
			"nb-found",
			current
				.as_ref()
				.is_some_and(|h| h.cell == cell.key && h.place == Place::Output),
		);
		let Some(code) = cv.code else {
			*mark = None;
			continue;
		};
		let here = current
			.as_ref()
			.filter(|h| h.cell == cell.key && h.place == Place::Source)
			.map(|h| h.range.clone());
		let want = (code.root(), rev, here.clone());
		if mark.as_ref() != Some(&want) {
			let cell_doc = cell.doc.borrow();
			code.with_view(ui, |ui, v| v.mark_matches(ui, &cell_doc, find.query.as_ref(), here));
			*mark = Some(want);
		}
	}
	if !std::mem::take(&mut find.reveal) {
		return;
	}
	let Some(hit) = current else {
		return;
	};
	// The match selected in another cell before becomes a caret there.
	if let Some(was) = find
		.selected
		.filter(|&k| k != hit.cell || hit.place != Place::Source)
		&& let (Some(cell), Some(code)) = (model.get(was), views.get_mut(was).and_then(|v| v.code))
	{
		let cell_doc = cell.doc.borrow();
		code.with_view(ui, |ui, v| {
			let at = v.selections().primary().start();
			v.set_selections(ui, &cell_doc, Selections::single(Selection::new(at, at)));
			v.layout(ui, &cell_doc);
		});
	}
	find.selected = (hit.place == Place::Source).then_some(hit.cell);
	let (Some(cell), Some(cv)) = (model.get(hit.cell), views.get_mut(hit.cell)) else {
		return;
	};
	let port = ui.rect(scroll).raw();
	let top = ui.node(scroll).scroll[1];
	let cell_top = ui.rect(cv.root).raw().y - port.y + top;
	let at = match (&hit.place, cv.code) {
		(Place::Source, Some(code)) => {
			let r = hit.range.clone();
			let cell_doc = cell.doc.borrow();
			let box_rect = code
				.with_view(ui, |ui, v| {
					v.set_selections(ui, &cell_doc, Selections::single(Selection::new(r.start, r.end)));
					v.layout(ui, &cell_doc);
					v.caret_box(ui, &cell_doc)
				})
				.flatten();
			box_rect.map(|b| (b.y - ui.rect(cv.root).raw().y + cell_top, b.h))
		},
		_ => None,
	};
	match at {
		Some((y, h)) => {
			let margin = (port.h * 0.2).min(80.0);
			if y < top + margin || y + h > top + port.h - margin {
				ui.scroll_to(scroll, 0.0, y - port.h / 3.0, ScrollBehavior::Instant);
			}
		},
		None => ui.scroll_into_view(cv.root, ScrollBlock::Nearest),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn hits(
		cells: &[(&str, Option<&str>)],
		pattern: &str,
		opts: Options,
	) -> Vec<(u32, Place, String)> {
		let ropes: Vec<(Rope, Option<Rope>)> = cells
			.iter()
			.map(|(s, o)| (Rope::from(*s), o.map(Rope::from)))
			.collect();
		let matcher = compile(pattern, opts)
			.expect("compiles")
			.expect("not empty");
		collect(
			ropes
				.iter()
				.enumerate()
				.map(|(i, (s, o))| (i as u32, s, o.as_ref())),
			&matcher,
		)
		.into_iter()
		.map(|h| {
			let text = match h.place {
				Place::Source => cells[h.cell as usize].0,
				Place::Output => cells[h.cell as usize].1.unwrap_or_default(),
			};
			(h.cell, h.place, text[h.range].to_owned())
		})
		.collect()
	}

	#[test]
	fn matches_run_across_cells_in_order_sources_before_outputs() {
		let cells =
			[("df = load()\ndf.head()", Some("df shape")), ("print('x')", None), ("DF", None)];
		let found = hits(&cells, "df", Options::default());
		let found: Vec<(u32, Place, &str)> =
			found.iter().map(|(c, p, t)| (*c, *p, t.as_str())).collect();
		assert_eq!(found, [
			(0, Place::Source, "df"),
			(0, Place::Source, "df"),
			(0, Place::Output, "df"),
			(2, Place::Source, "DF"),
		]);
		let cased = hits(&cells, "df", Options { case: true, ..Options::default() });
		assert_eq!(cased.len(), 3, "match case leaves DF out");
	}

	#[test]
	fn whole_words_and_regexes() {
		let cells = [("total = totals + subtotal", None)];
		assert_eq!(hits(&cells, "total", Options { word: true, ..Options::default() }), [(
			0,
			Place::Source,
			String::from("total")
		)]);
		let re = hits(&cells, r"\w*total\w*", Options { regex: true, ..Options::default() });
		assert_eq!(re.iter().map(|h| h.2.as_str()).collect::<Vec<_>>(), [
			"total", "totals", "subtotal"
		]);
		assert!(compile("(unclosed", Options { regex: true, ..Options::default() }).is_err());
		assert!(compile("(unclosed", Options::default()).is_ok(), "a literal parenthesis is fine");
		assert!(
			compile("", Options::default())
				.expect("empty is no search")
				.is_none()
		);
	}

	#[test]
	fn replacing_one_or_every_match() {
		let text = Rope::from("a1 b2 a3");
		let opts = Options { regex: true, ..Options::default() };
		let m = compile(r"a(\d)", opts).expect("ok").expect("some");
		assert_eq!(replaced(&text, &m, "x$1", None), "x1 b2 x3");
		assert_eq!(replaced(&text, &m, "x$1", Some(&(6..8))), "a1 b2 x3");
		let lit = compile("a", Options::default()).expect("ok").expect("some");
		assert_eq!(replaced(&text, &lit, "$1", None), "$11 b2 $13", "literal templates stay literal");
	}
}

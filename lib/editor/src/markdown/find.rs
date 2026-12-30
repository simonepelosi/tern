//! Find in rendered Markdown: the find bar ([`stencil_code::find::FindBar`],
//! the code view's, with its keys) searches the text the view draws, not the
//! Markdown. Hidden syntax (`**`, link targets, fences) never matches, a
//! soft line break reads as the space it draws, each block is a line and an
//! atom (image, math, HTML) one object character: the text assistive
//! technologies read ([`a11y::document_text`]), remade when the tree
//! changes.
//!
//! The current match becomes the editor's selection, so its source offsets
//! ([`MarkdownEditor::selection`]) carry over to Source mode (⌘E); the
//! overlay marks the matches on screen ([`marks`]). Replace changes the text
//! as typing over the match would: it keeps the marks (bold, a link) of the
//! text it replaces, and Markdown syntax in the replacement is escaped, so it
//! shows as typed. A match holding an atom stays. Rendered Markdown has no
//! go-to.

use std::ops::Range;

use stencil_code::{
	Document, Feel, Undoable,
	find::{FindAction, FindBar, FindDirection, FindOption, Mode as FindMode, ReplaceScope},
	keys::Chord,
};
use stencil_markdown::edit::{
	Node, Selection as TreeSelection,
	transform::{Mappable, TextChange},
};
use stencil_textbuf::{ChangeSet, Rope, Selection};
use stencil_ui::{NodeId, gfx};

use super::{
	MarkdownEditor, MarkdownHandle,
	a11y::{self, Window},
	hooks,
	input::{Did, report, with},
};
use crate::{data::outline::ops, host::EditorAction};

/// Handles a [`FindAction`] emitted from rendered Markdown's [`FindBar`].
pub(crate) fn on_action(doc: &mut stencil_ui::Document, root: NodeId, action: &FindAction) -> bool {
	match *action {
		FindAction::Changed => changed(doc, root),
		FindAction::Toggle(option) => toggle(doc, root, option),
		FindAction::Step(direction) => step(doc, root, direction == FindDirection::Previous),
		FindAction::Close => close(doc, root),
		FindAction::Replace(scope) => replace(doc, root, scope),
		FindAction::OpenReplace => {
			let _ = with(doc, root, |ed, ui, doc| ed.open_find(ui, doc, true));
		},
		FindAction::ToggleReplace => {
			let _ = with(doc, root, |ed, ui, _| ed.find.toggle_replace(ui));
		},
		FindAction::SubmitGoto => return false,
	}
	true
}

/// How far past the viewport's first and last positions the marks scan
/// (bytes of drawn text): a match on the top or bottom line that starts
/// above or ends below them still shows.
const SLACK: usize = 1_024;

/// The text find searches, made from one document tree.
pub struct Haystack {
	/// The tree it was made from.
	doc:  Node,
	/// The drawn text.
	text: Rope,
	/// Its map to document positions.
	map:  Window,
}

/// The haystack of `doc`: `slot`'s, or made anew when `slot` holds
/// another tree's (`find`'s captured selection then follows the edit).
fn haystack<'a>(slot: &'a mut Option<Haystack>, find: &mut FindBar, doc: &Node) -> &'a Haystack {
	if !slot.as_ref().is_some_and(|h| h.doc.ptr_eq(doc)) {
		let _span = tracing::trace_span!("md_find_text").entered();
		let (text, map) = a11y::document_text(doc);
		if let Some(old) = slot.as_ref().filter(|_| find.captures()) {
			let was = old.text.to_string();
			if let Some(edit) = ops::diff(&was, &text) {
				find.map_scope(&ChangeSet::replace(was.len(), edit.range, edit.text));
			}
		}
		*slot = Some(Haystack { doc: doc.clone(), text: Rope::from(text), map });
	}
	slot.as_ref().expect("made above")
}

impl MarkdownEditor {
	/// The selection's ends in the drawn text.
	fn drawn_selection(&mut self) -> Range<usize> {
		let sel = self.editor.state().selection;
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		hay.map.at_of(sel.from())..hay.map.at_of(sel.to())
	}

	/// The find bar's root while it is open ([`FindBar::open_root`]).
	pub fn find_bar(&self) -> Option<NodeId> {
		self.find.open_root()
	}

	/// Whether find may replace text.
	const fn replaces(&self, doc: &Document) -> bool {
		self.editor.editable() && !doc.read_only()
	}

	/// Opens the find bar (⌘F, ⌥⌘F with its replace row: `replacing`), the
	/// selection's drawn text (under 256 bytes, one line) as the query.
	pub(crate) fn open_find(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		replacing: bool,
	) {
		let r = self.drawn_selection();
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		if self.find.show_again(ui, FindMode::Find, replacing, &r) {
			return;
		}
		let seed = (!r.is_empty() && r.len() < 256).then(|| hay.text.text(r.clone()).into_owned());
		self.find.set_within(ui, (!r.is_empty()).then_some(r));
		self.find.set_replaces(ui, self.replaces(doc));
		self
			.find
			.show(ui, FindMode::Find, replacing, seed.as_deref());
		self.find_changed(ui, doc);
	}

	/// ⌘E (Use Selection for Find): the selection's drawn text (or the
	/// word at the caret) becomes the query; the text keeps focus.
	pub(crate) fn use_selection_for_find(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let r = self.drawn_selection();
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		let word = stencil_code::select::word_of(&hay.text, Selection::new(r.start, r.end));
		if word.is_empty() {
			return;
		}
		let text = hay.text.text(word.range()).into_owned();
		self.find.set_within(ui, (!r.is_empty()).then_some(r));
		self.find.set_replaces(ui, self.replaces(doc));
		self.find.show(ui, FindMode::Find, false, Some(&text));
		self.focus(ui);
		self.find_changed(ui, doc);
	}

	/// The query or an option changed: a new search, and the first match
	/// at or after the selection becomes current and selected.
	pub(crate) fn find_changed(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let from = self.drawn_selection().start;
		self.find_from(ui, doc, from);
	}

	/// Searches anew: the first match at or after `from` (drawn text offset)
	/// becomes current and selected.
	fn find_from(&mut self, ui: &mut stencil_ui::Document, doc: &Document, from: usize) {
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		match self.find.search(ui, &hay.text, from, doc.waker().clone()) {
			Some(r) => self.select_match(ui, r),
			None => self.dirty = true,
		}
	}

	/// ⌘G / ⇧⌘G: the next or previous match (wrapping) becomes current and
	/// selected.
	pub(crate) fn find_step(&mut self, ui: &mut stencil_ui::Document, doc: &Document, back: bool) {
		if self.find.is_stale() {
			self.find_changed(ui, doc);
		}
		let r = self.drawn_selection();
		let from = if back {
			r.start
		} else {
			r.end.max(r.start + usize::from(r.is_empty()))
		};
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		if let Some(m) = self.find.find_next(&hay.text, from, back) {
			self.select_match(ui, m);
		}
	}

	/// Replaces the current match, then steps to the next one after it, or
	/// every match in one undo step. The edits land in `out`; returns how
	/// many matches were replaced.
	pub(super) fn find_replace(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		scope: ReplaceScope,
		out: &mut Vec<Did>,
	) -> usize {
		if !self.replaces(doc) {
			out.push(Did::Refused);
			return 0;
		}
		if self.find.is_stale() {
			self.find_changed(ui, doc);
		}
		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		let positions = |r: Range<usize>| Some(hay.map.pos_at(r.start)?..hay.map.pos_at(r.end)?);
		let Some(replacements) = self.find.replacements(ui, &hay.text, scope) else {
			return 0;
		};
		let changes: Vec<TextChange> = replacements
			.edits()
			.iter()
			.filter_map(|e| Some((positions(e.range.clone())?, e.text.clone())))
			.collect();
		let current = self.find.current().and_then(positions);
		let within = self.find.within().and_then(positions);

		let mut tr = self.editor.state().tr();
		let replaced = tr.replace_text(&changes);
		let mapping = tr.mapping().clone();
		let map = |r: &Range<usize>| mapping.map(r.start, -1)..mapping.map(r.end, 1);
		let current = current.as_ref().map(map);
		if replaced > 0 {
			// The replacement stays selected: a caret after a `/` would open the
			// slash menu.
			if let Some(r) = &current {
				let sel = TreeSelection::between(tr.doc(), r.start, r.end, None);
				tr.set_selection(sel);
			}
			let hooks = hooks(ui, self.root);
			self.editor.dispatch(ui, tr, &mut self.kit.views(&hooks));
			self.drain(ui, doc, out);
		}

		let hay = haystack(&mut self.haystack, &mut self.find, &self.editor.state().doc);
		if let Some(r) = within.as_ref().map(map) {
			let within = hay.map.at_of(r.start)..hay.map.at_of(r.end);
			self.find.set_within(ui, Some(within));
		}
		match (scope, current) {
			(ReplaceScope::Current, Some(r)) => {
				let from = hay.map.at_of(r.end);
				self.find_from(ui, doc, from);
			},
			_ => self.find_changed(ui, doc),
		}
		replaced
	}

	/// Closes the find bar (its marks fade); focus returns to the text.
	pub(crate) fn close_find(&mut self, ui: &mut stencil_ui::Document) {
		self.find.hide(ui);
		self.focus(ui);
		self.dirty = true;
	}

	/// Selects match `r` (drawn text offsets), scrolled into view: the bar
	/// moves off it, or, docked (a phone), the match goes to the upper third
	/// of what the bar leaves.
	fn select_match(&mut self, ui: &mut stencil_ui::Document, r: Range<usize>) {
		let Some(hay) = &self.haystack else {
			return;
		};
		let (Some(a), Some(h)) = (hay.map.pos_at(r.start), hay.map.pos_at(r.end)) else {
			return;
		};
		let state = self.editor.state();
		let mut tr = state.tr();
		tr.set_selection(TreeSelection::between(&state.doc, a, h, None));
		tr.scroll_into_view();
		let hooks = hooks(ui, self.root);
		self.editor.dispatch(ui, tr, &mut self.kit.views(&hooks));
		self.settle(ui);
		if self.find.docked() {
			let bar = ui.rect(self.find.root()).raw().h;
			let y = ((self.viewport(ui).h - bar).max(0.0) / 3.0).floor();
			self.placement = Some((a, Some(y)));
		}
		self.dirty = true;
		self.epoch = ui.now;
	}
}

/// The find marks on screen into `out` (column px, `col` the column's
/// viewport rect), each with whether it is the current match; none while
/// the bar shows no marks. `scope` takes the selection the bar was opened on
/// ([`FindBar::scope`]).
pub(super) fn marks(
	ed: &mut MarkdownEditor,
	ui: &mut stencil_ui::Document,
	col: gfx::Rect,
	out: &mut Vec<(gfx::Rect, bool)>,
	scope: &mut Vec<gfx::Rect>,
) {
	out.clear();
	scope.clear();
	if ed.find.scope().is_some() {
		// Under the selection itself it would only darken it.
		let selected = ed.drawn_selection();
		let hay = haystack(&mut ed.haystack, &mut ed.find, &ed.editor.state().doc);
		if let Some(r) = ed.find.scope().filter(|r| *r != selected)
			&& let (Some(a), Some(b)) = (hay.map.pos_at(r.start), hay.map.pos_at(r.end))
		{
			ed.editor.view().selection_rects(ui, a, b, scope);
			for r in scope {
				*r = *r - col.origin();
			}
		}
	}
	if !ed.find.marks_shown() {
		return;
	}
	let view = ui.rect_now(ed.root).raw();
	let column = ui.rect_now(ed.editor.root()).raw();
	let size = ed.editor.state().doc.content().size();
	let x = column.x + 1.0;
	let first = ed
		.editor
		.view()
		.pos_at_coords(ui, x, view.y.max(column.y) + 1.0)
		.map_or_default(|p| p.pos);
	let last = ed
		.editor
		.view()
		.pos_at_coords(ui, x, (view.y + view.h).min(column.y + column.h) - 1.0)
		.map_or(size, |p| p.pos)
		.max(first);
	let hay = haystack(&mut ed.haystack, &mut ed.find, &ed.editor.state().doc);
	let lo = hay.map.at_of(first).saturating_sub(SLACK);
	let hi = (hay.map.at_of(last) + SLACK).min(hay.text.len());
	ed.find.scan(&hay.text, lo..hi);
	let current = ed.find.current();
	let mut at = None;
	let mut rects = Vec::new();
	for m in ed.find.visible() {
		let (Some(a), Some(b)) = (hay.map.pos_at(m.start), hay.map.pos_at(m.end)) else {
			continue;
		};
		rects.clear();
		ed.editor.view().selection_rects(ui, a, b, &mut rects);
		let is_current = current.as_ref() == Some(m);
		if is_current {
			at = rects.iter().copied().reduce(|all, r| all.union(&r));
		}
		out.extend(rects.iter().map(|r| (*r - col.origin(), is_current)));
	}
	ed.find.avoid(ui, at);
}

/// Runs code chord `chord` in `root`'s rendered Markdown when it is
/// one of find's (⌘F, ⌥⌘F, ⌘G / ⇧⌘G, Use Selection for Find); whether it ran
/// (false: another chord, or the editor is not mounted or hidden).
pub fn find_chord(ui: &mut stencil_ui::Document, root: NodeId, chord: Chord) -> bool {
	if !matches!(chord, Chord::Find(_) | Chord::FindStep(_) | Chord::UseSelection) {
		return false;
	}
	if ui.has_class(root, "ed-off") || MarkdownHandle::from_root(root).view(ui).is_none() {
		return false;
	}
	let _ = with(ui, root, |ed, ui, doc| match chord {
		Chord::FindStep(back) => ed.find_step(ui, doc, back),
		Chord::UseSelection => ed.use_selection_for_find(ui, doc),
		_ => ed.open_find(ui, doc, chord == Chord::Find(true)),
	});
	if matches!(chord, Chord::FindStep(_)) {
		ui.emit(root, EditorAction::SelectionChanged);
	}
	true
}

/// The find bar's query or an option changed.
pub fn changed(ui: &mut stencil_ui::Document, root: NodeId) {
	let _ = with(ui, root, |ed, ui, doc| ed.find_changed(ui, doc));
}

/// Toggles an option and searches again using the captured selection.
pub fn toggle(ui: &mut stencil_ui::Document, root: NodeId, option: FindOption) {
	let _ = with(ui, root, |ed, ui, doc| {
		ed.find.flip(ui, option);
		ed.find_changed(ui, doc);
	});
}

/// Steps to the next (`back`: previous) match.
pub fn step(ui: &mut stencil_ui::Document, root: NodeId, back: bool) {
	let _ = with(ui, root, |ed, ui, doc| ed.find_step(ui, doc, back));
	ui.emit(root, EditorAction::SelectionChanged);
}

/// Replaces the current match or every one.
fn replace(ui: &mut stencil_ui::Document, root: NodeId, scope: ReplaceScope) {
	let mut out = Vec::new();
	let Some((replaced, touch)) =
		with(ui, root, |ed, ui, doc| (ed.find_replace(ui, doc, scope, &mut out), ed.keys.is_some()))
	else {
		return;
	};
	report(ui, root, out);
	// A finger's Replace All: an outcome, undoable from a toast.
	if touch && replaced > 0 && scope == ReplaceScope::All {
		ui.emit(root, EditorAction::Feel(Feel::Success));
		ui.emit(root, EditorAction::Undoable(Undoable::Replaced(replaced)));
	}
}

/// Closes the find bar.
pub fn close(ui: &mut stencil_ui::Document, root: NodeId) {
	let _ = with(ui, root, |ed, ui, _| ed.close_find(ui));
}

/// Use Selection for Find from the context menu.
pub(crate) fn use_selection(ui: &mut stencil_ui::Document, root: NodeId) {
	let _ = with(ui, root, |ed, ui, doc| ed.use_selection_for_find(ui, doc));
}

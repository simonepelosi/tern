//! The focused editor as hosts drive it: native editing, the host's text
//! system and IME composition.

use std::rc::Weak;

use stencil_ui::ClipboardData;

use super::*;
use crate::kinds::{editing::byte_to_utf16, editor::utf16_to_byte};

/// A grid's input handlers run without borrowing the application. Only the
/// surface still receiving input can supply its editor and tray state.
struct GridView {
	instance: InstanceUid,
	state:    Weak<RefCell<State>>,
}

impl View {
	/// Whether a modal search takes the program's keys in place of its
	/// editor. A touch host keeps an existing keyboard up for this handoff.
	pub fn picker_search(&self, ui: &stencil_ui::Document) -> bool {
		open_picker(ui, &self.st.borrow()).is_some_and(|(_, m)| kinds::picker::searching(ui, m))
	}

	/// Whether the focused editor takes `op` now, keeping it for its program
	/// (typeahead, [`kinds::editor::keeps`]) or through native editing
	/// ([`crate::kinds::editing`]): hosts keep the keys it applies to from
	/// the program.
	pub fn accepts(&self, ui: &stencil_ui::Document, op: EditOp<'_>) -> bool {
		let st = self.st.borrow();
		Accepting::new(ui, &st).accepts(op)
	}

	/// The commands of `commands` the focused editor takes now
	/// ([`View::accepts`]), finding the open picker and the focused editor
	/// once for all of them.
	pub fn accepted(
		&self,
		ui: &stencil_ui::Document,
		commands: impl IntoIterator<Item = EditCommand>,
	) -> Vec<EditCommand> {
		let st = self.st.borrow();
		let accepting = Accepting::new(ui, &st);
		commands
			.into_iter()
			.filter(|&c| accepting.accepts(EditOp::Command(c)))
			.collect()
	}

	/// Whether plain `PageUp` and `PageDown` page the pane instead of reaching
	/// the program, as a chat app's message field pages its history:
	/// `surface` (one of `surfaces`) is inline, or a screen surface standing
	/// in for the inline one ([`Surfaces::stand_in`]), and not suspended
	/// (its `main` scrolls with the pane), the focus is the `dock`'s editor
	/// (omp's composer) and no list is open at its caret (omp's
	/// autocomplete, which pages with them), or the question that has the
	/// keys is collapsed ([`dialog`]).
	pub fn pages_pane(
		&self,
		ui: &stencil_ui::Document,
		surfaces: &Surfaces,
		surface: &Surface,
	) -> bool {
		let flows = match surface.mode() {
			SurfaceMode::Inline => true,
			SurfaceMode::Screen => !surfaces.covers(surface),
			SurfaceMode::Flow | SurfaceMode::Block => false,
		};
		self.pages_pane_with(ui, flows && !surface.doc().suspended())
	}

	/// Same as [`Self::pages_pane`], taking the precomputed `flows` flag
	/// (whether the live surface flows in the pane and is not suspended).
	pub fn pages_pane_with(&self, ui: &stencil_ui::Document, flows: bool) -> bool {
		if !flows {
			return false;
		}
		let st = self.st.borrow();
		if st.composer.ask.hides_keys() {
			return true;
		}
		let dock = st.regions[1];
		let composing = st
			.editing
			.focus
			.as_ref()
			.and_then(|id| st.nodes.get(id))
			.is_some_and(|m| {
				m.kind == Kind::Editor && ui.contains(m.el) && ui.ancestors(m.el).any(|a| a == dock)
			});
		composing && !list_at_caret(ui, &st)
	}

	/// Applies `op` to the focused editor: keeps it for its program
	/// (typeahead, an empty [`Edited`]), or natively: its selection moves, or
	/// the host gets the `edit` event (its `sf` set) to send the program and
	/// text for the clipboard. `None` when it does not apply
	/// ([`View::accepts`]). An edit in a collapsed question opens it
	/// ([`dialog`]).
	pub fn edit(&mut self, ui: &mut stencil_ui::Document, op: EditOp<'_>) -> Option<Edited> {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		if !replayable(ui, st) {
			return None;
		}
		let picker = open_picker(ui, st)
			.filter(|(_, m)| picker_takes(m, op))
			.map(|(id, _)| id.to_owned());
		if let Some(id) = picker {
			let sf = st.sf.clone();
			let m = st.nodes.get_mut(&id)?;
			let edited = picker_edit(ui, m, &id, &sf, op);
			st.dirty = true;
			return Some(edited);
		}
		if st.composer.ask.hides_keys() && Accepting::new(ui, st).accepts(op) {
			dialog::collapse(st, ui, false);
		}
		let id = st.editing.focus.clone()?;
		let m = st.nodes.get_mut(&id)?;
		if !matches!(m.kind, Kind::Editor | Kind::Input) {
			return None;
		}
		if !st.host.hibernated && kinds::editor::keep(ui, m, op) {
			st.refit.push(id);
			st.dirty = true;
			return Some(Edited::default());
		}
		if kinds::editor::holds(m) || !edits_natively(ui, st, op) {
			return None;
		}
		let m = st.nodes.get_mut(&id)?;
		// The link to the program is lost, or what was typed meanwhile has
		// yet to reach it: the draft edits here and goes as a whole once the
		// link is back ([`View::set_offline`]).
		let drafting = !st.host.hibernated && (st.host.offline || kinds::editor::unsent(m));
		let mut edited = kinds::editor::edit(ui, m, &id, op, st.host.hibernated || drafting)?;
		if drafting {
			kinds::editor::drafted(m);
			edited.event = None;
			st.editing.redraw.push(id.clone());
			st.editing.waiting = true;
		} else if kinds::editor::replay_finished(m) {
			st.editing.redraw.push(id.clone());
		}
		if let Some(Value::Object(ev)) = &mut edited.event {
			ev.insert("sf".into(), Value::String(st.sf.clone()));
		}
		st.refit.push(id);
		st.dirty = true;
		Some(edited)
	}

	/// Takes the state of the link to the program: `offline`, lost (what is
	/// written to it waits until it is back), at `now`. Going offline, what
	/// each editor expects the program to show (input that may never reach
	/// it) becomes its unsent draft, edited here from then on
	/// ([`View::edit`]); once the link is back, the next sync sends each
	/// draft as one `edit` replacing the program's text, again until the
	/// program shows it, and a Return waits for that ([`View::unsent`]).
	pub fn set_offline(&mut self, offline: bool, now: f64) {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		if st.host.offline == offline {
			return;
		}
		st.host.offline = offline;
		// A hibernated surface's editors edit locally anyway, their draft
		// handed to the program it wakes ([`View::local_draft`]); a program
		// without `edit` events takes its text as keys only, which the link
		// keeps for it.
		if offline && !st.host.hibernated && st.host.features.edit {
			let mut fields = Vec::new();
			for kind in [Kind::Editor, Kind::Input] {
				fields.extend(st.nodes.entries_of_kind(kind).map(|(id, _)| id.clone()));
			}
			for id in fields {
				if let Some(m) = st.nodes.get_mut(&id)
					&& kinds::editor::go_offline(m, now)
				{
					st.editing.redraw.push(id);
					st.editing.waiting = true;
				}
			}
		}
		st.dirty = true;
	}

	/// Whether an editor keeps a draft the program has not shown yet
	/// ([`View::set_offline`]): input that would act on the program's text,
	/// a Return sending it, waits for it.
	pub fn unsent(&self) -> bool {
		let st = self.st.borrow();
		[Kind::Editor, Kind::Input]
			.into_iter()
			.any(|kind| st.nodes.of_kind(kind).any(kinds::editor::unsent))
	}

	/// Whether dropping the view would lose input: an editor holds some its
	/// program does not have, or some for the program waits to be taken
	/// ([`View::take`]). What the program has comes back with its document,
	/// so an empty composer, or text the program shows, holds nothing.
	pub fn holds_input(&self) -> bool {
		let st = self.st.borrow();
		[Kind::Editor, Kind::Input]
			.into_iter()
			.any(|kind| st.nodes.of_kind(kind).any(kinds::editor::holds_input))
			|| st.out.iter().any(Output::is_input)
	}

	/// Shows the whole edit sent when a program woke, without sending it
	/// again. Further typing uses the same expectation as ordinary input.
	pub fn replayed(&mut self, draft: Replay) -> bool {
		let mut st = self.st.borrow_mut();
		if st.editing.focus.as_deref() != Some(&draft.node)
			|| !st.editing.replayable_composers.contains(&draft.node)
		{
			return false;
		}
		let Some(m) = st.nodes.get_mut(&draft.node) else {
			return false;
		};
		kinds::editor::replayed(m, draft.text, draft.cursor, &draft.typed);
		st.editing.redraw.push(draft.node);
		st.dirty = true;
		true
	}

	/// Takes the drafts and kept typing the editors hold from a view whose
	/// program is lost for good: each one's node id, text and caret (UTF-16).
	/// A secret field's goes, as the field's own text does.
	pub fn take_drafts(&mut self) -> Vec<(String, String, usize)> {
		let mut st = self.st.borrow_mut();
		let mut fields = Vec::new();
		for kind in [Kind::Editor, Kind::Input] {
			fields.extend(
				st.nodes
					.entries_of_kind(kind)
					.filter(|(_, m)| kinds::editor::holds_input(m))
					.map(|(id, _)| id.clone()),
			);
		}
		if fields.is_empty() {
			return Vec::new();
		}
		st.dirty = true;
		fields
			.into_iter()
			.filter_map(|id| {
				let (text, cursor) = kinds::editor::take_draft(st.nodes.get_mut(&id)?)?;
				Some((id, text, cursor))
			})
			.collect()
	}

	/// The host wrote `sent` to the program at the focused editor's caret
	/// ([`kinds::editor::sent`]): the typing draws at the caret at once, and
	/// native editing and [`View::host_text`] work on what its text and caret
	/// will be until its frames show them.
	pub fn sent(&mut self, ui: &mut stencil_ui::Document, sent: EditSent<'_>) {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let Some(id) = st.editing.focus.as_ref() else {
			return;
		};
		let Some(m) = st
			.nodes
			.get_mut(id)
			.filter(|m| matches!(m.kind, Kind::Editor | Kind::Input))
		else {
			return;
		};
		// The host still holds what it sends a waking program and shows it
		// itself ([`View::queued`]): expected here too, it would draw twice.
		if st
			.editing
			.queued
			.as_deref()
			.is_some_and(|(held, _)| held == id)
		{
			return;
		}
		if kinds::editor::sent(ui, m, sent) {
			st.refit.push(id.clone());
			st.dirty = true;
		}
		if kinds::editor::replay_finished(m) {
			st.editing.redraw.push(id.clone());
			st.dirty = true;
		}
		// Typing while the draft waits for the link: it edits the draft.
		if !st.host.hibernated
			&& st.host.features.edit
			&& (st.host.offline || kinds::editor::unsent(m))
		{
			kinds::editor::drafted(m);
			st.editing.redraw.push(id.clone());
			st.editing.waiting = true;
			st.dirty = true;
		}
	}

	/// The focused editor's text for the host's text system
	/// ([`kinds::editor::host_text`]) while `shown` (the host shows it
	/// there: Tern's focused pane, the editor its composer) and native
	/// editing applies to it (the setting is on and the program applies
	/// `edit` events); `None` otherwise.
	///
	/// While it is shown and the host's text interaction draws its caret and
	/// selection ([`stencil_ui::HostCaps::text_interaction`]), the editor
	/// is `.hosted` ([`kinds::editor::set_hosted`]); otherwise none is.
	pub fn host_text(&mut self, ui: &mut stencil_ui::Document, shown: bool) -> Option<HostText> {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let text = if shown && st.host.native_edit && replayable(ui, st) {
			st.editing
				.focus
				.as_ref()
				.and_then(|id| st.nodes.get_mut(id))
				.filter(|m| matches!(m.kind, Kind::Editor | Kind::Input) && ui.contains(m.el))
				.and_then(|m| kinds::editor::host_text(ui, m))
		} else {
			None
		};
		let hosted = st
			.editing
			.focus
			.clone()
			.filter(|_| text.is_some() && ui.host_config().caps.text_interaction);
		if st.editing.hosted != hosted {
			if let Some(m) = st
				.editing
				.hosted
				.as_ref()
				.and_then(|id| st.nodes.get_mut(id))
			{
				kinds::editor::set_hosted(ui, m, false);
			}
			st.editing.hosted = hosted;
		}
		// Every time: a node drawn anew under the same id lost the mark.
		if let Some(m) = st
			.editing
			.hosted
			.as_ref()
			.and_then(|id| st.nodes.get_mut(id))
		{
			kinds::editor::set_hosted(ui, m, true);
		}
		text
	}

	/// The host's text system moved the focused editor's selection to
	/// `anchor..focus`: UTF-16 offsets into the text [`View::host_text`]
	/// last gave ([`kinds::editor::select`]). Returns the `edit` event (its
	/// `sf` set) to send the program when its caret moved; `None` when
	/// native editing does not apply.
	pub fn host_select(
		&mut self,
		ui: &mut stencil_ui::Document,
		anchor: usize,
		focus: usize,
	) -> Option<Edited> {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		if !st.host.native_edit || !replayable(ui, st) {
			return None;
		}
		let id = st.editing.focus.clone()?;
		let m = st
			.nodes
			.get_mut(&id)
			.filter(|m| matches!(m.kind, Kind::Editor | Kind::Input))?;
		if kinds::editor::holds(m) {
			return None;
		}
		let mut edited = kinds::editor::select(ui, m, &id, anchor, focus)?;
		if let Some(Value::Object(ev)) = &mut edited.event {
			ev.insert("sf".into(), Value::String(st.sf.clone()));
		}
		st.refit.push(id);
		st.dirty = true;
		Some(edited)
	}

	/// Bind the grid's input handlers to the view of its live surface.
	pub fn bind_grid(ui: &mut stencil_ui::Document, grid: NodeId, live: Option<&Self>) {
		let Some((view, instance)) = live.and_then(|v| Some((v, v.read?))) else {
			ui.take_state::<GridView>(grid);
			return;
		};
		if ui.state::<GridView>(grid).is_some_and(|bound| {
			bound.instance == instance && bound.state.as_ptr() == Rc::as_ptr(&view.st)
		}) {
			return;
		}
		ui.set_state(grid, GridView { instance, state: Rc::downgrade(&view.st) });
	}

	/// Ignore a binding left over from a replaced or suspended surface.
	pub(super) fn grid_state(
		ui: &stencil_ui::Document,
		grid: NodeId,
		live: &Surface,
	) -> Option<Rc<RefCell<State>>> {
		let bound = ui.state::<GridView>(grid)?;
		if bound.instance != live.doc().epoch().instance() {
			return None;
		}
		bound.state.upgrade()
	}

	/// Take kept input before the terminal encodes its next key, provided
	/// the surface currently receiving input still owns this binding.
	pub fn take_kept(ui: &stencil_ui::Document, grid: NodeId, live: &Surface) -> Option<String> {
		let state = Self::grid_state(ui, grid, live)?;
		Self::drain_kept(&mut state.borrow_mut())
	}

	/// Takes the suggestion the focused editor of `live` shows while empty,
	/// for a key that accepts it ([`kinds::editor::take_suggestion`]).
	pub fn take_suggestion(ui: &stencil_ui::Document, grid: NodeId, live: &Surface) -> bool {
		let Some(state) = Self::grid_state(ui, grid, live) else {
			return false;
		};
		let st = &mut *state.borrow_mut();
		st.editing
			.focus
			.as_ref()
			.and_then(|id| st.nodes.get_mut(id))
			.filter(|m| m.kind == Kind::Editor)
			.is_some_and(kinds::editor::take_suggestion)
	}

	/// Takes the typing the program has yet to get (typeahead): the text a
	/// field sent as its prop cleared that the host has not taken
	/// ([`Output::Typed`], which [`View::take`] hands over only after the
	/// next draw), then what the focused editor still keeps
	/// ([`kinds::editor::send_kept`]). Hosts write it to the program, as
	/// typed, ahead of the key about to go to it, so keys typed since the
	/// prop cleared never overtake it. `None` when there is none.
	pub fn send_kept(&mut self) -> Option<String> {
		Self::drain_kept(&mut self.st.borrow_mut())
	}

	fn drain_kept(st: &mut State) -> Option<String> {
		let mut text = String::new();
		for out in st.out.extract_if(.., |out| matches!(out, Output::Typed(_))) {
			if let Output::Typed(sent) = out {
				text.push_str(&sent);
			}
		}
		let kept = st
			.editing
			.focus
			.as_ref()
			.and_then(|id| st.nodes.get_mut(id))
			.filter(|m| matches!(m.kind, Kind::Editor | Kind::Input))
			.and_then(kinds::editor::send_kept);
		if let Some(kept) = kept {
			text.push_str(&kept);
		}
		(!text.is_empty()).then_some(text)
	}

	/// Whether the focused editor is a `secret` field: the host's input
	/// field standing in for it takes a password
	/// ([`stencil_ui::Document::set_secret`]).
	pub fn secret(&self) -> bool {
		let st = self.st.borrow();
		st.editing
			.focus
			.as_ref()
			.and_then(|id| st.nodes.get(id))
			.is_some_and(|m| {
				matches!(m.kind, Kind::Editor | Kind::Input) && kinds::editor::is_secret(m)
			})
	}

	/// Whether a plain Return in the focused editor keeps the view where it
	/// is (`part::stays`): its composer's sends are answered elsewhere, such
	/// as follow-ups to a side question's note.
	pub fn sends_stay(&self, surface: &Surface) -> bool {
		let st = self.st.borrow();
		let doc = surface.doc();
		st.editing
			.focus
			.as_deref()
			.and_then(|id| doc.get(id))
			.is_some_and(|field| part::in_staying_composer(doc, field))
	}

	/// Draws the host's IME composition `preedit` at the focused editor's
	/// caret, and none in any other (`None`: no composition). Keys and the
	/// commit still go to the program, whose next frame shows the text; a
	/// pointer action commits it first ([`commit_composition`]).
	pub fn compose(&mut self, ui: &mut stencil_ui::Document, preedit: Option<&Preedit>) {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let preedit = preedit.filter(|p| !p.text.is_empty());
		let target = preedit.and_then(|_| st.editing.focus.clone()).filter(|id| {
			st.nodes
				.get(id)
				.is_some_and(|m| matches!(m.kind, Kind::Editor | Kind::Input))
		});
		if st.editing.composing != target
			&& let Some(old) = st.editing.composing.take()
			&& let Some(m) = st.nodes.get_mut(&old)
			&& kinds::editor::compose(ui, m, None)
		{
			st.refit.push(old);
			st.dirty = true;
		}
		st.editing.composing.clone_from(&target);
		if let Some(id) = target
			&& let Some(m) = st.nodes.get_mut(&id)
			&& kinds::editor::compose(ui, m, preedit)
		{
			st.refit.push(id);
			st.dirty = true;
		}
	}

	/// The misspelled word drawn under viewport point `at` in an editor, with
	/// its replacement guesses: a context menu offers them, a pick goes
	/// through [`View::replace`]. `None` off a `typo` decoration, without a
	/// spell checker, or when the program does not apply `edit` events.
	pub fn misspelling_at(&self, ui: &stencil_ui::Document, at: Vec2) -> Option<Misspelling> {
		let st = self.st.borrow();
		if !st.host.features.edit {
			return None;
		}
		st.nodes
			.entries_of_kind(Kind::Editor)
			.chain(st.nodes.entries_of_kind(Kind::Input))
			.filter(|(_, m)| ui.contains(m.el))
			.find_map(|(id, m)| kinds::editor::misspelling_at(ui, m, id, at))
	}

	/// The `edit` event (its `sf` set) replacing `typo` with `with`, for the
	/// host to send the program; `None` when the editor is gone or its text
	/// no longer holds the word.
	pub fn replace(&self, typo: &Misspelling, with: &str) -> Option<Value> {
		let st = self.st.borrow();
		let mut event = kinds::editor::replace(st.nodes.get(&typo.node)?, typo, with)?;
		if let Value::Object(ev) = &mut event {
			ev.insert("sf".into(), Value::String(st.sf.clone()));
		}
		Some(event)
	}

	/// The dock composer's draft, for a host editing it elsewhere (Tern's
	/// draft editor, ⌃G): its focused editor, else the composer's first,
	/// with the attachments `surface` shows in the composer's chips row
	/// ([`attachments`], pasted texts [`unfolded`]). `None` without a drawn
	/// composer editor, while native editing steps aside from it
	/// ([`kinds::editor::content`]) or when the program does not apply
	/// `edit` events, which [`View::redraft`] sends.
	pub fn draft(&self, ui: &stencil_ui::Document, surface: &Surface) -> Option<Draft> {
		let st = self.st.borrow();
		if !st.host.features.edit {
			return None;
		}
		let (node, m) = composer_editor(ui, &st)?;
		let (text, cursor) = kinds::editor::content(ui, m)?;
		let cursor = utf16_to_byte(&text, cursor);
		let doc = surface.doc();
		let mut attachments =
			composer::composer_node(&st, doc).map_or_default(|col| attachments(doc, col));
		if let Some(editor) = doc.get(node) {
			unfolded(editor, &mut attachments);
		}
		Some(Draft { node: node.to_owned(), text, cursor, attachments })
	}

	/// Whether [`View::draft`] has a draft now, without copying its text or
	/// reading its attachments.
	pub fn has_draft(&self, ui: &stencil_ui::Document) -> bool {
		let st = self.st.borrow();
		st.host.features.edit
			&& composer_editor(ui, &st).is_some_and(|(_, m)| kinds::editor::has_content(ui, m))
	}

	/// The dock composer's editor as edited here, for a host to hand to a
	/// program it wakes ([`View::redraft`]): its node id, its text (the
	/// local edits of a hibernated surface included, [`View::edit`]) and the
	/// caret as a byte offset into it. Unlike [`View::draft`], it asks
	/// nothing of the program. `None` without a drawn composer editor or
	/// while native editing steps aside from it ([`kinds::editor::content`]).
	pub fn local_draft(&self, ui: &stencil_ui::Document) -> Option<LocalDraft> {
		let st = self.st.borrow();
		let (node, m) = composer_editor(ui, &st)?;
		let (text, cursor, decor) = kinds::editor::content_with_decor(ui, m)?;
		let cursor = utf16_to_byte(&text, cursor);
		Some(LocalDraft { node: node.to_owned(), text, cursor, decor })
	}

	/// Whether an internal widget handler (such as a phone form or mention chip)
	/// mutated a hibernated composer draft locally since the last check.
	pub fn take_local_draft_dirty(&self) -> bool {
		std::mem::take(&mut self.st.borrow_mut().editing.local_draft_dirty)
	}

	/// What `copied` (an [`Edited::copy`]) puts on the clipboard
	/// ([`Copied::clipboard`]): images by their blobs in `surfaces`, and the
	/// labels of the pasted texts in its live surface's composer chips as
	/// those texts.
	pub fn clipboard(&self, copied: Copied, surfaces: &Surfaces) -> ClipboardData {
		if !copied
			.decor
			.iter()
			.any(crate::CopiedDecor::needs_attachment)
		{
			return copied.clipboard(surfaces, &[]);
		}
		let st = self.st.borrow();
		let attachments = surfaces.live().map_or_default(|surface| {
			let doc = surface.doc();
			composer::composer_node(&st, doc).map_or_default(|col| attachments(doc, col))
		});
		copied.clipboard(surfaces, &attachments)
	}

	/// The `edit` event (its `sf` set) putting `text` in composer editor
	/// `node` ([`Draft::node`]) in place of what it holds now, the caret at
	/// byte `cursor` of `text`, for the host to send the program. What it
	/// holds stays where it ends in the last `kept` bytes of `text`, with the
	/// attachments there. `None` when that editor is gone or native editing
	/// steps aside from it.
	pub fn redraft(
		&mut self,
		ui: &mut stencil_ui::Document,
		node: &str,
		text: &str,
		kept: usize,
		cursor: usize,
	) -> Option<Value> {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let m = st
			.nodes
			.get_mut(node)
			.filter(|m| m.kind == Kind::Editor && ui.contains(m.el))?;
		let cursor = byte_to_utf16(text, cursor.min(text.len()));
		let mut event = kinds::editor::rewrite(ui, m, node, text, kept, cursor)?;
		if let Value::Object(ev) = &mut event {
			ev.insert("sf".into(), Value::String(st.sf.clone()));
		}
		st.refit.push(node.to_owned());
		st.dirty = true;
		Some(event)
	}

	/// The focused editor's drawn caret element, if any.
	pub fn caret(&self, ui: &stencil_ui::Document) -> Option<NodeId> {
		let st = self.st.borrow();
		let caret = st.nodes.get(st.editing.focus.as_deref()?)?.caret?;
		ui.contains(caret).then_some(caret)
	}
}

/// The dock composer's local draft ([`View::local_draft`]).
#[derive(Clone, Debug, PartialEq)]
pub struct LocalDraft {
	/// The composer editor's node id.
	pub node:   String,
	/// Its text, local edits of a hibernated surface included.
	pub text:   String,
	/// The caret, a byte offset into `text`.
	pub cursor: usize,
	/// Remapped `decor` array (`Some(Value::Array(_))`), `Some(Value::Null)`
	/// when all prior decorations were removed, or `None` when none existed.
	pub decor:  Option<Value>,
}

/// The dock composer's draft ([`View::draft`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
	/// The composer editor's node id.
	pub node:        String,
	/// Its text as the program holds it (omp's attachments as their inline
	/// labels, `📷 #1`).
	pub text:        String,
	/// The caret, a byte offset into `text`.
	pub cursor:      usize,
	/// The attachments the composer holds, in its chips row's order.
	pub attachments: Vec<Attachment>,
}

/// An attachment the composer holds (omp's chips), as its draft names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
	/// Its label, the exact text standing for it in the draft (`📷 #1`).
	pub label:     String,
	/// What it is.
	pub kind:      AttachmentKind,
	/// The picture's blob id (an image's; a video's contact sheet).
	pub blob:      Option<String>,
	/// Normalized waveform amplitude peaks (`0..=255`) for audio attachments.
	pub peaks:     Vec<u8>,
	/// Pasted text's first lines.
	pub preview:   Option<String>,
	/// The card's caption (`800x600`, `+42 lines`).
	pub caption:   Option<String>,
	/// Pasted text's full content, when the program sends it: the `plain`
	/// of the composer editor's `decor` range over the label, else the
	/// card's `expansion`.
	pub expansion: Option<String>,
}

/// What an [`Attachment`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttachmentKind {
	/// A picture.
	Image,
	/// A video (its contact sheet as the picture).
	Video,
	/// An audio recording (its waveform peaks in [`Attachment::peaks`]).
	Audio,
	/// Pasted text.
	Text,
}

/// The attachments composer `col` holds: one per card of its chips row
/// (`omp.composer.chips`), named by the card's `head`. Its kind is the
/// card's `kind` prop (`image`, `video`, `paste`), else an image child
/// makes it a picture and none pasted text; the image child's `blob` is
/// its picture, a paste's first text child its preview and the last text
/// child the caption.
/// Joins `spans` back into text, restoring the single space omp's
/// `normalizeIconSpans` strips on either side of an `icon` span so card
/// heads (`\u{f15c}` + `#1`) match the editor's un-normalized text (`\u{f15c}
/// #1`).
fn plain_with_icon_spaces(spans: &[crate::text::Span]) -> String {
	let mut out = String::new();
	let mut prev_icon = None;
	for span in spans {
		if span.t.is_empty() {
			continue;
		}
		let is_icon = span.has("icon");
		if let Some(was_icon) = prev_icon
			&& was_icon != is_icon
			&& !out.ends_with(char::is_whitespace)
			&& !span.t.starts_with(char::is_whitespace)
		{
			out.push(' ');
		}
		out.push_str(&span.t);
		prev_icon = Some(is_icon);
	}
	out
}

fn chip_label(card: &Node) -> Option<String> {
	let label = plain_with_icon_spaces(&Props(card.props()).text("head"));
	let trimmed = label.trim();
	(!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn attachments(doc: &Document, col: &Node) -> Vec<Attachment> {
	let Some(chips) = composer::find(doc, col, |n| part::composer(n) == Some("attachments")) else {
		return Vec::new();
	};
	let spans = |n: &Node| -> String {
		Props(n.props())
			.spans_or_text()
			.into_iter()
			.map(|s| s.t)
			.collect()
	};
	doc.children(chips)
		.filter(|card| card.kind() == Kind::Card)
		.filter_map(|card| {
			let props = Props(card.props());
			let label = chip_label(card)?;
			let image = doc.children(card).find(|n| n.kind() == Kind::Image);
			let wave = doc
				.children(card)
				.find(|n| n.kind() == Kind::Meter && Props(n.props()).str("style") == Some("wave"));
			let kind = match props.str("kind") {
				Some("image") => AttachmentKind::Image,
				Some("video") => AttachmentKind::Video,
				Some("audio") => AttachmentKind::Audio,
				Some("paste") => AttachmentKind::Text,
				_ if image.is_some() => AttachmentKind::Image,
				_ if wave.is_some() => AttachmentKind::Audio,
				_ => AttachmentKind::Text,
			};
			let peaks: Vec<u8> = wave.map_or_default(|n| {
				Props(n.props())
					.arr("peaks")
					.iter()
					.take(512)
					.filter_map(|v| {
						let f = v.as_f64()?;
						#[expect(
							clippy::cast_possible_truncation,
							clippy::cast_sign_loss,
							reason = "clamped 0..=255 waveform peak"
						)]
						f.is_finite()
							.then_some((f.clamp(0.0, 1.0) * 255.0).round() as u8)
					})
					.collect()
			});
			let texts: Vec<String> = doc
				.children(card)
				.filter(|n| n.kind() == Kind::Text)
				.map(spans)
				.collect();
			let (preview, caption) = match kind {
				AttachmentKind::Text => (texts.first().cloned(), texts.get(1).cloned()),
				AttachmentKind::Image | AttachmentKind::Video | AttachmentKind::Audio => {
					(None, texts.last().cloned())
				},
			};
			Some(Attachment {
				label,
				kind,
				blob: image
					.and_then(|n| Props(n.props()).str("blob"))
					.map(str::to_owned),
				peaks,
				preview,
				caption,
				expansion: props.str("expansion").map(str::to_owned),
			})
		})
		.collect()
}

/// Gives each pasted text among `attachments` the `plain` of the `decor`
/// range over its label in composer editor `editor`: the text that label
/// stands for (omp sends it there, on the range it owns, rather than on the
/// card). Paste `decor` entries (`richAtom.type == "paste"`) still unfold
/// even if the card's label changed or no card was drawn.
fn unfolded(editor: &Node, attachments: &mut Vec<Attachment>) {
	let text = editor.text();
	for decor in Props(editor.props()).arr("decor") {
		let Some(d) = decor.as_object().map(Props) else {
			continue;
		};
		let (Some(plain), Some(from), Some(to)) = (d.str("plain"), d.count("from"), d.count("to"))
		else {
			continue;
		};
		let Some(label) = text.get(utf16_to_byte(text, from)..utf16_to_byte(text, to)) else {
			continue;
		};
		if let Some(a) = attachments
			.iter_mut()
			.find(|a| a.kind == AttachmentKind::Text && a.label == label)
		{
			a.expansion = Some(plain.to_owned());
		} else if d.obj("richAtom").and_then(|a| a.str("type")) == Some("paste") {
			attachments.push(Attachment {
				label:     label.to_owned(),
				kind:      AttachmentKind::Text,
				blob:      None,
				peaks:     Vec::new(),
				preview:   None,
				caption:   None,
				expansion: Some(plain.to_owned()),
			});
		}
	}
}

/// Full text of a clicked composer paste `card` (`omp.composer.chip`,
/// `kind="paste"`).
pub fn paste_for_card(doc: &Document, st: &State, card: &Node) -> Option<String> {
	let col = composer::composer_node(st, doc)?;
	let editor = composer::find(doc, col, |n| n.kind() == Kind::Editor)?;
	let label = chip_label(card)?;
	let ed_text = editor.text();
	Props(editor.props()).arr("decor").iter().find_map(|decor| {
		let d = decor.as_object().map(Props)?;
		let (plain, from, to) = (d.str("plain")?, d.count("from")?, d.count("to")?);
		let slice = ed_text.get(utf16_to_byte(ed_text, from)..utf16_to_byte(ed_text, to))?;
		(slice == label).then(|| plain.to_owned())
	})
}

/// Full text and editable `omp.composer.chip` card id for an inline `paste`
/// atom at UTF-16 `from` in `editor`.
pub fn paste_at(
	doc: &Document,
	st: &State,
	editor: &Node,
	from: usize,
) -> Option<(String, String)> {
	let ed_text = editor.text();
	let (plain, label) = Props(editor.props())
		.arr("decor")
		.iter()
		.find_map(|decor| {
			let d = decor.as_object().map(Props)?;
			if d.count("from") != Some(from)
				|| d.obj("richAtom").and_then(|a| a.str("type")) != Some("paste")
			{
				return None;
			}
			let (plain, to) = (d.str("plain")?, d.count("to")?);
			let label = ed_text.get(utf16_to_byte(ed_text, from)..utf16_to_byte(ed_text, to))?;
			Some((plain.to_owned(), label))
		})?;
	let chips = composer::composer_node(st, doc)
		.and_then(|col| composer::find(doc, col, |n| part::composer(n) == Some("attachments")))?;
	let card = doc
		.children(chips)
		.filter(|c| c.kind() == Kind::Card)
		.find(|c| {
			let p = Props(c.props());
			p.str("role") == Some("omp.composer.chip")
				&& p.str("kind") == Some("paste")
				&& p.obj("actions").and_then(|a| a.str("click")) == Some("edit")
				&& chip_label(c).as_deref() == Some(label)
		})?
		.id()
		.to_owned();
	Some((plain, card))
}

/// Has the editor `want` names leave that range of its text (UTF-16
/// offsets), and its caret, out of its drawing, and the editor that did
/// until now draw its whole text again (`None`: no editor elides).
///
/// A picker asks while its search bar shows that text
/// ([`kinds::picker`]'s `anchor.query`); [`Editing::elided`] keeps the
/// range for the editor's next frames.
pub fn elide(
	ui: &mut stencil_ui::Document,
	st: &mut State,
	want: Option<(String, (usize, usize))>,
) {
	if st.editing.elided == want {
		return;
	}
	let was = std::mem::replace(&mut st.editing.elided, want);
	let now = st.editing.elided.clone();
	// The editor that elided and the one that does now; one that stays is
	// asked twice, the second time for nothing.
	for id in was.into_iter().chain(now.clone()).map(|(id, _)| id) {
		let range = now
			.as_ref()
			.filter(|(editor, _)| *editor == id)
			.map(|&(_, range)| range);
		if let Some(m) = st.nodes.get_mut(&id)
			&& matches!(m.kind, Kind::Editor | Kind::Input)
			&& kinds::editor::elide(ui, m, range)
		{
			st.refit.push(id);
			st.dirty = true;
		}
	}
}

/// Refreshes the set of writable prompt composer editor ids in `dock` from
/// `doc` (empty when a blocking prerequisite overlay/ask dialog is active).
pub(super) fn sync_replayable_composers(st: &mut State, doc: &stencil_term::surface::Document) {
	st.editing.replayable_composers.clear();
	if doc.has_blocking_overlay() {
		return;
	}
	let Some(dock) = doc.get("dock") else {
		return;
	};
	fn collect(
		doc: &stencil_term::surface::Document,
		node: &stencil_term::surface::Node,
		out: &mut Vec<String>,
	) {
		if node.prop("hidden").and_then(Value::as_bool) == Some(true)
			|| stencil_term::surface::part::asks(node)
		{
			return;
		}
		if node.kind() == Kind::Editor {
			let role = node.role();
			let non_prompt_role =
				matches!(role, Some("omp.editor.ask" | "omp.editor.bash" | "omp.editor.python"));
			let readonly = node.prop("readonly").and_then(Value::as_bool) == Some(true);
			let disabled = node.prop("disabled").and_then(Value::as_bool) == Some(true);
			if !non_prompt_role
				&& !readonly
				&& !disabled
				&& stencil_term::surface::part::in_prompt_composer(doc, node)
			{
				out.push(node.id().to_owned());
			}
		}
		for child in doc.children(node) {
			collect(doc, child, out);
		}
	}
	collect(doc, dock, &mut st.editing.replayable_composers);
}

/// With no program to receive edits, only a writable prompt composer field can
/// consume input locally.
fn replayable(ui: &stencil_ui::Document, st: &State) -> bool {
	!st.host.hibernated
		|| composer_editor(ui, st).is_some_and(|(id, m)| {
			st.editing.focus.as_deref() == Some(id) && kinds::editor::has_content(ui, m)
		})
}

/// Whether field `id` may be edited locally (always when live; only writable
/// prompt composers when hibernated).
pub(crate) fn replayable_field(ui: &stencil_ui::Document, st: &State, id: &str) -> bool {
	!st.host.hibernated
		|| (st.editing.replayable_composers.iter().any(|r| r == id)
			&& st.nodes.get(id).is_some_and(|m| {
				m.kind == Kind::Editor && ui.contains(m.el) && kinds::editor::has_content(ui, m)
			}))
}

/// The dock composer's writable prompt editor (node id and mounted state): the
/// focused editor when it is one, else the first drawn in the composer.
pub(super) fn composer_editor<'s>(
	ui: &stencil_ui::Document,
	st: &'s State,
) -> Option<(&'s str, &'s Mounted)> {
	let dock = st.regions[1];
	let col = st
		.composer
		.ids
		.borrow()
		.col
		.as_deref()
		.and_then(|id| st.nodes.get(id))
		.map(|m| m.el)
		.filter(|&el| ui.contains(el) && ui.ancestors(el).any(|a| a == dock))?;
	let inside = |id: &str, m: &Mounted| {
		m.kind == Kind::Editor
			&& st.editing.replayable_composers.iter().any(|r| r == id)
			&& ui.contains(m.el)
			&& ui.ancestors(m.el).any(|a| a == col)
	};
	let focused = st
		.editing
		.focus
		.as_ref()
		.and_then(|id| st.nodes.get_key_value(id))
		.filter(|(id, m)| inside(id, m));
	focused
		.or_else(|| {
			st.nodes
				.entries_of_kind(Kind::Editor)
				.find(|(id, m)| inside(id, m))
		})
		.map(|(id, m)| (id.as_str(), m))
}

/// The focused node, when it is an `editor` or `input` drawn.
pub(super) fn focused_editor(st: &State) -> Option<&Mounted> {
	let m = st.nodes.get(st.editing.focus.as_ref()?)?;
	matches!(m.kind, Kind::Editor | Kind::Input).then_some(m)
}

/// The picker open in `layer` (its node id and mounted state), when there is
/// one: its query is the field select all works on ([`picker_takes`]).
fn open_picker<'s>(ui: &stencil_ui::Document, st: &'s State) -> Option<(&'s String, &'s Mounted)> {
	let layer = st.regions[2];
	st.nodes.entries_of_kind(Kind::Picker).find(|(_, m)| {
		kinds::picker::is_modal(m) && ui.contains(m.el) && ui.ancestors(m.el).any(|a| a == layer)
	})
}

/// Whether picker `m` takes `op` for its program's query, which the
/// program keeps and edits from its keys: select all while it has a query
/// ([`kinds::picker::select_all`]), and, while that is selected, what
/// replaces or takes it (typing, a paste, ⌫ and the deletes, cut, copy).
/// Every other key stays the program's.
fn picker_takes(m: &Mounted, op: EditOp<'_>) -> bool {
	if kinds::picker::query(m).is_none() {
		return false;
	}
	match op {
		EditOp::Command(EditCommand::SelectAll) => true,
		EditOp::Insert(_) => kinds::picker::selected(m),
		EditOp::Command(cmd) => {
			kinds::picker::selected(m)
				&& matches!(
					cmd,
					EditCommand::Copy
						| EditCommand::Cut
						| EditCommand::DeleteBackward
						| EditCommand::DeleteForward
						| EditCommand::DeleteWordBackward
						| EditCommand::DeleteWordForward
						| EditCommand::DeleteToLineStart
						| EditCommand::DeleteToLineEnd
				)
		},
	}
}

/// Applies `op` to picker `m`'s (node `id`, surface `sf`) query
/// ([`picker_takes`]): select all selects it whole; copy copies it; with it
/// selected, cut, a delete or typing asks the program to clear it (the
/// picker's `clear` action) and ends the selection, typed text then going
/// on to the program as typed ([`Edited::pass`]).
fn picker_edit(
	ui: &mut stencil_ui::Document,
	m: &mut Mounted,
	id: &str,
	sf: &str,
	op: EditOp<'_>,
) -> Edited {
	let query = kinds::picker::query(m).unwrap_or_default().to_owned();
	let clear = || Some(json!({ "ev": "action", "id": id, "act": "clear", "sf": sf }));
	let edited = match op {
		EditOp::Command(EditCommand::SelectAll) => {
			kinds::picker::select_all(ui, m, true);
			return Edited::default();
		},
		EditOp::Command(EditCommand::Copy) => {
			return Edited { copy: Some(Copied::text(query)), ..Edited::default() };
		},
		EditOp::Command(EditCommand::Cut) => {
			Edited { event: clear(), copy: Some(Copied::text(query)), ..Edited::default() }
		},
		EditOp::Insert(_) => Edited { event: clear(), pass: true, ..Edited::default() },
		EditOp::Command(_) => Edited { event: clear(), ..Edited::default() },
	};
	kinds::picker::select_all(ui, m, false);
	edited
}

/// What [`View::accepts`] reads whatever the op: the open modal picker and
/// the focused editor.
struct Accepting<'a> {
	ui:         &'a stencil_ui::Document,
	st:         &'a State,
	picker:     Option<&'a Mounted>,
	editor:     Option<&'a Mounted>,
	/// [`replayable`]: a hibernated surface takes edits only in the
	/// composer field a wake hands to its program.
	replayable: bool,
	/// `editor`'s text, as the ops asked about read it.
	text_runs:  kinds::editor::TextRuns,
}

impl<'a> Accepting<'a> {
	fn new(ui: &'a stencil_ui::Document, st: &'a State) -> Self {
		let picker = open_picker(ui, st).map(|(_, m)| m);
		let replayable = replayable(ui, st);
		Self {
			ui,
			st,
			picker,
			editor: focused_editor(st),
			replayable,
			text_runs: kinds::editor::TextRuns::default(),
		}
	}

	/// [`View::accepts`]. A hibernated surface keeps no typeahead (no
	/// program runs to take it) and edits its composer locally.
	fn accepts(&self, op: EditOp<'_>) -> bool {
		if !self.replayable {
			return false;
		}
		if self.picker.is_some_and(|m| picker_takes(m, op)) {
			return true;
		}
		let Some(m) = self.editor else {
			return false;
		};
		let hibernated = self.st.host.hibernated;
		(!hibernated && kinds::editor::keeps(m, op))
			|| (!kinds::editor::holds(m)
				&& edits_natively(self.ui, self.st, op)
				&& kinds::editor::accepts(self.ui, m, op, hibernated, &self.text_runs))
	}
}

/// Whether native editing may take `op` from the program, whichever editor
/// has the focus: it is on, the program applies what `op` would send it
/// (undo needs the `undo` feature), `op` is not a list's key, and a line
/// break is in a Markdown prompt.
fn edits_natively(ui: &stencil_ui::Document, st: &State, op: EditOp<'_>) -> bool {
	st.host.native_edit
		&& (st.host.features.undo || op != EditOp::Command(EditCommand::Undo))
		&& !lists_at_caret(ui, st, op)
		&& (st.editing.markdown_prompt || op != EditOp::Command(EditCommand::InsertNewline))
}

/// Whether `op` is a plain ↑/↓ while a list or inline picker is open at the
/// caret, Shift+←/→ while an inline picker is open, or a plain ←/→ while
/// that picker draws `tiles`, or a line break while an inline picker is open:
/// the program's keys, which walk the list or the tiles or step the
/// highlighted row's `level` (omp's thinking effort, shown once the first
/// step opts in). A row with no level leaves Shift+←/→ to the program's own
/// selection, as native editing would.
fn lists_at_caret(ui: &stencil_ui::Document, st: &State, op: EditOp<'_>) -> bool {
	let EditOp::Command(cmd) = op else {
		return false;
	};
	match cmd {
		EditCommand::MoveLeft { extend } | EditCommand::MoveRight { extend } => {
			inline_picker(ui, st).is_some_and(|el| extend || ui.has_class(el, "lay-tiles"))
		},
		EditCommand::InsertNewline => inline_picker(ui, st).is_some(),
		_ => {
			Motion::of(cmd).is_some_and(|(m, extend)| m.is_vertical() && !extend)
				&& list_at_caret(ui, st)
		},
	}
}

/// Whether an `overlay` anchored at an editor's caret (omp's autocomplete
/// list) or an inline picker (`.pk-inline`) is drawn.
pub(super) fn list_at_caret(ui: &stencil_ui::Document, st: &State) -> bool {
	st.nodes
		.of_kind(Kind::Overlay)
		.any(|m| ui.contains(m.el) && ui.has_class(m.el, "at-caret"))
		|| inline_picker(ui, st).is_some()
}

/// The drawn inline picker's element (`.pk-inline`), if one is.
fn inline_picker(ui: &stencil_ui::Document, st: &State) -> Option<NodeId> {
	st.nodes
		.of_kind(Kind::Picker)
		.find(|m| ui.contains(m.el) && ui.has_class(m.el, "pk-inline"))
		.map(|m| m.el)
}

/// The program drew: the wait of what the focused editor expects starts
/// ([`kinds::editor::heard`]), and a timer drops what is still unmatched
/// once it may be over, with the typing drawn for it
/// ([`kinds::editor::lapse`]): no frame may follow to do it.
pub(super) fn program_drew(cx: &mut Cx<'_>) {
	let st = &mut *cx.st;
	let Some(id) = st.editing.focus.as_ref() else {
		return;
	};
	let now = cx.ui.now;
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let Some(wait) = kinds::editor::heard(m, now) else {
		return;
	};
	let (rc, id, owner) = (Rc::clone(cx.rc), id.clone(), m.el);
	cx.ui.after_for(owner, wait + 1.0, move |ui| {
		let Ok(mut st) = rc.try_borrow_mut() else {
			return;
		};
		let st = &mut *st;
		let Some(m) = st.nodes.get_mut(&id) else {
			return;
		};
		if kinds::editor::lapse(ui, m) {
			st.refit.push(id.clone());
			st.dirty = true;
		}
		if kinds::editor::replay_finished(m) {
			st.editing.redraw.push(id);
			st.dirty = true;
		}
	});
}

/// Commits the IME composition the focused editor draws ([`View::compose`])
/// ahead of a pointer action for the program.
///
/// The host's focused field, which holds it, takes it as the input
/// method's commit would ([`stencil_ui::Document::commit_composition`]),
/// so the program reads
/// the text before the action (a password still composing on a phone
/// keyboard as Submit is tapped) and the input method never commits it
/// again.
pub fn commit_composition(st: &State, ui: &mut stencil_ui::Document) {
	if st.editing.composing.is_some()
		&& let Some(field) = ui.focused()
	{
		ui.commit_composition(field);
	}
}

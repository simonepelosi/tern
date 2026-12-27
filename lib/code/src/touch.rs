//! A finger's parts of the code view (a phone, [`CodeView::set_touch`]).
//!
//! - **The hunk bar.** A tap on a change's gutter bar unfolds a 44 px bar under
//!   the hunk's first line, in flow: blank phantom rows above the next line
//!   make its room, so the lines after it move down rather than hide under it
//!   (past the text's last line there is no next line, and the bar floats under
//!   it instead). `Hunk 1/3` · Show Old · + Stage · Revert: the hover bar's and
//!   the peek's actions, for a finger.
//! - **The key strip.** While the text has the keyboard, a 44 px strip at the
//!   view's foot: ⇥ ⇤, `{ } ( ) : ; " =` in a run that scrolls sideways, and ⌕
//!   (find) fixed after it. Its keys keep the keyboard up and play no haptic
//!   (typing).

use stencil_icons::{Icon, IconHandle};
use stencil_ui::{EventKind, NodeId, Tag, css::Property as P, ui};

use crate::{CodeAction, CodeView, Document, Feel, Undoable, find, git::Kind, host, keys::Chord};

/// The hunk bar's height (CSS px, `.ed-hbar`).
const BAR_H: f64 = 44.0;
/// The air above and below the bar inside its room (CSS px).
const BAR_AIR: f64 = 6.0;

/// The open hunk bar.
pub struct HunkBar {
	/// The hunk's key: (first text line, first base line).
	pub key:    (usize, usize),
	/// `.ed-hbar`.
	pub node:   NodeId,
	/// The line whose phantom rows make the bar's room (the one after the
	/// hunk's first line).
	pub line:   usize,
	/// Rows of room.
	pub rows:   u32,
	/// The room is in flow (`line` is in the text).
	pub inflow: bool,
}

/// A key of the strip.
#[derive(Clone, Copy)]
enum StripKey {
	/// ⇥ (false) or ⇤ (true).
	Indent(bool),
	/// Types its text.
	Text(&'static str),
	/// ⌕: the find bar.
	Find,
}

/// The strip's keys: the key, its label and its name.
fn strip() -> [(StripKey, &'static str, std::borrow::Cow<'static, str>); 11] {
	[
		(StripKey::Indent(false), "⇥", stencil_i18n::tr!("touch.indent")),
		(StripKey::Indent(true), "⇤", stencil_i18n::tr!("touch.outdent")),
		(StripKey::Text("{"), "{", stencil_i18n::tr!("touch.left_brace")),
		(StripKey::Text("}"), "}", stencil_i18n::tr!("touch.right_brace")),
		(StripKey::Text("("), "(", stencil_i18n::tr!("touch.left_paren")),
		(StripKey::Text(")"), ")", stencil_i18n::tr!("touch.right_paren")),
		(StripKey::Text(":"), ":", stencil_i18n::tr!("touch.colon")),
		(StripKey::Text(";"), ";", stencil_i18n::tr!("touch.semicolon")),
		(StripKey::Text("\""), "\"", stencil_i18n::tr!("touch.quote")),
		(StripKey::Text("="), "=", stencil_i18n::tr!("touch.equals")),
		(StripKey::Find, "", stencil_i18n::tr!("find.find")),
	]
}

impl CodeView {
	/// Mounts the key strip (hidden until the text has the keyboard:
	/// `.ed-code.touch.typing`).
	pub(crate) fn mount_strip(&mut self, ui: &mut stencil_ui::Document) {
		if self.input.strip.is_some() {
			return;
		}
		let root = self.nodes.root;
		let strip_root = ui.create(Tag::Div);
		ui.append(root, strip_root);
		ui!(patch ui, strip_root =>
			<div class="ed-keys" role="toolbar" aria-label={stencil_i18n::tr!("touch.keys")}/>
		);
		ui.on_event(strip_root, EventKind::PointerDown, |_, ev| {
			// The keyboard stays up.
			ev.keep_focus();
			ev.stop();
		});
		let run = ui.create(Tag::Div);
		ui.add_class(run, "ed-keys-run");
		ui.append(strip_root, run);
		for (key, label, name) in strip() {
			let b = ui.create(Tag::Button);
			ui.add_class(b, "ed-key");
			ui.add_class(b, "tp-press");
			ui.add_class(b, "tp-btn");
			ui.set_attr(b, "aria-label", name);
			if !label.is_empty() {
				ui.append_text(b, label);
			}
			let find = matches!(key, StripKey::Find);
			ui.append(if find { strip_root } else { run }, b);
			ui.on_event(b, EventKind::Click, move |ui, _| strip_key(ui, root, key));
			if find {
				ui.add_class(b, "find");
				IconHandle::mount(Icon::Search, ui, b);
			}
		}
		self.input.strip = Some(strip_root);
	}

	/// Removes the key strip.
	pub(crate) fn unmount_strip(&mut self, ui: &mut stencil_ui::Document) {
		if let Some(node) = self.input.strip.take() {
			ui.remove(node);
		}
	}

	/// The hunk bar's room as phantom rows: (line, rows), in flow only.
	pub(crate) fn bar_room(&self) -> Option<(usize, u32)> {
		self
			.input
			.hunk_bar
			.as_ref()
			.filter(|b| b.inflow)
			.map(|b| (b.line, b.rows))
	}

	/// The blank phantom rows above `line` that make the hunk bar's room
	/// (they come before the line's base rows).
	pub(crate) fn room_rows(&self, line: usize) -> u32 {
		self
			.bar_room()
			.filter(|&(l, _)| l == line)
			.map_or(0, |(_, rows)| rows)
	}

	/// A finger's tap on hunk `i`'s gutter bar: unfolds its bar (another
	/// hunk's closes), or folds it when it is that hunk's. True when it
	/// opened.
	pub(crate) fn tap_hunk(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		i: usize,
	) -> bool {
		let Some(h) = self.git.changes.hunks().get(i) else {
			return false;
		};
		let key = (h.new.start, h.old.start);
		let same = self.input.hunk_bar.as_ref().is_some_and(|b| b.key == key);
		self.close_hunk_bar(ui);
		if same {
			self.sync_phantoms(false);
			self.layout(ui, doc);
			return false;
		}
		self.open_hunk_bar(ui, doc, i);
		true
	}

	/// Unfolds hunk `i`'s bar under its first line.
	pub fn open_hunk_bar(&mut self, ui: &mut stencil_ui::Document, doc: &Document, i: usize) {
		self.close_hunk_bar(ui);
		let Some(h) = self.git.changes.hunks().get(i).cloned() else {
			return;
		};
		let key = (h.new.start, h.old.start);
		let bar_node = ui.create(Tag::Div);
		ui.append(self.nodes.root, bar_node);
		ui!(patch ui, bar_node =>
			<div class="ed-hbar" role="toolbar" aria-label={stencil_i18n::tr!("changes.change")}/>
		);
		ui.on_event(bar_node, EventKind::PointerDown, |_, ev| {
			ev.keep_focus();
			ev.stop();
		});
		self.fill_hunk_bar(ui, doc, bar_node, i);
		let last = doc.text.len_lines();
		let line = h.new.start + 1;
		let z = f64::from(ui.current_zoom(bar_node));
		let row_h = self.font.metrics.map_or(18.0, |m| f64::from(m.h));
		let rows = (2.0f64.mul_add(BAR_AIR, BAR_H) * z / row_h).ceil().max(1.0) as u32;
		self.input.hunk_bar = Some(HunkBar { key, node: bar_node, line, rows, inflow: line < last });
		self.sync_phantoms(false);
		self.layout(ui, doc);
	}

	/// Builds the bar's parts for hunk `i` into `node`.
	fn fill_hunk_bar(&self, ui: &mut stencil_ui::Document, doc: &Document, node: NodeId, i: usize) {
		let code_root = self.nodes.root;
		let h = &self.git.changes.hunks()[i];
		let key = (h.new.start, h.old.start);
		let n = self.git.changes.hunks().len();
		let tone = match h.kind {
			Kind::Added => "add",
			Kind::Modified => "mod",
			Kind::Deleted => "del",
		};
		let show_old_btn = !h.old.is_empty();
		let shown = show_old_btn && self.inline_shown() && self.expanded(h);
		let can_stage = self.git.changes.can_stage();
		let can_revert = !doc.read_only();
		let count_label = stencil_i18n::tr!("touch.hunk", current = i + 1, total = n);
		let old_label = if shown {
			stencil_i18n::tr!("touch.hide_old")
		} else {
			stencil_i18n::tr!("touch.show_old")
		};
		ui!(patch ui, node =>
			<div data-kind={tone}>
				<span class="ed-hbar-n">{count_label}</span>
				<span class="ed-hbar-sp"/>
				if show_old_btn {
					<button class="ed-hbar-b tp-press tp-btn"
						on:click={move |ui, _| show_old(ui, code_root, key)}>{old_label}</button>
				}
				if can_stage {
					<button class="ed-hbar-b stage tp-press tp-btn"
						on:click={move |ui, _| stage(ui, code_root, key)}>{stencil_i18n::tr!("touch.stage")}</button>
				}
				if can_revert {
					<button class="ed-hbar-b revert tp-press tp-btn"
						on:click={move |ui, _| revert(ui, code_root, key)}>{stencil_i18n::tr!("changes.revert")}</button>
				}
			</div>
		);
	}

	/// Folds the hunk bar away (its room stays until the phantoms sync).
	pub(crate) fn close_hunk_bar(&mut self, ui: &mut stencil_ui::Document) {
		if let Some(bar) = self.input.hunk_bar.take() {
			ui.remove(bar.node);
		}
	}

	/// Keeps the hunk bar in its room as the view scrolls; closes it when
	/// its hunk is gone (staged, reverted, edited away).
	pub(crate) fn place_hunk_bar(&mut self, ui: &mut stencil_ui::Document) {
		let Some(bar) = self.input.hunk_bar.as_ref() else {
			return;
		};
		let (key, node, line, rows, inflow) = (bar.key, bar.node, bar.line, bar.rows, bar.inflow);
		let (Some(m), Some(_)) = (self.font.metrics, self.hunk_by_key(key)) else {
			self.close_hunk_bar(ui);
			self.sync_phantoms(false);
			return;
		};
		let z = f64::from(ui.current_zoom(node));
		let row_h = f64::from(m.h);
		let y = if inflow {
			let top = self.text.map.top_of(line) as f64;
			top.mul_add(row_h, -self.offset()) + (f64::from(rows) * row_h - BAR_H * z) * 0.5
		} else {
			let above = line - 1;
			let end = self.text.map.row_of(above) + u64::from(self.text.map.line_rows(above));
			(end as f64).mul_add(row_h, -self.offset()) + BAR_AIR * z
		};
		ui.style(node).set(P::Top, y / z);
	}
}

/// A strip key: indents, types or opens find, as its keys would.
fn strip_key(ui: &mut stencil_ui::Document, root: NodeId, key: StripKey) {
	match key {
		StripKey::Indent(out) => crate::input::run_chord(ui, root, Chord::Indent(out)),
		StripKey::Text(s) => crate::input::type_text(ui, root, s),
		StripKey::Find => {
			host::lend(ui, root, |ui, view, doc| {
				view.open_find(ui, doc, find::Mode::Find, true);
			});
		},
	}
}

/// The hunk bar's Show Old / Hide Old: the base lines inline (or, without
/// inline lines, the peek under the change).
fn show_old(ui: &mut stencil_ui::Document, root: NodeId, key: (usize, usize)) {
	host::lend(ui, root, |ui, view, doc| {
		let Some(i) = view.hunk_by_key(key) else {
			return;
		};
		if view.folds_old(i) {
			view.toggle_old_lines(ui, doc, i);
			if let Some(node) = view.input.hunk_bar.as_ref().map(|b| b.node) {
				view.fill_hunk_bar(ui, doc, node, i);
			}
		} else {
			let line = view.git.changes.hunks()[i].new.start;
			view.open_peek(ui, doc, line);
		}
	});
}

/// The hunk bar's + Stage: emits [`CodeAction::Stage`] and
/// [`CodeAction::Feel`].
fn stage(ui: &mut stencil_ui::Document, root: NodeId, key: (usize, usize)) {
	host::run(ui, root, |ui, view, doc, out| {
		let patch = view
			.hunk_by_key(key)
			.and_then(|i| view.stage_change(doc, i));
		view.close_hunk_bar(ui);
		view.sync_phantoms(false);
		view.layout(ui, doc);
		if let Some(hunk) = patch {
			out.push(CodeAction::Stage(hunk));
			out.push(CodeAction::Feel(Feel::Success));
		}
	});
}

/// The hunk bar's Revert: the hunk back to its base lines as one undoable
/// edit, with Warning and [`CodeAction::Undoable`] naming how many lines.
fn revert(ui: &mut stencil_ui::Document, root: NodeId, key: (usize, usize)) {
	enum Outcome {
		Refused,
		Reverted(stencil_textbuf::ChangeSet, usize),
		None,
	}
	let mut outcome = Outcome::None;
	host::lend(ui, root, |ui, view, doc| {
		if doc.read_only() {
			outcome = Outcome::Refused;
			return;
		}
		if let Some(i) = view.hunk_by_key(key) {
			let h = &view.git.changes.hunks()[i];
			let lines = h.new.len().max(h.old.len());
			if let Some(changes) = view.revert_change(doc, i) {
				outcome = Outcome::Reverted(changes, lines);
			}
		}
		view.close_hunk_bar(ui);
		view.sync_phantoms(false);
	});
	match outcome {
		Outcome::Refused => {
			ui.emit(root, CodeAction::Refused);
		},
		Outcome::Reverted(changes, lines) => {
			crate::apply_changes(ui, root, changes, stencil_textbuf::EditKind::Replace);
			ui.emit(root, CodeAction::Feel(Feel::Warning));
			ui.emit(root, CodeAction::Undoable(Undoable::Reverted(lines)));
		},
		Outcome::None => {},
	}
}

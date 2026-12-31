//! Code blocks' language chip: the language label in a code block's head
//! is a chip; pressing it opens a menu of languages under it, and choosing
//! one rewrites the block's info string (its first word; the rest of the
//! info string stays). The menu lists common languages and those of the
//! user's own grammars ([`stencil_highlight::user_languages`]).
//!
//! A host that can give the menu more languages
//! ([`EditorPolicy::adds_languages`]) gets an "Add a language…" last row,
//! which closes the menu and emits [`EditorAction::AddLanguage`].
//!
//! The menu is clipped glass placed inside the pane with its own scroller:
//! ↑↓ move the highlight without wrapping, Home/End go to the ends, ⏎
//! chooses, Esc (or input outside it and its chip's head, a scroll of the
//! document) closes; the pointer highlights the row it moves over.

use std::sync::Arc;

use stencil_kit::{
	AttachedPopover, Listbox, ListboxAction, ListboxHandle, ListboxReveal, ListboxRow, Popover,
	PopoverDismiss,
};
use stencil_markdown::edit::{Attrs, Cx, Fence, NodeType};
use stencil_ui::{Document, Event, EventKind, Key, NodeId, Tag, ui};

use super::source::{inside, put, run};
use crate::{
	host::EditorAction,
	markdown::{
		MarkdownEditor, MarkdownHandle,
		input::{report, with},
		nodes::child_with,
	},
};

/// The languages the menu always offers (the info string written; empty:
/// plain text).
const LANGS: &[&str] = &[
	"",
	"bash",
	"c",
	"cpp",
	"csharp",
	"css",
	"diff",
	"go",
	"html",
	"java",
	"javascript",
	"json",
	"kotlin",
	"lua",
	"markdown",
	"mermaid",
	"php",
	"python",
	"ruby",
	"rust",
	"sql",
	"swift",
	"toml",
	"tsx",
	"typescript",
	"xml",
	"yaml",
];

/// The open language menu.
pub(in crate::markdown) struct Menu {
	/// `div.mde-langs`.
	pop:   NodeId,
	/// Registered overlay.
	layer: AttachedPopover,
	/// The languages listed.
	langs: Vec<String>,
	/// "Add a language…" follows them.
	add:   bool,
	/// The highlighted row.
	index: usize,
	/// The position before the code block.
	pos:   usize,
}

/// The languages the menu offers: [`LANGS`] and the user grammars', sorted
/// (plain text first).
fn offered() -> Vec<String> {
	let mut langs: Vec<String> = LANGS.iter().map(|&lang| lang.to_owned()).collect();
	langs.extend(stencil_highlight::user_languages());
	langs.sort_unstable();
	langs.dedup();
	langs
}

/// A press in the document: on a code block's chip it opens the menu, or
/// closes it when it is that block's; on the menu it is the menu's.
pub(super) fn press(
	ed: &mut MarkdownEditor,
	ui: &mut Document,
	target: NodeId,
	adds: bool,
) -> bool {
	if let Some(m) = &ed.chrome.language {
		if inside(ui, target, m.pop) {
			return true;
		}
		if chip_block(ed, ui, target) == Some(m.pos) {
			close(ed, ui);
			return true;
		}
	}
	let Some(pos) = chip_block(ed, ui, target) else {
		return false;
	};
	if !ed.editor.editable() {
		return true;
	}
	let chip = ui.closest(target, ".code-head > span").unwrap_or(target);
	open(ed, ui, pos, chip, adds);
	true
}

/// The chip of the code block at `pos` as drawn now: a block drawn again
/// (its highlights landing, say) has another than the one pressed.
fn chip_at(ed: &MarkdownEditor, ui: &Document, pos: usize) -> Option<NodeId> {
	let dom = ed.editor.view().node_dom(pos)?;
	let head = child_with(ui, dom, "code-head")?;
	ui.children(head).first().copied()
}

/// The code block whose chip is `target` (the position before it).
fn chip_block(ed: &MarkdownEditor, ui: &Document, target: NodeId) -> Option<usize> {
	let head = ui.closest(target, ".code-head")?;
	if !inside(ui, head, ed.editor.root()) {
		return None;
	}
	let pos = ed.editor.view().node_from_dom(ui, head)?;
	let node = ed.editor.state().doc.node_at(pos)?;
	(node.kind() == NodeType::CodeBlock).then_some(pos)
}

/// The pointer is over `target`: a chip gets its button look and name.
pub(super) fn hover(ed: &MarkdownEditor, ui: &mut Document, target: NodeId) {
	if !ed.editor.editable() || chip_block(ed, ui, target).is_none() {
		return;
	}
	if let Some(chip) = ui
		.closest(target, ".code-head")
		.and_then(|h| ui.children(h).first().copied())
	{
		let lang = ui.text_content(chip);
		ui.add_class(chip, "mde-chip");
		ui.set_attr(chip, "role", "button");
		ui.set_attr(chip, "aria-haspopup", "listbox");
		ui.set_attr(chip, "aria-label", stencil_i18n::tr!("markdown_language.current", lang = lang));
		ui.set_attr(chip, "title", stencil_i18n::tr!("markdown_language.language"));
	}
}

/// Opens the menu of the code block at `pos` under `chip`, ending with
/// "Add a language…" when `add`. Input outside it and the block's head
/// (whose press toggles it) closes it ([`Document::set_layer_light_dismiss`]).
pub(in crate::markdown) fn open(
	ed: &mut MarkdownEditor,
	ui: &mut Document,
	pos: usize,
	chip: NodeId,
	add: bool,
) {
	let Some(node) = ed.editor.state().doc.node_at(pos) else {
		return;
	};
	let current = node.attrs().language().unwrap_or("").to_owned();
	let mut langs = offered();
	if !langs.iter().any(|l| l.eq_ignore_ascii_case(&current)) {
		langs.insert(1, current.clone());
	}
	let root = ed.root;
	let pop = ui.create(Tag::Div);
	ui.append(ed.col, pop);
	ui!(patch ui, pop =>
		<div class="pop mde-langs" role="dialog" aria-label={stencil_i18n::tr!("markdown_language.language")}/>
	);
	let index = langs
		.iter()
		.position(|lang| lang.eq_ignore_ascii_case(&current))
		.unwrap_or(0);
	let mut rows: Vec<ListboxRow> = langs
		.iter()
		.map(|lang| ListboxRow {
			label: if lang.is_empty() {
				stencil_i18n::tr!("markdown_language.plain_text").into_owned()
			} else {
				lang.clone()
			},
			selected: lang.eq_ignore_ascii_case(&current),
			..ListboxRow::default()
		})
		.collect();
	let adder = langs.len();
	if add {
		rows.push(ListboxRow {
			label: stencil_i18n::tr!("markdown_language.add_language").into_owned(),
			..ListboxRow::default()
		});
	}
	let list = Listbox::new(rows)
		.class("mde-langs-list")
		.row_class("mi")
		.row_slot(move |doc, row, k| {
			doc.toggle_class(row, "on", k == index);
			doc.toggle_class(row, "mde-langs-add", k == adder);
		})
		.mount(ui, pop);
	ui.set_state(pop, MarkdownHandle::from_root(root));
	ui.receive_action(pop, |ui, pop, action: &ListboxAction| {
		let Some(&handle) = ui.state::<MarkdownHandle>(pop) else {
			return false;
		};
		let root = handle.root();
		match *action {
			ListboxAction::Select(k) => {
				let _ = with(ui, root, |ed, _, _| {
					if let Some(menu) = &mut ed.chrome.language {
						menu.index = k;
					}
				});
			},
			ListboxAction::Activate(k, _) => choose(ui, root, k),
		}
		true
	});
	ui.set_attr(list.root, "aria-label", stencil_i18n::tr!("markdown_language.language"));
	ui.set_attr(list.root, "tabindex", "-1");
	ui.on_event(pop, EventKind::KeyDown, move |ui, ev| keydown(ui, root, list, ev));
	let head = ui.closest(chip, ".code-head").unwrap_or(chip);
	let layer = Popover::new()
		.dismiss(PopoverDismiss::Light { invoker: Some(head) })
		.on_close(move |ui| {
			let _ = with(ui, root, |ed, ui, _| close(ed, ui));
		})
		.attach(ui, pop);
	ed.chrome.language = Some(Menu { pop, layer, langs, add, index, pos });
	put(ed, ui, pop, move |ui| {
		MarkdownHandle::from_root(root).with_view(ui, |ui, ed| {
			let chip = chip_at(ed, ui, pos);
			if chip.is_none() && ed.chrome.language.as_ref().is_some_and(|m| m.pop == pop) {
				close(ed, ui);
			}
			chip.map(|chip| ui.rect_now(chip).raw())
		})?
	});
	// After the press that opened it, which focuses the document.
	ui.after_layout(list.root, move |ui| {
		list.select(ui, Some(index), ListboxReveal::Nearest);
		ui.focus(list.root);
	});
	tracing::debug!(pos, "md_language_menu");
}

/// Keys in the menu: ↑↓ (no wrap), Home/End, PageUp/PageDown, ⏎, Esc;
/// none reaches the document.
fn keydown(ui: &mut Document, root: NodeId, list: ListboxHandle, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	ev.stop();
	ev.prevent();
	if press.key == Key::Enter {
		if let Some(Some(k)) = with(ui, root, |ed, _, _| ed.chrome.language.as_ref().map(|m| m.index))
		{
			choose(ui, root, k);
		}
		return;
	}
	// The key's move lands in the menu now (Enter reads it next); the
	// list's own Select reports the same row after this handler.
	let _ = with(ui, root, |ed, ui, _| {
		let m = ed.chrome.language.as_mut()?;
		let (i, last) = (m.index, (m.langs.len() + usize::from(m.add)).saturating_sub(1));
		let to = match press.key {
			Key::Up => i.saturating_sub(1),
			Key::Down => (i + 1).min(last),
			Key::Home => 0,
			Key::End => last,
			Key::PageUp => i.saturating_sub(8),
			Key::PageDown => (i + 8).min(last),
			Key::Escape => {
				close(ed, ui);
				ed.focus(ui);
				return None;
			},
			_ => return None,
		};
		m.index = to;
		list.select(ui, Some(to), ListboxReveal::Nearest);
		Some(())
	});
}

/// Sets the language of row `k` and closes the menu; the row after the
/// languages ("Add a language…") asks the host instead.
fn choose(ui: &mut Document, root: NodeId, k: usize) {
	let mut out = Vec::new();
	let adding = with(ui, root, |ed, ui, doc| {
		let m = ed.chrome.language.as_ref()?;
		let (pos, lang, adding) = (m.pos, m.langs.get(k).cloned(), m.add && k == m.langs.len());
		close(ed, ui);
		if let Some(lang) = lang {
			run(ed, ui, doc, &mut out, move |cx: &mut Cx<'_>| set_language(cx, pos, &lang));
		}
		ed.focus(ui);
		Some(adding)
	})
	.flatten();
	report(ui, root, out);
	if adding == Some(true) {
		ui.emit(root, EditorAction::AddLanguage);
	}
}

/// Sets the language (the info string's first word) of the code block at
/// `pos` to `lang`; an indented block becomes fenced.
fn set_language(cx: &mut Cx<'_>, pos: usize, lang: &str) -> bool {
	let Some(node) = cx.doc().node_at(pos) else {
		return false;
	};
	let Attrs::Code { info, fence } = node.attrs() else {
		return false;
	};
	let rest = info.trim_start();
	let rest = rest
		.find(char::is_whitespace)
		.map_or_default(|k| &rest[k..]);
	let new = format!("{lang}{rest}");
	if *info.as_ref() == new {
		return false;
	}
	let fence = match fence {
		Fence::Indented => Fence::Backtick(3),
		f => *f,
	};
	let attrs = Attrs::Code { info: Arc::from(new.trim()), fence };
	cx.apply(|tr| tr.set_node_attrs(pos, attrs.clone()).map(|_| ()))
}

/// Closes the menu.
pub(in crate::markdown) fn close(ed: &mut MarkdownEditor, ui: &mut Document) {
	if let Some(m) = ed.chrome.language.take() {
		m.layer.close(ui);
		ui.remove(m.pop);
	}
}

/// The scroller scrolled: the menu closes.
pub(super) fn scrolled(ed: &mut MarkdownEditor, ui: &mut Document) {
	close(ed, ui);
}

#[cfg(test)]
mod tests;

//! Comments on a rendered document: written over the passage they are about,
//! gathered on the document, and sent to an agent as one message.
//!
//! In rendered Markdown a comment is on the selected text; in a PDF on the
//! selected text or a box dragged around a figure, an equation or a table
//! (the toolbar's Comment, or ⌥-drag). Comment on selection (⌥⌘M, the
//! context menu, the selection's bar) opens the composer
//! ([`super::super::comment`]) over the document's foot. The passages
//! commented on stay marked; a bar at the foot counts the comments, lists
//! them to go back to, and sends them.
//!
//! They are a document's notes in [`crate::reviews`], so they last across
//! restarts until sent. In Markdown a comment follows its text through edits
//! ([`Passage::locate`]); in a PDF it holds for the file as it was, so once
//! the file changes its mark goes and the agent is told.
//!
//! The message names each comment's place (page, or source lines), quotes its
//! text and, for a PDF, names a picture of the passage as drawn, put on the
//! agent's host for it to read.

use std::fmt::Write as _;

use stencil_editor::{PdfMark, PdfSpan};
use stencil_git::repos::Place;
use stencil_i18n::tr;
use stencil_kit::{Menu, TextAreaHandle, ToastLevel};
#[cfg(native)]
use stencil_math::Rect;
use stencil_textbuf::Selection;
use stencil_ui::ui;
use tern_icons::Icon;

use super::*;
#[cfg(native)]
use crate::session::hosts;
use crate::{
	plugins::ops::agents,
	reviews::{Lines, Notes, Passage, Remark, Span},
	view::{
		comment::{self, Composer, ComposerAction},
		git, menus, stage,
	},
};

/// Characters of a passage's text a message quotes.
const QUOTE_MAX: usize = 2_000;
/// Characters of a comment its row in the list shows.
const ROW_MAX: usize = 60;

/// Every file block's comments: what is being written, sent and marked.
#[derive(Default)]
pub(super) struct Comments {
	/// The comment being written in each block.
	drafts:  HashMap<u64, Draft>,
	/// Documents whose comments are on their way to an agent.
	sending: Vec<Place>,
	/// What each block's marks were last made from.
	marked:  HashMap<u64, Marked>,
}

/// A comment being written, its composer mounted.
struct Draft {
	/// The document it is on.
	place:   Place,
	/// The passage it is on.
	on:      Passage,
	/// The comment it rewrites (`None`: a new one).
	editing: Option<u64>,
	/// The live editor owns the unsubmitted text.
	area:    TextAreaHandle,
}

/// What a block's marks depend on.
#[derive(PartialEq)]
struct Marked {
	/// The document.
	place:   Place,
	/// [`crate::reviews::Reviews::rev`].
	rev:     u64,
	/// The text's version, or the PDF's stamp.
	version: u64,
	/// The passage of the comment being written.
	open:    Option<Passage>,
}

/// Where a file block's comments mount, kept on its view's root.
#[derive(Clone, Copy)]
struct Slots {
	/// The composer's (`div.cmt`).
	composer: NodeId,
	/// The bar's (`div.cmt-bar`).
	bar:      NodeId,
}

/// Mounts the comments' slots into file block `id`'s new view `handle`.
pub(super) fn install(ui: &mut UiDocument, handle: FileHandle, id: u64) {
	let Some(body) = handle.view(ui).map(FileView::body) else {
		return;
	};
	let composer = ui!(retain ui, body => <div class="cmt"/>);
	let bar = ui!(retain ui, body => <div class="cmt-bar"/>);
	ui.on_action::<ComposerAction>(composer, move |doc, &act| {
		crate::view::defer(doc, move |app| match act {
			ComposerAction::Submit => submit(app, id),
			ComposerAction::Delete => delete(app, id),
			ComposerAction::Cancel | ComposerAction::Ask => cancel(app, id),
		});
		true
	});
	ui.set_state(handle.root(), Slots { composer, bar });
}

/// The document file block `id` shows as drawn, when it takes comments:
/// rendered Markdown or a PDF. A note is no file an agent could open.
fn place(app: &Tern, id: u64) -> Option<Place> {
	let block = app.session.pane(id).and_then(Pane::file)?;
	let drawn =
		matches!((block.kind, block.mode), (Kind::Markdown, Mode::Rendered) | (_, Mode::Pdf));
	(drawn && !block.is_note()).then(|| place_of(&block.file))
}

/// `file` as its notes are kept.
fn place_of(file: &FileRef) -> Place {
	Place::new(file.host, file.path.clone())
}

/// Document `place`'s comments, once read.
fn remarks<'a>(app: &'a Tern, place: &Place) -> &'a [Remark] {
	app.session.reviews.get(place).map_or(&[], |n| &n.remarks)
}

/// The passage picked in file block `id`.
fn picked(app: &Tern, id: u64) -> Option<Passage> {
	place(app, id)?;
	if let Some(pdf) = pdf(app, id) {
		let view = pdf.get(&app.ui)?;
		let passage = view.passage()?;
		return Some(Passage::Pages {
			spans:  passage
				.spans
				.iter()
				.map(|s| Span { page: s.page, rect: s.rect })
				.collect(),
			quote:  passage.text,
			region: passage.region,
			stamp:  view.stamp()?,
		});
	}
	let range = send::selected(app, id)?;
	let doc = app.files.doc_of_block(id)?.text.as_ref()?.borrow();
	let quote = doc.text.text(range.clone()).into_owned();
	(!quote.trim().is_empty()).then_some(Passage::Text { start: range.start, quote })
}

/// The PDF view file block `id` shows.
fn pdf(app: &Tern, id: u64) -> Option<stencil_editor::PdfHandle> {
	let view = file_handle(app, id)?.view(&app.ui)?;
	view.pdf().filter(|_| view.mode() == Mode::Pdf)
}

/// Whether the focused file block has a passage picked to comment on.
pub fn available(app: &Tern) -> bool {
	focused(app).is_some_and(|id| picked(app, id).is_some())
}

/// Whether the focused file block's document has comments to send.
pub fn sendable(app: &Tern) -> bool {
	focused(app)
		.and_then(|id| place(app, id))
		.is_some_and(|place| !remarks(app, &place).is_empty())
}

/// Comment on selection: writes a comment on the passage picked in the
/// focused file block.
pub fn comment(app: &mut Tern) {
	if let Some(id) = focused(app) {
		write(app, id);
	}
}

/// Hands the keys back to block `id`'s composer when it holds text not saved
/// yet, so asking for another comment never drops it; whether it does.
fn resume(app: &mut Tern, id: u64) -> bool {
	let unsaved = app.files.comments.drafts.get(&id).filter(|d| {
		let saved = d
			.editing
			.and_then(|remark| remarks(app, &d.place).iter().find(|r| r.id == remark))
			.map_or("", |r| r.text.as_str());
		d.area.value(&app.ui).trim() != saved
	});
	let Some(area) = unsaved.map(|d| d.area) else {
		return false;
	};
	area.focus(&mut app.ui);
	true
}

/// Opens block `id`'s composer on the passage picked there.
pub(super) fn write(app: &mut Tern, id: u64) {
	if resume(app, id) {
		return;
	}
	if let Some(on) = picked(app, id) {
		open(app, id, on, None);
	}
}

/// Opens comment `remark` of block `id`'s document to rewrite, its passage
/// in view.
pub(super) fn edit(app: &mut Tern, id: u64, remark: u64) {
	if resume(app, id) {
		return;
	}
	let Some(place) = place(app, id) else {
		return;
	};
	let Some(remark) = remarks(app, &place)
		.iter()
		.find(|r| r.id == remark)
		.cloned()
	else {
		return;
	};
	reveal(app, id, &remark.on);
	open(app, id, remark.on, Some((remark.id, remark.text)));
}

/// Scrolls block `id` to passage `on`, where it still is.
fn reveal(app: &mut Tern, id: u64, on: &Passage) {
	if let Passage::Pages { spans, stamp, .. } = on {
		if let (Some(pdf), Some(first)) = (pdf(app, id), spans.first()) {
			let span = PdfSpan { page: first.page, rect: first.rect };
			pdf.with(&mut app.ui, |ui, view| {
				if view.stamp() == Some(*stamp) {
					view.reveal(ui, span);
				}
			});
		}
		return;
	}
	let Tern { ui, files, .. } = app;
	let Some(text) = files.doc_of_block(id).and_then(|d| d.text.as_ref()) else {
		return;
	};
	let text = text.borrow();
	if let Some(range) = on.locate(&text.text)
		&& let Some(md) = app
			.stage
			.registered::<FileHandle>(id)
			.and_then(|h| h.view(ui)?.markdown())
	{
		md.with_view(ui, |ui, md| md.goto(ui, &text, range.start));
	}
}

/// Opens block `id`'s composer on passage `on`, rewriting `editing` (its id
/// and text) when given; it takes the keys.
fn open(app: &mut Tern, id: u64, on: Passage, editing: Option<(u64, String)>) {
	let Some(place) = place(app, id) else {
		return;
	};
	close(app, id);
	let Some(slots) = slots(app, id) else {
		return;
	};
	let at = label(app, &place, &on);
	let (title, submit) = if editing.is_some() {
		(tr!("git.diff_comments.edit_comment_lines", lines = &at), tr!("git.diff_comments.save"))
	} else {
		(tr!("git.diff_comments.comment_lines", lines = &at), tr!("git.diff_comments.comment"))
	};
	let deletes = editing.is_some();
	let (editing, text) = editing.map_or_default(|(id, text)| (Some(id), text));
	let file = FileRef { host: place.host, path: place.root.clone() }
		.name()
		.to_owned();
	let area = comment::composer(
		&mut app.ui,
		slots.composer,
		Some(Composer { title, file, text, submit, asks: false, deletes }),
	)
	.expect("open comment composer");
	area.focus(&mut app.ui);
	app.files
		.comments
		.drafts
		.insert(id, Draft { place, on, editing, area });
	app.render();
}

/// Where the slots of block `id`'s comments are.
fn slots(app: &Tern, id: u64) -> Option<Slots> {
	app.ui.state::<Slots>(file_handle(app, id)?.root()).copied()
}

/// Closes block `id`'s composer; what was being written.
fn close(app: &mut Tern, id: u64) -> Option<Draft> {
	let draft = app.files.comments.drafts.remove(&id)?;
	if let Some(slots) = slots(app, id) {
		let _ = comment::composer(&mut app.ui, slots.composer, None);
	}
	Some(draft)
}

/// Closes block `id`'s composer and hands the keys back to the document,
/// the passage no longer picked.
fn done(app: &mut Tern, id: u64) {
	close(app, id);
	if let Some(pdf) = pdf(app, id) {
		pdf.with(&mut app.ui, |ui, view| view.clear_passage(ui));
	}
	if let Some(handle) = file_handle(app, id) {
		handle.with_view(&mut app.ui, |ui, view| view.focus(ui));
	}
	app.render();
}

/// Leaves a caret after the text just commented on in block `id`'s rendered
/// Markdown: the mark shows in place of the selection.
fn deselect(app: &mut Tern, id: u64) {
	let Some(end) = send::selected(app, id).map(|r| r.end) else {
		return;
	};
	if let Some(md) = file_handle(app, id).and_then(|h| h.view(&app.ui)?.markdown()) {
		md.with_view(&mut app.ui, |_, md| md.take_selection(Selection::caret(end)));
	}
}

/// Closes block `id`'s composer unsaved.
fn cancel(app: &mut Tern, id: u64) {
	done(app, id);
}

/// Saves block `id`'s comment being written (an empty one stays open).
fn submit(app: &mut Tern, id: u64) {
	let Some(draft) = app.files.comments.drafts.get(&id) else {
		return;
	};
	let value = draft.area.value(&app.ui);
	let text = value.trim();
	if text.is_empty() {
		return;
	}
	app.session.reviews.change(&draft.place, |n| {
		if let Some(editing) = draft.editing
			&& let Some(remark) = n.remarks.iter_mut().find(|r| r.id == editing)
		{
			text.clone_into(&mut remark.text);
		} else {
			n.remark(draft.on.clone(), text.to_owned());
		}
		true
	});
	deselect(app, id);
	done(app, id);
}

/// Deletes the comment block `id`'s composer rewrites.
fn delete(app: &mut Tern, id: u64) {
	if let Some(Draft { place, editing: Some(remark), .. }) = app.files.comments.drafts.get(&id) {
		app.session
			.reviews
			.change(place, |n| forget(n, |r| r.id == *remark));
	}
	done(app, id);
}

/// Drops the comments `gone` picks from `notes`; whether any went.
fn forget(notes: &mut Notes, gone: impl Fn(&Remark) -> bool) -> bool {
	let before = notes.remarks.len();
	notes.remarks.retain(|r| !gone(r));
	notes.remarks.len() != before
}

/// Where passage `on` of document `place` is, in words: its lines, or its
/// page.
fn label(app: &Tern, place: &Place, on: &Passage) -> String {
	match on {
		Passage::Pages { spans, .. } => {
			let page = spans.first().map_or(1, |s| s.page + 1);
			tr!("files_carly.file_comments.page", page = page)
		},
		Passage::Text { .. } => text_lines(app, place, on).map_or_else(
			|| tr!("files_carly.file_comments.outdated").into_owned(),
			|(first, last)| Lines::lines_label(first as u32, last as u32),
		),
	}
}

/// The lines (1-based) text passage `on` of document `place` is on now.
fn text_lines(app: &Tern, place: &Place, on: &Passage) -> Option<(usize, usize)> {
	let file = FileRef { host: place.host, path: place.root.clone() };
	let doc = app.files.doc_of(&file)?.text.as_ref()?.borrow();
	Some(send::lines(&doc.text, &on.locate(&doc.text)?))
}

/// Follows the blocks each render: composers of documents no longer shown
/// close, and the bars count what there is to send.
pub(super) fn sync(app: &mut Tern) {
	let ids: Vec<u64> = app.files.blocks.iter().map(|b| b.id).collect();
	let gone: Vec<u64> = app
		.files
		.comments
		.drafts
		.iter()
		.filter(|(id, d)| place(app, **id).as_ref() != Some(&d.place))
		.map(|(id, _)| *id)
		.collect();
	for id in gone {
		close(app, id);
	}
	app.files.comments.marked.retain(|id, _| ids.contains(id));
	for id in ids {
		let Some(slots) = slots(app, id) else {
			continue;
		};
		let writing = app.files.comments.drafts.contains_key(&id);
		let place = place(app, id).filter(|_| !writing);
		let count = place.as_ref().map_or(0, |p| remarks(app, p).len());
		let sending = place.is_some_and(|p| app.files.comments.sending.contains(&p));
		bar(&mut app.ui, slots.bar, id, count, sending);
	}
}

/// The bar of block `id`'s `count` comments: none without any.
fn bar(ui: &mut UiDocument, host: NodeId, id: u64, count: usize, sending: bool) {
	ui!(patch ui, host =>
		<div class="cmt-bar">
			if count > 0 {
				<div class="cmt-list">
					<button class="btn sm quiet cmt-n" aria-haspopup="menu"
						on:click={move |doc, ev| {
							let anchor = ev.current;
							crate::view::defer(doc, move |app| list(app, id, anchor));
						}}><i:message/>{tr!("git.changes_files.count_plural_one_comment_other_comments", count = count)}</button>
					<button class="btn sm accent cmt-send" disabled={sending}
						on:click={move |doc, _| {
							crate::view::defer(doc, move |app| send_all(app, id));
						}}>{tr!("files_carly.file_comments.send_to_agent")}</button>
				</div>
			}
		</div>
	);
}

/// Lists the comments of block `id`'s document over the bar's count; one
/// chosen opens at its passage.
fn list(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(place) = place(app, id) else {
		return;
	};
	let rows: Vec<MenuItem> = remarks(app, &place)
		.iter()
		.map(|r| {
			let remark = r.id;
			let line = r.text.lines().next().unwrap_or_default();
			let mut shown: String = line.chars().take(ROW_MAX).collect();
			if shown.len() < r.text.len() {
				shown.push('…');
			}
			MenuItem::new(shown)
				.sub(label(app, &place, &r.on))
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| edit(app, id, remark));
				})
		})
		.collect();
	menus::toggle_above(app, anchor, Menu::default().items(rows), false);
}

/// Per frame: marks the passages commented on in the `visible` blocks, once
/// the comments, the document or the composer changed; whether any did.
pub(super) fn tick(app: &mut Tern, visible: &[u64]) -> bool {
	let mut changed = false;
	for &id in visible {
		let Some(place) = place(app, id) else {
			continue;
		};
		let pdf = pdf(app, id);
		let version = match pdf {
			Some(pdf) => pdf.get(&app.ui).and_then(|v| v.stamp()),
			None => app
				.files
				.doc_of_block(id)
				.filter(|d| d.load == Load::Ready)
				.and_then(|d| Some(d.text.as_ref()?.borrow().version)),
		};
		let Some(version) = version else {
			continue;
		};
		if app
			.files
			.comments
			.marked
			.get(&id)
			.is_none_or(|m| m.place != place)
		{
			// Another window may have written some since.
			let host = crate::filetree::host_identity(&app.session, place.host);
			app.session.reviews.open(&place, &host);
			app.render();
		}
		let draft = app.files.comments.drafts.get(&id);
		let marked = Marked {
			rev: app.session.reviews.rev(),
			version,
			open: draft.map(|d| d.on.clone()),
			place,
		};
		if app.files.comments.marked.get(&id) == Some(&marked) {
			continue;
		}
		let editing = draft.and_then(|d| d.editing);
		mark(app, id, &marked, editing, pdf);
		app.files.comments.marked.insert(id, marked);
		changed = true;
	}
	changed
}

/// Marks block `id`'s passages as `marked` has them, the one of the comment
/// being written (`editing`: which) apart.
fn mark(
	app: &mut Tern,
	id: u64,
	marked: &Marked,
	editing: Option<u64>,
	pdf: Option<stencil_editor::PdfHandle>,
) {
	let Tern { ui, files, session, stage, .. } = app;
	let remarks = session
		.reviews
		.get(&marked.place)
		.map_or(&[][..], |n| &n.remarks);
	if let Some(pdf) = pdf {
		let marks = remarks
			.iter()
			.filter_map(|r| match &r.on {
				Passage::Pages { spans, stamp, .. } if *stamp == marked.version => Some(PdfMark {
					id:      r.id,
					spans:   spans
						.iter()
						.map(|s| PdfSpan { page: s.page, rect: s.rect })
						.collect(),
					current: editing == Some(r.id),
				}),
				_ => None,
			})
			.collect();
		pdf.with(ui, |ui, view| view.set_marks(ui, marks));
		return;
	}
	let Some(text) = files.doc_of_block(id).and_then(|d| d.text.as_ref()) else {
		return;
	};
	let text = text.borrow();
	let new = marked.open.as_ref().filter(|_| editing.is_none());
	let notes = remarks
		.iter()
		.map(|r| (&r.on, editing == Some(r.id)))
		.chain(new.map(|on| (on, true)))
		.filter_map(|(on, open)| Some((on.locate(&text.text)?, open)))
		.collect();
	if let Some(md) = stage
		.registered::<FileHandle>(id)
		.and_then(|h| h.view(ui)?.markdown())
	{
		md.with_view(ui, |_, md| md.set_notes(notes));
	}
}

/// Send comments to agent: every comment on the focused file block's
/// document.
pub fn send(app: &mut Tern) {
	if let Some(id) = focused(app) {
		send_all(app, id);
	}
}

/// Sends every comment on block `id`'s document to an agent: the only one at
/// once, else the picker's choice.
fn send_all(app: &mut Tern, id: u64) {
	let Some(place) = place(app, id) else {
		return;
	};
	if remarks(app, &place).is_empty() || app.files.comments.sending.contains(&place) {
		return;
	}
	send::dispatch(app, send::Parcel::Comments(FileRef { host: place.host, path: place.root }));
}

/// Sends the comments on `file` to agent block `pane` as its next message,
/// the pictures of PDF passages put on its host first. Those sent are done
/// with; when it can't take them a toast says why and they stay.
pub(super) fn deliver(app: &mut Tern, pane: u64, file: &FileRef) {
	let place = place_of(file);
	let remarks = remarks(app, &place).to_vec();
	if remarks.is_empty() {
		return;
	}
	let shown: Vec<Shown> = remarks
		.iter()
		.map(|r| Shown {
			at:       at(app, &place, &r.on),
			quote:    quote(&r.on),
			pictures: Vec::new(),
			text:     r.text.clone(),
		})
		.collect();
	tracing::debug!(pane, comments = remarks.len(), "document comments sent to an agent");
	#[cfg(native)]
	{
		let pictures = pictures(app, &place, &remarks);
		if !pictures.is_empty() {
			app.files.comments.sending.push(place.clone());
			app.render();
			let name = file.name().to_owned();
			let make = move || draw(&name, pictures);
			let then = move |app: &mut Tern, placed: crate::view::upload::Placed| {
				app.files.comments.sending.retain(|p| *p != place);
				match placed {
					Ok(paths) => {
						let mut shown = shown;
						for (i, path) in paths {
							shown[i].pictures.push(path);
						}
						hand(app, pane, &place, &remarks, &shown);
					},
					Err(error) => refuse(app, &error),
				}
			};
			crate::view::upload::pictures(app, hosts::host_of(pane), make, then);
			return;
		}
	}
	hand(app, pane, &place, &remarks, &shown);
}

/// Gives agent block `pane` the message about document `place`, and drops
/// the comments it was made of (`sent`), but for any rewritten meanwhile.
fn hand(app: &mut Tern, pane: u64, place: &Place, sent: &[Remark], shown: &[Shown]) {
	let path = app
		.session
		.pane(pane)
		.and_then(|p| {
			let host = git::pane_host(app, p).ok()?;
			Some(send::shown(&place.root, place.host, host, &p.dir.path))
		})
		.unwrap_or(&place.root);
	let text = message(path, shown);
	if let Err(error) = agents::submit(app, pane, &text) {
		refuse(app, &error);
		return;
	}
	app.session
		.reviews
		.change(place, |n| forget(n, |r| sent.contains(r)));
	app.session.focus(pane);
	app.render();
	stage::focus_grid(app);
}

/// Says why the agent didn't get the comments, which stay.
fn refuse(app: &mut Tern, error: &str) {
	tracing::warn!(error, "could not send document comments to an agent");
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("git.review.couldn_t_ask_the_agent"),
		error,
	);
	app.render();
}

/// A comment as the message has it.
#[derive(Debug, Default)]
struct Shown {
	/// Where its passage is.
	at:       String,
	/// The passage's text.
	quote:    String,
	/// Pictures of the passage, on the agent's host.
	pictures: Vec<PathBuf>,
	/// What it says.
	text:     String,
}

/// Where passage `on` of document `place` is, for the agent.
fn at(app: &Tern, place: &Place, on: &Passage) -> String {
	match on {
		Passage::Pages { spans, region, stamp, .. } => {
			let first = spans.first().map_or(1, |s| s.page + 1);
			let last = spans.last().map_or(1, |s| s.page + 1);
			let mut at = if first == last {
				format!("page {first}")
			} else {
				format!("pages {first}-{last}")
			};
			if *region {
				at.push_str(", boxed region");
			}
			if open_pdf(app, place, *stamp).is_none() {
				at.push_str(", in an earlier version of the file");
			}
			at
		},
		Passage::Text { .. } => match text_lines(app, place, on) {
			Some((first, last)) if first == last => format!("line {first}"),
			Some((first, last)) => format!("lines {first}-{last}"),
			None => String::from("text since changed"),
		},
	}
}

/// The text of passage `on`, shortened to [`QUOTE_MAX`].
fn quote(on: &Passage) -> String {
	let (Passage::Text { quote, .. } | Passage::Pages { quote, .. }) = on;
	// A PDF's text can hold control characters, which a terminal acts on.
	let quote: String = quote
		.chars()
		.filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
		.collect();
	let quote = quote.trim();
	match quote.char_indices().nth(QUOTE_MAX) {
		Some((end, _)) => format!("{}…", &quote[..end]),
		None => quote.to_owned(),
	}
}

/// The message asking an agent to address `comments` on the document at
/// `path`.
fn message(path: &Path, comments: &[Shown]) -> String {
	let mut out = format!(
		"Please address my comments on the rendered {}: change it, or the source it is built from, \
		 to resolve each, then tell me what you changed.\n",
		path.display()
	);
	for (i, c) in comments.iter().enumerate() {
		let _ = writeln!(out, "\n{}. {}:", i + 1, c.at);
		for line in c.quote.lines() {
			let _ = writeln!(out, "   > {}", line.trim_end());
		}
		for picture in &c.pictures {
			let _ = writeln!(out, "   Picture of it: {}", picture.display());
		}
		for line in c.text.lines() {
			let _ = writeln!(out, "   {line}");
		}
	}
	out
}

#[test]
fn a_message_names_quotes_and_pictures_each_comment() {
	let comments = [
		Shown {
			at: String::from("page 3, boxed region"),
			pictures: vec!["/tmp/a.png".into()],
			text: String::from("Label the axes.\nBigger font."),
			..Shown::default()
		},
		Shown {
			at: String::from("lines 4-5"),
			quote: String::from("one\ntwo"),
			text: String::from("Merge these."),
			..Shown::default()
		},
	];
	let text = message(Path::new("out/paper.pdf"), &comments);
	let (ask, rest) = text.split_once("\n\n").expect("a line, then the comments");
	assert!(ask.contains("out/paper.pdf"));
	assert_eq!(
		rest,
		"1. page 3, boxed region:\n   Picture of it: /tmp/a.png\n   Label the axes.\n   Bigger \
		 font.\n\n2. lines 4-5:\n   > one\n   > two\n   Merge these.\n"
	);
}

/// The PDF at `place` as a block has it open, while its file's hash is
/// `stamp`.
fn open_pdf(app: &Tern, place: &Place, stamp: u64) -> Option<stencil_pdf::PdfDocument> {
	app.files
		.blocks
		.iter()
		.filter(|b| self::place(app, b.id).as_ref() == Some(place))
		.find_map(|b| {
			let view = pdf(app, b.id)?.get(&app.ui)?;
			(view.stamp() == Some(stamp))
				.then(|| view.document().cloned())
				.flatten()
		})
}

/// A picture to draw: which comment's, of which page, around which
/// rectangle of it (PDF page coordinates).
#[cfg(native)]
type Wanted = (usize, stencil_pdf::PdfPage, Rect);

/// The pictures of what `remarks` on the PDF at `place` are on, one per page
/// of each.
#[cfg(native)]
fn pictures(app: &Tern, place: &Place, remarks: &[Remark]) -> Vec<Wanted> {
	/// Pages of one passage worth a picture.
	const PAGES: usize = 4;
	let mut out = Vec::new();
	for (i, remark) in remarks.iter().enumerate() {
		let Passage::Pages { spans, stamp, .. } = &remark.on else {
			continue;
		};
		let Some(pdf) = open_pdf(app, place, *stamp) else {
			continue;
		};
		for spans in spans.chunk_by(|a, b| a.page == b.page).take(PAGES) {
			let around = spans.iter().map(|s| s.rect).reduce(|a, b| a.union(&b));
			if let (Some(around), Ok(page)) = (around, pdf.page(spans[0].page)) {
				out.push((i, page, around));
			}
		}
	}
	out
}

/// Draws the pictures `wanted` of the PDF named `name`, each with some of
/// the page around its passage; one that can't be drawn is left out.
#[cfg(native)]
fn draw(name: &str, wanted: Vec<Wanted>) -> Vec<crate::view::upload::Picture> {
	/// Points of the page around the passage.
	const MARGIN: f32 = 18.0;
	/// Pixels per point.
	const SCALE: f32 = 3.0;
	/// Pixels a side.
	const SIDE: u32 = 1_600;
	let _span = tracing::debug_span!("comment_pictures", count = wanted.len()).entered();
	let stem = Path::new(name)
		.file_stem()
		.map_or_default(|s| s.to_string_lossy());
	wanted
		.into_iter()
		.enumerate()
		.filter_map(|(n, (key, page, around))| {
			let view = page.viewport(stencil_pdf::ViewportParams::default());
			let area = view
				.convert_to_viewport_rect(around)
				.outset(MARGIN)
				.intersect(&Rect::new(0.0, 0.0, view.width, view.height));
			let png = stencil_raster::pdf::area_png(&page, area, SCALE, SIDE)
				.inspect_err(|error| tracing::warn!(%error, "cannot draw a commented PDF passage"))
				.ok()?;
			Some(crate::view::upload::Picture { key, name: format!("{stem}-{}.png", n + 1), png })
		})
		.collect()
}

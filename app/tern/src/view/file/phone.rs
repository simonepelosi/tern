//! The file page on the phone shell (`html.tn-phone`, `styles/file-phone.css`).
//!
//! On the phone every file opens as a page pushed over the pane it was
//! opened from ([`open_page`]; [`Where::Over`]: that pane parks under it,
//! its program running and its view where it stood, and comes back when the
//! page goes). Back, named for where it came from (`‹ omp`, `‹ Files`,
//! `‹ sample.rs`), and the left edge's swipe go back there
//! ([`phone_crumbs`], [`phone_pop`]: the one back rule of
//! [`super::super::phone_nav`]); holding Back lists every page under it. A
//! link in a file pushes another page over it. The caller may name the way
//! back and put its own view back as it was ([`Return`]: the Files page at
//! its folder). The `⋯` sheet's Keep as tab keeps the page as a tab of its
//! own ([`keep_as_tab`]).
//!
//! The page's chrome: the phone's top bar names the file, the folder (or
//! the save state) under it ([`phone_top`]); the file view's toolbar floats
//! at the foot as one pill (`stencil_editor::FileView::set_touch`).

use stencil_code::LineRange;
use stencil_editor::{Bar, FileView};
use stencil_ui::{Document, NodeId, PointerButton, RetainedComponent, Tag, ui};
use tern_icons::Icon;

use super::{Open, Where, open_from};
use crate::{
	plugins,
	session::{Body, Pane, file::FileRef},
	settings::{AUTO_SAVE_MS, AutoSave, FileSettings},
	view::{
		Tern,
		guard::{self, Closing, Target},
		phone,
		phone_nav::{self, Crumb},
		touch::{self, Haptic},
	},
};

/// How long `✓ Saved` stays under the title before the folder comes back
/// (ms; the top bar's place line folds back alike).
const SAVED_MS: f64 = 1600.0;

/// How a page names the way back and puts its caller back as it stood
/// ([`open_page`]).
pub struct Return {
	/// Back's label (`‹ Files`).
	pub label:   String,
	/// Runs once the page went: the caller's view as it was (the Files page
	/// at its folder, its scroll kept).
	pub restore: Option<Restore>,
}

/// What a page's Back runs once the page went.
pub type Restore = Box<dyn FnOnce(&mut Tern)>;

/// The pages' ways back, by page block (a field of the window's files).
#[derive(Default)]
pub struct Pages {
	/// Each page's [`Return`], when its caller gave one.
	backs:      Vec<(u64, Return)>,
	/// The phone shell showed at the last sync ([`follow_shell`]).
	shell:      bool,
	/// When the render [`follow_saving`] set up runs (ms, the app's clock).
	saving_due: Option<f64>,
}

/// Gives the window the phone's file defaults once the phone shell shows
/// (each file sync): code wraps and auto-save runs [`AUTO_SAVE_MS`] after
/// typing stops, as the phone build's own defaults read, wherever the
/// settings still hold this build's defaults. A desktop build's phone
/// client (a phone's browser, a scenario's `phone`) thus reads and saves as
/// the phone app does; nothing is saved, and a desktop window never shows
/// the shell.
pub(super) fn follow_shell(app: &mut Tern) {
	let on = phone::on(app);
	if on == app.files.pages.shell {
		return;
	}
	app.files.pages.shell = on;
	if !on {
		return;
	}
	let built = FileSettings::default();
	let files = &mut app.session.settings.files;
	if files.wrap_code == built.wrap_code {
		files.wrap_code = true;
	}
	if files.auto_save == built.auto_save {
		files.auto_save = AutoSave::AfterDelay(AUTO_SAVE_MS);
	}
}

/// Inputs to [`PhoneTools`].
#[derive(Clone, Copy, PartialEq, Eq)]
struct ToolsProps {
	editing: bool,
	undo:    bool,
	redo:    bool,
}

/// Actions emitted by [`PhoneTools`].
#[derive(Clone, Copy)]
enum ToolsAction {
	Undo,
	Redo,
	Revert,
	Done,
}

/// Undo, Redo and Done buttons in the phone top bar's editing slot.
struct PhoneTools;

impl RetainedComponent for PhoneTools {
	type Action = std::convert::Infallible;
	type Props<'a> = ToolsProps;
	type State = ToolsProps;

	fn mount(doc: &mut Document, parent: NodeId, props: ToolsProps) -> (NodeId, ToolsProps) {
		let root = doc.create(Tag::Span);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut ToolsProps, props: ToolsProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut ToolsProps) {
		let ToolsProps { editing, undo, redo } = *state;
		ui!(patch doc, root =>
			<span class="fp-tools" memo={(editing, undo, redo)}>
				<button class="icon-btn fp-undo tp-press tp-btn" hidden={(!editing).then_some(true)}
					aria-disabled={!undo}
					aria-label={stencil_i18n::tr!("files_carly.file_phone.undo")}
					title={stencil_i18n::tr!("files_carly.file_phone.undo")}
					on:click={ToolsAction::Undo}
					on:pointerdown={|doc, ev| {
						if ev.button == PointerButton::Secondary {
							ev.prevent();
							ev.stop();
							doc.emit(ev.current, ToolsAction::Revert);
						}
					}}><i:undo/></button>
				<button class="icon-btn fp-redo tp-press tp-btn" hidden={(!editing).then_some(true)}
					disabled={(!redo).then_some(true)}
					aria-label={stencil_i18n::tr!("files_carly.file_phone.redo")}
					title={stencil_i18n::tr!("files_carly.file_phone.redo")}
					on:click={ToolsAction::Redo}><i:redo/></button>
				<button class="fp-done tp-press tp-btn" hidden={(!editing).then_some(true)}
					on:click={ToolsAction::Done}>{stencil_i18n::tr!("files_carly.file_phone.done")}</button>
			</span>
		);
	}
}

/// What the phone's top bar shows on file page `pane`.
///
/// The file's name, and under it its one fact: the save state while it
/// changes (`● Edited`,
/// `Saving…`, `✓ Saved` for [`SAVED_MS`]), the disk's news, else the
/// folder it is in (an image's size, a large file's size); with the tone
/// the line takes (`data-tone`: `warn`, `bad`, `ok`). `None` for any other
/// pane.
pub fn phone_top(app: &Tern, pane: u64) -> Option<(String, String, Option<&'static str>)> {
	let block = app.session.pane(pane).and_then(Pane::file)?;
	let name = block.name().to_owned();
	let doc = app.files.doc_of_block(pane);
	let now = app.ui.now;
	let auto = matches!(app.session.settings.files.auto_save, AutoSave::AfterDelay(_));
	if let Some(sub) = super::disk_subtitle(app, pane) {
		let tone = if sub.starts_with('✓') {
			Some("ok")
		} else if sub.starts_with('!') {
			Some("bad")
		} else {
			Some("warn")
		};
		return Some((name, sub, tone));
	}
	let cycle = doc.and_then(|d| {
		save_line(block.dirty, auto, d.saving.map(|at| now - at), d.saved.map(|at| now - at))
	});
	let (sub, tone) = match (doc, cycle) {
		(Some(d), _) if d.bar == Bar::Conflict => {
			(stencil_i18n::tr!("files_carly.file_phone.changed_on_disk").into_owned(), Some("warn"))
		},
		(Some(d), _) if matches!(d.bar, Bar::Deleted { .. }) => {
			(stencil_i18n::tr!("files_carly.file_phone.deleted_on_disk").into_owned(), Some("bad"))
		},
		(Some(d), _) if d.save_failed.is_some() => {
			(stencil_i18n::tr!("files_carly.file_phone.couldn_t_save").into_owned(), Some("bad"))
		},
		(_, Some((line, tone))) => (line.into_owned(), tone),
		(Some(d), None) if d.read_only.is_some() => (
			stencil_i18n::tr!("files_carly.file_phone.read_only_folder", folder = folder(&block.file)),
			None,
		),
		_ => (fact(app, pane).unwrap_or_else(|| folder(&block.file)), None),
	};
	Some((name, sub, tone))
}

/// The save cycle as a file page's title line reads it, with its tone:
/// `● Edited` (`● Unsaved edits` while auto-save is off: Save waits for
/// the person), `Saving…` once a save ran [`super::SAVING_MS`] (a quick
/// one never flashes it), `✓ Saved` for [`SAVED_MS`] after it wrote.
/// `saving` and `saved` are how long ago (ms) the save under way started
/// and the last one wrote. `None` when the cycle has nothing to say.
fn save_line(
	dirty: bool,
	auto: bool,
	saving: Option<f64>,
	saved: Option<f64>,
) -> Option<(std::borrow::Cow<'static, str>, Option<&'static str>)> {
	if saving.is_some_and(|ms| ms >= super::SAVING_MS) {
		Some((stencil_i18n::tr!("files_carly.file_phone.saving"), None))
	} else if dirty && !auto {
		Some((stencil_i18n::tr!("files_carly.file_phone.unsaved_edits"), Some("warn")))
	} else if dirty {
		Some((stencil_i18n::tr!("files_carly.file_phone.edited"), Some("warn")))
	} else if saved.is_some_and(|ms| ms < SAVED_MS) {
		Some((stencil_i18n::tr!("files_carly.file_phone.saved"), Some("ok")))
	} else {
		None
	}
}

/// Re-renders when a save under way has run [`super::SAVING_MS`] (each
/// file sync): the title's line turns to `Saving…` then, not at whatever
/// renders next.
pub(super) fn follow_saving(app: &mut Tern) {
	if !phone::on(app) {
		return;
	}
	let now = app.ui.now;
	let due = app
		.files
		.docs
		.iter()
		.filter_map(|d| d.saving)
		.map(|at| at + super::SAVING_MS)
		.filter(|&due| due > now)
		.reduce(f64::min);
	let Some(due) = due else {
		return;
	};
	if app.files.pages.saving_due.is_some_and(|at| at <= due) {
		return;
	}
	app.files.pages.saving_due = Some(due);
	let owner = app.ui.body();
	app.ui.after_for(owner, due - now + 1.0, |doc| {
		crate::view::defer(doc, |app| {
			app.files.pages.saving_due = None;
			app.render();
		});
	});
}

/// A press on file page `pane`'s title: the Jump sheet. False for any
/// other pane.
pub fn phone_title(app: &mut Tern, pane: u64) -> bool {
	if app.session.pane(pane).and_then(Pane::file).is_none() {
		return false;
	}
	super::sheets::jump(app, pane);
	true
}

/// The viewer's one fact under the title, where it has one: an image's
/// size and file size.
fn fact(app: &Tern, pane: u64) -> Option<String> {
	let view = super::file_handle(app, pane)?.view(&app.ui)?;
	let f = view.image_facts(&app.ui).filter(|f| f.width > 0)?;
	Some(format!("{} × {} · {}", f.width, f.height, stencil_editor::human_size(f.bytes)))
}

/// The folder a file is in, as the title's line shows it: its last two
/// folders (`…/fixtures/files`).
pub(super) fn folder(file: &FileRef) -> String {
	let Some(parent) = file.path.parent() else {
		return String::new();
	};
	let parts: Vec<&str> = parent
		.iter()
		.filter_map(|p| p.to_str())
		.filter(|p| *p != "/")
		.collect();
	match parts.len() {
		0 => String::from("/"),
		1 | 2 => format!("/{}", parts.join("/")),
		n => format!("…/{}", parts[n - 2..].join("/")),
	}
}

/// Shows `file` in Files: its folder, its row marked.
pub(super) fn show_in_files(app: &mut Tern, file: &FileRef) {
	crate::view::files::phone::reveal(app, file);
}

/// A save left nothing unsaved: the title's `✓ Saved` folds back to the
/// folder once [`SAVED_MS`] passed.
pub(super) fn saved(app: &mut Tern) {
	if phone::on(app) {
		let owner = app.ui.body();
		app.ui.after_for(owner, SAVED_MS + 16.0, |doc| {
			crate::view::defer(doc, |app| app.render());
		});
	}
}

/// Keyboard focus came into or left a file view (a tap on a line, Done,
/// a press elsewhere): on the phone the page follows once focus settled,
/// the pill or the key strip at its foot and Undo, Redo and Done in the
/// top bar ([`sync_bar`]) showing the keyboard as it now stands.
pub(super) fn keyboard_moved(app: &mut Tern) {
	if phone::on(app) {
		let owner = app.ui.body();
		app.ui.after_for(owner, 0.0, |doc| {
			crate::view::defer(doc, |app| app.render());
		});
	}
}

/// Keeps the top bar's editing tools in step (each sync).
///
/// While the keyboard is in the focused file page's text, Undo, Redo and
/// Done show in
/// the shell's page tools slot `slot` and the bar `bar` takes
/// `.ph-editing` (its own tools step aside).
pub fn sync_bar(app: &mut Tern, slot: NodeId, bar: NodeId) {
	let focus = app.session.focus_id();
	let editing = phone::on(app)
		&& focus.is_some_and(|id| {
			super::file_handle(app, id)
				.and_then(|h| h.view(&app.ui))
				.is_some_and(|v| v.editing(&app.ui))
		});
	let (undo, redo) = focus
		.filter(|_| editing)
		.and_then(|id| app.files.doc_of_block(id))
		.and_then(|d| d.text.as_ref())
		.map_or((false, false), |t| {
			let t = t.borrow();
			(t.history.can_undo(), t.history.can_redo())
		});
	app.ui.toggle_class(bar, "ph-editing", editing);
	let root = ui!(retain &mut app.ui, slot =>
		<PhoneTools props={ToolsProps { editing, undo, redo }}/>
	);
	app.ui.on_action::<ToolsAction>(root, |doc, &action| {
		crate::view::defer(doc, move |app| match action {
			ToolsAction::Undo => step(app, false),
			ToolsAction::Redo => step(app, true),
			ToolsAction::Revert => {
				if let Some(id) = app.session.focus_id() {
					touch::haptic(app, Haptic::Medium);
					super::sheets::revert(app, id);
				}
			},
			ToolsAction::Done => done(app),
		});
		true
	});
}

/// Undo (`redo`: Redo) in the focused file page; an error tap when there is
/// nothing to undo.
fn step(app: &mut Tern, redo: bool) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let can = app
		.files
		.doc_of_block(id)
		.and_then(|d| d.text.as_ref())
		.is_some_and(|t| {
			let t = t.borrow();
			if redo {
				t.history.can_redo()
			} else {
				t.history.can_undo()
			}
		});
	if !can {
		touch::haptic(app, Haptic::Error);
		return;
	}
	touch::haptic(app, Haptic::Selection);
	if let Some(handle) = super::file_handle(app, id) {
		stencil_editor::file::undo(&mut app.ui, handle.root(), redo);
	}
	app.render();
}

/// Done: the keyboard goes down and the pill comes back; with auto-save on
/// the edits save now.
fn done(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	touch::haptic(app, Haptic::Light);
	let dirty = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.is_some_and(|b| b.dirty);
	if dirty && matches!(app.session.settings.files.auto_save, AutoSave::AfterDelay(_)) {
		super::save(app, id);
	}
	app.ui.blur();
	app.render();
}

/// Opens `file` at `line` as the phone's file page.
///
/// It is pushed over the focused pane, Back named `back`'s label (else for
/// that pane) and
/// putting it back as `back` says. Off the phone it opens where a file
/// opens ([`Where::Default`]). `origin` is where the person asked (the
/// plugins' routing). The block's id.
pub fn open_page(
	app: &mut Tern,
	file: FileRef,
	line: Option<LineRange>,
	origin: plugins::Origin,
	back: Option<Return>,
) -> Option<u64> {
	let open = Open { file, line, col: None, how: Where::Default };
	let id = open_from(app, open, origin).block()?;
	if let Some(back) = back
		&& app.session.covered(id).is_some()
	{
		app.files.pages.backs.retain(|(page, _)| *page != id);
		app.files.pages.backs.push((id, back));
	}
	Some(id)
}

/// A page now covers pane `under`: the keyboard leaves its text (a field
/// under the page would take the typing unseen), its selection and scroll
/// staying as they stood for Back.
pub(super) fn cover(app: &mut Tern, under: u64) {
	let Some(root) = app.stage.pane_root(under) else {
		return;
	};
	let ui = &mut app.ui;
	if ui
		.focused()
		.is_some_and(|f| f == root || ui.ancestors(f).any(|a| a == root))
	{
		ui.blur();
	}
}

/// Where a file opening as `how` goes on the phone: a page over the
/// focused pane for any open that doesn't name a place of its own (the
/// default, a preview, a glimpse, a link replacing a file); `how` itself
/// off the phone, or when it names one.
pub(super) fn how(app: &Tern, how: Where) -> Where {
	if !phone::on(app) {
		return how;
	}
	match how {
		Where::Default | Where::Preview | Where::Glimpse => {
			app.session.focus_id().map_or(how, Where::Over)
		},
		Where::Replace(id) => Where::Over(id),
		how => how,
	}
}

/// The levels above file page `pane`, root first: the levels above the
/// pane at the bottom of its stack of pages ([`phone_nav::crumbs`]), then
/// that pane and each page over it below `pane`.
pub fn phone_crumbs(app: &Tern, pane: u64) -> Vec<Crumb> {
	let mut chain = Vec::new();
	let mut at = pane;
	while let Some(under) = app.session.covered(at) {
		chain.push(Crumb { label: label(app, at, under) });
		at = under;
	}
	let mut crumbs = if at == pane {
		Vec::new()
	} else {
		phone_nav::crumbs(app, at)
	};
	crumbs.extend(chain.into_iter().rev());
	// Compare is a page pushed over the file: Back names the file.
	if super::file_handle(app, pane)
		.and_then(|h| h.view(&app.ui))
		.is_some_and(FileView::comparing)
		&& let Some(block) = app.session.pane(pane).and_then(Pane::file)
	{
		crumbs.push(Crumb { label: block.name().to_owned() });
	}
	crumbs
}

/// Goes up `levels` of file page `pane`'s [`phone_crumbs`]: closes the
/// pages one by one, each putting its caller back; past the bottom page,
/// the pane under it goes up the rest of its own levels.
pub fn phone_pop(app: &mut Tern, pane: u64, levels: usize) {
	let mut at = pane;
	let mut left = levels;
	if left > 0
		&& let Some(handle) = super::file_handle(app, pane)
		&& handle.view(&app.ui).is_some_and(FileView::comparing)
	{
		handle.with_view(&mut app.ui, |ui, view| view.close_compare(ui));
		left -= 1;
		app.render();
	}
	while left > 0 {
		let Some(under) = app.session.covered(at) else {
			break;
		};
		if !leave(app, at) {
			// It asks first (unsaved text, auto-save off): the answer goes
			// back.
			return;
		}
		left -= 1;
		at = under;
	}
	if left > 0 && at != pane {
		phone_nav::pop(app, at, left);
	}
}

/// Closes file page `id`, its caller back as it stood ([`Return`], once it
/// went: [`sweep`]): at once when nothing would be lost; with unsaved text,
/// once it saved when auto-save is on, else after asking
/// ([`super::sheets::ask_leave`]). A block of another kind (a notebook, an
/// HTML file's browser block) closes as anywhere else ([`guard::close`]): a
/// changed notebook asks, and the answer finishes the close, which uncovers
/// the pane under it. False unless it went at once.
fn leave(app: &mut Tern, id: u64) -> bool {
	if app.session.pane(id).is_some_and(|p| p.file().is_none()) {
		return guard::close(app, Target::Pane(id)) == Closing::Closed;
	}
	if super::loses_text(app, id) {
		if matches!(app.session.settings.files.auto_save, AutoSave::Off) {
			super::sheets::ask_leave(app, id);
		} else {
			super::save_then(app, id, super::Leave::Close);
		}
		app.render();
		return false;
	}
	app.session.close_pane(id);
	app.render();
	true
}

/// Puts back the callers of pages that went ([`Return::restore`]); runs
/// each file sync.
pub(super) fn sweep(app: &mut Tern) {
	if app.files.pages.backs.is_empty() {
		return;
	}
	let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut app.files.pages.backs)
		.into_iter()
		.partition(|(page, _)| app.session.pane(*page).is_none());
	app.files.pages.backs = kept;
	for (_, back) in gone {
		if let Some(restore) = back.restore {
			restore(app);
		}
	}
}

/// Keeps file page `id` as a tab of its own (the `⋯` sheet's Keep as tab):
/// the pane it covered goes back to its place, the page stays in front as
/// that tab. False when it is no page.
pub fn keep_as_tab(app: &mut Tern, id: u64) -> bool {
	if !app.session.keep_over(id) {
		return false;
	}
	app.files.pages.backs.retain(|(page, _)| *page != id);
	touch::haptic(app, Haptic::Success);
	stencil_kit::toast(
		&mut app.ui,
		&stencil_i18n::tr!("files_carly.file_phone.kept_as_a_tab"),
		"in the drawer",
	);
	app.render();
	true
}

/// Hands file block `id`'s file to the system's share sheet (Open in…,
/// Save to Files), anchored at the block's foot: the file itself when it
/// is on this machine, else its path.
pub(super) fn share(app: &mut Tern, id: u64) {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let local = crate::session::hosts::on_this_machine(file.host);
	let data = stencil_window::ShareData {
		title: Some(file.name().to_owned()),
		text:  (!local).then(|| file.path.to_string_lossy().into_owned()),
		urls:  Vec::new(),
		files: if local {
			vec![file.path.clone()]
		} else {
			Vec::new()
		},
	};
	let anchor = super::file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.map(|v| v.toolbar())
		.map_or_default(|bar| app.ui.rect(bar).raw());
	app.system.share(data, anchor);
}

/// Back's label on page `page` over pane `under`: its caller's word when
/// it gave one, else what `under` is (a file's name, a program's, a
/// terminal's folder).
fn label(app: &Tern, page: u64, under: u64) -> String {
	if let Some((_, back)) = app.files.pages.backs.iter().find(|(p, _)| *p == page) {
		return back.label.clone();
	}
	app.session
		.pane(under)
		.map_or_else(|| stencil_i18n::tr!("files_carly.file_phone.back").into_owned(), origin_label)
}

/// What a page's caller is called on Back: a file's name, a program's
/// (`omp`), else the folder it is in.
fn origin_label(pane: &Pane) -> String {
	if let Body::File(block) = &pane.body {
		return block.name().to_owned();
	}
	if let Some(program) = pane
		.agent
		.command
		.as_deref()
		.and_then(|c| c.split_whitespace().next())
		.and_then(|p| p.rsplit('/').next())
		.filter(|p| !p.is_empty())
	{
		return program.to_owned();
	}
	crate::session::dir_name(&pane.dir.path)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn save_line_walks_the_cycle() {
		let slow = super::super::SAVING_MS;
		// Typing with auto-save on, then off (Save waits for the person).
		assert_eq!(
			save_line(true, true, None, None)
				.as_ref()
				.map(|(label, tone)| (label.as_ref(), *tone)),
			Some(("● Edited", Some("warn")))
		);
		assert_eq!(
			save_line(true, false, None, None)
				.as_ref()
				.map(|(label, tone)| (label.as_ref(), *tone)),
			Some(("● Unsaved edits", Some("warn")))
		);
		// A quick save never flashes Saving…; a slow one says so.
		assert_eq!(
			save_line(true, true, Some(40.0), None)
				.as_ref()
				.map(|(label, tone)| (label.as_ref(), *tone)),
			Some(("● Edited", Some("warn")))
		);
		assert_eq!(
			save_line(true, true, Some(slow), None)
				.as_ref()
				.map(|(label, tone)| (label.as_ref(), *tone)),
			Some(("Saving…", None))
		);
		// Written: Saved for a while, then the folder again.
		assert_eq!(
			save_line(false, true, None, Some(200.0))
				.as_ref()
				.map(|(label, tone)| (label.as_ref(), *tone)),
			Some(("✓ Saved", Some("ok")))
		);
		assert_eq!(save_line(false, true, None, Some(SAVED_MS)), None);
	}
}

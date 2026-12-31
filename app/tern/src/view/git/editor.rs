//! A git block's whole file: the diff surface's File mode on
//! `stencil-editor`.
//!
//! File mode shows the revision's text in one [`FileView`] (its
//! block id is the git block's, its toolbar hidden: the surface's header is
//! its chrome), a painted code view over a rope the worker decoded from the
//! blob. Its changes show against the scope's old side through the code
//! view's own git machinery ([`FileBases`] as `code::git::Bases`): tinted
//! lines, word marks, the deleted lines inline, the gutter lane and the
//! hover bar (Stage on worktree files), and its rail in place of the
//! surface's minimap. Find is the code view's (⌘F); the header's change
//! navigation and ⌥↑ / ⌥↓ step through its hunks, rolling into the adjacent
//! file at either end.
//!
//! Edit (the header's button, `E`, the palette; [`start_inline`]) makes a
//! worktree file on this machine writable right there. Everywhere else (the
//! phone, another host, a text that would not survive its encoding, the file
//! menu) it opens in a file block beside the git block, at the line the
//! whole file shows ([`start`]).
//!
//! # Unsaved edits
//!
//! They live in the view's document alone, so nothing may drop it: the
//! repository keeps the file open while they are unsaved (`Open::held`),
//! and when the surface shows something else all the same, they are put
//! aside until their file shows again ([`Kept`]). A save writes on a worker,
//! and only over the text the edits started from; the user is asked about any
//! other.
//!
//! Policies ([`EditorPolicy`], [`CodePolicy`](stencil_code::CodePolicy)) and
//! actions ([`EditorAction`], [`CodeAction`]) are wired directly onto the
//! mounted [`FileHandle`] root.

use std::{cell::RefCell, io, path::PathBuf, rc::Rc, sync::Arc};

use serde_json::{Value, json};
use stencil_code::{
	CodeAction, Document, FileMeta, Kind, MenuContext, Mode,
	git::{self as code_git, Bases},
};
use stencil_editor::{
	ContextCommand, EditorAction, EditorPolicy, EditorSource, FileAction, FileHandle, FileView,
	Position, Prefs, Status, context_command,
};
use stencil_git::{
	blame::BlameFile,
	model::{Change, FileBases, FileDoc, Rev, Scope, is_outside_sparse_cone, short},
	notes::Level,
	ops::Op,
	repo::OpenMode,
	repos::Place,
};
use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_textbuf::{Rope, encoding};
use stencil_ui::{Document as UiDocument, Key, KeyPress};
use tern_icons::Icon;

use super::{
	Origin,
	dialog::{self, AfterUnsaved},
	diff,
};
use crate::view::{
	Tern,
	file::{FileRef, Open, Where},
	services::Capability,
};

/// Row height per px of font: the diff rows' (`body.rs`: `font * 5 / 3`).
const LINE_HEIGHT: f32 = 5.0 / 3.0;

/// The inline edits of a worktree file: what their text started from.
struct Edit {
	/// The file's repository.
	root:    Place,
	/// Its path there.
	path:    String,
	/// The file's text as last read or saved: a save writes over nothing
	/// else unasked.
	base:    Rope,
	/// What the last save replaced: a read that began before it landed
	/// still brings this.
	before:  Option<Rope>,
	/// `Document::version` of `base`.
	clean:   u64,
	/// The file's text once something else changed it under the edits, and
	/// whether the user was asked about it.
	outside: Option<(Rope, bool)>,
}

impl Edit {
	/// Edits of `file` in `root`, whose text `doc` shows as it was read.
	fn new(root: Place, file: &FileDoc, doc: &Document) -> Self {
		Self {
			root,
			path: file.path.clone(),
			base: file.text.clone(),
			before: None,
			clean: doc.version,
			outside: None,
		}
	}

	/// Whether it edits `path` of the repository `root`.
	fn of(&self, root: &Place, path: &str) -> bool {
		self.root == *root && self.path == path
	}
}

/// Unsaved edits whose file left the surface: they come back when it shows
/// again ([`show_file`]), and closing the block asks about them.
struct Kept {
	/// The edits.
	edit: Edit,
	/// Their text and undo history.
	doc:  Document,
}

/// A save a worker is writing.
struct Saving {
	/// The file's repository.
	root:    Place,
	/// Its path there.
	path:    String,
	/// The text being written.
	text:    Rope,
	/// `Document::version` of `text`.
	version: u64,
	/// Save was asked for again meanwhile: what was typed since goes next.
	again:   bool,
	/// What waits for it.
	after:   Option<(Origin, AfterUnsaved)>,
	/// Its answer.
	done:    flume::Receiver<Result<(), Refused>>,
}

/// Why a save wrote nothing.
#[cfg_attr(not(native), expect(dead_code, reason = "only a native build has a disk to write"))]
enum Refused {
	/// The file is not the text the edits started from (or is gone).
	Changed,
	/// It could not be written, and why.
	Failed(String),
}

/// A git block's file view and the document it shows (read-only by default,
/// writable while inline editing is active).
#[derive(Default)]
pub struct Editors {
	/// The view, mounted into the diff surface on first use.
	view:      Option<FileHandle>,
	/// It shows the whole file (File mode, text content).
	shows:     bool,
	/// The document shared with [`FileHandle`].
	source:    Rc<RefCell<Option<Document>>>,
	/// The latest [`FileDoc`] the shown document is in step with.
	file:      Option<Rc<FileDoc>>,
	/// The [`BlameFile`] currently pushed into `view` (while blame is on).
	blame:     Option<Arc<BlameFile>>,
	/// The read-only hint was shown for this file.
	told:      Option<String>,
	/// What the minimap and the column header last showed.
	marks:     Option<Marks>,
	/// The shown worktree file's inline edits, while it is writable.
	edit:      Option<Edit>,
	/// Unsaved edits of files that left the surface, the latest last.
	kept:      Vec<Kept>,
	/// The save under way.
	saving:    Option<Saving>,
	/// What waits for the user to overwrite a file that changed outside
	/// Tern.
	then:      Option<(Origin, AfterUnsaved)>,
	/// Repo-relative path queued to enter inline edit mode once its `FileDoc`
	/// finishes loading.
	want_edit: Option<String>,
	/// Whether the edits were unsaved when the header last showed them.
	was_dirty: bool,
	/// Whether the find bar was open when the surface last heard of it.
	finding:   bool,
}

impl Editors {
	/// The shown document.
	fn doc(&self) -> Option<std::cell::Ref<'_, Document>> {
		if !self.shows {
			return None;
		}
		std::cell::Ref::filter_map(self.source.borrow(), Option::as_ref).ok()
	}

	/// Fits the shown file view to the frame's layout ([`FileView::fit`]):
	/// its toolbar gives way to the room the frame leaves it. The stage's
	/// post-layout pass calls it for every git block.
	pub fn fit(&mut self, ui: &mut UiDocument) {
		if !self.shows {
			return;
		}
		if let Some(view) = self.view {
			view.with(ui, |ui, v, doc| v.fit(ui, doc.as_deref()));
		}
	}
}

/// What the column header and the change position last showed.
#[derive(Clone, Debug, PartialEq)]
struct Marks {
	/// Lines.
	lines:   usize,
	/// Lines as people count them (a final line break ends the last line).
	label:   usize,
	/// Changes (hunks).
	changes: usize,
	/// Changes at or above the caret (the header's `3` of `3/7`).
	at:      usize,
	/// The caret's line (Edit opens the file there).
	line:    usize,
}

/// Git block `id`'s file views.
fn editors(app: &Tern, id: u64) -> Option<&Editors> {
	super::view(app, id).map(|v| &v.editor)
}

/// The document and git block `id`'s file views, borrowed at once.
fn split(app: &mut Tern, id: u64) -> Option<(&mut UiDocument, &mut Editors)> {
	let Tern { ui, stage, .. } = app;
	Some((
		ui,
		&mut stage
			.registered_mut::<crate::view::git::GitView>(id)?
			.editor,
	))
}

// ----------------------------------------------------------------- showing

/// Shows `file` (File mode) in block `id`, mounting the view on first use.
pub fn show_file(app: &mut Tern, id: u64, file: &Rc<FileDoc>) {
	let _span = tracing::trace_span!("git_file_show", id, bytes = file.size).entered();
	let Some(parent) = diff::view_node(app, id) else {
		return;
	};
	let waker = waker(app);
	let prefs = prefs(app);
	{
		let Some((ui, editor)) = split(app, id) else {
			return;
		};
		let source = Rc::clone(&editor.source) as EditorSource;
		let view = *editor.view.get_or_insert_with(|| {
			let handle = FileHandle::mount(ui, parent, Kind::Code, Mode::Text, false, source);
			let root = handle.root();
			let policy_waker = waker.clone();
			ui.provide(root, EditorPolicy {
				waker: Some(Rc::new(move |_, _| policy_waker.clone())),
				..Default::default()
			});
			// Tern's actions, sequences and rebound chords, plus ⌥↑ / ⌥↓, which
			// step the whole file through its changes.
			let mut policy = crate::view::keys::code_policy();
			let base = policy.keeps.take();
			policy.keeps = Some(Rc::new(move |doc, node, press| {
				let KeyPress { key, mods, .. } = press;
				(mods.alt && !mods.primary && !mods.secondary && matches!(key, Key::Up | Key::Down))
					|| base.as_ref().is_some_and(|f| f(doc, node, press))
			}));
			ui.provide(root, policy);
			ui.on_action::<EditorAction>(root, move |doc, action| match action {
				EditorAction::File(FileAction::ToggleWrap) => {
					crate::view::defer(doc, move |app| crate::view::diff::toggle_wrap(app));
					true
				},
				EditorAction::Menu { x, y, at } => {
					let (x, y, at) = (*x, *y, at.clone());
					crate::view::defer(doc, move |app| menu(app, id, x, y, at));
					true
				},
				EditorAction::SelectionChanged | EditorAction::SelectionSynced => {
					crate::view::defer(doc, move |app| marks(app, id));
					true
				},
				EditorAction::RequestPaste => {
					crate::view::defer(doc, move |app| {
						if is_editing(app, id) {
							focus(app, id);
							app.input.paste = Some(crate::view::Paste::Text);
						}
					});
					true
				},
				_ => false,
			});
			ui.on_action::<CodeAction>(root, move |doc, action| match action {
				CodeAction::FontSize(px) => {
					let px = *px;
					crate::view::defer(doc, move |app| diff::set_font_size(app, id, px));
					true
				},
				CodeAction::ToggleWrap => {
					crate::view::defer(doc, move |app| crate::view::diff::toggle_wrap(app));
					true
				},
				CodeAction::Menu { x, y, at } => {
					let (x, y, at) = (*x, *y, at.clone());
					crate::view::defer(doc, move |app| menu(app, id, x, y, at));
					true
				},
				CodeAction::SelectionChanged | CodeAction::SelectionSynced => {
					crate::view::defer(doc, move |app| marks(app, id));
					true
				},
				CodeAction::Stage(hunk) => {
					let hunk = hunk.clone();
					crate::view::defer(doc, move |app| stage(app, id, hunk));
					true
				},
				CodeAction::Refused => {
					crate::view::defer(doc, move |app| refused(app, id));
					true
				},
				CodeAction::OpenCommit(sha) => {
					let sha = sha.clone();
					crate::view::defer(doc, move |app| open_commit(app, id, &sha));
					true
				},
				_ => false,
			});
			handle
		});
		ui.remove_class(view.root(), "kd-off");
	}
	let Some(editor) = editors(app, id) else {
		return;
	};
	let fresh = editor.file.as_ref().is_none_or(|f| !Rc::ptr_eq(f, file));
	let same_path = editor.file.as_ref().is_some_and(|f| f.path == file.path);
	let worktree = file.rev == Rev::Worktree;
	let mut want_edit_now = worktree && editor.want_edit.as_deref() == Some(file.path.as_str());
	if want_edit_now && file.lossy {
		// Its text stands with replacement characters a save would write; a
		// file block says so and can read it in another encoding.
		want_edit_now = false;
		if let Some((_, editor)) = split(app, id) {
			editor.want_edit = None;
		}
		let path = file.path.clone();
		crate::view::defer(&mut app.ui, move |app| {
			if let Some(origin) = Origin::block(app, id) {
				start(app, &origin, &path);
			}
		});
	}
	if fresh {
		// A reload of the same file keeps its place, and stays writable.
		let same = same_path && shown(app, id);
		if !(same && catch_up(app, id, file)) {
			let editing = want_edit_now || (same && worktree && !file.lossy && is_editing(app, id));
			let at = same.then(|| position(app, id)).flatten();
			keep_edits(app, id);
			if !(worktree && restore_edits(app, id, file)) {
				load(app, id, file, editing);
				switch(app, id, at);
			}
			if want_edit_now {
				if let Some((_, editor)) = split(app, id) {
					editor.want_edit = None;
				}
				diff::sync_head(app, id);
				focus(app, id);
			}
		}
	} else if want_edit_now {
		enable_editing_now(app, id, file);
	}
	if fresh {
		let stage = file.rev == Rev::Worktree && tracked(app, id, &file.path);
		let Some((ui, editor)) = split(app, id) else {
			return;
		};
		if let Some(view) = editor.view {
			view.with(ui, |ui, v, doc| {
				v.set_git_bases(ui, doc.as_deref(), Some(bases_of(&file.bases, stage)))
			});
		}
	}
	{
		let Some((ui, editor)) = split(app, id) else {
			return;
		};
		let editing = editor.edit.is_some();
		if let Some(view) = editor.view {
			let file_path = file.path.clone();
			view.with(ui, |ui, v, doc| {
				v.set_prefs(ui, doc.as_deref(), prefs);
				v.show(ui, doc.as_deref());
				// The diff rows' rhythm, so Diff ⇄ File keeps its lines.
				if let Some(code) = v.code() {
					let code_root = code.root();
					code.with_view(ui, |ui, code| code.set_line_height(ui, LINE_HEIGHT));
					let name = if editing {
						file_path.clone()
					} else {
						tr!("git.editor.value_read_only", value = stencil_i18n::Arg::display(&file_path))
					};
					if ui
						.attr(code_root, "aria-label")
						.and_then(|v| v.text())
						.as_deref()
						!= Some(name.as_str())
					{
						ui.set_attr(code_root, "aria-label", name);
					}
				}
			});
		}
	}
	status(app, id);
	sync_dirty(app, id);
	sync_blame(app, id, file);
	marks(app, id);
}

/// Makes `file` the shown document, writable when `editing`.
fn load(app: &mut Tern, id: u64, file: &Rc<FileDoc>, editing: bool) {
	let waker = waker(app);
	let root = super::root(app, id).filter(|_| editing);
	let mut meta = FileMeta::new(file.path.clone(), Kind::Code, file.size, file.stored, file.lossy);
	meta.read_only = root.is_none().then(|| read_only_reason(&file.rev));
	if let Some(indent) = encoding::Indent::detect(&file.text) {
		meta.indent = indent;
	}
	let doc = Document::new(file.text.clone(), meta, &waker);
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	editor.edit = root.map(|root| Edit::new(root, file, &doc));
	*editor.source.borrow_mut() = Some(doc);
	editor.file = Some(Rc::clone(file));
}

/// Takes `file`, a newer read of the one block `id` edits, without touching
/// the text: it says what the save wrote or what the edits started from, or
/// that something else changed the file ([`ask_outside`]). False when the
/// view is to show it instead (nothing unsaved is in the way, or it is not
/// the worktree's).
fn catch_up(app: &mut Tern, id: u64, file: &Rc<FileDoc>) -> bool {
	let dirty = is_dirty(app, id);
	let Some((_, editor)) = split(app, id) else {
		return false;
	};
	let Some(edit) = editor.edit.as_mut().filter(|_| file.rev == Rev::Worktree) else {
		return false;
	};
	let source = editor.source.borrow();
	let Some(doc) = source.as_ref() else {
		return false;
	};
	let (ours, theirs) = (&doc.meta.stored, &file.stored);
	if doc.text == file.text && ours.encoding == theirs.encoding && ours.bom == theirs.bom {
		edit.base = file.text.clone();
		edit.clean = doc.version;
		edit.before = None;
		edit.outside = None;
	} else if edit.before.as_ref() == Some(&file.text) {
		// Read before the last save landed; a newer read follows.
	} else if !dirty {
		return false;
	} else {
		edit.before = None;
		let ours = file.text == edit.base
			|| editor
				.saving
				.as_ref()
				.is_some_and(|s| edit.of(&s.root, &s.path) && s.text == file.text);
		if ours {
			edit.outside = None;
		} else if edit
			.outside
			.as_ref()
			.is_none_or(|(text, _)| *text != file.text)
		{
			edit.outside = Some((file.text.clone(), false));
		}
	}
	editor.file = Some(Rc::clone(file));
	true
}

/// Puts block `id`'s unsaved edits aside, as the surface goes on to show
/// something else; says so unless their file is about to show again.
fn keep_edits(app: &mut Tern, id: u64) {
	if !is_dirty(app, id) {
		return;
	}
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	let doc = editor.source.borrow_mut().take();
	let (Some(edit), Some(doc)) = (editor.edit.take(), doc) else {
		return;
	};
	let path = edit.path.clone();
	editor.kept.retain(|k| !k.edit.of(&edit.root, &edit.path));
	editor.kept.push(Kept { edit, doc });
	let returns = super::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.is_some_and(|o| o.mode == OpenMode::File && o.request.path == path && o.error.is_none());
	if !returns {
		app.session.repos.notes.push(
			Level::Info,
			tr!("git.editor.unsaved_edits_kept", path = stencil_i18n::Arg::display(&path)),
			tr!("git.editor.edit_the_file_again_to_go_on"),
		);
	}
}

/// Puts the edits kept for `file` ([`keep_edits`]) back into block `id`'s
/// view; false when there are none.
fn restore_edits(app: &mut Tern, id: u64, file: &Rc<FileDoc>) -> bool {
	let Some(root) = super::root(app, id) else {
		return false;
	};
	let Some((_, editor)) = split(app, id) else {
		return false;
	};
	let Some(at) = editor
		.kept
		.iter()
		.position(|k| k.edit.of(&root, &file.path))
	else {
		return false;
	};
	let Kept { edit, doc } = editor.kept.remove(at);
	editor.edit = Some(edit);
	*editor.source.borrow_mut() = Some(doc);
	switch(app, id, None);
	catch_up(app, id, file);
	true
}

/// Tells the header, the file's status and the repository's hold on the
/// open file when block `id`'s edits became unsaved, or are not any more.
fn sync_dirty(app: &mut Tern, id: u64) {
	let dirty = is_dirty(app, id);
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	let flipped = std::mem::replace(&mut editor.was_dirty, dirty) != dirty;
	// Opening the file again starts over without a hold.
	if (dirty || flipped)
		&& let Some(open) = super::repo_mut(app, id).and_then(|r| r.open.as_mut())
	{
		open.held = dirty;
	}
	if flipped {
		status(app, id);
		diff::sync_head(app, id);
	}
}

/// Pushes or clears per-line git blame on block `id`'s shown file view.
fn sync_blame(app: &mut Tern, id: u64, file: &Rc<FileDoc>) {
	let want_blame = !crate::view::phone::on(app) && app.session.settings.git.diff_blame;
	if want_blame && is_dirty(app, id) {
		// The view keeps its entries on their lines through the edits; new
		// ones would name the saved text's lines.
		return;
	}
	let loaded = want_blame
		.then(|| {
			super::repo(app, id)
				.and_then(|r| r.open.as_ref())
				.filter(|o| o.request.path == file.path)
				.and_then(|o| o.blame.as_ref())
				.filter(|(rev, _)| *rev == file.rev)
				.map(|(_, blame)| Arc::clone(blame))
		})
		.flatten();
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	let Some(view) = editor.view.filter(|_| editor.shows) else {
		return;
	};
	match loaded {
		Some(blame) => {
			if editor
				.blame
				.as_ref()
				.is_some_and(|cur| Arc::ptr_eq(cur, &blame))
			{
				return;
			}
			let entries = crate::view::file::blame::to_code_entries(&blame);
			editor.blame = Some(blame);
			view.with_view(ui, |ui, v| v.set_blame(ui, entries));
		},
		None => {
			if editor.blame.take().is_some() {
				view.with_view(ui, |ui, v| v.set_blame(ui, Vec::new()));
			}
		},
	}
}

/// Jumps from a blame entry in block `id`'s file view to `sha` in the graph.
fn open_commit(app: &mut Tern, id: u64, sha: &str) {
	diff::jump_to_commit(app, id, sha);
}

/// Forgets what block `id`'s column header and minimap show (they were
/// rebuilt).
pub fn remark(app: &mut Tern, id: u64) {
	if let Some((_, editor)) = split(app, id) {
		editor.marks = None;
	}
}

/// Hides block `id`'s view (the surface shows no whole file) and drops its
/// document; unsaved edits are put aside ([`Kept`]).
pub fn hide(app: &mut Tern, id: u64) {
	let waiting_for_file = super::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.is_some_and(|o| {
			o.mode == OpenMode::File
				&& o.file.is_none()
				&& o.error.is_none()
				&& editors(app, id)
					.is_some_and(|e| e.want_edit.as_deref() == Some(o.request.path.as_str()))
		});
	keep_edits(app, id);
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	if let Some(view) = editor.view {
		ui.add_class(view.root(), "kd-off");
	}
	if !waiting_for_file {
		editor.want_edit = None;
	}
	unload(app, id);
}

/// Empties block `id`'s view: no document, no edits.
fn unload(app: &mut Tern, id: u64) {
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	if let Some(view) = editor.view.filter(|_| editor.shows) {
		view.with_view(ui, |ui, v| v.reset(ui));
	}
	editor.shows = false;
	*editor.source.borrow_mut() = None;
	editor.file = None;
	editor.blame = None;
	editor.marks = None;
	editor.edit = None;
	let was_dirty = std::mem::take(&mut editor.was_dirty);
	if was_dirty && let Some(open) = super::repo_mut(app, id).and_then(|r| r.open.as_mut()) {
		open.held = false;
	}
}

/// Switches block `id`'s view to the read-only document (a fresh view: its
/// caches follow one document), put at `keep`.
fn switch(app: &mut Tern, id: u64, keep: Option<Position>) {
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	let Some(view) = editor.view else {
		return;
	};
	let was = editor.shows;
	editor.shows = true;
	editor.blame = None;
	editor.marks = None;
	view.with(ui, |ui, v, doc| {
		if was {
			v.reset(ui);
		}
		v.show(ui, doc.as_deref());
	});
	restore(app, id, keep);
}

/// Block `id`'s shown view's position.
fn position(app: &mut Tern, id: u64) -> Option<Position> {
	let (ui, editor) = split(app, id)?;
	let view = editor.view.filter(|_| editor.shows)?;
	view.with(ui, |ui, v, doc| v.position(ui, doc?)).flatten()
}

/// Puts block `id`'s shown view back at `position`.
fn restore(app: &mut Tern, id: u64, position: Option<Position>) {
	let Some(position) = position else {
		return;
	};
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	let Some(view) = editor.view.filter(|_| editor.shows) else {
		return;
	};
	view.with(ui, |ui, v, doc| v.restore(ui, doc.as_deref(), position));
}

/// Why a revision's text is read-only (the lock's title).
fn read_only_reason(rev: &Rev) -> String {
	match rev {
		Rev::Worktree => tr!("git.editor.read_only_here_edit_e_to").into_owned(),
		Rev::Index => tr!("git.editor.the_staged_version_is_read_only").into_owned(),
		Rev::Commit(commit) => tr!("git.editor.read_only_the_file_at_value", value = short(commit)),
	}
}

/// The code view's git bases for `bases` (`stage`: the hover bar stages).
fn bases_of(bases: &FileBases, stage: bool) -> Bases {
	Bases { index: bases.index.clone(), head: bases.head.clone(), stage }
}

/// Whether `path` of block `id`'s repository is tracked and unconflicted
/// (its changes can be staged hunk by hunk).
fn tracked(app: &Tern, id: u64, path: &str) -> bool {
	super::repo(app, id).is_some_and(|r| {
		r.snap
			.working
			.files
			.iter()
			.find(|f| f.path == path)
			.is_none_or(|f| {
				f.unstaged != Some(Change::Untracked)
					&& f.conflict.is_none()
					&& f.unstaged != Some(Change::Conflicted)
			})
	})
}

/// Match the diff's size, row height and wrap, with the editor's caret and
/// input method.
fn prefs(app: &Tern) -> Prefs {
	let settings = &app.session.settings;
	let cursor = &settings.cursor;
	let blame = !crate::view::phone::on(app) && settings.git.diff_blame;
	Prefs {
		font: diff::font(app),
		line_height: LINE_HEIGHT,
		wrap: crate::view::diff::wraps(app),
		line_numbers: true,
		sticky_scroll: settings.files.sticky_scroll,
		font_ligatures: settings.files.font_ligatures,
		blame_inline: blame,
		blame_gutter: blame,
		cursor: cursor.style(cursor.editors),
		ime: settings.editor_ime,
		vim_mode: false,
		..Prefs::default()
	}
}

/// The window's waker for the views' background work.
fn waker(app: &Tern) -> stencil_thread::Wake {
	stencil_thread::Wake::Later(app.session.repos.waker().clone())
}

/// Pushes the shown file's status (read-only/editable, dirty, size) to block
/// `id`'s view.
fn status(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	let dirty = is_dirty(app, id);
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	let (Some(view), Some(file)) = (editor.view.filter(|_| editor.shows), editor.file.as_ref())
	else {
		return;
	};
	let status = Status {
		path: file.path.clone(),
		load: stencil_editor::Load::Ready,
		read_only: editor.edit.is_none().then(|| read_only_reason(&file.rev)),
		dirty,
		size: Some(file.size),
		..Status::default()
	};
	view.with_view(ui, |ui, v| v.status(ui, &status, now));
}

// ------------------------------------------------------------------- ticks

/// Advances block `id`'s shown view (carets, highlighting, git diffs);
/// keeps the column header's counts and the minimap in step. True while
/// frames are needed.
pub fn tick(app: &mut Tern, id: u64, now: f64) -> bool {
	let _span = tracing::trace_span!("git_file_tick", id).entered();
	let window = app.session.window_focused;
	let more = {
		let Some((ui, editor)) = split(app, id) else {
			return false;
		};
		let Some(view) = editor.view.filter(|_| editor.shows) else {
			return false;
		};
		view.tick(ui, now, window)
	};
	if is_editing(app, id) {
		sync_dirty(app, id);
		ask_outside(app, id);
	}
	// A rendered Markdown file shows its source while find is open.
	let finding = find_bar(app, id).is_some();
	if let Some((_, editor)) = split(app, id)
		&& std::mem::replace(&mut editor.finding, finding) != finding
	{
		app.render();
	}
	marks(app, id);
	more
}

/// Recomputes block `id`'s column header counts and the caret's change
/// position; tells them only when something changed.
fn marks(app: &mut Tern, id: u64) {
	let Some(now) = ({
		let Some((ui, editor)) = split(app, id) else {
			return;
		};
		let Some(view) = editor.view.filter(|_| editor.shows) else {
			return;
		};
		view
			.with(ui, |ui, v, doc| {
				let doc = doc?;
				let code = v.code()?;
				code.with_view(ui, |_, code| {
					let lines = doc.text.len_lines();
					let label =
						lines - usize::from(lines > 1 && doc.text.line_range(lines - 1).is_empty());
					let hunks = code.hunks();
					let line = doc.text.byte_to_line(code.selections().primary().head);
					let at = code_git::find(hunks, line).map_or_else(
						|| hunks.iter().take_while(|h| h.new.start <= line).count(),
						|i| i + 1,
					);
					Marks { lines, label, changes: hunks.len(), at, line }
				})
			})
			.flatten()
	}) else {
		return;
	};
	let Some(editor) = editors(app, id) else {
		return;
	};
	if editor.marks.as_ref() == Some(&now) {
		return;
	}
	let counts_changed = editor
		.marks
		.as_ref()
		.is_none_or(|m| m.lines != now.lines || m.changes != now.changes);
	let before = change_position(app, id);
	if let Some((_, editor)) = split(app, id) {
		editor.marks = Some(now);
	}
	if counts_changed {
		diff::file_counts(app, id);
	}
	if change_position(app, id) != before {
		diff::sync_head(app, id);
	}
}

/// Block `id`'s shown file's line count and change count (the column
/// header).
pub fn counts(app: &Tern, id: u64) -> Option<(usize, usize)> {
	editors(app, id)?
		.marks
		.as_ref()
		.map(|m| (m.label, m.changes))
}

/// Where the caret is among block `id`'s shown file's changes: `(changes
/// at or above it, changes)` (the header's `3/7`); `None` without a shown
/// file.
pub fn change_position(app: &Tern, id: u64) -> Option<(usize, usize)> {
	let m = editors(app, id)?.marks.as_ref()?;
	Some((m.at, m.changes))
}

/// Whether block `id`'s view shows a text (File mode, text content).
pub fn shown(app: &Tern, id: u64) -> bool {
	editors(app, id).is_some_and(|e| e.shows)
}

/// Moves block `id`'s caret to the next (`delta > 0`) or previous change
/// and centers it; false at either end (the caller rolls into the adjacent
/// file).
pub fn step_change(app: &mut Tern, id: u64, delta: isize) -> bool {
	let moved = {
		let Some((ui, editor)) = split(app, id) else {
			return false;
		};
		let Some(view) = editor.view.filter(|_| editor.shows) else {
			return false;
		};
		view
			.with(ui, |ui, v, doc| {
				let Some(doc) = doc else {
					return false;
				};
				let Some(code) = v.code() else {
					return false;
				};
				code
					.with_view(ui, |ui, code| {
						let hunks = code.hunks();
						let line = doc.text.byte_to_line(code.selections().primary().head);
						let cur = code_git::find(hunks, line);
						let target = if delta > 0 {
							match cur {
								Some(i) => Some(i + 1),
								None => hunks.iter().position(|h| h.new.start > line),
							}
						} else {
							match cur {
								Some(i) => i.checked_sub(1),
								None => hunks.iter().rposition(|h| h.new.start <= line),
							}
						};
						target.is_some_and(|k| code.goto_change(ui, doc, k))
					})
					.unwrap_or(false)
			})
			.unwrap_or(false)
	};
	if moved {
		remark(app, id);
		marks(app, id);
	}
	moved
}

/// Opens block `id`'s code view's find bar (⌘F over the whole file).
pub fn open_find(app: &mut Tern, id: u64) -> bool {
	let Some((ui, editor)) = split(app, id) else {
		return false;
	};
	let Some(view) = editor.view.filter(|_| editor.shows) else {
		return false;
	};
	view
		.with(ui, |ui, v, doc| {
			let Some(doc) = doc else {
				return false;
			};
			let Some(code) = v.code() else {
				return false;
			};
			code
				.with_view(ui, |ui, code| {
					code.open_find(ui, doc, stencil_code::find::Mode::Find, false);
					true
				})
				.unwrap_or(false)
		})
		.unwrap_or(false)
}

/// Block `id`'s code view's find bar while it is open.
pub fn find_bar(app: &Tern, id: u64) -> Option<stencil_ui::NodeId> {
	let editor = &super::view(app, id)?.editor;
	let view = editor.view.filter(|_| editor.shows)?;
	view.view(&app.ui)?.find_bar(&app.ui)
}

/// Searches block `id`'s shown file for `query` (scenarios).
pub fn search(app: &mut Tern, id: u64, query: &str) -> bool {
	let Some((ui, editor)) = split(app, id) else {
		return false;
	};
	let Some(view) = editor.view.filter(|_| editor.shows) else {
		return false;
	};
	view
		.with(ui, |ui, v, doc| {
			let Some(doc) = doc else {
				return false;
			};
			let Some(code) = v.code() else {
				return false;
			};
			code
				.with_view(ui, |ui, code| {
					code.search(ui, doc, query, false, false);
					true
				})
				.unwrap_or(false)
		})
		.unwrap_or(false)
}

/// Gives block `id`'s shown view keyboard focus.
pub fn focus(app: &mut Tern, id: u64) {
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	if let Some(view) = editor.view.filter(|_| editor.shows) {
		view.with_view(ui, |ui, v| v.focus(ui));
	}
}

// -------------------------------------------------------------------- edit

/// Whether `path` of `origin`'s repository can be edited: a worktree file
/// inside the sparse-checkout cone that is not deleted there and has text to
/// edit.
pub fn can_edit(app: &Tern, origin: &Origin, path: &str) -> bool {
	app.session.repos.get(&origin.root).is_some_and(|r| {
		r.snap.working.files.iter().find(|f| f.path == path).is_none_or(|f| f.unstaged != Some(Change::Deleted))
			// Files outside the sparse-checkout cone are read-only.
			&& !r
				.prefs
				.as_ref()
				.and_then(|p| p.sparse.as_deref())
				.is_some_and(|list| is_outside_sparse_cone(list, path))
			// A binary or image change shown as a diff has nothing to edit as text.
			&& r.open
				.as_ref()
				.filter(|o| o.request.path == path)
				.and_then(|o| o.doc.as_deref())
				.is_none_or(|d| !d.binary && d.assets.is_none() && d.submodule.is_none())
			// Another host's disk is not here to ask: its working tree
			// said the file is there.
			&& (!crate::session::hosts::on_this_machine(r.host)
				|| r.root.join(path).symlink_metadata().is_ok_and(|m| m.is_file()))
	})
}

/// Whether block `id` is currently editing a worktree file inline.
pub fn is_editing(app: &Tern, id: u64) -> bool {
	editors(app, id).is_some_and(|e| e.shows && e.edit.is_some())
}

/// Whether block `id` is currently editing inline or waiting to enter inline
/// edit mode for its open file.
pub fn is_editing_or_pending(app: &Tern, id: u64) -> bool {
	let path = super::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.map(|o| o.request.path.as_str());
	editors(app, id).is_some_and(|e| {
		(e.shows && e.edit.is_some()) || (e.want_edit.is_some() && e.want_edit.as_deref() == path)
	})
}

/// Whether block `id` has a pending inline-edit request waiting for its file
/// to load.
pub fn has_pending_edit(app: &Tern, id: u64) -> bool {
	editors(app, id).is_some_and(|e| e.want_edit.is_some())
}

/// Whether block `id`'s inline-edited file has unsaved changes.
pub fn is_dirty(app: &Tern, id: u64) -> bool {
	editors(app, id).is_some_and(|e| {
		e.edit
			.as_ref()
			.is_some_and(|edit| e.doc().is_some_and(|d| d.version != edit.clean))
	})
}

/// Any git block on `root` across all tabs that currently holds unsaved inline
/// edits (preferring the focused block), with its repository-relative file
/// path.
pub fn dirty_block_for(app: &Tern, root: &stencil_git::repos::Place) -> Option<(u64, String)> {
	let focused = app.session.focus_id();
	let mut found = None;
	for id in super::mounted(app) {
		if super::root(app, id).as_ref() != Some(root) || !is_dirty(app, id) {
			continue;
		}
		let Some(path) = editors(app, id)
			.and_then(|e| e.file.as_ref())
			.map(|f| f.path.clone())
		else {
			continue;
		};
		if Some(id) == focused {
			return Some((id, path));
		}
		if found.is_none() {
			found = Some((id, path));
		}
	}
	found
}

/// The unsaved inline edits block `id` holds: the shown file's, else the
/// latest put aside (their repository and path in it). Save and Don't Save
/// act on these.
pub fn unsaved(app: &Tern, id: u64) -> Option<(Place, String)> {
	let e = editors(app, id)?;
	let edit = if is_dirty(app, id) {
		e.edit.as_ref()?
	} else {
		&e.kept.last()?.edit
	};
	Some((edit.root.clone(), edit.path.clone()))
}

/// Asks Save / Don't Save / Cancel before closing `target` loses unsaved
/// inline edits in any git block it covers, those put aside too. Returns
/// `true` while asking.
pub fn guard_close(app: &mut Tern, target: crate::view::guard::Target) -> bool {
	let Some((block, (root, path))) = crate::view::guard::blocks(app, target)
		.into_iter()
		.find_map(|id| Some((id, unsaved(app, id)?)))
	else {
		return false;
	};
	let origin = Origin { root, block: Some(block) };
	dialog::open(app, &origin, dialog::Form::UnsavedChanges {
		block,
		path,
		after: AfterUnsaved::CloseTarget(target),
	});
	true
}

/// The focused git block if it is currently in inline edit mode (and focus
/// is not in the Files pane, preferences, or a dialog).
pub fn focused_editing_block(app: &Tern) -> Option<u64> {
	let pane = app.session.focused()?;
	pane.git()?;
	if crate::view::files::has_focus(app)
		|| crate::view::prefs::has_focus(app)
		|| dialog::is_open(app)
	{
		return None;
	}
	is_editing(app, pane.id).then_some(pane.id)
}

/// Whether DOM keyboard focus is inside the inline editor node of the focused
/// git block (not on a git toolbar or diff header button).
pub fn editor_focused(app: &Tern) -> bool {
	let Some(id) = focused_editing_block(app) else {
		return false;
	};
	let Some(root) = editors(app, id).and_then(|e| e.view).map(FileHandle::root) else {
		return false;
	};
	app.ui.focused_within(root).is_some()
}

/// Starts inline editing for block `id`'s open worktree file directly inside
/// the diff surface's File mode, or opens it in a file block where that
/// cannot be: on the phone, on another host, and for a file whose changes
/// are all staged (the surface goes back to the staged version at the next
/// status).
pub fn start_inline(app: &mut Tern, id: u64) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let Some((req, mode)) = super::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.map(|o| (o.request.clone(), o.mode))
	else {
		return;
	};
	let path = req.path.clone();
	if !can_edit(app, &origin, &path) {
		return;
	}
	let writable = super::repo(app, id).is_some_and(|r| {
		cfg!(desktop)
			&& crate::session::hosts::on_this_machine(r.host)
			&& (req.scope == Scope::Unstaged
				|| r
					.snap
					.working
					.files
					.iter()
					.any(|f| f.path == path && f.unstaged.is_some()))
	});
	if crate::view::phone::on(app) || !writable {
		start(app, &origin, &path);
		return;
	}
	let loaded = editors(app, id)
		.filter(|e| e.shows)
		.and_then(|e| e.file.clone())
		.filter(|f| f.path == path && f.rev == Rev::Worktree && !f.lossy);
	if let Some(file) = loaded
		&& mode == OpenMode::File
		&& req.scope == Scope::Unstaged
	{
		enable_editing_now(app, id, &file);
		app.render();
		return;
	}
	if let Some((_, editor)) = split(app, id) {
		editor.want_edit = Some(path);
	}
	super::with_repo(app, id, |repo, _| {
		if req.scope == Scope::Unstaged {
			repo.set_mode(OpenMode::File);
		} else {
			let mut unstaged = req;
			unstaged.scope = Scope::Unstaged;
			repo.open_file(unstaged, OpenMode::File);
		}
	});
	app.render();
}

/// Makes block `id`'s shown worktree document, read from `file`, writable.
fn enable_editing_now(app: &mut Tern, id: u64, file: &FileDoc) {
	if !is_editing(app, id)
		&& let Some(root) = super::root(app, id)
		&& let Some((_, editor)) = split(app, id)
		&& let Some(doc) = editor.source.borrow_mut().as_mut()
	{
		doc.meta.read_only = None;
		editor.edit = Some(Edit::new(root, file, doc));
	}
	if let Some((_, editor)) = split(app, id) {
		editor.want_edit = None;
	}
	status(app, id);
	diff::sync_head(app, id);
	focus(app, id);
}

/// Saves block `id`'s unsaved inline edits on a worker ([`poll`] takes the
/// answer): in the encoding, byte order mark and line endings the file has,
/// keeping its mode. A file that is no longer the one the edits started from
/// is written over only with `over`, else the user is asked (`Reload from
/// Disk` / `Overwrite`).
pub fn save(app: &mut Tern, id: u64, over: bool) {
	if let Some((_, editor)) = split(app, id) {
		// Overwrite goes on with what the save it answers was for.
		let after = editor.then.take().filter(|_| over);
		write(app, id, over, after);
	}
}

/// Saves block `id`'s unsaved inline edits as [`save`] does, then goes on
/// with `after`, from `origin`, once they are on disk.
pub fn save_then(app: &mut Tern, id: u64, origin: &Origin, after: AfterUnsaved) {
	write(app, id, false, Some((origin.clone(), after)));
}

/// Whether a save the app's quit waits for is under way.
pub fn saving_for_quit(app: &Tern) -> bool {
	super::mounted(app).into_iter().any(|id| {
		editors(app, id)
			.and_then(|e| e.saving.as_ref())
			.and_then(|s| s.after.as_ref())
			.is_some_and(|(_, after)| matches!(after, AfterUnsaved::Quit))
	})
}

/// Starts writing block `id`'s unsaved edits: the shown file's, else, as the
/// answer to a dialog (`over`, or `after` waits), the latest put aside, or
/// the shown file as it is (it may be gone from the disk). With nothing to
/// save, goes on with `after` at once.
fn write(app: &mut Tern, id: u64, over: bool, after: Option<(Origin, AfterUnsaved)>) {
	let dirty = is_dirty(app, id);
	let wake = app.session.waker_for(Capability::Git);
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	if let Some(saving) = &mut editor.saving {
		saving.again = true;
		if after.is_some() {
			saving.after = after;
		}
		return;
	}
	let source = editor.source.borrow();
	let shown = editor.edit.as_ref().zip(source.as_ref());
	let target = if dirty {
		shown
	} else if over || after.is_some() {
		let kept = editor.kept.last().map(|k| (&k.edit, &k.doc));
		kept.or(shown.filter(|_| over))
	} else {
		None
	};
	let Some((edit, doc)) = target else {
		drop(source);
		if let Some((origin, after)) = after {
			dialog::run_after_unsaved(app, &origin, after);
		}
		return;
	};
	let (answer, done) = flume::bounded(1);
	let started = spawn_write(
		Write {
			path:   edit.root.root.join(&edit.path),
			base:   (!over).then(|| edit.base.clone()),
			text:   doc.text.clone(),
			stored: doc.meta.stored,
		},
		answer,
		wake,
	);
	let saving = Saving {
		root: edit.root.clone(),
		path: edit.path.clone(),
		text: doc.text.clone(),
		version: doc.version,
		again: false,
		after,
		done,
	};
	drop(source);
	match started {
		Ok(()) => editor.saving = Some(saving),
		Err(error) => not_saved(app, &saving.path, error.to_string()),
	}
}

/// What a worker writes to a file.
#[cfg_attr(not(native), expect(dead_code, reason = "only a native build has a disk to write"))]
struct Write {
	/// The file.
	path:   PathBuf,
	/// The text it must still hold (`None`: whatever it holds).
	base:   Option<Rope>,
	/// Its new text.
	text:   Rope,
	/// How both are stored.
	stored: encoding::Meta,
}

/// Runs `job` on a worker, which sends its `answer` and wakes the window.
#[cfg(native)]
fn spawn_write(
	job: Write,
	answer: flume::Sender<Result<(), Refused>>,
	wake: stencil_thread::Wake,
) -> io::Result<()> {
	stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
		if answer.send(job.run()).is_ok() {
			wake.wake();
		}
	})
}

/// A browser has no disk to write.
#[cfg(not(native))]
fn spawn_write(
	_: Write,
	_: flume::Sender<Result<(), Refused>>,
	_: stencil_thread::Wake,
) -> io::Result<()> {
	Err(io::ErrorKind::Unsupported.into())
}

#[cfg(native)]
impl Write {
	/// Writes the file, unless something else changed it.
	fn run(&self) -> Result<(), Refused> {
		use crate::files::disk;

		let failed = |error: io::Error| Refused::Failed(error.to_string());
		let hash = |text: &Rope| disk::hash_pieces(encoding::encode(text, &self.stored)).1;
		if let Some(base) = &self.base {
			match disk::hash(&self.path) {
				// Content equal to what this save writes overwrites nothing.
				Ok((_, now)) if now == hash(base) || now == hash(&self.text) => {},
				Ok(_) => return Err(Refused::Changed),
				Err(error) if error.kind() == io::ErrorKind::NotFound => {
					return Err(Refused::Changed);
				},
				Err(error) => return Err(failed(error)),
			}
		}
		let mut pieces = encoding::encode(&self.text, &self.stored);
		pieces.by_ref().for_each(drop);
		if pieces.unmappable() {
			return Err(Refused::Failed(tr!(
				"git.editor.encoding_lacks_characters",
				encoding = self.stored.encoding.name()
			)));
		}
		disk::save(&self.path, encoding::encode(&self.text, &self.stored))
			.map(drop)
			.map_err(failed)
	}
}

/// Takes the saves that landed since, in every mounted git block (a hidden
/// tab's too: its closing may wait for one).
pub fn poll(app: &mut Tern) {
	for id in super::mounted(app) {
		let Some(answer) = editors(app, id)
			.and_then(|e| e.saving.as_ref())
			.and_then(|s| match s.done.try_recv() {
				Ok(answer) => Some(answer),
				Err(flume::TryRecvError::Empty) => None,
				Err(flume::TryRecvError::Disconnected) => Some(Err(Refused::Failed(String::new()))),
			})
		else {
			continue;
		};
		if let Some(saving) = split(app, id).and_then(|(_, editor)| editor.saving.take()) {
			landed(app, id, saving, answer);
			app.render();
		}
	}
}

/// Block `id`'s `saving` got its `answer`: its edits are saved up to the
/// version written, or the user is asked or told why not.
fn landed(app: &mut Tern, id: u64, saving: Saving, answer: Result<(), Refused>) {
	let Saving { root, path, text, version, again, after, .. } = saving;
	match answer {
		Ok(()) => {
			let Some((_, editor)) = split(app, id) else {
				return;
			};
			editor
				.kept
				.retain(|k| !(k.edit.of(&root, &path) && k.doc.version == version));
			let edit = editor
				.edit
				.iter_mut()
				.chain(editor.kept.iter_mut().map(|k| &mut k.edit))
				.find(|e| e.of(&root, &path));
			if let Some(edit) = edit {
				edit.before = Some(std::mem::replace(&mut edit.base, text));
				edit.clean = version;
				edit.outside = None;
			}
			app.session.repos.with(&root, |repo, _| {
				repo.invalidate_file_cache(&path);
				repo.refresh();
			});
			sync_dirty(app, id);
			if again && is_dirty(app, id) {
				write(app, id, false, after);
			} else if let Some((origin, after)) = after {
				dialog::run_after_unsaved(app, &origin, after);
			}
		},
		Err(Refused::Changed) => {
			if let Some((_, editor)) = split(app, id) {
				editor.then = after;
			}
			let origin = Origin { root, block: Some(id) };
			dialog::open(app, &origin, dialog::Form::ExternalModified { block: id, path });
		},
		Err(Refused::Failed(why)) => not_saved(app, &path, why),
	}
}

/// Says that `path` could not be saved, and `why`.
fn not_saved(app: &mut Tern, path: &str, why: String) {
	tracing::warn!(path, why, "cannot save inline edit");
	app.session
		.repos
		.notes
		.push(Level::Error, tr!("git.editor.could_not_save_file"), why);
	app.render();
}

/// Asks once whether to take the text something else gave the file block
/// `id` has unsaved edits of, or to write them over it. Waits while another
/// dialog is open.
fn ask_outside(app: &mut Tern, id: u64) {
	let unasked = |e: &Edit| matches!(e.outside, Some((_, false)));
	if !editors(app, id).is_some_and(|e| e.edit.as_ref().is_some_and(unasked))
		|| dialog::is_open(app)
	{
		return;
	}
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	editor.then = None;
	let Some(edit) = editor.edit.as_mut() else {
		return;
	};
	if let Some((_, asked)) = &mut edit.outside {
		*asked = true;
	}
	let path = edit.path.clone();
	dialog::open(app, &origin, dialog::Form::ExternalModified { block: id, path });
	app.render();
}

/// Drops block `id`'s unsaved edits for what the disk holds.
pub fn reload_from_disk(app: &mut Tern, id: u64) {
	let dirty = is_dirty(app, id);
	if let Some((_, editor)) = split(app, id) {
		editor.then = None;
		if !dirty && editor.kept.pop().is_some() {
			return;
		}
	}
	let Some(req) = super::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.map(|o| o.request.clone())
	else {
		return;
	};
	let path = req.path.clone();
	unload(app, id);
	if let Some((_, editor)) = split(app, id) {
		editor.saving = None;
		editor.want_edit = Some(path.clone());
	}
	super::with_repo(app, id, |repo, _| {
		repo.invalidate_file_cache(&path);
		repo.open_file(req, OpenMode::File);
		repo.refresh();
	});
	app.render();
}

/// Drops the unsaved edits block `id` was asked about (`Don't Save`): the
/// shown file's, else the latest put aside.
pub fn discard_edits(app: &mut Tern, id: u64) {
	let dirty = is_dirty(app, id);
	let Some((_, editor)) = split(app, id) else {
		return;
	};
	if dirty {
		editor.want_edit = None;
		editor.saving = None;
		unload(app, id);
		diff::sync_head(app, id);
	} else {
		editor.kept.pop();
	}
}

/// Edit: opens worktree file `path` of `origin`'s repository in a file
/// block (beside, or the one already showing it), at the line the
/// block's whole file shows when it shows that file.
pub fn start(app: &mut Tern, origin: &Origin, path: &str) {
	if !can_edit(app, origin, path) {
		return;
	}
	let line = origin.block.and_then(|id| {
		let editor = editors(app, id)?;
		let marks = editor
			.marks
			.as_ref()
			.filter(|_| editor.shows && editor.file.as_ref().is_some_and(|f| f.path == path))?;
		u32::try_from(marks.line + 1).ok()
	});
	let path = stencil_files::proto::join(&origin.root.root, path.as_bytes());
	let file = FileRef { host: origin.root.host, path };
	let line = line.map(Into::into);
	crate::view::file::open(app, Open { file, line, col: None, how: Where::Default });
	app.render();
}

// --------------------------------------------------------------- scenarios

/// Whether block `id`'s shown file is fully presented: laid out, its
/// highlighting through and its git changes current (scenarios settle on
/// it).
pub fn settled(app: &Tern, id: u64) -> bool {
	let Some(e) = editors(app, id) else {
		return false;
	};
	let (Some(handle), Some(doc)) = (e.view, e.doc()) else {
		return false;
	};
	let Some(view) = handle.view(&app.ui) else {
		return false;
	};
	let lit = doc.highlighter().is_none_or(|h| {
		let (known, lines) = h.progress();
		known >= lines
	});
	lit && view.git_settled(&app.ui, &doc) && e.marks.is_some()
}

/// Whether block `id`'s file view has counted its find bar's matches, or
/// shows no find bar (scenarios settle on it after a find).
pub fn find_counted(app: &Tern, id: u64) -> bool {
	editors(app, id)
		.and_then(|e| e.view)
		.and_then(|h| h.view(&app.ui))
		.and_then(FileView::code)
		.and_then(|c| c.view(&app.ui))
		.is_none_or(stencil_code::CodeView::find_counted)
}

/// Block `id`'s file view's part of the `state` JSON.
pub fn state(app: &Tern, id: u64) -> Value {
	let Some(e) = editors(app, id) else {
		return Value::Null;
	};
	json!({
		"shows": if e.shows { "file" } else { "none" },
		"lines": e.marks.as_ref().map(|m| m.lines),
		"changes": e.marks.as_ref().map(|m| m.changes),
	})
}

// ------------------------------------------------------------------ actions

/// The context menu of block `id`'s whole file at viewport (`x`, `y`):
/// Cut and Paste when inline editing is enabled, Copy and Find selection over
/// a selection, and Select all.
fn menu(app: &mut Tern, id: u64, x: f32, y: f32, at: MenuContext) {
	let MenuContext::Text { selection, read_only, .. } = at else {
		return;
	};
	let Some(root) = editors(app, id).and_then(|e| e.view).map(FileHandle::root) else {
		return;
	};
	let editable = !read_only && is_editing(app, id);
	let run =
		move |what: ContextCommand| move |doc: &mut UiDocument| context_command(doc, root, what);
	let mut items = Vec::new();
	if selection {
		if editable {
			items.push(
				MenuItem::new(tr!("core.menus.cut"))
					.lead(Icon::Scissors)
					.sub(crate::view::menus::spelled("cmd+x"))
					.on_click(run(ContextCommand::Cut)),
			);
		}
		items.push(
			MenuItem::new(tr!("git.editor.copy"))
				.lead(Icon::Copy)
				.sub(crate::view::menus::spelled("cmd+c"))
				.on_click(run(ContextCommand::Copy)),
		);
	}
	if editable {
		items.push(
			MenuItem::new(tr!("core.menus.paste"))
				.lead(Icon::Clipboard)
				.sub(crate::view::menus::spelled("cmd+v"))
				.on_click(run(ContextCommand::Paste)),
		);
	}
	items.push(
		MenuItem::new(tr!("git.editor.select_all"))
			.lead(Icon::Selection)
			.sub(crate::view::menus::spelled("cmd+a"))
			.on_click(run(ContextCommand::SelectAll)),
	);
	if selection {
		items.push(MenuItem::separator());
		items.push(
			MenuItem::new(tr!("git.editor.find_selection"))
				.lead(Icon::Search)
				.sub(crate::view::menus::spelled("cmd+e"))
				.on_click(run(ContextCommand::FindSelection)),
		);
	}
	crate::view::menus::open_at(app, x, y, items);
}

/// The hover bar's Stage on block `id`'s worktree file: stages `hunk`.
fn stage(app: &mut Tern, id: u64, hunk: String) {
	let Some(path) = editors(app, id)
		.and_then(|e| e.file.as_ref().filter(|_| e.shows))
		.map(|f| f.path.clone())
	else {
		return;
	};
	if let Some(origin) = Origin::block(app, id) {
		super::run(app, &origin, Op::StageHunk { path, hunk });
		app.render();
	}
}

/// Typing into block `id`'s read-only file: flashes the lock and, once
/// per file, says how to edit it.
fn refused(app: &mut Tern, id: u64) {
	let Some((rev, path)) = editors(app, id)
		.and_then(|e| e.file.as_ref())
		.map(|f| (f.rev.clone(), f.path.clone()))
	else {
		return;
	};
	let Some((ui, editor)) = split(app, id) else {
		return;
	};
	if let Some(view) = editor.view {
		view.with_view(ui, |ui, v| v.flash_lock(ui));
	}
	if editor.told.as_deref() == Some(path.as_str()) {
		return;
	}
	editor.told = Some(path.clone());
	let worktree = rev == Rev::Worktree;
	let editable = Origin::block(app, id).is_some_and(|o| can_edit(app, &o, &path));
	let (text, sub) = if worktree && editable {
		(
			tr!("git.editor.read_only_view").into_owned(),
			tr!("git.editor.press_e_to_edit_the_file").into_owned(),
		)
	} else {
		(tr!("git.editor.this_version_is_read_only").into_owned(), read_only_reason(&rev))
	};
	app.session.repos.notes.push(Level::Info, text, sub);
	app.render();
}

#[cfg(all(test, desktop))]
mod tests {
	use std::{
		fs,
		path::Path,
		time::{Duration, Instant},
	};

	use stencil_git::{fixture, model::DiffRequest};
	use stencil_textbuf::change::ChangeSet;

	use super::*;
	use crate::{session::Session, settings::Settings};

	const PATH: &str = "src/graph.rs";

	/// Draws `app` until it is `ready`.
	fn until(app: &mut Tern, what: &str, ready: impl Fn(&Tern) -> bool) {
		let start = Instant::now();
		loop {
			app.poll();
			app.render();
			app.drain_deferred();
			app.ui.update(0.0);
			if ready(app) {
				return;
			}
			assert!(start.elapsed() < Duration::from_secs(10), "{what}");
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	/// Opens [`PATH`]'s whole worktree file in block `id`.
	fn show(app: &mut Tern, id: u64) {
		let request = DiffRequest {
			path:       PATH.into(),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		super::super::with_repo(app, id, |repo, _| repo.open_file(request, OpenMode::File));
		until(app, "the file did not show", |app| shown(app, id));
	}

	/// Types `text` at the start of the file block `id` edits.
	fn type_first(app: &mut Tern, id: u64, text: &str) {
		{
			let (_, editor) = split(app, id).unwrap();
			let mut source = editor.source.borrow_mut();
			let doc = source.as_mut().unwrap();
			let len = doc.text.len();
			doc.apply_remote(&ChangeSet::insert(len, 0, text));
		}
		tick(app, id, 0.0);
	}

	#[test]
	fn unsaved_edits_outlive_the_surface_and_overwrite_nothing_unasked() {
		let dir = tempfile::tempdir().unwrap();
		let root = fixture::repo(dir.path()).unwrap();
		let file = root.join(PATH);
		let before = fs::read_to_string(&file).unwrap();
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, root.clone(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1000.0, 620.0, 1.0);
		let id = app.session.new_git(Place::local(root), Where::Tab);
		until(&mut app, "the repository was not read", |app| {
			super::super::repo(app, id).is_some_and(|r| r.ready)
		});
		show(&mut app, id);
		start_inline(&mut app, id);
		until(&mut app, "the file is not writable", |app| is_editing(app, id));
		type_first(&mut app, id, "// mine\n");

		// Something closed the file without asking; it opens again.
		super::super::with_repo(&mut app, id, |repo, _| repo.close_file());
		until(&mut app, "the file did not close", |app| !shown(app, id));
		show(&mut app, id);
		assert!(is_dirty(&app, id));
		save(&mut app, id, false);
		until(&mut app, "the save did not land", |app| !is_dirty(app, id));
		let mine = format!("// mine\n{before}");
		assert_eq!(fs::read_to_string(&file).unwrap(), mine);

		// Someone else writes the file under newer edits.
		type_first(&mut app, id, "// more\n");
		fs::write(&file, "theirs\n").unwrap();
		save(&mut app, id, false);
		until(&mut app, "the save did not ask", dialog::is_open);
		assert_eq!(fs::read_to_string(&file).unwrap(), "theirs\n");
		assert!(is_dirty(&app, id));
	}

	#[test]
	fn a_save_keeps_how_the_file_is_stored_or_writes_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("a.txt");
		let job = |from: &encoding::Decoded, path: &Path, text: &str| Write {
			path:   path.to_owned(),
			base:   Some(from.rope.clone()),
			text:   Rope::from(text),
			stored: from.meta,
		};
		// A byte order mark, CRLF, no line break at the end.
		let bytes = b"\xEF\xBB\xBFone\r\ntwo";
		fs::write(&path, bytes).unwrap();
		#[cfg(unix)]
		fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
		let read = encoding::decode(bytes);
		assert!(job(&read, &path, "one\r\n2").run().is_ok());
		assert_eq!(fs::read(&path).unwrap(), b"\xEF\xBB\xBFone\r\n2");
		#[cfg(unix)]
		assert_eq!(
			std::os::unix::fs::MetadataExt::mode(&fs::metadata(&path).unwrap()) & 0o777,
			0o755
		);

		// The file moved on from what was read.
		assert!(matches!(job(&read, &path, "mine").run(), Err(Refused::Changed)));
		assert_eq!(fs::read(&path).unwrap(), b"\xEF\xBB\xBFone\r\n2");

		// The arrow does not exist in the file's encoding.
		let bytes = b"caf\xE9";
		fs::write(&path, bytes).unwrap();
		let read = encoding::decode_as(bytes, encoding::WINDOWS_1252);
		assert!(matches!(job(&read, &path, "caf\u{e9} \u{2192}").run(), Err(Refused::Failed(_))));
		assert_eq!(fs::read(&path).unwrap(), bytes);
	}
}

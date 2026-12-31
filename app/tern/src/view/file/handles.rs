//! Other blocks' documents ([`DocHandle`]): opened, read, changed, saved and
//! closed through the file blocks' documents.

use super::*;

/// Where the file blocks' last save of `doc` stands, as a handle's reads:
/// a disk bar fails it until the block resolves it.
#[cfg(desktop)]
pub(super) fn block_save_state(doc: &Doc) -> SaveState {
	if let Some(failure) = &doc.save_failed {
		SaveState::Failed(format!("{failure:?}"))
	} else if doc.bar != Bar::None {
		SaveState::Failed(String::from("document has a disk conflict; resolve it before saving"))
	} else if doc.saving.is_some() {
		SaveState::Saving
	} else {
		SaveState::Idle
	}
}

/// Whether `changes` may go into `text` as made against `version`.
pub(super) fn check_change(
	text: &Document,
	version: u64,
	changes: &ChangeSet,
) -> Result<(), String> {
	if text.version != version {
		return Err(String::from("document changed while the edit was prepared; retry the edit"));
	}
	if let Some(reason) = &text.meta.read_only {
		return Err(reason.clone());
	}
	changes.check(&text.text).map_err(|e| e.to_string())
}

/// Document `doc` as a block reads it.
pub(super) fn state_of(doc: &Doc, client: &client::Files) -> DocState {
	let text = doc.text.as_ref().map(|t| t.borrow());
	DocState {
		load:      doc.load.clone(),
		version:   text.as_ref().map_or_default(|t| t.version),
		text:      text.as_ref().map(|t| t.text.clone()),
		disk_seq:  doc.disk_seq,
		clean:     !client.dirty(doc.id),
		missing:   doc.text.is_some() && doc.disk.is_none(),
		read_only: doc.read_only.clone(),
		lossy:     text.as_ref().is_some_and(|t| t.meta.lossy),
		failed:    doc.error.clone(),
	}
}

/// Opens block `block`'s own document on `file` and returns its handle.
///
/// `create`: a missing file opens as a new, empty one. The same block and
/// file get the same handle again. The window's one document per file is
/// shared with the file blocks and other handles on it; it stays open
/// until [`close_document`] or the block goes.
pub fn open_document(app: &mut Tern, block: u64, file: &FileRef, create: bool) -> DocHandle {
	let files = &mut app.files;
	if let Some(b) = files
		.handles
		.iter()
		.find(|b| b.block == block && b.file == *file && !b.closing)
	{
		return b.handle;
	}
	files.last_handle += 1;
	let handle = DocHandle(files.last_handle);
	tracing::debug!(
		handle = handle.0, block, path = %file.path.display(), "block document opened"
	);
	files.push_handle(Bound {
		handle,
		block,
		file: file.clone(),
		create,
		doc: None,
		save: SaveState::Idle,
		text: None,
		saving: None,
		closing: false,
	});
	files.bind_handles();
	handle
}

/// Handle `h`'s document as it stands (`None`: the handle was closed or
/// went with its block); [`Load::Opening`] until its host's hub is linked.
pub fn document(app: &Tern, h: DocHandle) -> Option<DocState> {
	app.files.bound(h)?;
	let Some(doc) = app.files.doc_of_handle(h) else {
		return Some(DocState {
			load:      Load::Opening,
			text:      None,
			version:   0,
			disk_seq:  0,
			clean:     true,
			missing:   false,
			read_only: None,
			lossy:     false,
			failed:    None,
		});
	};
	Some(state_of(doc, &app.files.client))
}

/// Puts `changes`, made against version `version` of handle `h`'s text,
/// into its document as a change from elsewhere.
///
/// The editors showing it record no undo entry for it, and nothing
/// auto-saves it. The caller renders.
///
/// # Errors
///
/// The document has not loaded or is not text, its text moved past
/// `version`, it refuses changes, or `changes` do not fit its text.
pub fn change_document(
	app: &mut Tern,
	h: DocHandle,
	version: u64,
	changes: &ChangeSet,
) -> Result<(), String> {
	let doc = app
		.files
		.doc_of_handle(h)
		.filter(|d| d.load == Load::Ready)
		.ok_or("document is not loaded")?;
	let id = doc.id;
	let text = doc.text.clone().ok_or("document is not text")?;
	{
		let mut text = text.borrow_mut();
		check_change(&text, version, changes)?;
		text.apply_remote(changes);
	}
	remote_edit(app, id, changes);
	Ok(())
}

/// Makes handle `h`'s text `text`, as one [`change_document`] of the lines
/// that differ; given before the document loaded, once it has.
pub fn replace_document(app: &mut Tern, h: DocHandle, text: &str) {
	if let Some(b) = app.files.bound_mut(h) {
		b.text = Some(text.to_owned());
	}
	flush_handles(app);
}

/// Saves handle `h`'s document, after any text [`replace_document`] gave.
///
/// To `to` for Save As (the handle, and the blocks showing the file, move
/// there), over the disk content hash `over` a [`SaveState::Changed`]
/// reported, and creating missing folders when `create_dirs`. Only
/// [`document_save_state`] tells how it went: no file block asks or shows
/// a bar about it.
pub fn save_document(
	app: &mut Tern,
	h: DocHandle,
	to: Option<PathBuf>,
	over: Option<u64>,
	create_dirs: bool,
) {
	if let Some(b) = app.files.bound_mut(h) {
		b.saving = Some((to, over, create_dirs));
		b.save = SaveState::Saving;
	}
	flush_handles(app);
}

/// Where handle `h`'s last save stands ([`SaveState::Idle`] for a handle
/// that never saved, or is gone).
pub fn document_save_state(app: &Tern, h: DocHandle) -> SaveState {
	app.files
		.handle(h)
		.map_or(SaveState::Idle, |b| b.save.clone())
}

/// Drops the unsaved changes of handle `h`'s document (every window's):
/// its text becomes the disk's, as a change from the disk
/// ([`DocState::disk_seq`]).
pub fn revert_document(app: &mut Tern, h: DocHandle) {
	if let Some(b) = app.files.bound_mut(h) {
		b.text = None;
	}
	if let Some(doc) = app.files.doc_of_handle(h).map(|d| d.id) {
		app.files.client.revert(doc);
	}
}

/// [`revert_document`], reading the file in `encoding` (an `encoding_rs`
/// label) rather than the one the document had.
pub fn reopen_document(app: &mut Tern, h: DocHandle, encoding: &str) {
	if let Some(b) = app.files.bound_mut(h) {
		b.text = None;
	}
	if let Some(doc) = app.files.doc_of_handle(h).map(|d| d.id) {
		app.files.client.reopen(doc, encoding);
	}
}

/// The text of `doc` when it has unsaved changes: while its hub sends it again
/// ([`FileEvent::Reopened`]), as it was before.
pub(super) fn unsaved_in(doc: &Doc, client: &client::Files) -> Option<Rope> {
	if let Some(mine) = &doc.mine {
		return mine.dirty.then(|| mine.text.snapshot());
	}
	let text = doc
		.text
		.as_ref()
		.filter(|_| doc.load == Load::Ready && client.dirty(doc.id))?;
	Some(text.borrow().text.snapshot())
}

/// Handle `h`'s text when it has unsaved changes.
pub fn unsaved_text(app: &Tern, h: DocHandle) -> Option<Rope> {
	unsaved_in(app.files.doc_of_handle(h)?, &app.files.client)
}

/// The user, who was shown handle `h`'s unsaved changes ([`unsaved_text`]),
/// does not save them ([`client::Files::discard`]).
pub fn discard_document(app: &mut Tern, h: DocHandle) {
	if let Some(doc) = app.files.doc_of_handle(h).map(|d| d.id) {
		app.files.client.discard(doc);
	}
}

/// Closes handle `h` once the text and save it gave before the document
/// loaded are sent; the document closes when no file block shows it and
/// no other handle binds it.
pub fn close_document(app: &mut Tern, h: DocHandle) {
	let Some(b) = app.files.handle_mut(h) else {
		return;
	};
	if b.text.is_some() || b.saving.is_some() {
		b.closing = true;
	} else {
		app.files.remove_handle(h);
	}
	app.files.close_unused();
}

/// Hands a change already in document `doc`'s text to its hub and marks
/// the blocks showing it.
pub(super) fn remote_edit(app: &mut Tern, doc: u64, changes: &ChangeSet) {
	app.files.client.edit(doc, changes);
	let dirty = events::observe_text(&mut app.files, doc);
	mark_dirty(app, doc, dirty);
}

/// Sends the text and saves handles gave before their document loaded
/// once it has, fails them on a document that cannot take them, and lets
/// closed handles with nothing left to send go; whether any document
/// changed.
pub(super) fn flush_handles(app: &mut Tern) -> bool {
	let mut changed = false;
	for at in 0..app.files.handles.len() {
		let b = &app.files.handles[at];
		if b.text.is_none() && b.saving.is_none() {
			continue;
		}
		let Some(doc) = b.doc.and_then(|id| app.files.doc(id)) else {
			continue;
		};
		let id = doc.id;
		// Why it cannot take them, if it cannot.
		let refused = match &doc.load {
			Load::Opening | Load::Loading { .. } => continue,
			Load::Failed(_) => Some(doc.error.as_ref().map_or_else(
				|| {
					stencil_i18n::tr!("files_carly.file_handles.the_file_could_not_be_read").into_owned()
				},
				ToString::to_string,
			)),
			Load::Ready if doc.text.is_none() => {
				Some(stencil_i18n::tr!("files_carly.file_handles.the_file_is_not_text").into_owned())
			},
			Load::Ready => doc.read_only.clone(),
		};
		let text = doc.text.clone();
		if let Some(why) = refused {
			let b = &mut app.files.handles[at];
			b.text = None;
			if b.saving.take().is_some() {
				b.save = SaveState::Failed(why);
			}
			changed = true;
			continue;
		}
		if let (Some(new), Some(text)) = (app.files.handles[at].text.take(), text) {
			let changes = {
				let mut text = text.borrow_mut();
				let changes = crate::files::diff::line_changes(&text.text, &Rope::from(new.as_str()));
				if !changes.is_empty() {
					text.apply_remote(&changes);
				}
				changes
			};
			if !changes.is_empty() {
				remote_edit(app, id, &changes);
				changed = true;
			}
		}
		if let Some((to, over, create_dirs)) = app.files.handles[at].saving.take() {
			save_handle(app, at, id, to, over, create_dirs);
			changed = true;
		}
	}
	let before = app.files.handles.len();
	app.files
		.retain_handles(|b| !b.closing || b.text.is_some() || b.saving.is_some());
	if app.files.handles.len() != before {
		app.files.close_unused();
	}
	changed
}

/// Saves document `doc` for the handle at `at` in [`Files::handles`]
/// (moving it, the other handles on the document and the blocks showing
/// it to `to` for Save As).
pub(super) fn save_handle(
	app: &mut Tern,
	at: usize,
	doc: u64,
	to: Option<PathBuf>,
	over: Option<u64>,
	create_dirs: bool,
) {
	let handle = app.files.handles[at].handle;
	if let Some(d) = app.files.doc_mut(doc) {
		let created = d.disk.is_none();
		d.savers.push_back(Some((handle, created)));
	}
	if create_dirs {
		app.files.client.save_creating(doc, to.clone(), over);
	} else {
		app.files.client.save(doc, to.clone(), over);
	}
	let Some(path) = to else {
		return;
	};
	let from = app.files.handles[at].file.clone();
	let to = FileRef { host: from.host, path };
	follow(app, &from, &to);
	if let Some(d) = app.files.doc_mut(doc) {
		d.file = to.clone();
	}
	for b in &mut app.files.handles {
		if b.doc == Some(doc) {
			b.file = to.clone();
		}
	}
}

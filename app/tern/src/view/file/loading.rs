//! What a document shows as it loads and follows its file: local paging,
//! binaries reread from disk, reopened text, status.

use std::borrow::Cow;

use stencil_editor::file::encoding_name;

use super::*;

pub(super) fn browser_player_failure() -> Failure {
	Failure {
		kind:   FailureKind::Unsupported,
		detail: stencil_i18n::tr!(
			"files_carly.file_bind.files_on_the_host_don_t_open_in_the_browser"
		)
		.into_owned(),
	}
}

/// Opens the page source off the UI thread, without reading the whole file.
pub(super) fn open_pages(app: &mut Tern, id: u64, path: std::path::PathBuf) {
	if let Some(d) = app.files.doc_mut(id) {
		d.load = Load::Loading { done: 0, total: d.size };
	}
	worker_io(
		app,
		ReadOwner::Document(id),
		move || stencil_editor::DiskBytes::open(&path),
		move |app, result| {
			if let Some(d) = app.files.doc_mut(id) {
				match result {
					Ok(pages) => {
						d.pages = Some(Arc::new(pages));
						d.load = Load::Ready;
					},
					Err(err) => d.load = Load::Failed(failure(&wire::Error::Io(err.to_string()))),
				}
			}
		},
	);
}

/// Settles a file the hub cannot deliver as text. Asking the owning hub for
/// its prefix works for every host; guessing never starts a whole-file read.
pub(super) fn inspect_document(app: &mut Tern, id: u64, size: u64, large: bool, changed: bool) {
	let Some(d) = app.files.doc_mut(id) else {
		return;
	};
	d.size = size;
	d.head = None;
	d.load = Load::Loading { done: 0, total: size };
	let file = d.file.clone();
	let owner = ReadOwner::Document(id);
	cancel_reads(app, owner);
	inspect(app, owner, &file, move |app, read| {
		let Some(d) = app.files.doc_mut(id) else {
			return;
		};
		let (head, size) = match read {
			Ok(read) => read,
			Err(err) => {
				d.load = Load::Failed(failure(&err));
				return;
			},
		};
		let file = d.file.clone();
		if changed && !large && !crate::files::requires_bytes(&file.path, &head) {
			// A watched binary was replaced by editable text: let its hub own
			// the buffer and deliver normalized chunks and git versions.
			app.files.reopen(id);
			return;
		}
		let kind = stencil_editor::sniff(&file.path, &head);
		let from = ReadFrom::here(file.host, false, kind);
		d.size = size;
		d.bytes = None;
		d.pages = None;
		d.local = None;
		if from == ReadFrom::Memory {
			d.kind = kind;
			if size > WEB_VIDEO_MAX {
				d.load =
					Load::Failed(Failure { kind: FailureKind::TooLarge(size), detail: String::new() });
			} else {
				read_whole(app, id, &file, head, size);
			}
			return;
		}
		if matches!(kind, Kind::External | Kind::Audio | Kind::Video) {
			d.kind = kind;
			let head: Arc<[u8]> = head.into();
			d.head = Some(Arc::clone(&head));
			if from == ReadFrom::Copy {
				copy_external(app, id, &file, head, size);
			} else if from == ReadFrom::Nowhere && kind == Kind::Audio {
				d.load = Load::Failed(browser_player_failure());
			} else {
				d.load = Load::Ready;
			}
			return;
		}
		if large && from != ReadFrom::Disk {
			d.load = Load::Failed(failure(&wire::Error::TooLarge(size)));
			return;
		}
		d.kind = if large || (kind.is_text() && kind != Kind::Markup) {
			Kind::Hex
		} else {
			kind
		};
		if from == ReadFrom::Disk && matches!(d.kind, Kind::Hex | Kind::Unsupported) {
			// A fact card / hex view reads individual pages, not the file.
			d.head = Some(head.into());
			open_pages(app, id, file.path);
		} else {
			read_whole(app, id, &file, head, size);
		}
	});
}

fn read_whole(app: &mut Tern, id: u64, file: &FileRef, head: Vec<u8>, size: u64) {
	let ready = move |app: &mut Tern, read: Result<(Vec<u8>, u64), wire::Error>| {
		if let Some(d) = app.files.doc_mut(id) {
			match read {
				Ok((bytes, size)) => {
					d.bytes = Some(bytes.into());
					d.size = size;
					d.load = Load::Ready;
				},
				Err(err) => d.load = Load::Failed(failure(&err)),
			}
		}
	};
	if head.len() as u64 >= size {
		ready(app, Ok((head, size)));
	} else {
		read_through(app, ReadOwner::Document(id), file, head, size, ready);
	}
}

/// The hub's watch told what binary document `doc`'s file is now
/// ([`client::Files::watch`]): its first word is what the blocks show; a
/// change from there is read again once the file rests ([`SETTLE_MS`]),
/// in place, the way a clean text follows the disk.
pub(super) fn watched(app: &mut Tern, doc: u64, stat: Result<wire::Stat, wire::Error>) {
	let Some(d) = app.files.doc_mut(doc) else {
		return;
	};
	if d.seen.as_ref() == Some(&stat) {
		return;
	}
	let first = d.seen.is_none();
	d.seen = Some(stat.clone());
	if let Ok(s) = &stat {
		d.mtime = Some(s.mtime);
	}
	if !first {
		let owner = app.ui.body();
		app.ui.after_for(owner, SETTLE_MS, move |d| {
			let stat = stat.clone();
			crate::view::defer(d, move |app| reread(app, doc, &stat));
		});
	}
}

/// Binary document `doc`'s file rested at `stat` after a change: every
/// block showing it shows the file as it is now, keeping its mode and
/// place, with the "Updated from disk" chip; a file gone shows the deleted
/// bar until it is back. A later change has a timer of its own.
pub(super) fn reread(app: &mut Tern, doc: u64, stat: &Result<wire::Stat, wire::Error>) {
	let now = app.ui.now;
	let Some(d) = app
		.files
		.doc_mut(doc)
		.filter(|d| d.seen.as_ref() == Some(stat))
	else {
		return;
	};
	let stat = match stat {
		Ok(stat) => stat,
		Err(wire::Error::NotFound) => {
			d.bar = Bar::Deleted { dirty: false };
			app.render();
			return;
		},
		Err(error) => {
			tracing::debug!(id = doc, path = %d.file.path.display(), error = %error,
				"cannot follow binary file");
			return;
		},
	};
	tracing::debug!(id = doc, path = %d.file.path.display(), "binary file changed on disk");
	d.bar = Bar::None;
	d.size = stat.size;
	d.updated = Some(now);
	let large = stat.size > stencil_code::limits::TEXT;
	inspect_document(app, doc, stat.size, large, true);
	// A player/reader showing the same local path must reopen it.
	let Tern { ui, stage, files, .. } = app;
	for shown in files.blocks.iter().filter(|s| s.doc == doc) {
		if let Some(handle) = stage
			.registered::<stencil_editor::FileHandle>(shown.id)
			.copied()
		{
			handle.with_view(ui, |ui, view| {
				// The PDF reader needs its old page layout when the new bytes
				// arrive.
				if view.mode() != Mode::Pdf {
					view.reset(ui);
				}
			});
		}
	}
	app.render();
}

/// What the error card says for a hub error.
pub(in crate::view) fn failure(error: &wire::Error) -> Failure {
	let kind = match error {
		wire::Error::NotFound => FailureKind::NotFound,
		wire::Error::Denied => FailureKind::Denied,
		wire::Error::Directory => FailureKind::IsDirectory,
		wire::Error::TooLarge(size) => FailureKind::TooLarge(*size),
		wire::Error::NotFile
		| wire::Error::Binary(_)
		| wire::Error::MissingParent
		| wire::Error::Io(_) => FailureKind::Other,
	};
	Failure { kind, detail: error.to_string() }
}

/// Settles document `doc` once the text its hub reopened has loaded over
/// `mine` ([`FileEvent::Reopened`]). The same text changed nothing, and
/// text without unsaved changes follows the disk; unsaved text goes back on
/// top, under the conflict bar when the disk changed under it (the deleted
/// bar when the file went). A note's unsaved text goes through its hub
/// ([`client::Files::keep`]), which raises that bar.
pub(super) fn reopened(app: &mut Tern, doc: u64, mine: Mine, now: f64) {
	if app.files.client.keeps(doc) {
		return;
	}
	let Some(d) = app.files.doc_mut(doc) else {
		return;
	};
	let Some(text) = d.text.clone() else {
		return;
	};
	let gone = d.disk.is_none() && mine.disk.is_some();
	if gone {
		d.bar = Bar::Deleted { dirty: mine.dirty };
	}
	let changes = {
		let mut text = text.borrow_mut();
		if text.text == mine.text {
			return;
		}
		if !mine.dirty {
			if !gone {
				d.updated = Some(now);
			}
			return;
		}
		let changes = crate::files::diff::line_changes(&text.text, &mine.text);
		text.apply_remote(&changes);
		changes
	};
	let moved = d.disk.map(|disk| disk.hash) != mine.disk.map(|disk| disk.hash);
	if !gone && (mine.conflict || moved) {
		d.bar = Bar::Conflict;
	}
	remote_edit(app, doc, &changes);
}

/// Document `doc` holds what it should after it loaded (again): what was
/// asked while it did goes on, except saves over a file that is not the one
/// the text was changed from any more, which ask first.
pub(super) fn settle(app: &mut Tern, doc: u64, now: f64) {
	let Some(d) = app.files.doc(doc) else {
		return;
	};
	let failure = match (d.bar, d.disk) {
		(Bar::None, _) => None,
		(Bar::Conflict, Some(disk)) => Some(wire::SaveFailure::Changed(disk)),
		_ => Some(wire::SaveFailure::Error(wire::Error::NotFound)),
	};
	for _ in 0..app.files.client.settled(doc, failure.is_none()) {
		if let Some(failure) = failure.clone() {
			events::apply(app, FileEvent::SaveFailed { doc, to: None, failure }, now);
		}
	}
}

/// Marks every block showing document `doc` dirty or clean.
pub(super) fn mark_dirty(app: &mut Tern, doc: u64, dirty: bool) {
	let blocks: Vec<u64> = app
		.files
		.blocks
		.iter()
		.filter(|s| s.doc == doc)
		.map(|s| s.id)
		.collect();
	for id in blocks {
		app.session.set_file_dirty(id, dirty);
	}
}

/// What block `block`'s view shows about document `doc`, its location's
/// folders named `crumbs` ([`crate::view::crumbs::Crumbs::trail`]).
pub(super) fn status(
	doc: &Doc,
	block: &crate::session::FileBlock,
	crumbs: Vec<String>,
	now: f64,
) -> Status {
	let tier = doc.text.as_ref().map(|t| t.borrow().meta.tier());
	let large = tier.and_then(|t| t.reason()).map(Cow::into_owned);
	let read_only = doc.read_only.clone().or_else(|| {
		if tier.is_some_and(|t| !t.editable()) {
			large.clone()
		} else {
			None
		}
	});
	let fallback = doc.text.as_ref().and_then(|t| {
		let t = t.borrow();
		t.meta
			.lossy
			.then(|| encoding_name(t.meta.stored.encoding).into_owned())
	});
	let note = block.is_note();
	Status {
		path: if note {
			block.name().to_owned()
		} else {
			block.file.path.to_string_lossy().into_owned()
		},
		crumbs,
		note,
		load: doc.load.clone(),
		bar: doc.bar,
		new_file: doc.new_file,
		read_only,
		restored: doc.restored,
		updated: doc.updated.is_some_and(|at| now - at < UPDATED_MS),
		fallback,
		large,
		back: !block.back.is_empty(),
		forward: !block.forward.is_empty(),
		size: Some(doc.size),
		modified: doc.mtime.map(modified),
		preview: block.preview,
		dirty: block.dirty,
		saving: doc.saving.is_some_and(|at| now - at >= SAVING_MS),
		save_failed: doc.save_failed.clone(),
		auto_save: false,
		encoding: doc
			.text
			.as_ref()
			.filter(|_| !note)
			.map(|t| t.borrow().meta.stored.encoding.name().to_owned()),
		eol: doc
			.text
			.as_ref()
			.filter(|_| !note)
			.map(|t| t.borrow().meta.stored.eol.localized_label().into_owned()),
	}
}

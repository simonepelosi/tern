//! The file service's events drained into the documents.

use std::borrow::Cow;

use smallvec::SmallVec;
use stencil_files::proto::path_string;

use super::*;

/// Drains the file service's events into the documents and hands landed
/// web images to their views; re-renders what changed.
pub fn poll(app: &mut Tern) {
	let _span = tracing::trace_span!("file_poll").entered();
	web::land(app);
	wiki::poll(app);
	let now = app.ui.now;
	for ticket in app.files.lsp_queries.borrow_mut().canceled.drain(..) {
		app.files.client.lsp_cancel(ticket);
	}
	let events: Vec<FileEvent> = app.files.client.poll().collect();
	let mut render = poll_io(app);
	render |= editorconfig::land(&mut app.files);
	render |= open_drafts(app);
	if events.is_empty() && !render {
		return;
	}
	render |= apply_batch(app, events, now);
	render |= open_drafts(app);
	// Loads that ended let the handles' waiting text and saves go.
	render |= flush_handles(app);
	// Saves that ended let a tab or session waiting on them close.
	render |= poll_close(app);
	if render {
		app.render();
	}
}

/// Holds every load after its document's first chunk (`file hold`), or
/// lets what was held land (`file release`): a load shot mid-way shows the
/// same progress in every run, however fast the disk reads.
pub fn hold_loads(app: &mut Tern, hold: bool) {
	app.files.hold = hold;
	if hold {
		return;
	}
	let now = app.ui.now;
	let events = std::mem::take(&mut app.files.held);
	let mut render = apply_batch(app, events, now);
	render |= flush_handles(app);
	if render {
		app.render();
	}
}

/// Applies the batch before recording checkpoints: the client has already
/// advanced to the last hub revision in it.
fn apply_batch(app: &mut Tern, events: Vec<FileEvent>, now: f64) -> bool {
	let mut observed = SmallVec::<[u64; 4]>::new();
	let mut render = false;
	for event in events {
		if app.files.hold && held_back(&app.files, &event) {
			app.files.held.push(event);
			continue;
		}
		match &event {
			FileEvent::Loaded { doc }
			| FileEvent::Meta { doc, first: false, .. }
			| FileEvent::Edited { doc, .. }
			| FileEvent::Saved { doc, .. }
			| FileEvent::Changed { doc, .. }
			| FileEvent::SaveFailed { doc, .. } => observed.push(*doc),
			_ => {},
		}
		render |= apply(app, event, now);
	}
	observed.sort_unstable();
	observed.dedup();
	for doc in observed {
		let dirty = app.files.client.dirty(doc);
		let observed_dirty = observe_text(&mut app.files, doc);
		if dirty != observed_dirty {
			mark_dirty(app, doc, observed_dirty);
			render = true;
		}
		if !observed_dirty && let Some(d) = app.files.doc_mut(doc) {
			d.edited = false;
			d.auto_at = None;
		}
	}
	render
}

/// Shares the window's text with the client, not a second editable copy.
pub(super) fn observe_text(files: &mut Files, doc: u64) -> bool {
	let Files { client, docs, doc_index, .. } = files;
	let text = doc_index.get(&doc).and_then(|&i| {
		let d = &docs[i];
		(d.load == Load::Ready && d.bar == Bar::None && d.saving.is_none() && d.savers.is_empty())
			.then_some(d.text.as_ref())
			.flatten()
			.map(|text| text.borrow())
	});
	client.observe_text(doc, text.as_ref().map(|text| &text.text));
	client.dirty(doc)
}

/// Whether `event` waits while loads are held: what reaches a document
/// after its first chunk, and anything behind an event held already.
pub(super) fn held_back(files: &Files, event: &FileEvent) -> bool {
	let Some(doc) = held_doc(event) else {
		return false;
	};
	files.held.iter().any(|e| held_doc(e) == Some(doc))
		|| files
			.doc(doc)
			.is_some_and(|d| matches!(d.load, Load::Loading { done, .. } if done > 0))
}

/// The document a load's event is for (its metadata, a chunk, its end).
pub(super) const fn held_doc(event: &FileEvent) -> Option<u64> {
	match event {
		FileEvent::Meta { doc, .. } | FileEvent::Chunk { doc, .. } | FileEvent::Loaded { doc } => {
			Some(*doc)
		},
		_ => None,
	}
}

/// Applies one file service event; whether the blocks need a render.
pub(super) fn apply(app: &mut Tern, event: FileEvent, now: f64) -> bool {
	let waker = app.files.waker.clone();
	match event {
		FileEvent::Meta { doc, meta, size, first, .. } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			// The disk holds the text now: no conflict is left to resolve.
			let clean = meta.clean && !first;
			if clean && d.bar == Bar::Conflict {
				d.bar = Bar::None;
			}
			d.size = size;
			d.new_file = meta.disk.is_none() && first;
			d.disk = meta.disk;
			d.mtime = meta.disk.map(|disk| disk.mtime);
			let tier = stencil_code::limits::Tier::of(size);
			d.read_only = if tier.editable() {
				meta.read_only.then(|| {
					stencil_i18n::tr!(
						"files_carly.file_events.you_don_t_have_permission_to_change_this_file"
					)
					.into_owned()
				})
			} else {
				tier.reason().map(Cow::into_owned)
			};
			d.restored = meta.restored;
			let kind = if crate::files::accepts_text(d.kind) {
				d.kind
			} else {
				Kind::Code
			};
			d.kind = kind;
			if first || d.text.is_none() {
				let mut file_meta = FileMeta::new(meta.path.clone(), kind, size, meta.text, meta.lossy);
				file_meta.read_only.clone_from(&d.read_only);
				d.text = Some(Rc::new(RefCell::new(Document::new(Rope::new(), file_meta, &waker))));
				d.load = Load::Loading { done: 0, total: size };
			} else if let Some(text) = &d.text {
				let mut text = text.borrow_mut();
				text.meta.path.clone_from(&meta.path);
				text.meta.stored = meta.text;
				text.meta.lossy = meta.lossy;
				text.meta.read_only.clone_from(&d.read_only);
				text.meta.size = size;
			}
			if !first {
				let dirty = app.files.client.dirty(doc);
				mark_dirty(app, doc, dirty);
			}
			note_became_file(app, doc, &meta.path);
			true
		},
		FileEvent::Moved { doc, to } => doc_moved(app, doc, &to),
		FileEvent::Uncarried { error } => {
			app.session.out.toast(crate::session::Toast {
				level: stencil_kit::ToastLevel::Error,
				text:  stencil_i18n::tr!("files_carly.file_phone.couldn_t_save").into_owned(),
				sub:   error.to_string(),
				pane:  None,
			});
			true
		},
		FileEvent::Draft { host, text } => {
			app.files.drafts.push((host, text));
			false
		},
		FileEvent::Chunk { doc, offset, text, done, total } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			if let Some(buffer) = &d.text {
				let mut buffer = buffer.borrow_mut();
				if offset == 0 && !buffer.text.is_empty() {
					buffer.reset(text);
				} else {
					buffer.append(text);
				}
			}
			d.load = Load::Loading { done, total };
			true
		},
		FileEvent::Loaded { doc } => {
			let Files { docs, doc_index, seeds, client: files, .. } = &mut app.files;
			let Some(d) = doc_index.get(&doc).copied().and_then(|i| docs.get_mut(i)) else {
				return false;
			};
			d.load = Load::Ready;
			let mine = d.mine.take();
			tracing::debug!(id = doc, path = %d.file.path.display(), "file loaded");
			let seed = seeds
				.iter()
				.position(|(file, _)| *file == d.file)
				.map(|at| seeds.swap_remove(at).1);
			if let Some(text) = &d.text {
				let mut text = text.borrow_mut();
				// The seed is not the user's edit: undo never takes it out.
				if let Some(seed) = seed.filter(|_| text.text.is_empty()) {
					let changes = ChangeSet::insert(0, 0, seed);
					text.apply_remote(&changes);
					files.edit(doc, &changes);
				}
				let detected = stencil_textbuf::encoding::Indent::detect(&text.text);
				if let Some(indent) = detected {
					text.meta.indent = indent;
				}
				// A note has no name to sniff: it is Markdown whatever it holds.
				let kind = if d.file.is_note() {
					Kind::Markdown
				} else {
					let end = text
						.text
						.floor_char(text.text.len().min(stencil_editor::SNIFF_LEN));
					stencil_editor::sniff(&d.file.path, text.text.text(0..end).as_bytes())
				};
				if crate::files::accepts_text(kind) {
					d.kind = kind;
					text.meta.kind = kind;
					text.detect_interpreter();
				} else if !d.restored && !d.new_file && mine.is_none() && !files.dirty(doc) {
					// Older hubs may have decoded a byte-backed format as text.
					// Ask for its original bytes, not a re-encoding of the rope.
					drop(text);
					d.text = None;
					let size = d.size;
					inspect_document(app, doc, size, false, false);
					return true;
				}
			}
			if let Some(mine) = mine {
				reopened(app, doc, mine, now);
			}
			settle(app, doc, now);
			wiki::loaded(app, doc, now);
			true
		},
		FileEvent::Reopened { doc, meta, version, size, dirty } => {
			// The hub lost the buffer (a restart without its journal, a clean
			// one let go while the link was down): the fresh text follows as
			// chunks over this window's, kept until it has loaded.
			if let Some(d) = app.files.doc_mut(doc) {
				let mut kept = None;
				if d.mine.is_none()
					&& let Some(text) = &d.text
				{
					let text = text.borrow().text.snapshot();
					kept = Some(text.snapshot());
					d.mine = Some(Mine { text, dirty, disk: d.disk, conflict: d.bar == Bar::Conflict });
				}
				d.disk_seq += 1;
				d.save_as_lost();
				if let Some(text) = kept {
					app.files.client.keep(doc, text);
				}
			}
			apply(app, FileEvent::Meta { doc, meta, version, size, first: false }, now)
		},
		FileEvent::Bytes { ticket, offset, bytes, size, last } => {
			if let Some(at) = app.files.fetches.iter().position(|f| f.ticket == ticket) {
				let fetch = &mut app.files.fetches[at];
				fetch.size = size;
				// A profile parses each piece as it comes.
				if let Fetching::Profile(block) = fetch.what {
					if last {
						app.files.fetches.remove(at);
					}
					return crate::view::profiler::piece(app, block, ticket, &bytes, size, last);
				}
				// A download writes each piece as it comes.
				#[cfg(desktop)]
				if let Fetching::Download(job) = fetch.what {
					if last {
						app.files.fetches.remove(at);
					}
					return crate::view::transfer::piece(app, job, ticket, &bytes, size, last);
				}
				#[cfg(wasm)]
				if let Fetching::WebDownload(read) = &mut fetch.what {
					let result = read.piece(offset, &bytes, size, last);
					if last || result.is_err() {
						if !last {
							app.files.client.cancel_bytes(ticket);
						}
						if let Fetching::WebDownload(read) = app.files.fetches.swap_remove(at).what {
							read.finish(app, result);
						}
						return true;
					}
					if let Some((title, detail)) = read.progress(app.ui.now) {
						stencil_kit::toast_level(
							&mut app.ui,
							stencil_kit::ToastLevel::Info,
							&title,
							&detail,
						);
						return true;
					}
					return false;
				}
				// A page's file goes to the page as it comes.
				#[cfg(native)]
				if let Fetching::Page(ask) = &fetch.what {
					let reading = ask.piece(bytes, size, last);
					if last || !reading {
						app.files.fetches.remove(at);
					}
					if !last && !reading {
						app.files.client.cancel_bytes(ticket);
					}
					return false;
				}
				fetch.bytes.extend_from_slice(&bytes);
				if last {
					let fetch = app.files.fetches.remove(at);
					// A block reads its bytes when it next renders.
					let block = matches!(fetch.what, Fetching::Block(..) | Fetching::Read(..));
					fetched(app, fetch);
					return block;
				}
				return false;
			}
			let Some(d) = app
				.files
				.docs
				.iter_mut()
				.find(|d| d.fetch.as_ref().is_some_and(|f| f.0 == ticket))
			else {
				return false;
			};
			let Some((_, buffer)) = d.fetch.as_mut() else {
				return false;
			};
			if buffer.capacity() == 0 {
				buffer.reserve_exact(usize::try_from(size).unwrap_or(0));
			}
			let at = usize::try_from(offset).unwrap_or(usize::MAX);
			if buffer.len() == at {
				buffer.extend_from_slice(&bytes);
			}
			d.size = size;
			if last {
				let (_, buffer) = d.fetch.take().unwrap_or_default();
				let head = &buffer[..buffer.len().min(stencil_editor::SNIFF_LEN)];
				// The hub found it binary: content that sniffs as text
				// (NULs past the window) still shows as hex, except compressed
				// markup (e.g. gzipped man pages) which MarkupView reads from
				// bytes.
				let kind = stencil_editor::sniff(&d.file.path, head);
				d.kind = if kind.is_text() && kind != Kind::Markup {
					Kind::Hex
				} else {
					kind
				};
				d.bytes = Some(Arc::from(buffer));
				d.load = Load::Ready;
			} else {
				d.load = Load::Loading { done: offset + bytes.len() as u64, total: size };
			}
			true
		},
		FileEvent::Watched { doc, stat } => {
			watched(app, doc, stat);
			false
		},
		FileEvent::Found { ticket, root, mut files, done, capped } => {
			if !crate::view::search::found(app, ticket, &root, &mut files, done, capped) {
				crate::view::palette::found(app, ticket, &root, files, done, capped);
			}
			false
		},
		FileEvent::Replaced { ticket, files_changed, replacements, open_buffers_updated, errors } => {
			crate::view::search::replaced(
				app,
				ticket,
				files_changed,
				replacements,
				open_buffers_updated,
				&errors,
			);
			false
		},
		FileEvent::Formatted { ticket, text, formatter, error } => {
			format::formatted(app, ticket, text, formatter, error)
		},
		FileEvent::WorkspaceSymbols { ticket, root, symbols, done } => {
			crate::view::palette::workspace_symbols_found(app, ticket, &root, symbols, done);
			false
		},
		FileEvent::NoteImage { ticket, name } => note_image_saved(app, ticket, Some(&name)),
		FileEvent::Stat { ticket, path, stat } => {
			if let Some(at) = app.files.stats.iter().position(|(t, _)| *t == ticket) {
				let (_, reply) = app.files.stats.swap_remove(at);
				reply(app, stat.map(|stat| (path, stat)));
				return true;
			}
			crate::view::termlinks::answer(app, ticket, stat.ok().map(|s| s.kind))
		},
		FileEvent::Edited { doc, changes, origin, ack } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			if !ack && let Some(text) = &d.text {
				let mut text = text.borrow_mut();
				// The text here and the one the replica's changes track parted:
				// read it again rather than apply a change made against another.
				if changes.base_len() != text.text.len() {
					drop(text);
					app.files.client.resync(doc);
					return false;
				}
				if origin == Origin::Replace {
					let before = stencil_textbuf::Selections::caret(0);
					let after = before.mapped(&changes);
					let tx = Transaction {
						changes: changes.clone(),
						before,
						after,
						kind: stencil_textbuf::EditKind::Replace,
						at_ms: now,
					};
					text.apply(&tx);
				} else {
					text.apply_remote(&changes);
				}
			}
			if origin == Origin::Disk {
				d.updated = Some(now);
				d.disk_seq += 1;
			}
			let dirty = app.files.client.dirty(doc);
			mark_dirty(app, doc, dirty);
			if ack {
				lsp::sync_queries(app);
			}
			!ack
		},
		FileEvent::Saved { doc, disk, clean } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			// Whose save it is: a clean one wrote what every save asked so
			// far would have.
			let savers: Vec<Option<(DocHandle, bool)>> = if clean {
				d.savers.drain(..).collect()
			} else {
				d.savers.pop_front().into_iter().collect()
			};
			let handles: Vec<(DocHandle, bool)> = savers.into_iter().flatten().collect();
			if handles.is_empty() {
				d.disk_seq += 1;
			}
			// A note's own save, not the Save As the user asked for: that one's
			// answer is still to come, or its failure still to be seen.
			let pending = d.save_as.pending();
			if !pending {
				d.saving = None;
			}
			if !matches!(d.save_as, SaveAs::Failed(_)) {
				d.save_failed = None;
			}
			if clean {
				d.saved = Some(app.ui.now);
				d.saved_undo = d.text.as_ref().map_or(0, |t| t.borrow().history.undo_len());
			}
			tracing::debug!(id = doc, path = %d.file.path.display(), clean, "file saved");
			d.disk = Some(disk);
			d.mtime = Some(disk.mtime);
			d.new_file = false;
			d.bar = Bar::None;
			d.restored = false;
			d.auto = false;
			// Typed while it saved: that text is still this window's to write.
			d.edited &= !clean;
			let later = d.edited && d.auto_at.is_none();
			let leaving = if pending {
				Vec::new()
			} else {
				std::mem::take(&mut d.leaving)
			};
			mark_dirty(app, doc, !clean);
			for (id, leave) in leaving {
				match leave {
					Leave::Close => app.session.close_pane(id),
					Leave::Table => swap_to_table(app, id),
					Leave::Stage => disk::staged(app, id),
				}
			}
			if later && let AutoSave::AfterDelay(ms) = app.session.settings.files.auto_save {
				auto_save_later(app, doc, ms);
			}
			if clean {
				phone::saved(app);
			}
			for (handle, created) in handles {
				if let Some(b) = app.files.handle_mut(handle) {
					b.save = SaveState::Saved { created };
				}
			}
			app.files.blame.invalidate(doc);
			true
		},
		FileEvent::SaveFailed { doc, to, failure } => {
			let named = app.files.client.names_failed_saves(doc);
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			// A handle's save tells its handle only: no box, no bar.
			if let Some((handle, _)) = d.savers.pop_front().flatten() {
				let state = match failure {
					wire::SaveFailure::Changed(disk) => SaveState::Changed(disk),
					wire::SaveFailure::Error(error) => {
						tracing::warn!(
							id = doc, path = %d.file.path.display(), error = %error,
							"cannot save block document"
						);
						SaveState::Failed(error.to_string())
					},
				};
				if let Some(b) = app.files.handle_mut(handle) {
					b.save = state;
				}
				return true;
			}
			// The Save As under way, or another save of the note: that one's
			// answer is still to come then. An older hub does not say which.
			let failed = match &d.save_as {
				SaveAs::Pending(path) if !named || to == Some(path_string(path)) => Some(path.clone()),
				_ => None,
			};
			let pending = failed.is_none() && d.save_as.pending();
			if !pending {
				d.saving = None;
				d.leaving.clear();
				d.save_as = failed.map_or(SaveAs::Idle, SaveAs::Failed);
			}
			let auto = std::mem::take(&mut d.auto);
			let name = d.file.name().to_owned();
			match failure {
				// An auto-save never writes over a change it did not see, and
				// never asks: the conflict bar offers Compare / Keep mine.
				wire::SaveFailure::Changed(disk) if auto => {
					d.disk = Some(disk);
					d.mtime = Some(disk.mtime);
					d.bar = Bar::Conflict;
				},
				wire::SaveFailure::Changed(disk) => {
					let hash = disk.hash;
					let block = app.files.blocks.iter().find(|s| s.doc == doc).map(|s| s.id);
					if let Some(block) = block {
						let message = MessageBox {
							kind:     MessageKind::Warning,
							title:    Some(stencil_i18n::tr!("files_carly.file_events.save").into_owned()),
							message:  stencil_i18n::tr!(
								"files_carly.file_events.\
								 name_changed_on_disk_since_you_opened_it_overwrite",
								name = stencil_i18n::Arg::display(&name)
							),
							detail:   Some(
								stencil_i18n::tr!(
									"files_carly.file_events.compare_shows_the_disk_version_beside_yours"
								)
								.into_owned(),
							),
							buttons:  vec![
								stencil_i18n::tr!("files_carly.file_events.overwrite").into_owned(),
								stencil_i18n::tr!("files_carly.file_events.compare").into_owned(),
								stencil_i18n::tr!("files_carly.file_events.cancel").into_owned(),
							],
							default:  0,
							cancel:   Some(2),
							checkbox: None,
						};
						ask_message(app, message, Ask::Overwrite(block, hash));
					}
				},
				wire::SaveFailure::Error(error) => {
					tracing::warn!(
						id = doc, path = %d.file.path.display(), error = %error, "cannot save file"
					);
					// The block shows the failure inline with the fix
					// (Retry, Save As…, or Create folders).
					d.save_failed = Some(SaveFailed {
						message:        error.to_string(),
						missing_parent: matches!(error, wire::Error::MissingParent),
					});
				},
			}
			if !pending {
				cancel_close(app, doc);
			}
			true
		},
		FileEvent::Changed { doc, kind: wire::DiskChange::Binary, clean, .. } => {
			// The hub let go of the text: the blocks start over on the file
			// as a binary opens (an image decodes, the rest shows as hex).
			let Some((file, text)) = app
				.files
				.doc_mut(doc)
				.map(|d| (d.file.clone(), d.text.clone()))
			else {
				return false;
			};
			if !clean && let Some(text) = text {
				// A change was on its way: no buffer has it, a note keeps it.
				let text = text.borrow().text.snapshot();
				app.files.drafts.push((file.host, text));
			}
			tracing::debug!(id = doc, path = %file.path.display(), "file turned binary");
			app.session.reset_file(&file);
			app.files.reopen(doc);
			true
		},
		FileEvent::Changed { doc, disk, kind, clean } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			d.disk = disk;
			d.mtime = disk.map(|d| d.mtime);
			d.bar = match kind {
				wire::DiskChange::Deleted => Bar::Deleted { dirty: !clean },
				wire::DiskChange::Modified if !clean => Bar::Conflict,
				wire::DiskChange::Modified | wire::DiskChange::Reloaded | wire::DiskChange::Binary => {
					Bar::None
				},
			};
			if kind == wire::DiskChange::Reloaded {
				d.updated = Some(now);
			}
			true
		},
		FileEvent::Refused { doc, reason } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			d.read_only = Some(reason.clone());
			d.save_as_lost();
			// The client dropped the saves it held: the handles' end here.
			let savers: Vec<(DocHandle, bool)> = d.savers.drain(..).flatten().collect();
			if let Some(text) = &d.text {
				text.borrow_mut().meta.read_only = Some(reason.clone());
			}
			for (handle, _) in savers {
				if let Some(b) = app.files.handle_mut(handle) {
					b.save = SaveState::Failed(reason.clone());
				}
			}
			true
		},
		FileEvent::Git { doc, bases, staged } => {
			let Some(d) = app.files.doc_mut(doc) else {
				return false;
			};
			let bases = bases.map(|b| stencil_code::git::Bases {
				index: b.index.map(|s| Rope::from(s.as_str())),
				head:  b.head.map(|s| Rope::from(s.as_str())),
				stage: b.stage,
			});
			d.git.clone_from(&bases);
			d.git_known = true;
			if staged.is_some() {
				d.staging = d.staging.saturating_sub(1);
			}
			let name = d.file.name().to_owned();
			let Tern { ui, stage, files, .. } = app;
			let text = files.doc(doc).and_then(|d| d.text.clone());
			for shown in files.blocks.iter().filter(|s| s.doc == doc) {
				if let Some(handle) = stage
					.registered::<stencil_editor::FileHandle>(shown.id)
					.copied()
				{
					handle.with_view(ui, |ui, view| {
						view.set_git_bases(
							ui,
							text.as_ref().map(|t| t.borrow()).as_deref(),
							bases.clone(),
						);
					});
				}
			}
			match staged {
				Some(Ok(())) => stencil_kit::toast(
					&mut app.ui,
					&stencil_i18n::tr!("files_carly.file_events.staged_change"),
					&name,
				),
				Some(Err(why)) => {
					tracing::warn!(id = doc, error = %why, "cannot stage file change");
					stencil_kit::toast(
						&mut app.ui,
						&stencil_i18n::tr!("files_carly.file_events.couldn_t_stage_the_change"),
						&why,
					);
				},
				None => {},
			}
			true
		},
		FileEvent::Failed { ticket, error, kind } => {
			if crate::view::search::failed(app, ticket, &error) {
				return false;
			}
			if format::format_failed(app, ticket, &error) {
				return true;
			}
			if crate::view::palette::workspace_symbols_failed(app, ticket, &error) {
				return false;
			}
			if crate::view::palette::search_failed(app, ticket, &error) {
				return false;
			}
			if let Some(at) = app.files.stats.iter().position(|(t, _)| *t == ticket) {
				let (_, reply) = app.files.stats.swap_remove(at);
				reply(app, Err(error));
				return true;
			}
			if crate::view::termlinks::answer(app, ticket, None) {
				return true;
			}
			if note_image_saved(app, ticket, None) {
				tracing::warn!(id = ticket, error = %error, "pasted image not kept with its note");
				return true;
			}
			if let Some(at) = app.files.fetches.iter().position(|f| f.ticket == ticket) {
				// A page asking for a file that is not there (its icon) is
				// the page's business.
				#[cfg(native)]
				let page = matches!(app.files.fetches[at].what, Fetching::Page(_));
				#[cfg(not(native))]
				let page = false;
				if page || matches!(app.files.fetches[at].what, Fetching::Thumbnail(_)) {
					tracing::debug!(id = ticket, error = %error, "preview or page file unread");
				} else {
					tracing::warn!(id = ticket, error = %error, "cannot fetch file bytes");
				}
				let fetch = app.files.fetches.remove(at);
				match fetch.what {
					Fetching::Asset(block, path) => {
						answer_asset(app, block, &path, Err(error.to_string()));
					},
					Fetching::Read(_, reply) => reply(app, Err(error)),
					Fetching::Thumbnail(reply) => {
						reply(app, None);
						return false;
					},
					Fetching::Disk(_) | Fetching::Note(_) => {},
					Fetching::Image(file) => match kind {
						client::Failure::Interrupted => app.notebooks.images.want(file),
						client::Failure::Answered => {
							app.notebooks.images.arrived(file, Err(error.to_string()))
						},
					},
					Fetching::Block(block, key) => {
						app.files.arrived.push((block, key, Err(error.to_string())));
					},
					Fetching::Profile(block) => {
						crate::view::profiler::unread(app, block, ticket, &error);
					},
					#[cfg(desktop)]
					Fetching::Download(job) => crate::view::transfer::unread(app, job, ticket, &error),
					#[cfg(wasm)]
					Fetching::WebDownload(read) => read.finish(app, Err(error.to_string())),
					#[cfg(native)]
					Fetching::Page(ask) => {
						ask.fail(error);
						return false;
					},
				}
				return true;
			}
			let Some(at) = app.files.doc_index.get(&ticket).copied().or_else(|| {
				app.files
					.docs
					.iter()
					.position(|d| d.fetch.as_ref().is_some_and(|f| f.0 == ticket))
			}) else {
				return false;
			};
			let d = &mut app.files.docs[at];
			d.error = Some(error.clone());
			// A binary its blocks show (from disk, read whole, paged) follows
			// its file there as a text does ([`watched`]).
			let shown = matches!(error, wire::Error::Binary(_) | wire::Error::TooLarge(_));
			if shown && d.id == ticket {
				app.files.client.watch(d.id, &d.file);
			}
			match error {
				wire::Error::Binary(size) | wire::Error::TooLarge(size) if d.id == ticket => {
					let large = matches!(error, wire::Error::TooLarge(_));
					let id = d.id;
					inspect_document(app, id, size, large, false);
				},
				error => {
					d.fetch = None;
					tracing::warn!(
						id = d.id, path = %d.file.path.display(), error = %error, "cannot load file"
					);
					d.load = Load::Failed(failure(&error));
				},
			}
			true
		},
		FileEvent::LspQueryResponse { ticket, ok, payload_json } => {
			if let Some(result) = app.files.lsp_queries.borrow_mut().pending.get_mut(&ticket) {
				*result = Some((ok, payload_json));
			}
			true
		},
		FileEvent::LspResponse { ticket, ok, payload_json } => {
			lsp::on_response(app, ticket, ok, payload_json)
		},
		FileEvent::LspDiagnostics { doc, diagnostics } => lsp::on_diagnostics(app, doc, diagnostics),
		FileEvent::LspDisconnected { host } => {
			for doc in app.files.docs.iter_mut().filter(|d| d.file.host == host) {
				app.files.lsp.forget_doc(doc.id);
				doc.save_as_lost();
			}
			note_images_lost(app, host);
			true
		},
		FileEvent::LspStatus { doc, server, language, workspace, status, capabilities } => {
			lsp::on_status(app, doc, server, language, workspace, status, capabilities)
		},
	}
}

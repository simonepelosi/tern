//! What the file blocks hold and how far they got, for automation, plugins and
//! world commands.

use super::*;

/// The focused file block, when the focused pane is one.
pub fn focused(app: &Tern) -> Option<u64> {
	app.session
		.focus_id()
		.filter(|&id| app.session.pane(id).and_then(Pane::file).is_some())
}

/// The text file block `id`'s editor holds, unsaved changes included
/// (`None` before it loads, or for a file shown as media or hex): Copy as
/// Markdown, and what Carly reads of a file block.
pub fn text(app: &Tern, id: u64) -> Option<String> {
	app.files
		.doc_of_block(id)
		.and_then(|d| d.text.as_ref())
		.map(|t| t.borrow().text.to_string())
}

/// Reads the loaded file document without copying text outside the requested
/// line window.
#[cfg(native)]
pub(in crate::view) fn read_content(
	app: &Tern,
	id: u64,
	caps: &crate::view::read::Caps,
) -> serde_json::Value {
	use serde_json::json;
	let Some(doc) = app.files.doc_of_block(id) else {
		return json!({ "load": "opening" });
	};
	let mut value = json!({
		"load": match &doc.load {
			Load::Opening => json!("opening"),
			Load::Loading { done, total } => json!({ "done": done, "total": total }),
			Load::Ready => json!("ready"), Load::Failed(_) => json!("failed"),
		},
	});
	if doc.load != Load::Opening {
		value["size"] = json!(doc.size);
	}
	if let Load::Failed(failure) = &doc.load {
		value["error"] = json!(crate::view::read::prefix(&failure.detail, caps.chars));
	}
	let block = app.session.pane(id).and_then(Pane::file);
	let view = file_handle(app, id).and_then(|h| h.view(&app.ui));
	if let Some(bytes) = view.and_then(|v| v.hex_selection(&app.ui)) {
		value["hex"] = json!({ "selection": [bytes.start, bytes.end] });
	}
	if let Some(image) = view.and_then(|v| v.image_facts(&app.ui)) {
		value["image"] = json!({
			"width": image.width, "height": image.height, "format": image.format,
		});
	}
	if let Some(model) = view.and_then(|v| v.model_facts(&app.ui)) {
		value["model"] = json!({
			"format": model.format, "vertices": model.vertices, "faces": model.faces,
			"triangles": model.triangles, "lines": model.lines, "points": model.points,
		});
	}
	if block.is_none_or(|b| !b.mode.is_text()) {
		return value;
	}
	let Some(text) = &doc.text else {
		return value;
	};
	let doc = text.borrow();
	let total = doc.text.len_lines();
	if let Some(view) = view
		&& let Some((selection, count)) = view.text_selection(&app.ui)
	{
		let head = selection.head.min(doc.text.len());
		let line = doc.text.byte_to_line(head);
		let prefix = doc.text.text(doc.text.line_to_byte(line)..head);
		let col = view.text_tab_width(&app.ui).map_or_else(
			|| prefix.chars().count(),
			|tab| stencil_code::cells::col_from(&prefix, (0, 0), prefix.len(), tab) as usize,
		);
		value["caret"] = json!({ "line": line + 1, "col": col + 1 });
		value["selections"] = json!(count);
		if selection.anchor != selection.head {
			value["selection"] = json!({ "anchor": selection.anchor, "head": selection.head });
		}
	}
	let default = value["caret"]["line"]
		.as_u64()
		.and_then(|n| usize::try_from(n).ok())
		.map_or_else(
			|| block.map_or(1, |b| b.view.top as usize + 1),
			|n| n.saturating_sub(caps.lines / 2).max(1),
		);
	let from = caps.from.unwrap_or(default).saturating_sub(1).min(total);
	let mut chars = caps.chars;
	let mut cut = false;
	let end = from.saturating_add(caps.lines).min(total);
	let lines: Vec<_> = (from..end)
		.map(|line| {
			let range = doc.text.line_range(line);
			let bytes: usize = doc
				.text
				.chars_at(range.start)
				.take(chars)
				.take_while(|ch| *ch != '\n' && *ch != '\r')
				.map(char::len_utf8)
				.sum();
			let stop = range.start.saturating_add(bytes).min(range.end);
			cut |= stop < range.end;
			let text = doc.text.text(range.start..stop);
			chars = chars.saturating_sub(text.chars().count() + 1);
			text.into_owned()
		})
		.collect();
	value["chars_clipped"] = json!(cut);
	value["first"] = json!(from + 1);
	value["total"] = json!(total);
	value["more"] = json!(total.saturating_sub(from + lines.len()));
	value["lines"] = json!(lines);
	value
}

/// Where file block `id`'s document load stands (`None`: it shows no
/// document yet). For world commands and `state`.
pub fn load(app: &Tern, id: u64) -> Option<Load> {
	app.files.doc_of_block(id).map(|d| d.load.clone())
}

/// The text of `file` as this window has it open (unsaved edits
/// included), with its metadata, once it loaded.
pub(in crate::view) fn open_text(app: &Tern, file: &FileRef) -> Option<(Rope, FileMeta)> {
	let doc = app.files.doc_of(file).filter(|d| d.load == Load::Ready)?;
	let text = doc.text.as_ref()?.borrow();
	Some((text.text.clone(), text.meta.clone()))
}

/// The pane showing `file`, including while its document is still loading.
#[cfg(desktop)]
pub fn document_pane(app: &Tern, file: &FileRef) -> Option<u64> {
	app.session
		.panes
		.iter()
		.find(|p| p.file().is_some_and(|b| b.file == *file))
		.map(|p| p.id)
}

/// A ready document snapshot and its edit version, or its loading/error state.
#[cfg(desktop)]
pub fn document_snapshot(app: &Tern, id: u64) -> Result<Option<(Rope, u64)>, String> {
	let Some(doc) = app.files.doc_of_block(id) else {
		return Ok(None);
	};
	let state = state_of(doc, &app.files.client);
	match state.load {
		Load::Opening | Load::Loading { .. } => Ok(None),
		Load::Failed(failure) => Err(format!("{failure:?}")),
		Load::Ready => state
			.text
			.map(|text| Some((text, state.version)))
			.ok_or_else(|| String::from("document is not editable text")),
	}
}

/// Applies an API edit through the document's undo, hub and autosave machinery.
#[cfg(desktop)]
pub fn document_edit(
	app: &mut Tern,
	id: u64,
	version: u64,
	changes: ChangeSet,
) -> Result<(), String> {
	let doc = app.files.doc_of_block(id).ok_or("document was closed")?;
	let text = doc.text.as_ref().ok_or("document is not text")?.clone();
	let mut text = text.borrow_mut();
	check_change(&text, version, &changes)?;
	let before = file_handle(app, id)
		.and_then(|h| {
			h.with_view(&mut app.ui, |ui, view| view.position(ui, &text))
				.flatten()
		})
		.map_or_else(
			|| {
				let block = app.session.pane(id).and_then(Pane::file);
				let position = block.map_or_else(
					|| stencil_textbuf::Selection::caret(0),
					|b| position_of(&text.text, &b.view).selection,
				);
				stencil_textbuf::Selections::single(position)
			},
			|position| stencil_textbuf::Selections::single(position.selection),
		);
	let tx = Transaction {
		after: before.mapped(&changes),
		before,
		changes,
		kind: stencil_textbuf::EditKind::Replace,
		at_ms: app.ui.now,
	};
	text.apply(&tx);
	drop(text);
	super::code_host::edited(app, id, &tx);
	app.render();
	Ok(())
}

/// Completes a document save only once its hub confirms it, or reports failure.
#[cfg(desktop)]
pub fn document_saved(app: &Tern, id: u64) -> Result<bool, String> {
	let doc = app.files.doc_of_block(id).ok_or("document was closed")?;
	match block_save_state(doc) {
		SaveState::Saving => Ok(false),
		SaveState::Idle | SaveState::Saved { .. } => Ok(true),
		SaveState::Failed(why) => Err(why),
		SaveState::Changed(_) => {
			Err(String::from("document has a disk conflict; resolve it before saving"))
		},
	}
}

/// Whether file block `id` waits on the app's clock to settle
/// ([`stencil_editor::FileView::clock_due`]: a debounce after edits).
pub fn clock_due(app: &Tern, id: u64) -> bool {
	file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.is_some_and(|v| v.clock_due(&app.ui))
}

/// Whether the hub has heard of what is on disk now for every document of a
/// file on this machine.
///
/// Its last write (size and modification time) or its removal reached the
/// document. What `file disk` and `notebook disk` wait for after writing:
/// the watcher reports in real time.
pub fn disk_caught_up(app: &Tern) -> bool {
	app.files.docs.iter().all(|d| {
		let Some(disk) = d.disk.filter(|_| d.load == Load::Ready) else {
			return true;
		};
		if !crate::session::hosts::on_this_machine(d.file.host) {
			return true;
		}
		std::fs::metadata(&d.file.path)
			.is_ok_and(|m| m.len() == disk.size && local_mtime(&d.file.path) == Some(disk.mtime))
	})
}

/// The disk bar file block `id` shows (`none`, `conflict`, `deleted`), for
/// `state`.
pub fn bar_name(app: &Tern, id: u64) -> &'static str {
	match app.files.doc_of_block(id).map(|d| d.bar) {
		None | Some(Bar::None) => "none",
		Some(Bar::Conflict) => "conflict",
		Some(Bar::Deleted { .. }) => "deleted",
	}
}

/// Whether file block `id` settled: what the `file wait` world command
/// waits for.
///
/// It finished loading (or failed), its image, hex or Compare view finished
/// its background work, no disk version it asked for is on its way, its
/// `.editorconfig` is read and, for text, its highlighter knows every line,
/// its git changes are current, its wrapped rows are measured and its find
/// bar counted.
pub fn settled(app: &Tern, id: u64) -> bool {
	let Some(doc) = app.files.doc_of_block(id) else {
		return false;
	};
	// The disk version on its way, for Compare or the phone's changed-on-disk
	// card: what they show lands with it.
	if app
		.files
		.fetches
		.iter()
		.any(|f| matches!(f.what, Fetching::Disk(b) | Fetching::Note(b) if b == id))
	{
		return false;
	}
	if matches!(app.files.editorconfigs.get(&doc.id), Some(editorconfig::EditorConfig::Reading(_))) {
		return false;
	}
	let view = file_handle(app, id).and_then(|h| h.view(&app.ui));
	match doc.load {
		// Held after its first chunk (`file hold`): as far as it gets.
		Load::Loading { done, .. } if app.files.hold => done > 0,
		Load::Opening | Load::Loading { .. } => false,
		Load::Failed(_) => true,
		Load::Ready if view.is_some_and(|v| !v.media_settled(&app.ui)) => false,
		Load::Ready => doc.text.as_ref().is_none_or(|t| {
			let text = t.borrow();
			let highlighted = text.highlighter().is_none_or(|h| {
				let (known, lines) = h.progress();
				known >= lines
			});
			// Git changes: the hub's read (none for notes) and every stage
			// answered, the diff of this version landed.
			let git = (doc.git_known || doc.file.is_note())
				&& doc.staging == 0
				&& view.is_none_or(|v| v.git_settled(&app.ui, &text));
			// Wrapped rows and the find bar's count: both on a worker, they
			// move what a jump shows and what the bar says.
			let wrapped = view.is_none_or(|v| v.measured(&app.ui));
			let counted = view
				.and_then(stencil_editor::FileView::code)
				.and_then(|c| c.view(&app.ui))
				.is_none_or(stencil_code::CodeView::find_counted);
			highlighted && git && wrapped && counted
		}),
	}
}

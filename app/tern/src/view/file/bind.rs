//! The documents kept in step with the session's file blocks: hosts' hubs
//! linked, blocks bound to documents.

use super::*;
use crate::settings::{FileSettings, Settings};

/// The file editor's grid, shared by drafts and read-only previews.
fn text_prefs(files: &FileSettings) -> stencil_editor::Prefs {
	stencil_editor::Prefs {
		font: files.font_size,
		line_height: f32::from(files.line_height) / 100.0,
		line_numbers: files.line_numbers,
		font_ligatures: files.font_ligatures,
		wrap_indent: files.wrap_indent.into(),
		math_input: files.math_input(),
		..stencil_editor::Prefs::default()
	}
}

/// Input settings belong to editors and drafts, not read-only previews.
pub(in crate::view) fn editor_prefs(settings: &Settings, files: &Files) -> stencil_editor::Prefs {
	stencil_editor::Prefs {
		cursor: settings.cursor.style(settings.cursor.editors),
		ime: settings.editor_ime,
		vim_mode: settings.files.vim_mode,
		vimrc: if settings.files.vim_mode && settings.files.use_vimrc {
			files.vimrc.clone()
		} else {
			None
		},
		..text_prefs(&settings.files)
	}
}

/// Keeps a mounted Files or Quick Look preview in step with editor preferences.
pub(in crate::view) fn sync_preview(
	ui: &mut stencil_ui::Document,
	view: &mut FileView,
	doc: &Document,
	files: &FileSettings,
) {
	let meta = &doc.meta;
	let prose = matches!(meta.kind, Kind::Markdown | Kind::Markup)
		|| meta
			.path
			.rsplit_once('.')
			.is_none_or(|(_, e)| e.eq_ignore_ascii_case("txt"));
	let prefs = stencil_editor::Prefs {
		wrap: if prose {
			files.wrap_prose
		} else {
			files.wrap_code
		},
		..text_prefs(files)
	};
	view.set_prefs(ui, Some(doc), prefs);
}

/// Service bindings must exist before any editor reads its document, including
/// when only a notebook or another non-editor block holds a document handle.
pub(super) struct Documents;

impl Reaction for Documents {
	type Props = ();

	const PHASE: Phase = Phase::DocumentBindings;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, owner: NodeId, _: &(), _: Change) {
		let _span = tracing::trace_span!("file_bind").entered();
		phone::follow_shell(app);
		phone::sweep(app);
		phone::follow_saving(app);
		link_hosts(app);
		opening::inspect_routes(app);
		lsp::sync_config(app);
		bind_blocks(app);
		#[cfg(native)]
		Files::prune_attachments(app);
		grammars::maybe_auto_download(app);
		follow_kinds(app);
		name_notes(app);
		if !crate::view::phone::on(app) {
			record::leave_tables(app);
		}
		data::publish_access(&mut app.ui, owner, &app.session);
	}
}

/// One retained editor per mounted file pane. Its source is shared with the
/// editor's child views; edits and clean reloads never replace the handle.
pub(super) struct FilePane;

impl Reaction for FilePane {
	type Props = (u64, Rc<editor_host::SharedEditorSource>);

	const PHASE: Phase = Phase::FilePanes;
	const SCREENS: bool = true;
	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-file", &FILE_PHONE));
	const SKINS: &'static [Sheet] = &[
		crate::view::stage::STAGE,
		crate::view::workplane::WORKPLANE,
		crate::view::comment::SHEET,
		PHONE_CODE,
		PHONE_DIFF,
		PHONE_HEX,
		PHONE_MEDIA,
		PHONE_TABLE,
	];

	fn react(app: &mut Tern, root: NodeId, (id, source): &Self::Props, _: Change) {
		let id = *id;
		let handle = FileHandle::from_root(root);
		if app.stage.registered::<FileHandle>(id) != Some(&handle) {
			return;
		}
		let phone_on = crate::view::phone::on(app);
		let Tern { ui, files, session, crumbs, plugins, .. } = app;
		let now = ui.now;
		let Some(block) = session.pane(id).and_then(Pane::file) else {
			return;
		};
		let Some(doc) = files.doc_of_block(id) else {
			*source.0.borrow_mut() = None;
			return;
		};
		source.0.borrow_mut().clone_from(&doc.text);
		let here = crate::session::hosts::on_this_machine(block.file.host);
		let link_base = (!block.is_note() && here).then(|| block.file.dir());
		ui.provide(root, editor_host::FileLinkBase(link_base));
		ui.provide(root, editor_host::FileHere(here));
		ui.provide(root, editor_host::RemoteNote(block.is_note() && !here));
		let lsp_click = session.settings.lsp.enabled
			&& super::lsp::navigation_available(doc, files.client.lsp_config());
		ui.provide(handle.root(), super::code_host::LspClickEnabled(lsp_click));

		let settings = &session.settings;
		let ext = block.file.path.extension().and_then(|e| e.to_str());
		let lang_name = doc.text.as_ref().and_then(|t| {
			let t = t.borrow();
			t.meta.language.clone().or_else(|| {
				#[cfg(native)]
				{
					stencil_highlight::language(&t.meta.path).map(|l| l.name().to_owned())
				}
				#[cfg(not(native))]
				{
					None
				}
			})
		});
		let prose =
			matches!(block.kind, Kind::Markdown | Kind::Markup) || is_prose(Some(&block.file.path));
		let ec = files
			.editorconfigs
			.get(&doc.id)
			.and_then(editorconfig::EditorConfig::overrides);
		let resolved = settings
			.files
			.resolve_for(lang_name.as_deref(), ext, prose, ec);
		if let Some(text) = &doc.text {
			let mut text = text.borrow_mut();
			text.meta.tab_width = resolved.tab_width;
			if let Some(indent) = resolved.indent {
				text.meta.indent = indent;
			}
		}
		let prefs = stencil_editor::Prefs {
			wrap: resolved.wrap,
			line_numbers: resolved.line_numbers.shows_gutter(),
			sticky_scroll: settings.files.sticky_scroll,
			line_number_mode: Some(resolved.line_numbers),
			tab_width: Some(resolved.tab_width),
			font_ligatures: resolved.font_ligatures,
			minimap: settings.files.minimap,
			rulers: resolved.rulers,
			render_whitespace: resolved.render_whitespace,
			git_changes: settings.files.git_changes.into(),
			blame_inline: settings.files.git_blame_inline,
			blame_gutter: settings.files.git_blame_gutter,
			// A new note opens rendered, ready to type in.
			markdown_editing: settings.files.markdown_editing || block.is_note(),
			..editor_prefs(settings, files)
		};
		let table = if block.kind == Kind::Data {
			stencil_db::format::JSONL.names(&block.file.path)
		} else {
			record::offers_table(doc)
		};
		let page = opening::has_page(doc);
		let trail = if block.is_note() {
			Vec::new()
		} else {
			crumbs
				.trail(&block.file)
				.into_iter()
				.map(|s| s.label)
				.collect()
		};
		let mut status = status(doc, block, trail, now);
		status.auto_save = matches!(settings.files.auto_save, AutoSave::AfterDelay(_));
		let caps = files.lsp.capabilities(doc.id);
		let lang_pointer = stencil_code::LanguagePointer {
			definition:      settings.lsp.enabled && caps.is_some_and(|c| c.definition),
			type_definition: settings.lsp.enabled && caps.is_some_and(|c| c.type_definition),
			// A plugin's `editor_hover` handlers hear the pointer too.
			hover:           plugins.editor_hover()
				|| (settings.lsp.enabled
					&& settings.lsp.hover
					&& caps.is_some_and(|c| c.hover || (settings.lsp.inlay_hints && c.inlay_hint))),
		};

		let text_borrow = doc.text.as_ref().map(|t| t.borrow());
		let mut want_hex = false;
		let Some((code_h, model_h)) = handle.with_view(ui, |ui, view| {
			view.set_headless(ui, session.ephemeral());
			if view.kind() != block.kind {
				view.set_kind(ui, block.kind, block.mode);
			} else if view.mode() != block.mode {
				view.set_mode(ui, text_borrow.as_deref(), block.mode);
			}
			view.set_table(ui, table);
			view.set_page(ui, page);
			view.set_touch(ui, phone_on);
			view.status(ui, &status, now);
			view.set_prefs(ui, text_borrow.as_deref(), prefs);
			match (&text_borrow, &doc.bytes, &doc.pages) {
				(Some(text), ..) => view.show(ui, Some(text)),
				(None, Some(bytes), _) => view.show_bytes(ui, bytes),
				(None, None, Some(pages)) => view.show_pages(ui, pages),
				(None, None, None) => {},
			}
			// Absence means the opening position has not been applied yet.
			// Record only after placement; a loading view must not overwrite
			// the session's last saved position.
			if doc.load == Load::Ready
				&& let Some(text) = text_borrow.as_deref()
				&& ui.state::<FirstChange>(root).is_none()
			{
				use crate::session::file::Start;
				let first = match block.start() {
					Start::Saved if block.view != crate::session::file::ViewState::default() => {
						view.restore(ui, Some(text), position_of(&text.text, &block.view));
						FirstChange::Off
					},
					Start::Saved | Start::Goto(..) => FirstChange::Off,
					Start::FirstChange => FirstChange::arm(),
				};
				ui.set_state(root, first);
			}
			if doc.load == Load::Ready && text_borrow.is_none() {
				match block.mode {
					Mode::Audio | Mode::Video if doc.bytes.is_none() => {
						if crate::session::hosts::on_this_machine(doc.file.host) {
							view.show_media_path(ui, &doc.file.path);
						} else if let Some(copy) = &doc.local {
							view.show_media_path(ui, copy.path());
						}
					},
					Mode::External => {
						let local = if crate::session::hosts::on_this_machine(doc.file.host) {
							Some(doc.file.path.as_path())
						} else {
							doc.local.as_ref().map(|c| c.0.as_path())
						};
						view.show_external(
							ui,
							local,
							&stencil_i18n::tr!(
								"files_carly.file_bind.files_on_the_host_don_t_open_in_the_browser"
							),
						);
					},
					Mode::Hex if doc.bytes.is_none() && doc.pages.is_none() && doc.fetch.is_none() => {
						want_hex = true;
					},
					_ => {},
				}
			}
			if let (Some(text), Some((line, col))) = (text_borrow.as_deref(), block.goto)
				&& doc.load == Load::Ready
			{
				view.goto(ui, text, line, col);
			}
			if let (Some(text), Some(heading)) = (text_borrow.as_deref(), &block.heading)
				&& doc.load == Load::Ready
			{
				view.goto_anchor(ui, text, heading);
			}
			(view.code(), view.model())
		}) else {
			return;
		};
		drop(text_borrow);
		if let Some(code) = code_h {
			code.with_view(ui, |_, code| code.set_language_pointer(lang_pointer));
		}
		// Consume a target only once its renderer has received it.
		let placed = doc.load == Load::Ready
			&& doc.text.is_some()
			&& (block.goto.is_some() || block.heading.is_some());
		let viewed = if let (Some(name), Some(model)) = (&block.viewpoint, model_h) {
			model.with(ui, |ui, model| model.show_viewpoint(ui, name));
			true
		} else {
			false
		};
		if (placed || viewed)
			&& let Some(block) = session.pane_mut(id).and_then(Pane::file_mut)
		{
			if placed {
				block.goto = None;
				block.heading = None;
			}
			if viewed {
				block.viewpoint = None;
			}
		}
		if want_hex {
			let doc = doc.id;
			fetch_hex(app, doc);
		}
	}
}

/// Window effects and cross-document overlays need the editors' new modes,
/// positions and focus before any other block providers run.
pub(super) struct FileStatus;

impl Reaction for FileStatus {
	type Props = ();

	const PHASE: Phase = Phase::Documents;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		let Tern { session, system, .. } = app;
		let focused = session
			.focus_id()
			.and_then(|id| session.pane(id))
			.and_then(Pane::file);
		system.set_represented_path(
			focused
				.filter(|b| crate::session::hosts::on_this_machine(b.file.host) && !b.is_note())
				.map(|b| b.file.path.as_path()),
		);
		system.set_edited(focused.is_some_and(|b| b.dirty));
		session.note_file_focus();
		crate::view::stage::sync_heads(app);
		disk::sync(app);
		data::sync(app);
		lsp::sync(app);
		comments::sync(app);
	}
}

/// Retire the old occupant before a replacement pane resolves its first images.
pub(in crate::view) fn forget_removed_hosts(app: &mut Tern) {
	let Tern { session, files, notebooks, ui, .. } = app;
	for host in session.out.take_removed_hosts() {
		// Disconnect fails outstanding tickets. Drop their destinations first
		// so those failures cannot queue reads on a new occupant of the slot.
		files
			.fetches
			.retain(|f| !matches!(&f.what, Fetching::Image(file) if file.host == host));
		notebooks.images.forget_host(ui, host);
	}
}

/// Links every attached host's hub through its daemon connection, again
/// when another connection replaced the one linked (Restart session
/// daemon, a reattach: the old one is gone), and this machine's in-process
/// hub once it settled without a daemon ([`Session::files_in_process`]; that
/// link is never moved to another hub, so linking it before a daemon
/// attaches would hide the daemon's notes and buffers for the window's
/// lifetime).
///
/// [`Session::files_in_process`]: crate::session::Session::files_in_process
pub(super) fn link_hosts(app: &mut Tern) {
	let Tern { session, files, .. } = app;
	let links = session.file_links();
	for (host, client) in &links {
		let linked = files.linked.iter().find(|(h, _)| h == host);
		// The same connection, or this machine's in-process hub, stays.
		if linked.is_some_and(|(_, c)| c.as_ref().is_none_or(|c| c.same(client))) {
			continue;
		}
		files.client.connect(*host, client);
		files.linked.retain(|(h, _)| h != host);
		files.linked.push((*host, Some(client.clone())));
	}
	#[cfg(native)]
	if !files.is_linked(crate::session::hosts::LOCAL) && !files.local && session.files_in_process() {
		files.local = true;
		if let Some(hub) = local_hub(session.is_ephemeral()) {
			files.client.in_process(crate::session::hosts::LOCAL, &hub);
			files.linked.push((crate::session::hosts::LOCAL, None));
		}
	}
	// Hosts that went away drop their link (their blocks go too).
	let alive: Vec<HostId> = links.iter().map(|(h, _)| *h).collect();
	files.linked.retain(|(h, _)| {
		let keep = alive.contains(h) || (*h == crate::session::hosts::LOCAL && files.local);
		if !keep {
			files.client.disconnect(*h);
		}
		keep
	});
}

/// This process's hub for this machine's files when no daemon serves them
/// (one per process, shared by its windows, journaling into the window
/// state directory for hot exit). Ephemeral sessions (headless shots,
/// tests) get a hub of their own that journals nothing.
#[cfg(native)]
pub(super) fn local_hub(ephemeral: bool) -> Option<Arc<crate::files::hub::Hub>> {
	use std::sync::Weak;

	use parking_lot::Mutex;

	use crate::files::hub::Hub;
	static SHARED: Mutex<Weak<Hub>> = Mutex::new(Weak::new());
	if ephemeral {
		return Hub::start(None)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot start ephemeral file hub"))
			.ok()
			.map(Arc::new);
	}
	let mut shared = SHARED.lock();
	if let Some(hub) = shared.upgrade() {
		return Some(hub);
	}
	let hub = Arc::new(
		Hub::start(crate::daemon::window_journals())
			.inspect_err(|error| tracing::warn!(error = %error, "cannot start local file hub"))
			.ok()?,
	);
	*shared = Arc::downgrade(&hub);
	Some(hub)
}

/// Binds each file block and each block document handle to its file's
/// document (opening documents as needed) and closes documents none binds.
/// A block whose host has no hub linked yet waits for it; handles go with
/// their block.
pub(super) fn bind_blocks(app: &mut Tern) {
	let Tern { session, files, stage, ui, .. } = app;
	files.retain_blocks(|s| session.pane(s.id).and_then(Pane::file).is_some());
	files.choices.retain(|id, (epoch, _)| {
		session
			.pane(*id)
			.and_then(Pane::file)
			.is_some_and(|b| b.epoch == *epoch)
	});
	files.retain_handles(|b| session.pane(b.block).is_some());
	files.arrived.retain(|(b, ..)| session.pane(*b).is_some());
	let mut unsaved = Vec::new();
	for pane in &session.panes {
		let Some(block) = pane.file() else { continue };
		let (id, epoch, file) = (pane.id, block.epoch, &block.file);
		if files.routes.contains_key(&id)
			|| files.block(id).is_some_and(|s| s.epoch == epoch)
			|| !files.is_linked(file.host)
		{
			continue;
		}
		let doc = if let Some(d) = files.doc_of(file) {
			d.id
		} else {
			let doc = files.client.open(file, true);
			files.push_doc(Doc::new(doc, file.clone(), block.kind));
			doc
		};
		if let Some(handle) = stage.registered::<stencil_editor::FileHandle>(id).copied() {
			let _ = ui.take_state::<FirstChange>(handle.root());
			let git = files.doc(doc).map(|d| (d.text.clone(), d.git.clone()));
			let entries = files
				.blame
				.entries(doc)
				.map(<[stencil_code::BlameEntry]>::to_vec);
			handle.with_view(ui, |ui, view| {
				view.reset(ui);
				if let Some((text, bases)) = git {
					let text = text.as_ref().map(|t| t.borrow());
					view.set_git_bases(ui, text.as_deref(), bases);
				}
				if let Some(entries) = entries {
					view.set_blame(ui, entries);
				}
			});
		}
		if crate::session::hosts::on_this_machine(file.host) && !file.is_note() {
			let Files { editorconfigs, waker, .. } = &mut *files;
			editorconfigs
				.entry(doc)
				.or_insert_with(|| editorconfig::EditorConfig::read(file.path.clone(), waker.clone()));
		}
		let shared = files
			.blocks
			.iter()
			.filter(|s| s.doc == doc)
			.filter_map(|s| session.pane(s.id).and_then(Pane::file))
			.any(|b| b.dirty);
		if shared {
			unsaved.push(id);
		}
		files.upsert_block(DocumentBinding { id, epoch, doc });
	}
	// A second block on unsaved text answers for it too: the last of them to
	// close asks.
	for id in unsaved {
		session.set_file_dirty(id, true);
	}
	files.bind_handles();
	files.close_unused();
}

/// How a file of `kind` shows: structured data as plain text when Settings ›
/// Files & Editor › Open data files in structured views is off.
pub const fn shown_kind(settings: &crate::settings::Settings, kind: Kind) -> Kind {
	if !settings.files.structured
		&& matches!(kind, Kind::Data | Kind::Manifest | Kind::Lockfile | Kind::Tasks | Kind::Rules)
	{
		Kind::Code
	} else {
		kind
	}
}

/// Shows every bound block as its document's kind ([`Doc::kind`]): the one
/// decision of what a file is, so every way of opening it (the palette, the
/// Files pane, a split, a restore) lands in the same view. An explicit
/// "Open as Text Anyway" is a choice for the current file epoch.
pub(super) fn follow_kinds(app: &mut Tern) {
	let Tern { session, files, .. } = app;
	let Files { blocks, docs, doc_index, choices, .. } = files;
	for shown in blocks {
		let Some(doc) = doc_index.get(&shown.doc).and_then(|&i| docs.get(i)) else {
			continue;
		};
		let choice = choices
			.get(&shown.id)
			.filter(|(epoch, _)| *epoch == shown.epoch);
		let kind = if choice.is_some_and(|(_, as_text)| *as_text) {
			Kind::Code
		} else {
			shown_kind(&session.settings, doc.kind)
		};
		let Some(block) = session.pane(shown.id).and_then(Pane::file) else {
			continue;
		};
		if block.kind == kind {
			continue;
		}
		let rendered = session.settings.files.markdown_rendered;
		let opening = |k| crate::session::file::opening_mode(k, &block.file.path, rendered, None);
		let default = (choice.is_none()
			&& !block.saved_view
			&& block.goto.is_none()
			&& block.mode == opening(block.kind))
		.then(|| opening(kind));
		session.set_file_kind(shown.id, kind);
		if let Some(mode) = default {
			session.set_file_mode(shown.id, mode);
		}
	}
}

/// Mark a user selection (including Text Anyway) before content settlement.
pub(super) fn choose_mode(app: &mut Tern, id: u64, as_text: bool) {
	if let Some(b) = app.session.pane(id).and_then(Pane::file) {
		app.files.choices.insert(id, (b.epoch, as_text));
	}
}

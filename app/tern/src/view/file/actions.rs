//! File actions and commands on a file block: opening another host's file, soft
//! wrap, Compare, copying.

use super::*;

/// Whether this build opens another host's file in the default app, as a
/// copy brought here ([`crate::view::transfer::open_copy`]); a phone or a
/// browser tab has no default app to hand it to.
pub(super) const OPENS_COPIES: bool = cfg!(desktop);

/// Opens another host's `file` in the default app: a copy brought here
/// ([`OPENS_COPIES`]), else a toast that it is on another host.
pub(super) fn open_copy(app: &mut Tern, file: &FileRef) {
	#[cfg(desktop)]
	crate::view::transfer::open_copy(app, file);
	#[cfg(not(desktop))]
	elsewhere(app, file);
}

/// Says `file` is on another host (where this machine cannot reveal or
/// open it).
pub(super) fn elsewhere(app: &mut Tern, file: &FileRef) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("files_carly.file_actions.the_file_is_on_another_host"),
		&file.path.to_string_lossy(),
	);
}

/// A file block's toolbar or bar button (and the matching commands).
pub fn action(app: &mut Tern, id: u64, action: FileAction) {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let local = crate::session::hosts::on_this_machine(file.host);
	let doc = app.files.doc_of_block(id).map(|d| d.id);
	disk::feel(app, action);
	match action {
		FileAction::Save | FileAction::Recreate => save(app, id),
		FileAction::UseDisk if crate::view::phone::on(app) => disk::use_disk(app, id),
		FileAction::StageResolved => disk::stage_resolved(app, id),
		FileAction::SaveAs => {
			let version = app
				.files
				.doc_of_block(id)
				.and_then(|d| d.text.as_ref())
				.map_or_default(|t| t.borrow().version);
			super::editor_host::save(app, id, SaveRequest { version, as_path: None, ask: true });
		},
		FileAction::Revert | FileAction::UseDisk | FileAction::Discard => {
			if let Some(doc) = doc {
				app.files.client.revert(doc);
				if let Some(d) = app.files.doc_mut(doc) {
					d.bar = Bar::None;
					d.restored = false;
				}
			}
		},
		FileAction::KeepMine => {
			// The disk version is seen: the next save overwrites it.
			if let Some(d) = doc.and_then(|doc| app.files.doc_mut(doc)) {
				d.bar = Bar::None;
				d.over = d.disk.map(|disk| disk.hash);
				// A note has no save of its own to wait for: its hub holds it
				// back until this choice.
				if d.file.is_note() {
					save_now(app, id);
				}
			}
		},
		FileAction::Compare => compare(app, id),
		FileAction::Close => {
			crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
		},
		FileAction::CopyAsMarkdown => {
			if let Some(text) = text(app, id) {
				copy_text(app, &text);
			}
		},
		FileAction::Reveal
		| FileAction::OpenOutside
		| FileAction::CopyPath
		| FileAction::CopyRelativePath
			if file.is_note() =>
		{
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Info,
				&stencil_i18n::tr!("files_carly.file_actions.a_note_has_no_file"),
				&stencil_i18n::tr!(
					"files_carly.file_actions.save_as_to_make_it_one_s",
					shortcut = crate::view::keymap::shown_label(&crate::view::keymap::Action::Run(
						crate::view::commands::Command::SaveAs
					))
				),
			);
		},
		FileAction::Reveal if local => app.system.reveal_path(&file.path),
		FileAction::OpenOutside if local => app.system.open_path(&file.path),
		FileAction::OpenOutside => open_copy(app, &file),
		FileAction::Reveal => elsewhere(app, &file),
		FileAction::Retry
			if doc.is_some_and(|doc| {
				app.files
					.doc_mut(doc)
					.is_some_and(|d| d.save_failed.is_some())
			}) =>
		{
			if let Some(to) = doc.and_then(|doc| failed_save_as(app, doc)) {
				let again = SaveRequest { version: 0, as_path: Some(to), ask: false };
				super::editor_host::save(app, id, again);
			} else {
				save(app, id);
			}
		},
		FileAction::Retry => {
			if let Some(doc) = doc {
				app.files.reopen(doc);
			}
		},
		FileAction::ReopenWith(label) => {
			if let Some(doc) = doc {
				app.files.client.reopen(doc, label);
			}
		},
		FileAction::ViewAsHex => super::editor_host::mode(app, id, Mode::Hex),
		FileAction::OpenInDisassembler => {
			if app.session.glimpse().is_some_and(|g| g.pane == id) {
				app.session.close_pane(id);
			}
			crate::view::disasm::open_file(app, file, Where::Default);
		},
		FileAction::Show(mode) => super::editor_host::mode(app, id, mode),
		FileAction::ViewAsText => {
			bind::choose_mode(app, id, true);
			app.session.set_file_kind(id, Kind::Code);
			app.session.set_file_mode(id, Mode::Text);
		},
		FileAction::ToggleWrap => toggle_wrap(app, id),
		FileAction::CopyPath => copy_text(app, &file.path.to_string_lossy()),
		FileAction::CopyRelativePath => {
			let base = relative_base(app, &file);
			let rel = file.path.strip_prefix(&base).unwrap_or(&file.path);
			copy_text(app, &rel.to_string_lossy());
		},
		FileAction::LineEndings(eol) => {
			if let Some(handle) = file_handle(app, id) {
				stencil_editor::file::convert_eol(&mut app.ui, handle.root(), eol);
			}
		},
		FileAction::Info => info::info(app, id),
		FileAction::Share => phone::share(app, id),
		FileAction::CreateFolders => {
			if let Some(doc) = doc {
				let to = failed_save_as(app, doc);
				let over = app.files.doc_mut(doc).and_then(|d| {
					d.saving = Some(app.ui.now);
					d.savers.push_back(None);
					d.save_failed = None;
					if let Some(to) = to.clone() {
						d.save_as_sent(to);
					}
					d.over.take()
				});
				app.files.client.save_creating(doc, to, over);
			}
		},
	}
	app.render();
}

/// Where the Save As of note document `doc` that failed was to write: what the
/// error's buttons try again.
fn failed_save_as(app: &Tern, doc: u64) -> Option<PathBuf> {
	match &app.files.doc(doc)?.save_as {
		SaveAs::Failed(to) => Some(to.clone()),
		_ => None,
	}
}

fn on_off(on: bool) -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!(if on {
		"prefs.pages.on"
	} else {
		"prefs.pages.off"
	})
}

/// Runs a file-block command on the focused file block.
pub fn command(app: &mut Tern, command: crate::view::commands::Command) {
	use crate::view::{commands::Command, draft};
	match command {
		Command::ToggleLsp | Command::RestartLsp => {
			lsp::run_command(app, command);
			return;
		},
		_ => {},
	}
	if draft::value_focused(app) {
		match command {
			Command::Save => {
				draft::close(app);
			},
			Command::GoToLine => draft::focus_goto(app),
			Command::ToggleWrap => draft::action(app, FileAction::ToggleWrap),
			Command::LspGoToDefinition
			| Command::LspGoToTypeDefinition
			| Command::LspGoToImplementation
			| Command::LspFindReferences
			| Command::LspRenameSymbol
			| Command::LspCodeActions
			| Command::LspHover
			| Command::LspNextDiagnostic
			| Command::LspPrevDiagnostic
			| Command::LspTriggerCompletion => {
				lsp::run_command(app, command);
			},
			_ => {},
		}
		return;
	}
	let target = if command == Command::ToggleSource {
		opening::source_target(app)
	} else {
		focused(app)
	};
	let Some(id) = target else {
		return;
	};
	if command == Command::ToggleSource && app.session.page_file(id).is_some() {
		opening::show_source(app, id);
		return;
	}
	match command {
		Command::Save => save(app, id),
		Command::SaveAs => action(app, id, FileAction::SaveAs),
		Command::Revert => action(app, id, FileAction::Revert),
		Command::BrowseFolder => {
			if let Some(name) = file_handle(app, id)
				.and_then(|h| h.view(&app.ui))
				.and_then(|v| v.crumb(Crumb::File))
			{
				crate::view::crumbs::open(app, id, Crumb::File, name);
			}
		},
		Command::RevealFile => action(app, id, FileAction::Reveal),
		Command::OpenFileOutside => action(app, id, FileAction::OpenOutside),
		Command::CopyFilePath => action(app, id, FileAction::CopyPath),
		Command::CopyRelativePath => action(app, id, FileAction::CopyRelativePath),
		Command::ToggleWrap => toggle_wrap(app, id),
		Command::ToggleStickyScroll => {
			app.session.settings.files.sticky_scroll = !app.session.settings.files.sticky_scroll;
			app.session.save_settings();
		},
		Command::DownloadGrammar => super::grammars::download_for_focused(app, id),
		Command::ToggleVimMode => toggle_vim_mode(app),
		Command::InsertSnippet => {
			open_snippet_picker(app, id);
			return;
		},
		Command::NavigateBack => {
			nav::step(app, false);
		},
		Command::NavigateForward => {
			nav::step(app, true);
		},
		Command::ToggleGitChanges => {
			let files = &mut app.session.settings.files;
			files.toggle_git_changes();
			let shown = files.git_changes;
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.git_changes"),
				&shown.label(),
			);
		},
		Command::ToggleGitBlame => {
			let files = &mut app.session.settings.files;
			files.git_blame_inline = !files.git_blame_inline;
			let on = files.git_blame_inline;
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.git_blame_inline"),
				&on_off(on),
			);
		},
		Command::ToggleGitBlameGutter => {
			let files = &mut app.session.settings.files;
			files.git_blame_gutter = !files.git_blame_gutter;
			let on = files.git_blame_gutter;
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.git_blame_gutter"),
				&on_off(on),
			);
		},
		Command::ToggleMinimap => {
			let files = &mut app.session.settings.files;
			files.minimap = !files.minimap;
			let on = files.minimap;
			app.session.save_settings();
			stencil_kit::toast(&mut app.ui, &stencil_i18n::tr!("prefs.files.minimap"), &on_off(on));
		},
		Command::ToggleFontLigatures => {
			let files = &mut app.session.settings.files;
			files.font_ligatures = !files.font_ligatures;
			let on = files.font_ligatures;
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.font_ligatures"),
				&on_off(on),
			);
		},
		Command::CycleLineNumberMode => {
			let files = &mut app.session.settings.files;
			let next = files.effective_line_number_mode().cycle();
			files.line_number_mode = next;
			files.line_numbers = next.is_on();
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.line_numbers"),
				&next.label(),
			);
		},
		Command::CycleWhitespaceMode => {
			let files = &mut app.session.settings.files;
			let next = files.render_whitespace.cycle();
			files.render_whitespace = next;
			app.session.save_settings();
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("prefs.files.whitespace"),
				&next.label(),
			);
		},
		Command::NextChange | Command::PrevChange => {
			if let Some(handle) = file_handle(app, id) {
				stencil_editor::file::step_change(
					&mut app.ui,
					handle.root(),
					command == Command::PrevChange,
				);
			}
		},
		Command::FoldAll | Command::UnfoldAll => {
			let chord = if command == Command::FoldAll {
				stencil_code::keys::Chord::FoldAll
			} else {
				stencil_code::keys::Chord::UnfoldAll
			};
			if let Some(code) = code_handle(app, id) {
				stencil_code::run_chord(&mut app.ui, code, chord);
			}
		},
		Command::ToggleSource => {
			let next = match app
				.session
				.pane(id)
				.and_then(Pane::file)
				.map(|b| (b.kind, b.mode))
			{
				Some((_, Mode::Rendered | Mode::Diagram)) => Mode::Source,
				Some((Kind::Diagram, Mode::Source)) => Mode::Diagram,
				// Data: the outline and its source; a manifest's (workflows
				// included) or a justfile's source goes back to its form; a
				// lockfile's packages, a rules file's rules and their source.
				Some((Kind::Data, Mode::Source)) => Mode::Outline,
				Some((Kind::Manifest | Kind::Tasks, Mode::Source)) => Mode::Form,
				Some((Kind::Lockfile, Mode::Source)) => Mode::Packages,
				Some((Kind::Rules, Mode::Source)) => Mode::Rules,
				Some((
					Kind::Data | Kind::Manifest | Kind::Lockfile | Kind::Tasks | Kind::Rules,
					Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules,
				)) => Mode::Source,
				Some((_, Mode::Source)) => Mode::Rendered,
				Some((Kind::Code, Mode::Text)) if opening::toggles_page(app, id) => Mode::Rendered,
				_ => return,
			};
			super::editor_host::mode(app, id, next);
		},
		Command::GoToLine => {
			if let Some(handle) = file_handle(app, id) {
				handle.with_view(&mut app.ui, |ui, view| view.focus_goto(ui));
			}
		},
		Command::FocusAddress => {
			if let Some(handle) = file_handle(app, id) {
				handle.with_view(&mut app.ui, |ui, view| view.focus_location(ui));
			}
		},
		Command::ReopenWithEncoding | Command::LineEndings => {
			// Under the toolbar's right end, where the ⋯ button opens.
			if let Some(bar) = file_handle(app, id)
				.and_then(|h| h.view(&app.ui))
				.map(stencil_editor::FileView::toolbar)
			{
				let r = app.ui.rect(bar).raw();
				let at = if command == Command::LineEndings {
					MenuContext::LineEndings
				} else {
					MenuContext::Encoding { invoker: None }
				};
				menu(app, id, r.x + r.w - 8.0, r.y + r.h, &at);
			}
		},
		Command::LspGoToDefinition
		| Command::LspGoToTypeDefinition
		| Command::LspGoToImplementation
		| Command::LspFindReferences
		| Command::LspRenameSymbol
		| Command::LspCodeActions
		| Command::LspHover
		| Command::LspNextDiagnostic
		| Command::LspPrevDiagnostic
		| Command::LspTriggerCompletion => {
			lsp::run_command(app, command);
		},
		_ => {},
	}
	app.render();
}

/// Whether block `id` shows git changes (the change navigation applies).
pub fn has_changes(app: &Tern, id: u64) -> bool {
	file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.is_some_and(|v| v.git_changes().is_some())
}

/// Puts `text` on the clipboard with the copy feedback.
pub(super) fn copy_text(app: &mut Tern, text: &str) {
	app.ui.copy(text.to_owned());
	stencil_kit::toast(&mut app.ui, &stencil_i18n::tr!("files_carly.file_actions.copied"), text);
}

/// Turns soft wrap on or off for block `id`'s kind (code or prose) and
/// saves it; every text view follows.
pub fn toggle_wrap(app: &mut Tern, id: u64) {
	let Some(kind) = app.session.pane(id).and_then(Pane::file).map(|b| b.kind) else {
		return;
	};
	let prose = matches!(kind, Kind::Markdown | Kind::Markup)
		|| is_prose(
			app.session
				.pane(id)
				.and_then(Pane::file)
				.map(|b| b.file.path.as_path()),
		);
	let files = &mut app.session.settings.files;
	if prose {
		files.wrap_prose = !files.wrap_prose;
	} else {
		files.wrap_code = !files.wrap_code;
	}
	app.session.save_settings();
}

/// Whether a path names prose (plain text wraps like Markdown).
pub(super) fn is_prose(path: Option<&Path>) -> bool {
	path.is_some_and(|p| {
		p.extension()
			.is_none_or(|e| e.eq_ignore_ascii_case("txt") || e.eq_ignore_ascii_case("text"))
	})
}

/// Whether block `id` wraps lines (its kind's setting).
pub fn wraps(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::file)
		.is_some_and(|block| wraps_block(&app.session.settings, block))
}

/// Whether `block` wraps lines (its kind's setting).
pub(super) fn wraps_block(
	settings: &crate::settings::Settings,
	block: &crate::session::FileBlock,
) -> bool {
	let files = &settings.files;
	if matches!(block.kind, Kind::Markdown | Kind::Markup) || is_prose(Some(&block.file.path)) {
		files.wrap_prose
	} else {
		files.wrap_code
	}
}

/// Opens the disk version beside the buffer, hunk by hunk: fetches the
/// file's bytes, then decodes them in the buffer's encoding.
pub(super) fn compare(app: &mut Tern, id: u64) {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let ticket = app.files.client.bytes(&file, 0..u64::MAX);
	app.files
		.fetches
		.push(Fetch { ticket, what: Fetching::Disk(id), bytes: Vec::new(), size: 0 });
}

/// Toggles Vim modal editing in `files.vim_mode` and persists settings.
pub fn toggle_vim_mode(app: &mut Tern) {
	app.session.settings.files.vim_mode = !app.session.settings.files.vim_mode;
	app.session.save_settings();
	app.render();
}

/// Loads built-in snippets for `language` merged with user snippets from
/// `<config_dir>/snippets/<lang>.json` and `<config_dir>/snippets/global.json`.
pub fn load_snippets(language: Option<&str>) -> Vec<stencil_code::SnippetDef> {
	let mut defs = Vec::new();
	#[cfg(native)]
	if let Some(base) = crate::settings::config_dir() {
		let dir = base.join("snippets");
		let lang_key = stencil_code::snippet::language_key(language);
		for name in [format!("{lang_key}.json"), String::from("global.json")] {
			let path = dir.join(name);
			if let Ok(raw) = std::fs::read_to_string(&path) {
				defs.extend(stencil_code::snippet::parse_vscode_snippets(&raw));
			}
		}
	}
	defs.extend(stencil_code::snippet::builtin_snippets(language));
	defs
}

/// Opens the snippet picker for file block `id`.
pub fn open_snippet_picker(app: &mut Tern, id: u64) {
	let language = code_handle(app, id).and_then(|code| {
		let doc = app.files.doc_of_block(id)?.text.as_ref()?.borrow();
		code
			.with_view(&mut app.ui, |_, view| view.facts(&doc).language)
			.flatten()
	});
	let defs = load_snippets(language.as_deref());
	crate::view::picker::open_snippets(app, id, defs);
}

/// Inserts TextMate/LSP snippet `body` at the primary selection of file block
/// `id`.
pub fn insert_snippet(app: &mut Tern, id: u64, body: &str) {
	let path = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.path.clone());
	let Some(code) = code_handle(app, id) else {
		return;
	};
	let tx = code
		.with(&mut app.ui, |ui, view, doc| {
			let primary = view.selections().primary();
			let line = doc.text.byte_to_line(primary.start().min(doc.text.len()));
			let selected = if primary.is_empty() {
				String::new()
			} else {
				doc.text.text(primary.range()).into_owned()
			};
			let env =
				stencil_code::SnippetEnv::from_path(path.as_deref(), line, selected, String::new());
			view.focus(ui);
			view.insert_snippet(ui, doc, body, &env)
		})
		.flatten();
	if let Some(tx) = tx {
		super::code_host::edited(app, id, &tx);
		super::code_host::selection_synced(app, id);
	}
	app.render();
}

/// Opens file block `id`'s find, or the filter of a view that has one.
pub fn find(app: &mut Tern, id: u64) {
	let Some(handle) = file_handle(app, id) else {
		return;
	};
	if handle.view(&app.ui).is_some_and(|v| v.mode().is_code()) {
		run_code_chord(app, id, stencil_code::keys::Chord::Find(false));
	} else {
		handle.with(&mut app.ui, |ui, view, doc| view.open_find(ui, doc.as_deref()));
	}
}

/// File block `id`'s find bar while it is open.
pub fn find_bar(app: &Tern, id: u64) -> Option<stencil_ui::NodeId> {
	file_handle(app, id)?.view(&app.ui)?.find_bar(&app.ui)
}

/// Runs code chord `chord` on file block `id` (routing find chords to rendered
/// Markdown first when applicable).
pub fn run_code_chord(app: &mut Tern, id: u64, chord: stencil_code::keys::Chord) {
	let Some(handle) = file_handle(app, id) else {
		return;
	};
	if let Some(md) = handle.view(&app.ui).and_then(FileView::markdown)
		&& stencil_editor::markdown::find_chord(&mut app.ui, md.root(), chord)
	{
		return;
	}
	if let Some(code) = handle.view(&app.ui).and_then(FileView::code) {
		stencil_code::run_chord(&mut app.ui, code, chord);
	}
}

/// Runs Markdown chord `chord` on file block `id`.
pub fn run_markdown_chord(app: &mut Tern, id: u64, chord: stencil_editor::markdown::keys::Chord) {
	if let Some(md) = file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(FileView::markdown)
	{
		stencil_editor::markdown::run_chord(&mut app.ui, md.root(), chord);
	}
}

//! The code views' host policy and action dispatch (`CodePolicy` /
//! `CodeAction` for file blocks).

use std::rc::Rc;

use stencil_code::{CodeAction, CodePolicy};

use super::*;

/// Synced on a file view's root so [`CodePolicy::lsp_click`] only intercepts
/// ⌘-clicks when LSP is active for the block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LspClickEnabled(pub(super) bool);

/// Attaches [`CodePolicy`] and a [`CodeAction`] receiver on `root` for file
/// block `id` (`slot == 0` for the primary code view).
pub(in crate::view) fn wire(doc: &mut stencil_ui::Document, root: NodeId, id: u64, slot: u32) {
	doc.provide(root, policy(id));
	doc.on_action::<CodeAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			if file_handle(app, id) == Some(FileHandle::from_root(root)) {
				dispatch(app, id, slot, action);
			}
		});
		true
	});
}

/// Returns the [`CodePolicy`] provided at file block `id`'s view root.
pub(in crate::view) fn policy(id: u64) -> CodePolicy {
	CodePolicy {
		lsp_key: Some(Rc::new(move |doc, root, press| {
			if !lsp::takes_key(doc, root, id, press) {
				return false;
			}
			let press = press.clone();
			crate::view::defer(doc, move |app| {
				lsp::on_key(app, id, &press);
			});
			true
		})),
		lsp_click: Some(Rc::new(move |doc, root, byte, mods, fallback| {
			if !doc.context::<LspClickEnabled>(root).is_some_and(|c| c.0) {
				return false;
			}
			let fallback = fallback.cloned();
			crate::view::defer(doc, move |app| {
				if !lsp::on_cmd_click(app, id, byte, mods, fallback.as_ref()) {
					if let Some(target) = fallback {
						open(app, id, &target, mods);
					} else if let Some(code) = code_handle(app, id) {
						code.with(&mut app.ui, |ui, view, doc| view.set_caret(ui, doc, byte));
						selection_changed(app, id);
					}
				}
			});
			true
		})),
		peek: Some(Rc::new(move |doc, _root, target, at| {
			let target = target.clone();
			crate::view::defer(doc, move |app| {
				peek(app, id, &target, at);
			});
			true
		})),
		jump_nav: Some(Rc::new(move |doc, _root, forward| {
			crate::view::defer(doc, move |app| {
				nav::step(app, forward);
			});
			true
		})),
		widen: Some(Rc::new(|doc, _root, query| {
			let query = query.to_owned();
			crate::view::defer(doc, move |app| crate::view::search::widen(app, &query));
			true
		})),
		..crate::view::keys::code_policy()
	}
}

/// Dispatches one [`CodeAction`] emitted from file block `id`'s view.
pub(in crate::view) fn dispatch(app: &mut Tern, id: u64, slot: u32, action: CodeAction) {
	match action {
		CodeAction::Edited(tx) => edited(app, id, &tx),
		CodeAction::FontSize(px) => set_font_size(app, id, px),
		CodeAction::ToggleWrap => toggle_wrap(app, id),
		CodeAction::Open { target, mods } => open(app, id, &target, mods),
		CodeAction::Menu { x, y, at } => menu(app, id, x, y, &at),
		CodeAction::Stage(hunk) => stage(app, id, hunk),
		CodeAction::SelectionChanged => selection_changed(app, id),
		CodeAction::SelectionSynced => selection_synced(app, id),
		CodeAction::Preedit => predict::on_preedit(app, id),
		CodeAction::Refused => refused(app, id),
		CodeAction::Feel(f) => feel(app, f),
		CodeAction::Undoable(what) => undoable(app, id, slot, what),
		CodeAction::Exit(exit) => code_exit(app, id, slot, exit),
		CodeAction::AtomHover(hover) => atom_hover(app, id, slot, hover),
		CodeAction::RunTarget(runnable) => run_target(app, id, &runnable),
		CodeAction::LspHover(point) => lsp::hover::moved(app, id, point),
		CodeAction::LspTyped(text) => lsp::on_typed(app, id, &text),
		CodeAction::LspBlur => {
			lsp::dismiss_completion_for(app, id);
			predict::on_blur(app, id);
		},
		CodeAction::InlineAiSubmit(request) => inline_ai::submit(app, id, slot, request),
		CodeAction::InlineAiCancel => inline_ai::cancel(app, id, slot),
		CodeAction::VimEx(cmd) => vim_ex(app, id, cmd),
		CodeAction::JumpRecord(offset) => nav::record_offset(app, id, offset),
		CodeAction::OpenCommit(sha) => super::blame::open_commit(app, id, &sha),
	}
}

/// Forwards a local edit in file block `id` to the hub, prediction, jump list,
/// auto-save, note naming, and sibling views on the same document.
pub(in crate::view) fn edited(app: &mut Tern, id: u64, tx: &Transaction) {
	let Some(doc) = app.files.doc_of_block(id).map(|d| d.id) else {
		return;
	};
	app.files.client.edit(doc, &tx.changes);
	predict::on_edited(app, id);
	nav::remap_doc(app, doc, &tx.changes);
	let dirty = events::observe_text(&mut app.files, doc);
	edited_for_auto_save(app, doc, dirty);
	let already = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.is_some_and(|b| b.dirty == dirty && !(dirty && b.preview));
	// A note's first line names it: the header and tab follow as it is
	// typed.
	let title = |app: &Tern| {
		app.session
			.pane(id)
			.and_then(Pane::file)
			.and_then(|b| b.title.clone())
	};
	let before = title(app);
	name_notes(app);
	let retitled = title(app) != before;
	if !already || retitled {
		mark_dirty(app, doc, dirty);
		app.render();
	} else {
		// Other blocks on the same document repaint; the header is as
		// it was.
		if let Some(text) = app.files.doc(doc).and_then(|d| d.text.as_ref()) {
			let text = text.borrow();
			for other in app
				.files
				.blocks
				.iter()
				.filter(|s| s.doc == doc && s.id != id)
			{
				if let Some(&handle) = app.stage.registered::<FileHandle>(other.id) {
					handle.with_view(&mut app.ui, |ui, view| view.show(ui, Some(&text)));
				}
			}
		}
	}
}

/// Opens a link, path, or in-document anchor clicked in file block `id`.
pub(in crate::view) fn open(app: &mut Tern, id: u64, target: &OpenTarget, mods: Modifiers) {
	match target {
		OpenTarget::Path { path, line, col, .. } if path.is_empty() => {
			if let Some(line) = line {
				goto(app, id, *line, *col);
			}
		},
		OpenTarget::Path { path, line, col, fragment } => {
			let Some(file) = linked_file(app, id, path) else {
				return;
			};
			let how = if mods.alt {
				Where::Beside
			} else {
				Where::Replace(id)
			};
			let open = Open { file, line: *line, col: *col, how };
			let fragment = fragment.clone();
			open_linked(app, open, move |app, opened| {
				// A Markdown file scrolls to the heading its text names once
				// that arrives; a scene's viewpoint binds once its model view
				// parsed it.
				if let (Some(name), Some(block)) = (
					fragment,
					opened
						.block()
						.and_then(|b| app.session.pane_mut(b))
						.and_then(Pane::file_mut),
				) {
					if block.kind == Kind::Markdown {
						block.heading = Some(name);
					} else {
						block.viewpoint = Some(name);
					}
					app.render();
				}
			});
		},
		OpenTarget::Url(url) => {
			if crate::view::routed_link(app, id, url, mods, crate::view::LinkOrigin::InApp)
				|| (!mods.alt && crate::view::github::route(app, id, url))
			{
				return;
			}
			if mods.alt {
				app.session.focus(id);
				crate::view::browser::open(app, url);
			} else {
				app.system.open_url(url.clone());
			}
		},
		OpenTarget::Anchor(anchor) => {
			let Tern { ui, stage, files, .. } = app;
			if let (Some(handle), Some(text)) = (
				stage.registered::<stencil_editor::FileHandle>(id).copied(),
				files.doc_of_block(id).and_then(|d| d.text.clone()),
			) {
				handle.with_view(ui, |ui, view| view.goto_anchor(ui, &text.borrow(), anchor));
			}
		},
	}
}

/// Applies font size `px` to editor settings.
pub(in crate::view) fn set_font_size(app: &mut Tern, _id: u64, px: u16) {
	app.session.set_editor_font(px);
	app.render();
}

/// Toggles soft wrap on file block `id`.
pub(in crate::view) fn toggle_wrap(app: &mut Tern, id: u64) {
	super::editor_host::action(app, id, FileAction::ToggleWrap);
}

/// Updates heads, widgets, LSP popups, predictions, and view recording after a
/// selection change in file block `id`.
pub(in crate::view) fn selection_changed(app: &mut Tern, id: u64) {
	selection_updated(app, id);
	predict::on_selection_changed(app, id);
}

/// Updates selection-dependent UI without cancelling predictions (an edit's
/// own selection echo or a deferred reveal).
pub(in crate::view) fn selection_synced(app: &mut Tern, id: u64) {
	selection_updated(app, id);
}

/// Updates heads, widgets, LSP popups, and view recording after a selection
/// change in file block `id`.
fn selection_updated(app: &mut Tern, id: u64) {
	crate::view::stage::sync_heads(app);
	crate::view::widgets::sync(app);
	lsp::dismiss_completion_for(app, id);
	lsp::hover::dismiss_for(app, id);
	record_soon(app);
}

/// Stages a unified-diff hunk into the git index for file block `id`.
pub(in crate::view) fn stage(app: &mut Tern, id: u64, hunk: String) {
	let Some(doc) = app.files.block(id).map(|s| s.doc) else {
		return;
	};
	app.files.client.stage(doc, hunk);
	if let Some(d) = app.files.doc_mut(doc) {
		d.staging += 1;
	}
}

/// Force-click / long-press Quick Look peek for `target` at `at`.
pub(in crate::view) fn peek(
	app: &mut Tern,
	id: u64,
	target: &OpenTarget,
	at: stencil_ui::gfx::Rect,
) -> bool {
	// On the phone a long press on a path lifts Quick Look with its menu.
	if crate::view::phone::on(app)
		&& let OpenTarget::Path { path, line, .. } = target
		&& !path.is_empty()
		&& let Some(file) = linked_file(app, id, path)
	{
		return quick_look(app, file, *line, at, None);
	}
	crate::view::quicklook::open(app, id, target, at)
}

fn code_exit(_app: &mut Tern, _id: u64, _slot: u32, _exit: stencil_code::Exit) {}

/// Plays the haptic feel for a meaningful editor moment.
pub(in crate::view) fn feel(app: &mut Tern, feel: stencil_code::Feel) {
	use crate::view::touch::Haptic;
	let h = match feel {
		stencil_code::Feel::Selection => Haptic::Selection,
		stencil_code::Feel::Light => Haptic::Light,
		stencil_code::Feel::Medium => Haptic::Medium,
		stencil_code::Feel::Success => Haptic::Success,
		stencil_code::Feel::Warning => Haptic::Warning,
		stencil_code::Feel::Error => Haptic::Error,
	};
	crate::view::touch::haptic(app, h);
}

fn atom_hover(_app: &mut Tern, _id: u64, _slot: u32, _hover: Option<stencil_code::AtomHover>) {}

/// Offers an Undo toast for a bulk edit on the phone.
pub(in crate::view) fn undoable(app: &mut Tern, id: u64, slot: u32, what: stencil_code::Undoable) {
	undo::offer(app, id, slot, what);
}

/// Runs a gutter runnable target beside file block `id`.
pub(in crate::view) fn run_target(app: &mut Tern, id: u64, runnable: &stencil_code::Runnable) {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let mut cwd = file.dir();
	// For Cargo targets, walk up to the nearest crate directory holding
	// `Cargo.toml` so `cargo test` / `cargo run` executes in the right root.
	if runnable.command.starts_with("cargo ") {
		let mut dir = cwd.as_path();
		loop {
			if dir.join("Cargo.toml").is_file() {
				cwd = dir.to_path_buf();
				break;
			}
			let Some(parent) = dir.parent() else {
				break;
			};
			dir = parent;
		}
	}
	super::data::run_script(app, id, &runnable.symbol, &runnable.command, &cwd);
}

/// Flashes the read-only lock and shows the read-only toast once for block
/// `id`.
pub(in crate::view) fn refused(app: &mut Tern, id: u64) {
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return;
	};
	// Reading rendered Markdown doesn't lock the file or require Save As.
	if block.kind == Kind::Markdown
		&& block.mode == Mode::Rendered
		&& app
			.files
			.doc_of_block(id)
			.is_some_and(|d| d.read_only.is_none())
	{
		return;
	}
	if let Some(handle) = file_handle(app, id) {
		handle.with_view(&mut app.ui, |ui, view| view.flash_lock(ui));
	}
	if app.files.told.contains(&id) {
		return;
	}
	app.files.told.push(id);
	let name = block.file.name();
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!(
			"files_carly.file_code_host.name_is_read_only",
			name = stencil_i18n::Arg::display(&name)
		),
		&stencil_i18n::tr!(
			"files_carly.file_code_host.save_as_to_keep_changes_s",
			shortcut = crate::view::keymap::shown_label(&crate::view::keymap::Action::Run(
				crate::view::commands::Command::SaveAs
			))
		),
	);
}

/// Executes a Vim Ex command targeting file block `id`.
pub(in crate::view) fn vim_ex(app: &mut Tern, id: u64, cmd: stencil_vim::ExCommand) {
	use stencil_vim::ExCommand;
	match cmd {
		ExCommand::Write { path: None } => save(app, id),
		ExCommand::Write { path: Some(path) } => {
			if let Some(doc) = app.files.doc_of_block(id).map(|d| d.id) {
				let resolved = linked_file(app, id, &path)
					.map(|f| f.path)
					.unwrap_or_else(|| PathBuf::from(path));
				let version = app
					.files
					.doc(doc)
					.and_then(|d| d.text.as_ref())
					.map_or_default(|t| t.borrow().version);
				super::editor_host::save(app, id, SaveRequest {
					version,
					as_path: Some(resolved),
					ask: false,
				});
			}
		},
		ExCommand::Quit { force: true } => {
			// Changes that came while the link was down were not shown.
			if let Some(doc) = app
				.files
				.doc_of_block(id)
				.filter(|d| unsaved_in(d, &app.files.client).is_some())
				.map(|d| d.id)
			{
				app.files.client.discard(doc);
			}
			close_now(app, id);
		},
		ExCommand::Quit { force: false } => {
			crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
		},
		ExCommand::WriteQuit => {
			save(app, id);
			crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
		},
		ExCommand::Edit(path) => {
			if let Some(file) = linked_file(app, id, &path) {
				open_linked(app, Open::new(file, Where::Replace(id)), |_, _| {});
			}
		},
		ExCommand::Split { vertical, path } => {
			let target = path
				.as_deref()
				.and_then(|p| linked_file(app, id, p))
				.or_else(|| {
					app.session
						.pane(id)
						.and_then(Pane::file)
						.map(|b| b.file.clone())
				});
			if let Some(file) = target {
				let how = if vertical {
					Where::Beside
				} else {
					Where::Below
				};
				look_up(app, file, move |app, file, _| {
					open_resolved(app, Open::new(file, how), false);
				});
			}
		},
		ExCommand::SetOption(_) | ExCommand::NoHlSearch => {},
	}
	app.render();
}

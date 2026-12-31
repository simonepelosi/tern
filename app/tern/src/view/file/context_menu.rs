//! A file block's menus: its own, its location's folders, and the plugin block
//! types that open its file.

use tern_icons::Icon;
use tern_plugins::catalog::{BlockType, Entry};

use super::*;
use crate::view::{commands::Command, explorer, keymap::Action, keys, menus};

/// The file view a content menu of block `id` opened in: the block's own, or
/// the preview an Explorer block shows.
fn shown(app: &Tern, id: u64) -> Option<FileHandle> {
	file_handle(app, id).or_else(|| explorer::preview_handle(app, id))
}

/// Block `id`'s menu at viewport (`x`, `y`) for what was under the pointer
/// (`at`), as the house popover ([`crate::view::menus`]).
///
/// The `⋯` menu ([`more_items`]), the encoding and line-ending menus (the
/// `⋯` button and the encoding chip toggle theirs), the block's menu
/// ([`block_items`]), a folder crumb's ([`folder_items`]), or the content's
/// context menu: the link under the press, the edit actions that apply
/// there, the code's, then the file's ([`file_rows`]) and Close.
pub fn menu(app: &mut Tern, id: u64, x: f32, y: f32, at: &MenuContext) {
	use stencil_editor::{ContextCommand as C, encoding_entries, line_ending_entries};

	use crate::view::menus::item;
	if app.session.focus_id() != Some(id) {
		app.session.focus(id);
		app.render();
	}
	let text = app.files.doc_of_block(id).and_then(|d| d.text.clone());
	let stored = text.as_ref().map(|t| t.borrow().meta.stored);
	// The block's file; none for a note, which has no file.
	let file = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.filter(|b| !b.is_note())
		.map(|b| b.file.clone());
	// Edit action `what` on the view, with the chord `keys` spelled as
	// keybinds spell it (empty: none).
	let edit = |label: &str, icon: Icon, keys: &str, what: C| {
		let row = MenuItem::new(label).lead(icon).on_click(move |doc| {
			crate::view::defer(doc, move |app| {
				if let Some(handle) = shown(app, id) {
					stencil_editor::context_command(&mut app.ui, handle.root(), what);
				}
				app.render();
			});
		});
		if keys.is_empty() {
			row
		} else {
			row.sub(crate::view::menus::spelled(keys))
		}
	};
	// The content menus' last groups: the file's rows, then Close.
	let tail = |app: &Tern, send: bool| {
		[
			file
				.as_ref()
				.map_or_default(|file| file_rows(app, id, file, send)),
			vec![menus::close_item()],
		]
	};
	let mode = shown(app, id)
		.and_then(|h| h.view(&app.ui))
		.map(FileView::mode);
	// A command acts on the file block in front, which a preview is not.
	let is_block = file_handle(app, id).is_some();
	let (items, invoker) = match at {
		MenuContext::More { invoker } => {
			let entries = file_handle(app, id)
				.and_then(|h| h.view(&app.ui))
				.map(|v| v.more_entries(&app.ui, text.as_ref().map(|t| t.borrow()).as_deref()));
			(more_items(app, id, entries.unwrap_or_default(), file.as_ref()), *invoker)
		},
		MenuContext::Encoding { invoker } => {
			(entry_items(id, encoding_entries(stored.map(|m| m.encoding))), *invoker)
		},
		MenuContext::LineEndings => {
			(entry_items(id, line_ending_entries(stored.map(|m| m.eol))), None)
		},
		MenuContext::Text { selection, target, read_only, block, diagram } => {
			let mut link = Vec::new();
			if let Some(target) = target.clone() {
				// A path says which file it opens; a link (a URL, a heading
				// of this document) is a link.
				let (label, icon) = match &target {
					OpenTarget::Path { path, .. } => {
						let name = Path::new(path)
							.file_name()
							.map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
						(
							stencil_i18n::tr!(
								"files_carly.file_context_menu.open_name",
								name = stencil_i18n::Arg::display(&name)
							),
							Icon::Open,
						)
					},
					OpenTarget::Url(_) | OpenTarget::Anchor(_) => (
						stencil_i18n::tr!("files_carly.file_context_menu.open_link").into_owned(),
						Icon::Link,
					),
				};
				link.push(MenuItem::new(label).lead(icon).on_click(move |doc| {
					let target = target.clone();
					crate::view::defer(doc, move |app| {
						super::code_host::open(app, id, &target, Modifiers::default());
						app.render();
					});
				}));
			}
			let mut edits = Vec::new();
			if *selection && !*read_only {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.cut"),
					Icon::Scissors,
					"cmd+x",
					C::Cut,
				));
			}
			if *selection || *block {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.copy"),
					Command::Copy.icon(),
					"cmd+c",
					C::Copy,
				));
				// Rendered Markdown copies its text as it reads; its source
				// on request.
				if mode == Some(Mode::Rendered) {
					edits.push(edit(
						&stencil_i18n::tr!("core.menus.copy_as_markdown"),
						Icon::Copy,
						"",
						C::CopyMarkdown,
					));
				}
			}
			if *diagram {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.copy_image"),
					Icon::Image,
					"",
					C::CopyImage,
				));
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.copy_mermaid_source"),
					Icon::Copy,
					"",
					C::CopySource,
				));
			}
			if !*read_only {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.paste"),
					Command::Paste.icon(),
					"cmd+v",
					C::Paste,
				));
			}
			edits.push(edit(
				&stencil_i18n::tr!("files_carly.file_context_menu.select_all"),
				Icon::Selection,
				"cmd+a",
				C::SelectAll,
			));
			// The code's: the symbol under the press, then the view's.
			let mut code = lsp::symbol_actions(app, id, x, y);
			if !*read_only && code_handle(app, id).is_some() {
				code.push(item(Command::InlineAiEdit));
			}
			if *selection {
				let row = edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.use_selection_for_find"),
					Icon::Search,
					"",
					C::FindSelection,
				);
				let caps = if is_block && mode.is_some_and(|m| m.is_code() || m == Mode::Rendered) {
					keys::available_caps(app, &Action::Code(stencil_code::keys::Chord::UseSelection))
				} else {
					Vec::new()
				};
				code.push(if caps.is_empty() {
					row
				} else {
					row.sub(menus::chord_fragment(caps))
				});
				if send::snippet(app, id).is_some() {
					code.push(item(Command::SendSelectionToAgent));
				}
				if is_block && comments::available(app) {
					code.push(item(Command::CommentOnSelection));
				}
			}
			if is_block {
				code.push(item(Command::GoToLine));
				if mode.is_some_and(Mode::is_code) {
					code.push(item(Command::ToggleGitBlameGutter));
				}
			}
			// Without a selection, Send to Agent sends the file.
			let [own, close] = tail(&*app, !*selection);
			(groups([link, edits, code, own, close]), None)
		},
		MenuContext::Hex { selection } => {
			let mut edits = Vec::new();
			if *selection {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.copy"),
					Command::Copy.icon(),
					"cmd+c",
					C::Copy,
				));
			}
			edits.push(edit(
				&stencil_i18n::tr!("files_carly.file_context_menu.select_all"),
				Icon::Selection,
				"cmd+a",
				C::SelectAll,
			));
			if is_block {
				edits.push(item(Command::GoToLine));
			}
			let [own, close] = tail(&*app, false);
			(groups([edits, own, close]), None)
		},
		MenuContext::Image { pixel } => {
			let mut edits = vec![edit(
				&stencil_i18n::tr!("files_carly.file_context_menu.copy_image"),
				Icon::Copy,
				"cmd+c",
				C::CopyImage,
			)];
			if pixel.is_some() {
				edits.push(edit(
					&stencil_i18n::tr!("files_carly.file_context_menu.copy_color"),
					Icon::Image,
					"shift+cmd+c",
					C::CopyColor,
				));
			}
			if is_block {
				edits.push(item(Command::SaveAs));
			}
			let [own, close] = tail(&*app, false);
			(groups([edits, own, close]), None)
		},
		MenuContext::Block => (block_items(app, id), None),
		MenuContext::Folder(i) => (folder_items(app, id, *i), None),
	};
	match invoker {
		Some(invoker) => {
			crate::view::menus::toggle_at(app, invoker, x, y, items);
		},
		None => {
			crate::view::menus::open_at(app, x, y, items);
		},
	}
}

/// The `⋯` menu of block `id` from the editor's `entries`, its groups kept:
/// the file's own rows (Reveal, Open in Default App, Copy Path, Copy
/// Relative Path) become [`file_rows`] (Send to Agent… among them) without
/// icons, as the editor's rows have none; a row that can't be chosen now
/// (Revert to Saved without changes) is left out. `file`: the block's (none
/// for a note).
fn more_items(
	app: &Tern,
	id: u64,
	entries: Vec<stencil_editor::MenuEntry>,
	file: Option<&FileRef>,
) -> Vec<MenuItem> {
	let mut parts: Vec<Vec<MenuItem>> = vec![Vec::new()];
	let mut placed = false;
	for e in entries {
		if e.is_separator() {
			parts.push(Vec::new());
			continue;
		}
		let Some(group) = parts.last_mut() else {
			continue;
		};
		match e.action {
			Some(
				FileAction::Reveal
				| FileAction::OpenOutside
				| FileAction::CopyPath
				| FileAction::CopyRelativePath,
			) => {
				if let Some(file) = file
					&& !placed
				{
					placed = true;
					group.extend(file_rows(app, id, file, true).into_iter().map(|mut row| {
						row.lead = None;
						row
					}));
				}
			},
			Some(_) if !e.enabled => {},
			_ => group.extend(entry_items(id, vec![e])),
		}
	}
	if let Some(file) = file
		&& !placed
	{
		parts.push(
			file_rows(app, id, file, true)
				.into_iter()
				.map(|mut row| {
					row.lead = None;
					row
				})
				.collect(),
		);
	}
	groups(parts)
}

/// File block `id`'s own menu, from its header or its toolbar (VS Code's
/// editor title menu): save, the file's rows ([`file_rows`]), then its
/// place in the tab (Keep Open for a preview, the pane's split, zoom and
/// moves), Close. A note, which has no file, skips the file's rows.
pub(super) fn block_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	use crate::view::menus::item;
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return Vec::new();
	};
	let (file, preview) = (&block.file, block.preview);
	let save = vec![item(Command::Save), item(Command::SaveAs)];
	let own = if file.is_note() {
		Vec::new()
	} else {
		file_rows(app, id, file, false)
	};
	let mut place = Vec::new();
	if preview {
		place.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.file_context_menu.keep_open"))
				.lead(Icon::Pin)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						app.session.pin(id);
						app.render();
					});
				}),
		);
	}
	place.extend(menus::layout_items(app));
	groups([save, own, place, vec![menus::close_item()]])
}

/// The rows about `file`, block `id`'s, in its menus: Copy Path ›
/// (absolute, relative), Reveal in Finder (on this machine), Reveal in
/// Files, Open With › ([`open_with_menu`]: the default app, where this
/// machine can open the file, and the plugin blocks), and with `send` Send
/// to Agent….
fn file_rows(app: &Tern, id: u64, file: &FileRef, send: bool) -> Vec<MenuItem> {
	let local = crate::session::hosts::on_this_machine(file.host);
	let mut items = vec![
		MenuItem::submenu(stencil_i18n::tr!("files_carly.file_context_menu.copy_path"), vec![
			action_item(
				id,
				&stencil_i18n::tr!("files_carly.file_context_menu.absolute"),
				Icon::Copy,
				FileAction::CopyPath,
			),
			action_item(
				id,
				&stencil_i18n::tr!("files_carly.file_context_menu.relative"),
				Icon::Copy,
				FileAction::CopyRelativePath,
			),
		])
		.lead(Icon::Copy),
	];
	if local {
		items.push(action_item(
			id,
			&stencil_platform::reveal_label(),
			Icon::FolderGo,
			FileAction::Reveal,
		));
	}
	items.push(
		MenuItem::new(stencil_i18n::tr!("files_carly.file_context_menu.reveal_in_files"))
			.lead(Command::RevealActiveFile.icon())
			.sub(menus::keycaps(Command::RevealActiveFile))
			.on_click(|doc| {
				crate::view::defer(doc, |app| Command::RevealActiveFile.run(app));
			}),
	);
	let outside = (local || OPENS_COPIES).then(|| {
		action_item(
			id,
			&stencil_i18n::tr!("files_carly.file_context_menu.default_app"),
			Icon::ArrowDiag,
			FileAction::OpenOutside,
		)
	});
	items.extend(open_with_menu(app, file, outside));
	if send {
		items.push(send_item(Rc::new([send::SendPath { file: file.clone(), folder: false }])));
	}
	items
}

/// The menu of folder crumb `i` of file block `id`'s location (as a folder
/// in an IDE's navigation bar or Finder's path bar): a shell there (one
/// row: a new tab, a split), the folder's paths, where else to see it.
pub(super) fn folder_items(app: &mut Tern, id: u64, i: usize) -> Vec<MenuItem> {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return Vec::new();
	};
	let Some(dir) = app.crumbs.trail(&file).into_iter().nth(i).map(|s| s.path) else {
		return Vec::new();
	};
	let copy = |label: &str, text: String| {
		MenuItem::new(label).lead(Icon::Copy).on_click(move |doc| {
			let text = text.clone();
			crate::view::defer(doc, move |app| copy_text(app, &text));
		})
	};
	let mut shell = Vec::new();
	// A shell starts on the current space's host, which knows no remote
	// `~` spelling.
	if file.host == app.session.current_host() && dir.is_absolute() {
		let (tab, split) = (dir.clone(), dir.clone());
		shell.push(menus::icon_row(
			stencil_i18n::tr!("files_carly.file_context_menu.terminal_here"),
			Icon::Terminal,
			vec![
				menus::RowButton {
					icon:  Command::NewTab.icon(),
					title: stencil_i18n::tr!("files_carly.file_context_menu.new_tab_here").into_owned(),
					on:    false,
					run:   Rc::new(move |app: &mut Tern| {
						app.session.new_tab_in(tab.clone());
						app.render();
					}),
				},
				menus::RowButton {
					icon:  Icon::Split,
					title: stencil_i18n::tr!("files_carly.file_context_menu.split_here").into_owned(),
					on:    false,
					run:   Rc::new(move |app: &mut Tern| {
						app.session
							.split_in(crate::layout::Axis::Row, split.clone());
						app.render();
					}),
				},
			],
		));
	}
	let absolute = dir.to_string_lossy().into_owned();
	let relative = dir
		.strip_prefix(relative_base(app, &file))
		.ok()
		.filter(|rel| !rel.as_os_str().is_empty())
		.map(|rel| rel.to_string_lossy().into_owned());
	let mut places = vec![match relative {
		Some(relative) => {
			MenuItem::submenu(stencil_i18n::tr!("files_carly.file_context_menu.copy_path"), vec![
				copy(&stencil_i18n::tr!("files_carly.file_context_menu.absolute"), absolute),
				copy(&stencil_i18n::tr!("files_carly.file_context_menu.relative"), relative),
			])
			.lead(Icon::Copy)
		},
		None => copy(&stencil_i18n::tr!("files_carly.file_context_menu.copy_path"), absolute),
	}];
	if crate::session::hosts::on_this_machine(file.host) {
		let shown = dir.clone();
		places.push(
			MenuItem::new(stencil_platform::reveal_label())
				.lead(Icon::FolderGo)
				.on_click(move |doc| {
					let shown = shown.clone();
					crate::view::defer(doc, move |app| app.system.reveal_path(shown));
				}),
		);
	}
	let folder = FileRef { host: file.host, path: dir };
	places.push(
		MenuItem::new(stencil_i18n::tr!("files_carly.file_context_menu.reveal_in_files"))
			.lead(Command::RevealActiveFile.icon())
			.on_click(move |doc| {
				let folder = folder.clone();
				crate::view::defer(doc, move |app| crate::view::files::open_dir(app, &folder));
			}),
	);
	groups([shell, places])
}

/// `parts` as one menu's rows: a separator between two groups, none for an
/// empty one.
pub(in crate::view) fn groups(parts: impl IntoIterator<Item = Vec<MenuItem>>) -> Vec<MenuItem> {
	let mut items = Vec::new();
	for part in parts {
		if part.is_empty() {
			continue;
		}
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		items.extend(part);
	}
	items
}

/// Row `label` with icon `icon` running file action `what` on block `id`,
/// with the keys of the command doing the same ([`command_of`]).
pub(super) fn action_item(id: u64, label: &str, icon: Icon, what: FileAction) -> MenuItem {
	let row = MenuItem::new(label).lead(icon).on_click(move |doc| {
		crate::view::defer(doc, move |app| action(app, id, what));
	});
	match command_of(what) {
		Some(command) => row.sub(menus::keycaps(command)),
		None => row,
	}
}

/// The Open With submenu of `file`: `outside` (its Default App row, where
/// this machine can open the file), then a row per plugin block type
/// opening it ([`openers`]), with the block type's icon (a puzzle piece
/// when it resolves to none); none without either.
pub(in crate::view) fn open_with_menu(
	app: &Tern,
	file: &FileRef,
	outside: Option<MenuItem>,
) -> Option<MenuItem> {
	let mut rows: Vec<MenuItem> = outside.into_iter().collect();
	for (i, (_, block)) in openers(app, file).into_iter().enumerate() {
		let file = file.clone();
		rows.push(
			MenuItem::new(block.localized_title())
				.lead(tern_surface::icons::resolve(&block.icon).unwrap_or_else(|| Icon::Puzzle.any()))
				.on_click(move |doc| {
					let file = file.clone();
					crate::view::defer(doc, move |app| open_with(app, &file, i));
				}),
		);
	}
	(!rows.is_empty()).then(|| {
		MenuItem::submenu(stencil_i18n::tr!("files_carly.file_context_menu.open_with"), rows)
			.lead(Icon::Open)
	})
}

/// "Send to Agent…" keeps the paths selected when the menu opened.
pub(in crate::view) fn send_item(paths: Rc<[send::SendPath]>) -> MenuItem {
	MenuItem::new(stencil_i18n::tr!("files_carly.file_context_menu.send_to_agent"))
		.lead(Icon::Send)
		.on_click(move |doc| {
			let paths = paths.clone();
			crate::view::defer(doc, move |app| send::send_paths(app, paths));
		})
}

/// What Copy Relative Path copies `file`'s paths relative to: the focused
/// shell's directory, else the file's checkout, else its folder.
pub(super) fn relative_base(app: &Tern, file: &FileRef) -> PathBuf {
	app.session
		.focused()
		.filter(|p| p.file().is_none())
		.map(|p| p.dir.path.clone())
		.or_else(|| crate::gitinfo::root_of(&file.path))
		.unwrap_or_else(|| file.dir())
}

/// The rows of the editor's menu `entries` for block `id`: each runs its
/// [`FileAction`] and shows the keys of the command doing the same
/// ([`command_of`]).
pub(super) fn entry_items(id: u64, entries: Vec<stencil_editor::MenuEntry>) -> Vec<MenuItem> {
	entries
		.into_iter()
		.map(|e| {
			let Some(what) = e.action else {
				return if e.is_separator() {
					MenuItem::separator()
				} else {
					MenuItem::submenu(e.label, entry_items(id, e.sub))
				};
			};
			let mut row = MenuItem::new(e.label)
				.disabled(!e.enabled)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| action(app, id, what));
				});
			if let Some(command) = command_of(what) {
				row = row.sub(crate::view::menus::keycaps(command));
			}
			if e.radio {
				row.radio(e.checked)
			} else if e.checked {
				row.checked(true)
			} else {
				row
			}
		})
		.collect()
}

/// The command doing what `⋯` menu action `what` does, whose keys its row
/// shows.
pub(super) const fn command_of(what: FileAction) -> Option<crate::view::commands::Command> {
	use crate::view::commands::Command;
	Some(match what {
		FileAction::Save => Command::Save,
		FileAction::SaveAs => Command::SaveAs,
		FileAction::Revert => Command::Revert,
		FileAction::ToggleWrap => Command::ToggleWrap,
		FileAction::Reveal => Command::RevealFile,
		FileAction::OpenOutside => Command::OpenFileOutside,
		FileAction::CopyPath => Command::CopyFilePath,
		FileAction::CopyRelativePath => Command::CopyRelativePath,
		_ => return None,
	})
}

/// The plugin block types that open `file` (its Open With › rows), as
/// (plugin, block): those of the Ready plugins on its host whose `files`
/// globs match its name. None for a file on a host other than the current
/// space's, where the block would start.
fn openers<'a>(app: &'a Tern, file: &FileRef) -> Vec<(&'a Entry, &'a BlockType)> {
	if file.host != app.session.current_host() {
		return Vec::new();
	}
	let Some(name) = file.path.file_name().map(|n| n.to_string_lossy()) else {
		return Vec::new();
	};
	app.session
		.host(file.host)
		.map_or_default(|h| h.plugins.catalog.openers(&name))
}

/// Opens `file` in its `i`th [`openers`] block type, beside the focused
/// pane in the file's folder (an Open With › row).
fn open_with(app: &mut Tern, file: &FileRef, i: usize) {
	let Some((entry, block)) = openers(app, file).into_iter().nth(i) else {
		return;
	};
	let kind = format!("{}.{}", entry.id, block.id);
	let path = file.path.to_string_lossy().into_owned();
	let dir = file.path.parent().map(Path::to_path_buf);
	app.session
		.new_plugin_block(file.host, &kind, vec![path], dir, Where::Beside);
	app.render();
}

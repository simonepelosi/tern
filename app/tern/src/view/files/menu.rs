//! The Files pane's context menus, as the house popover
//! ([`crate::view::menus`]): a row's (file, folder or several items), the
//! empty area's and the header ⋯ button's (with Sort By).

use std::rc::Rc;

use stencil_kit::MenuItem;
use stencil_ui::NodeId;
use tern_icons::Icon;

use super::{
	Tern,
	file::{FileRef, Where, send::SendPath},
	input, ops,
};
use crate::{
	filetree::{self, RootKey},
	session::hosts,
	settings::{FileTreeSettings, FilesLayout, FilesSort},
	view::{commands::Command, menus},
};

/// What the menu's rows act on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
	/// One file.
	File,
	/// One folder.
	Folder,
	/// Several entries (`true`: all files).
	Many(bool),
}

/// Row `label` with icon `icon` and the chord `keys` as keybinds spell it
/// (`alt+cmd+enter`; empty: none), running `run`.
fn row(label: &str, icon: Icon, keys: &str, run: impl Fn(&mut Tern) + 'static) -> MenuItem {
	let run = Rc::new(run);
	let row = MenuItem::new(label).lead(icon).on_click(move |doc| {
		let run = run.clone();
		crate::view::defer(doc, move |app| run(app));
	});
	if keys.is_empty() {
		row
	} else {
		row.sub(menus::spelled(keys))
	}
}

/// A button of an [`menus::icon_row`]: icon `icon`, named `label` with the
/// chord `keys` as keybinds spell it (empty: none), running `run`.
fn button(
	label: &str,
	icon: Icon,
	keys: &str,
	run: impl Fn(&mut Tern) + 'static,
) -> menus::RowButton {
	let title = if keys.is_empty() {
		label.to_owned()
	} else {
		format!("{label}  {}", crate::view::keymap::chord_label(keys))
	};
	menus::RowButton { icon, title, on: false, run: Rc::new(run) }
}

/// Copy Path › (`Paths` for several entries): absolute, relative to the
/// root.
fn copy_path_menu(many: bool) -> MenuItem {
	MenuItem::submenu(
		stencil_i18n::tr!(
			"files_carly.files_menu.many_select_true_copy_paths_other_copy_path",
			many = many
		),
		vec![
			row(
				&stencil_i18n::tr!("files_carly.file_context_menu.absolute"),
				Icon::Copy,
				"alt+cmd+c",
				|app| ops::copy_paths(app, false),
			),
			row(
				&stencil_i18n::tr!("files_carly.file_context_menu.relative"),
				Icon::Copy,
				"alt+shift+cmd+c",
				|app| ops::copy_paths(app, true),
			),
		],
	)
	.lead(Icon::Copy)
}

/// Reveal in Finder, or the platform's file manager (local roots only).
fn reveal_row() -> MenuItem {
	row(&stencil_platform::reveal_label(), Icon::FolderGo, "alt+cmd+r", ops::reveal_in_finder)
}

/// Whether the shown root is on this Mac.
fn local(app: &Tern) -> bool {
	app.session
		.files
		.root()
		.is_some_and(|r| r.key.host == hosts::LOCAL)
}

/// Whether ⌘V has something to paste into this root.
fn can_paste(app: &Tern) -> bool {
	let host = app.session.files.root().map(|r| r.key.host);
	app.session
		.files
		.cut
		.as_ref()
		.is_some_and(|(h, _)| Some(*h) == host)
		|| ops::has_copied(app, host)
}

/// The row menu for the selection (the pressed row is selected by now), in
/// groups: open (a file's, every selected file's) or make (a folder's: new
/// entries, a shell there, find), a folder's tree (expand, collapse, pin),
/// hand off (send, insert, copy paths, reveal, transfer), edit (reorder,
/// rename, duplicate, cut, copy, paste), then Move to Trash. Rows that don't
/// apply (Insert Path without a terminal, Paste with nothing copied) are
/// left out.
pub fn rows(app: &mut Tern, x: f32, y: f32) {
	let Some(root) = app.session.files.root() else {
		return;
	};
	let rows = filetree::top_most(root);
	let (_, flat, sel) = root.shown();
	let include_children = !rows.is_empty() && sel.len() > rows.len();
	let rows = if rows.is_empty() {
		input::cursor(app).into_iter().collect()
	} else {
		rows
	};
	// Sending a folder sends no contents. Include explicitly selected children
	// in tree order, but keep the other actions on the top-most rows.
	let send_path = |i| {
		let (host, path, folder) = super::row_path(app, i)?;
		Some(SendPath { file: FileRef { host, path }, folder })
	};
	let paths: Rc<[SendPath]> = if include_children {
		flat
			.rows()
			.iter()
			.enumerate()
			.filter(|(_, row)| sel.contains(&row.tail))
			.filter_map(|(i, _)| send_path(i))
			.collect()
	} else {
		rows.iter().copied().filter_map(send_path).collect()
	};
	let target = match paths.first() {
		None => return area(app, x, y),
		Some(_) if rows.len() > 1 => Target::Many(paths.iter().all(|p| !p.folder)),
		Some(path) if path.folder => Target::Folder,
		Some(_) => Target::File,
	};
	let local = local(app);
	let paste = can_paste(app);
	let terminal = app
		.session
		.focused()
		.is_some_and(|p| p.term.is_some() && p.file().is_none());
	let one = !matches!(target, Target::Many(_));
	let mut head = Vec::new();
	let mut folder = Vec::new();
	let mut hand = Vec::new();
	if let Target::Many(_) = target {
		head.push(MenuItem::section(stencil_i18n::tr!(
			"files_carly.files_menu.n_items",
			count = rows.len()
		)));
	}
	match target {
		Target::File | Target::Many(true) => {
			head.extend([
				row(&stencil_i18n::tr!("files_carly.files_menu.open"), Icon::File, "enter", |app| {
					input::open_selection(app, Where::Default, true);
				}),
				menus::icon_row(
					stencil_i18n::tr!("files_carly.files_menu.open_in"),
					Icon::Columns,
					vec![
						button(
							&stencil_i18n::tr!("files_carly.files_menu.open_to_the_side"),
							Icon::Split,
							"cmd+enter",
							|app| {
								input::open_selection(app, Where::Beside, true);
							},
						),
						button(
							&stencil_i18n::tr!("files_carly.files_menu.open_in_new_tab"),
							Command::NewTab.icon(),
							"alt+cmd+enter",
							|app| {
								input::open_selection(app, Where::Tab, true);
							},
						),
					],
				),
			]);
			if let [SendPath { file, .. }] = &*paths {
				let outside = local.then(|| {
					let path = file.path.clone();
					row(
						&stencil_i18n::tr!("files_carly.file_context_menu.default_app"),
						Icon::ArrowDiag,
						"",
						move |app| {
							app.system.open_path(path.clone());
						},
					)
				});
				head.extend(super::file::open_with_menu(app, file, outside));
			}
		},
		Target::Folder => {
			let open = rows.first().is_some_and(|&i| {
				app.session.files.root().is_some_and(|root| {
					let (tree, flat, _) = root.shown();
					flat.get(i).is_some_and(|r| tree.is_open(r.tail))
				})
			});
			let mut shell = vec![
				button(
					&stencil_i18n::tr!("files_carly.files_menu.new_tab_here"),
					Command::NewTab.icon(),
					"cmd+t",
					ops::new_tab_here,
				),
				button(
					&stencil_i18n::tr!("files_carly.files_menu.split_here"),
					Icon::Split,
					"",
					ops::split_here,
				),
			];
			if terminal {
				shell.push(button(
					&stencil_i18n::tr!("files_carly.files_menu.cd_here"),
					Icon::FolderGo,
					"shift+enter",
					ops::cd_here,
				));
			}
			head.extend([
				new_row(ops::Destination::Cursor),
				menus::icon_row(
					stencil_i18n::tr!("files_carly.file_context_menu.terminal_here"),
					Icon::Terminal,
					shell,
				),
				row(
					&stencil_i18n::tr!("files_carly.files_menu.find_in_folder"),
					Icon::Search,
					"",
					find_in_folder,
				),
			]);
			folder.push(row(
				&stencil_i18n::tr!("files_carly.files_menu.expand_all"),
				Icon::Unfold,
				"alt+right",
				|app| fold(app, true),
			));
			if open {
				folder.push(row(
					&stencil_i18n::tr!("files_carly.files_menu.collapse"),
					Icon::FolderMinus,
					"alt+left",
					|app| fold(app, false),
				));
			}
			folder.push(row(
				&stencil_i18n::tr!("files_carly.files_menu.pin_as_root"),
				Icon::Pin,
				"",
				pin_here,
			));
		},
		Target::Many(false) => {},
	}
	hand.push(super::file::send_item(paths));
	if terminal && target != Target::Folder {
		let label = if one {
			stencil_i18n::tr!("files_carly.files_menu.insert_path")
		} else {
			stencil_i18n::tr!("files_carly.files_menu.insert_paths")
		};
		hand.push(row(&label, Icon::PathInsert, "alt+enter", ops::insert_paths));
	}
	hand.push(copy_path_menu(!one));
	if local {
		hand.push(reveal_row());
	}
	#[cfg(desktop)]
	if !local && target == Target::Folder {
		hand.push(row(
			&stencil_i18n::tr!("files_carly.files_menu.upload_files"),
			Icon::ArrowUp,
			"",
			|app| ops::upload_files(app, true),
		));
	}
	#[cfg(desktop)]
	let download = !local;
	#[cfg(wasm)]
	let download = ops::can_download(app);
	#[cfg(any(desktop, wasm))]
	if download {
		hand.push(row(
			&stencil_i18n::tr!("files_carly.files_menu.download"),
			Icon::Download,
			"",
			ops::download,
		));
	}
	let mut edit = Vec::new();
	if super::order::manual(app) {
		let mut steps = Vec::new();
		if super::order::can_move(app, false) {
			steps.push(button(
				&stencil_i18n::tr!("files_carly.files_menu.move_up"),
				Icon::ArrowUp,
				"shift+cmd+up",
				|app| super::order::move_selection(app, false),
			));
		}
		if super::order::can_move(app, true) {
			steps.push(button(
				&stencil_i18n::tr!("files_carly.files_menu.move_down"),
				Icon::ArrowDown,
				"shift+cmd+down",
				|app| super::order::move_selection(app, true),
			));
		}
		if !steps.is_empty() {
			edit.push(menus::icon_row(stencil_i18n::tr!("core.menus.move"), Icon::Grip, steps));
		}
	}
	if one {
		edit.push(row(
			&stencil_i18n::tr!("files_carly.files_menu.rename"),
			Command::Rename.icon(),
			"f2",
			ops::rename_cursor,
		));
	}
	edit.extend([
		row(&stencil_i18n::tr!("files_carly.files_menu.duplicate"), Icon::Stack, "", ops::duplicate),
		row(&stencil_i18n::tr!("files_carly.files_menu.cut"), Icon::Scissors, "cmd+x", |app| {
			ops::copy(app, true);
		}),
		row(
			&stencil_i18n::tr!("files_carly.files_menu.copy"),
			Command::Copy.icon(),
			"cmd+c",
			|app| ops::copy(app, false),
		),
	]);
	if paste && one {
		edit.push(row(
			&stencil_i18n::tr!("files_carly.files_menu.paste"),
			Command::Paste.icon(),
			"cmd+v",
			|app| ops::paste(app, ops::Destination::Cursor),
		));
	}
	let trash = vec![
		row(
			&stencil_i18n::tr!("files_carly.files_menu.move_to_trash"),
			Icon::Trash,
			"cmd+backspace",
			ops::trash_selection,
		)
		.danger(),
	];
	let items = super::file::groups([head, folder, hand, edit, trash]);
	menus::open_at(app, x, y, items);
}

/// New: a file and a folder, one row.
fn new_row(dest: ops::Destination) -> MenuItem {
	menus::icon_row(stencil_i18n::tr!("files_carly.file_context_menu.new"), Icon::Plus, vec![
		button(
			&stencil_i18n::tr!("files_carly.files_menu.new_file"),
			Icon::FilePlus,
			"cmd+n",
			move |app| ops::new_entry(app, false, dest),
		),
		button(
			&stencil_i18n::tr!("files_carly.files_menu.new_folder"),
			Icon::FolderPlus,
			"shift+cmd+n",
			move |app| ops::new_entry(app, true, dest),
		),
	])
}

/// The empty area's menu.
pub fn area(app: &mut Tern, x: f32, y: f32) {
	let items = general(app, ops::Destination::Root);
	menus::open_at(app, x, y, items);
}

/// The header ⋯ button's menu (the empty area's) under the button
/// `button`, which toggles it.
pub fn more(app: &mut Tern, button: NodeId) {
	let items = general(app, ops::Destination::Cursor);
	menus::toggle_below(app, button, items);
}

/// New (file, folder) · Paste · Collapse all · Pin/Follow · Open folder… ·
/// Sort By › and the view toggles · Reveal root in Finder (Upload Files…
/// on another host). Without a root only Open folder… and the view.
fn general(app: &Tern, dest: ops::Destination) -> Vec<MenuItem> {
	let s = &app.session.settings.file_tree;
	let pinned = app
		.session
		.tab()
		.is_some_and(|t| app.session.files.pins.contains_key(&t.id));
	let has_root = app.session.files.root().is_some();
	let pin = if pinned {
		stencil_i18n::tr!("files_carly.files_menu.follow_focused_block")
	} else {
		stencil_i18n::tr!("files_carly.files_menu.pin_this_folder")
	};
	let mut make = Vec::new();
	let mut tree = Vec::new();
	if has_root {
		make.push(new_row(dest));
		if can_paste(app) {
			make.push(row(
				&stencil_i18n::tr!("files_carly.files_menu.paste"),
				Command::Paste.icon(),
				"cmd+v",
				move |app| ops::paste(app, dest),
			));
		}
		tree.extend([
			row(
				&stencil_i18n::tr!("files_carly.files_menu.collapse_all"),
				Icon::FolderMinus,
				"cmd+left",
				super::collapse_all,
			),
			row(&pin, Icon::Pin, "", super::toggle_pin),
		]);
	}
	tree.push(row(
		&stencil_i18n::tr!("files_carly.files_menu.open_folder"),
		Icon::FolderGo,
		"",
		super::open_folder,
	));
	let view = vec![
		MenuItem::submenu(
			stencil_i18n::tr!("files_carly.files_menu.sort_by"),
			sort_rows(app.session.window_chrome().files),
		)
		.lead(Icon::ListOrdered),
		row(
			&stencil_i18n::tr!("files_carly.files_menu.show_hidden_files"),
			Icon::EyeOff,
			"shift+cmd+.",
			|app| {
				toggle(app, |s| s.hidden = !s.hidden);
			},
		)
		.checked(s.hidden),
		row(
			&stencil_i18n::tr!("files_carly.files_menu.show_ignored_files"),
			Icon::FunnelX,
			"",
			|app| {
				toggle(app, |s| s.ignored = !s.ignored);
			},
		)
		.checked(s.ignored),
		row(
			&stencil_i18n::tr!("files_carly.files_menu.search_ignored_files"),
			Icon::Search,
			"",
			|app| {
				toggle(app, |s| s.search_ignored = !s.search_ignored);
			},
		)
		.checked(s.search_ignored),
		row(&stencil_i18n::tr!("files_carly.files_menu.compact_folders"), Icon::Folder, "", |app| {
			toggle(app, |s| s.compact = !s.compact);
		})
		.checked(s.compact),
		row(&stencil_i18n::tr!("files_carly.files_menu.reveal_active_file"), Icon::Eye, "", |app| {
			toggle(app, |s| s.reveal = !s.reveal);
		})
		.checked(s.reveal),
		row(&stencil_i18n::tr!("files_carly.files_menu.view_tabs"), Icon::Layers, "", |app| {
			toggle(app, |s| s.view_tabs = !s.view_tabs);
		})
		.checked(s.view_tabs),
	];
	let mut place = Vec::new();
	if has_root && local(app) {
		place.push(row(
			&stencil_platform::in_file_manager_label(&stencil_i18n::tr!(
				"files_carly.files_menu.reveal_root"
			)),
			Icon::FolderGo,
			"",
			reveal_root,
		));
	} else if has_root {
		#[cfg(desktop)]
		place.push(row(
			&stencil_i18n::tr!("files_carly.files_menu.upload_files"),
			Icon::ArrowUp,
			"",
			|app| ops::upload_files(app, false),
		));
	}
	super::file::groups([make, tree, view, place])
}

/// Sort By: the keys, then the direction (none for a manual order). Picking
/// a date shows the newest first, a name A first.
fn sort_rows(shown: FilesLayout) -> Vec<MenuItem> {
	let key = |label: std::borrow::Cow<'static, str>, icon: Icon, sort: FilesSort| {
		row(&label, icon, "", move |app| {
			app.change_chrome(|c| {
				if c.files.sort != sort {
					c.files.sort = sort;
					c.files.descending = matches!(sort, FilesSort::Modified | FilesSort::Created);
				}
			});
			app.render();
		})
		.checked(shown.sort == sort)
	};
	let manual = shown.sort == FilesSort::Manual;
	let direction = |label: std::borrow::Cow<'static, str>, icon: Icon, descending: bool| {
		row(&label, icon, "", move |app| {
			app.change_chrome(|c| c.files.descending = descending);
			app.render();
		})
		.checked(!manual && shown.descending == descending)
		.disabled(manual)
	};
	vec![
		key(stencil_i18n::tr!("files_carly.files_menu.sort_name"), Icon::Type, FilesSort::Name),
		key(
			stencil_i18n::tr!("files_carly.files_menu.sort_modified"),
			Icon::Clock,
			FilesSort::Modified,
		),
		key(
			stencil_i18n::tr!("files_carly.files_menu.sort_created"),
			Icon::Calendar,
			FilesSort::Created,
		),
		key(stencil_i18n::tr!("files_carly.files_menu.sort_manual"), Icon::Grip, FilesSort::Manual),
		MenuItem::separator(),
		direction(stencil_i18n::tr!("files_carly.files_menu.sort_ascending"), Icon::ArrowUp, false),
		direction(stencil_i18n::tr!("files_carly.files_menu.sort_descending"), Icon::ArrowDown, true),
	]
}

/// Flips a view setting and saves it (the sync rebuilds the rows).
fn toggle(app: &mut Tern, flip: impl FnOnce(&mut FileTreeSettings)) {
	flip(&mut app.session.settings.file_tree);
	app.session.save_settings();
	app.render();
}

/// Expand All (`expand`: opens the cursor folder deep, re-opening an open
/// one deep) or Collapse.
fn fold(app: &mut Tern, expand: bool) {
	let Some(i) = input::cursor(app) else {
		return;
	};
	let open = app.session.files.root().is_some_and(|r| {
		let (tree, flat, _) = r.shown();
		flat.get(i).is_some_and(|row| tree.is_open(row.tail))
	});
	if expand && open {
		input::toggle_row(app, i, false);
	}
	if expand || open {
		input::toggle_row(app, i, expand);
	}
}

/// Pin as Root: the cursor folder becomes the pinned root.
fn pin_here(app: &mut Tern) {
	if let Some((host, path, true)) = input::cursor(app).and_then(|i| super::row_path(app, i)) {
		filetree::pin(&mut app.session, Some(RootKey { host, path }));
		app.render();
	}
}

/// Find in Folder…: the project search pinned to the cursor folder.
fn find_in_folder(app: &mut Tern) {
	if let Some((host, path, true)) = input::cursor(app).and_then(|i| super::row_path(app, i)) {
		crate::view::search::open_folder(app, host, path);
	}
}

/// Reveal Root in Finder (local roots only).
fn reveal_root(app: &mut Tern) {
	let root = app
		.session
		.files
		.root()
		.filter(|r| r.key.host == hosts::LOCAL)
		.map(|r| r.key.path.clone());
	if let Some(path) = root {
		app.system.reveal_path(path);
	}
}

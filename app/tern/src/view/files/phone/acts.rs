//! What the page does with files: its menus, the thumb zone, the long
//! press, selecting, moving, creating, renaming and deleting
//! (files-browse-07 to -12).
//!
//! - **The title menu** chooses the tree and how it shows (Follow the Tab again
//!   when a folder is pinned, Open Folder…, Hosts…, hidden and ignored files,
//!   the sort, Refresh); **⋯** acts on the folder (New Tab Here, cd Here over a
//!   terminal, Split Here, Pin as Root unless it is the pinned root, Copy Path,
//!   Share…, Select); **+** makes something (New File, New Folder, Paste).
//! - **The long press** lifts the row: the page dims and blurs under a preview
//!   (a file's head with its changes marked, a folder's first entries) and the
//!   whole menu (`div.fb-lift`), a medium impact as it lifts.
//! - **Select** puts checks on the rows and the count in the title; the thumb
//!   zone becomes Insert · Copy paths · Share · Move · Delete.
//! - **Move…** is a folder picker sheet ([`super::super::super::phone_sheet`]):
//!   folders only, the moving ones dimmed, Move here and New Folder.
//! - **New** is a short sheet over the keyboard: File | Folder, the name, and
//!   where it goes, a path that opens the same picker.
//! - **Rename** happens in the row: the name becomes the field with its stem
//!   selected; a taken name is said under the row and Done dims until it is
//!   free.
//! - **Delete** asks nothing: the row folds away and an Undo toast rises
//!   (`ops::toast` on the phone); a host without a Trash asks first.

use std::path::PathBuf;

use stencil_files::{
	model::Load,
	ops::{Op, validate_name},
};
use stencil_kit::{MenuItem, Segmented, SegmentedAction};
use stencil_ui::{Document, Key, NodeId, RetainedComponent, Tag, ui};
use stencil_window::ClipboardData;
use tern_icons::Icon;

type SegmentedBar = Segmented<()>;

use super::{Over, Sort, gesture::Target, rows};
use crate::{
	filetree::{self, RootKey},
	session::{file::FileRef, hosts},
	view::{
		Tern, file, menus,
		phone_sheet::{self, Detent, Dismiss, Spec},
		touch::{self, Haptic},
	},
};

/// The row being renamed.
pub struct Rename {
	/// Its entry.
	pub rel:     Vec<u8>,
	/// What is typed.
	pub value:   String,
	/// Validation problem (`Some("taken")` or message), `None` when free.
	pub problem: Option<String>,
	/// A folder.
	pub dir:     bool,
}

impl Rename {
	/// Whether the current typed name is valid and free.
	pub const fn is_ok(&self) -> bool {
		self.problem.is_none()
	}
}

/// The lift: the long-pressed row's preview and menu.
pub struct Lift {
	/// `div.fb-lift`.
	root:    NodeId,
	/// The menu.
	menu:    NodeId,
	/// Copy Path has replaced the actions with its submenu.
	copying: bool,
}

/// The folder picker sheet: what it moves (none: it chooses where a new
/// entry goes) and the folder it shows.
pub struct Picker {
	/// What moves.
	moving: Vec<Vec<u8>>,
	/// The folder shown (root-relative).
	dir:    Vec<u8>,
	/// Its body container inside `parts.page`.
	host:   NodeId,
}

/// The New sheet's draft.
pub(super) struct Draft {
	/// A folder.
	dir:         bool,
	/// Where (root-relative).
	into:        Vec<u8>,
	/// The draft's retained form and any destination page above it.
	form:        NodeId,
	destination: Option<(NodeId, Vec<u8>)>,
}

// ---------------------------------------------------------------- the menus

/// The title menu: which tree and how to show it.
pub fn title_menu(app: &mut Tern, anchor: NodeId) {
	let p = &app.tree.phone;
	if p.over != Over::Folder || p.picked.is_some() {
		return;
	}
	let s = &app.session.settings.file_tree;
	let (hidden, ignored) = (s.hidden, s.ignored);
	let sort = p.sort;
	let pinned = app
		.session
		.tab()
		.is_some_and(|t| app.session.files.pins.contains_key(&t.id));
	let local = app
		.session
		.files
		.root()
		.is_some_and(|r| hosts::on_this_machine(r.key.host));
	let mut items = Vec::new();
	// A pinned tree can go back to following the tab (Pin as Root, in ⋯,
	// pins one).
	if pinned {
		items.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.follow_the_tab"))
				.lead(Icon::Eye)
				.on_click(|doc| {
					crate::view::defer(doc, |app| {
						filetree::pin(&mut app.session, None);
						app.render();
					});
				}),
		);
	}
	if local {
		items.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.open_folder"))
				.lead(Icon::FolderGo)
				.on_click(|doc| crate::view::defer(doc, super::super::open_folder)),
		);
	}
	items.extend([
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.hosts"))
			.lead(Icon::Server)
			.on_click(|doc| {
				crate::view::defer(doc, |app| crate::view::commands::Command::SwitchHost.run(app));
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.show_hidden_files"))
			.lead(Icon::EyeOff)
			.checked(hidden)
			.on_click(|doc| {
				crate::view::defer(doc, |app| view_toggle(app, |s| s.hidden = !s.hidden));
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.show_ignored_files"))
			.lead(Icon::FunnelX)
			.checked(ignored)
			.on_click(|doc| {
				crate::view::defer(doc, |app| view_toggle(app, |s| s.ignored = !s.ignored));
			}),
		MenuItem::separator(),
	]);
	for (label, by) in [
		(stencil_i18n::tr!("files_carly.files_phone_acts.sort_by_name"), Sort::Name),
		(stencil_i18n::tr!("files_carly.files_phone_acts.sort_by_kind"), Sort::Kind),
		(stencil_i18n::tr!("files_carly.files_phone_acts.changes_first"), Sort::Changes),
	] {
		items.push(
			MenuItem::new(label)
				.checked(sort == by)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						touch::haptic(app, Haptic::Selection);
						app.tree.phone.sort = by;
						app.render();
					});
				}),
		);
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.refresh"))
			.lead(Icon::Refresh)
			.on_click(|doc| crate::view::defer(doc, refresh)),
	]);
	menus::toggle_below(app, anchor, items);
}

/// Flips a view setting and saves it (the rows rebuild).
fn view_toggle(app: &mut Tern, flip: impl FnOnce(&mut crate::settings::FileTreeSettings)) {
	touch::haptic(app, Haptic::Selection);
	flip(&mut app.session.settings.file_tree);
	app.session.save_settings();
	app.render();
}

/// Lists the folder again and re-reads git status.
fn refresh(app: &mut Tern) {
	if let Some(node) = folder_node(app) {
		app.session
			.files
			.list(node, stencil_files::proto::Prio::Reveal);
	}
	filetree::refresh_status(&app.session);
	app.render();
}

/// The shown folder's node.
fn folder_node(app: &Tern) -> Option<stencil_files::model::NodeIx> {
	let root = app.session.files.root()?;
	let dir = &app.tree.phone.dir;
	if dir.is_empty() {
		Some(root.tree.root())
	} else {
		root.tree.resolve(dir)
	}
}

/// The shown folder's absolute path and host.
fn folder(app: &Tern) -> Option<(hosts::HostId, PathBuf)> {
	super::abs(app, &app.tree.phone.dir)
}

/// ⋯: what to do with this folder; cd Here only over a terminal, Pin as
/// Root only where the folder isn't the pinned root already.
pub fn folder_menu(app: &mut Tern, anchor: NodeId) {
	let Some((host, dir)) = folder(app) else {
		return;
	};
	let shell = terminal(app).is_some();
	let root = app
		.session
		.tab()
		.and_then(|t| app.session.files.pins.get(&t.id))
		.is_some_and(|k| k.host == host && k.path == dir);
	let d1 = dir.clone();
	let d2 = dir.clone();
	let d3 = dir.clone();
	let d4 = dir.clone();
	let d5 = dir.clone();
	let mut items = vec![
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.new_tab_here"))
			.lead(Icon::Plus)
			.on_click(move |doc| {
				let d = d1.clone();
				crate::view::defer(doc, move |app| {
					super::close(app);
					app.session.new_tab_in(d);
					app.render();
				});
			}),
	];
	if shell {
		items.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.cd_here"))
				.lead(Icon::Terminal)
				.on_click(move |doc| {
					let d = d2.clone();
					crate::view::defer(doc, move |app| cd(app, &d));
				}),
		);
	}
	items.push(
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.split_here"))
			.lead(Icon::Split)
			.on_click(move |doc| {
				let d = d3.clone();
				crate::view::defer(doc, move |app| {
					super::close(app);
					app.session.split_in(crate::layout::Axis::Row, d);
					app.render();
				});
			}),
	);
	if !root {
		items.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.pin_as_root"))
				.lead(Icon::Pin)
				.on_click(move |doc| {
					let d = d4.clone();
					crate::view::defer(doc, move |app| {
						filetree::pin(&mut app.session, Some(RootKey { host, path: d.clone() }));
						app.tree.phone.want = Some((host, d));
						app.render();
					});
				}),
		);
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.copy_path"))
			.lead(Icon::Copy)
			.on_click(move |doc| {
				let d = d5.clone();
				crate::view::defer(doc, move |app| {
					copy_text(
						app,
						&d.to_string_lossy(),
						&stencil_i18n::tr!("files_carly.files_phone_acts.copied_path"),
					);
				});
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.share"))
			.lead(Icon::Share)
			.on_click(move |doc| {
				let dir = dir.clone();
				crate::view::defer(doc, move |app| {
					share(app, std::slice::from_ref(&dir), host);
				});
			}),
		MenuItem::separator(),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.select"))
			.lead(Icon::Check)
			.on_click(|doc| crate::view::defer(doc, |app| select(app, None))),
	]);
	menus::toggle_below(app, anchor, items);
}

/// +: New File · New Folder · Paste.
pub(super) fn plus_menu(app: &mut Tern, anchor: NodeId) {
	let host = app.session.files.root().map(|r| r.key.host);
	let paste = super::super::ops::has_copied(app, host);
	let mut items = vec![
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.new_file"))
			.lead(Icon::FilePlus)
			.on_click(|doc| crate::view::defer(doc, |app| new_sheet(app, false))),
		MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.new_folder"))
			.lead(Icon::FolderPlus)
			.on_click(|doc| crate::view::defer(doc, |app| new_sheet(app, true))),
	];
	if paste {
		items.push(MenuItem::separator());
		items.push(
			MenuItem::new(stencil_i18n::tr!("files_carly.files_phone_acts.paste"))
				.lead(Icon::Clipboard)
				.on_click(|doc| {
					crate::view::defer(doc, |app| {
						if let Some((_, into)) = folder(app) {
							super::super::ops::paste_copied(app, into);
						}
					});
				}),
		);
	}
	menus::toggle_below(app, anchor, items);
}

// ------------------------------------------------------------ the thumb zone

/// Actions in the select toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickAct {
	Insert,
	CopyPaths,
	Share,
	Move,
	Delete,
}

/// Runs a select-bar action against the current [`Page::picked`].
pub(super) fn run_pick_act(app: &mut Tern, act: PickAct) {
	match act {
		PickAct::Insert => {
			let rels = picked_rels(app);
			insert(app, &rels, true);
		},
		PickAct::CopyPaths => {
			let paths = picked_paths(app);
			let text = paths
				.iter()
				.map(|p| p.to_string_lossy())
				.collect::<Vec<_>>()
				.join("\n");
			copy_text(app, &text, &stencil_i18n::tr!("files_carly.files_phone_acts.copied_paths"));
		},
		PickAct::Share => {
			let paths = picked_paths(app);
			if let Some(host) = app.session.files.root().map(|r| r.key.host) {
				share(app, &paths, host);
			}
		},
		PickAct::Move => {
			let rels = picked_rels(app);
			move_picker(app, rels);
		},
		PickAct::Delete => {
			let rels = picked_rels(app);
			app.tree.phone.picked = None;
			trash(app, rels, None);
		},
	}
}

// ---------------------------------------------------------------- selecting

/// Enters select mode (`first` picked); a light impact.
pub fn select(app: &mut Tern, first: Option<Vec<u8>>) {
	dismiss(app);
	super::gesture::close_open(app);
	app.tree.phone.picked = Some(first.into_iter().collect());
	touch::haptic(app, Haptic::Light);
	app.render();
}

/// Picks or unpicks `rel` (a selection tick).
pub fn toggle_pick(app: &mut Tern, rel: Vec<u8>) {
	let Some(picked) = app.tree.phone.picked.as_mut() else {
		return;
	};
	match picked.iter().position(|r| *r == rel) {
		Some(i) => {
			picked.remove(i);
		},
		None => picked.push(rel),
	}
	touch::haptic(app, Haptic::Selection);
	app.render();
}

/// Select All: every entry of the folder (all again: none).
pub fn select_all(app: &mut Tern) {
	let all: Vec<Vec<u8>> = app.tree.phone.list.iter().map(|e| e.rel.clone()).collect();
	if let Some(picked) = app.tree.phone.picked.as_mut() {
		*picked = if picked.len() == all.len() {
			Vec::new()
		} else {
			all
		};
	}
	touch::haptic(app, Haptic::Selection);
	app.render();
}

/// Done: commits a rename, or leaves select mode.
pub fn done(app: &mut Tern) {
	if app.tree.phone.rename.is_some() {
		commit_rename(app);
		return;
	}
	app.tree.phone.picked = None;
	app.render();
}

/// The picked entries.
fn picked_rels(app: &Tern) -> Vec<Vec<u8>> {
	app.tree.phone.picked.clone().unwrap_or_default()
}

/// The picked entries' absolute paths.
fn picked_paths(app: &Tern) -> Vec<PathBuf> {
	picked_rels(app)
		.iter()
		.filter_map(|r| super::abs(app, r).map(|(_, p)| p))
		.collect()
}

// --------------------------------------------------------------- operations

/// Opens file `rel` (files-open's page, the folder its Back).
pub fn open_file(app: &mut Tern, rel: &[u8]) {
	let Some((host, path)) = super::abs(app, rel) else {
		return;
	};
	let (label, restore) = super::back_to(app);
	let back = file::phone::Return { label, restore: Some(restore) };
	file::phone::open_page(
		app,
		FileRef { host, path },
		None,
		crate::plugins::Origin::Files,
		Some(back),
	);
	app.render();
}

/// The covered pane when it is a terminal block.
fn terminal(app: &Tern) -> Option<u64> {
	app.session
		.pane(app.tree.phone.pane)
		.filter(|p| p.term.is_some() && p.file().is_none())
		.map(|p| p.id)
}

/// Types `rels`' paths at the covered pane's prompt (relative to its
/// directory) and goes back to it; `button`: a success tick (a full swipe
/// had its impact).
pub fn insert(app: &mut Tern, rels: &[Vec<u8>], button: bool) {
	let pane = app.tree.phone.pane;
	let paths: Vec<PathBuf> = rels
		.iter()
		.filter_map(|r| super::abs(app, r).map(|(_, p)| p))
		.collect();
	let Some(cwd) = app.session.pane(pane).map(|p| p.dir.path.clone()) else {
		return;
	};
	if paths.is_empty() {
		return;
	}
	let mut text = crate::browse::insert_text(&cwd, &paths);
	text.push(' ');
	super::close(app);
	app.paste_into(pane, &text, Vec::new());
	if button {
		touch::haptic(app, Haptic::Success);
	}
	app.render();
}

/// `cd` into `dir` at the covered terminal's prompt, and back to it.
fn cd(app: &mut Tern, dir: &std::path::Path) {
	let Some(id) = terminal(app) else {
		return;
	};
	let Some(pane) = app.session.pane(id) else {
		return;
	};
	if pane.commands.running.is_some() || !pane.at_prompt() {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&stencil_i18n::tr!(
				"files_carly.files_phone_acts.busy_swipe_a_row_right_to_insert_its_path_instead"
			),
			"",
		);
		return;
	}
	let line = format!("cd {}\r", crate::browse::insert_text(&pane.dir.path, &[dir.to_path_buf()]));
	if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) {
		term.write(line.as_bytes());
	}
	super::close(app);
	touch::haptic(app, Haptic::Success);
}

/// Puts `text` on the pasteboard, saying `what` with a success tick.
fn copy_text(app: &mut Tern, text: &str, what: &str) {
	app.system
		.set_clipboard(ClipboardData { text: Some(text.to_owned()), ..ClipboardData::default() });
	touch::haptic(app, Haptic::Success);
	let first = text.lines().next().unwrap_or_default();
	stencil_kit::toast(&mut app.ui, what, first);
}

/// The system share sheet for `paths` (files on this machine; a remote
/// host's as their paths).
fn share(app: &mut Tern, paths: &[PathBuf], host: hosts::HostId) {
	let anchor = app.ui.rect(super::bar_node(app)).raw();
	let mut data = stencil_window::ShareData::default();
	if hosts::on_this_machine(host) {
		data.files = paths.to_vec();
	} else {
		data.text = Some(
			paths
				.iter()
				.map(|p| p.to_string_lossy())
				.collect::<Vec<_>>()
				.join("\n"),
		);
	}
	app.system.share(data, anchor);
}

/// Moves `rels` to the Trash: their rows fold away first; the toast offers
/// Undo ([`super::super::ops::toast`]).
pub fn trash(app: &mut Tern, rels: Vec<Vec<u8>>, row: Option<NodeId>) {
	let Some(host) = app.session.files.root().map(|r| r.key.host) else {
		return;
	};
	let paths: Vec<PathBuf> = rels
		.iter()
		.filter_map(|r| super::abs(app, r).map(|(_, p)| p))
		.collect();
	if paths.is_empty() {
		return;
	}
	let rows: Vec<NodeId> = match row {
		Some(r) => vec![r],
		None => {
			let items = super::items_node(app);
			if items == NodeId::default() {
				Vec::new()
			} else {
				app.ui
					.mounted_items(items)
					.filter(|i| {
						app.tree
							.phone
							.list
							.get(*i)
							.is_some_and(|e| rels.contains(&e.rel))
					})
					.filter_map(|i| app.ui.item_element(items, i))
					.collect()
			}
		},
	};
	for &r in &rows {
		app.ui.add_class(r, "fb-fold");
	}
	let root = app.tree.phone.root;
	app.ui.after_for(root, 250.0, move |doc| {
		doc.emit(root, super::PhoneAction::Trash { host, paths, rows });
	});
	app.render();
}

/// Finishes trashing `paths` after their rows folded away.
pub(super) fn finish_trash(
	app: &mut Tern,
	host: hosts::HostId,
	paths: Vec<PathBuf>,
	rows: Vec<NodeId>,
) {
	super::super::ops::trash_paths(app, host, paths);
	for r in rows {
		if app.ui.contains(r) {
			app.ui.remove_class(r, "fb-fold");
		}
	}
	app.render();
}

/// Duplicates `rel` beside itself.
fn duplicate(app: &mut Tern, rel: &[u8]) {
	if let Some((_, path)) = super::abs(app, rel) {
		super::super::ops::duplicate_paths(app, vec![path]);
	}
}

// ------------------------------------------------------------------ rename

/// Starts renaming `rel` in its row.
fn rename(app: &mut Tern, rel: Vec<u8>) {
	let dir = app.tree.phone.list.iter().any(|e| e.rel == rel && e.dir);
	let value = super::leaf(app, &rel);
	app.tree.phone.rename = Some(Rename { rel, value, problem: None, dir });
	let items = super::items_node(app);
	if items != NodeId::default()
		&& let Some(i) = app
			.tree
			.phone
			.list
			.iter()
			.position(|e| Some(&e.rel) == app.tree.phone.rename.as_ref().map(|r| &r.rel))
	{
		app.ui
			.reveal_item(items, i, stencil_ui::ScrollBlock::Nearest);
	}
	app.render();
}

/// Handles an [`InlineEditAction`] emitted from the row's rename field.
pub(super) fn on_rename_action(app: &mut Tern, action: &stencil_kit::InlineEditAction) {
	match action {
		stencil_kit::InlineEditAction::Input(value) => check_rename(app, value),
		stencil_kit::InlineEditAction::Commit(_) => commit_rename(app),
		stencil_kit::InlineEditAction::Blur(_) => {
			// Blur commits only a free name; ⏎ keeps a taken one open.
			if app.tree.phone.rename.as_ref().is_some_and(Rename::is_ok) {
				commit_rename(app);
			} else {
				end_rename(app);
				app.render();
			}
		},
		stencil_kit::InlineEditAction::Cancel => {
			end_rename(app);
			app.render();
		},
		stencil_kit::InlineEditAction::Move(..) => {},
	}
}

/// Why `name` can't be the renamed entry's: `None` when it can.
fn rename_problem(app: &Tern, name: &str) -> Option<String> {
	let r = app.tree.phone.rename.as_ref()?;
	if let Err(e) = validate_name(name) {
		return Some(e.to_string());
	}
	let old = super::leaf(app, &r.rel);
	if old.eq_ignore_ascii_case(name) {
		return None;
	}
	taken(app, &app.tree.phone.dir, name).then(|| String::from("taken"))
}

/// Whether folder `dir` (root-relative) has an entry named `name`.
fn taken(app: &Tern, dir: &[u8], name: &str) -> bool {
	let Some(root) = app.session.files.root() else {
		return false;
	};
	let tree = &root.tree;
	let node = if dir.is_empty() {
		Some(tree.root())
	} else {
		tree.resolve(dir)
	};
	node.is_some_and(|n| {
		tree.child(n, name.as_bytes(), true).is_some()
			|| tree.child(n, name.as_bytes(), false).is_some()
	})
}

/// The field changed: says a taken name under the row (an error tick as it
/// becomes taken) and dims Done.
fn check_rename(app: &mut Tern, value: &str) {
	let problem = rename_problem(app, value);
	let Some(r) = app.tree.phone.rename.as_mut() else {
		return;
	};
	value.clone_into(&mut r.value);
	let was = r.problem.is_none();
	r.problem = problem;
	let ok = r.is_ok();
	if was && !ok {
		touch::haptic(app, Haptic::Error);
	}
	app.render();
}

/// Renames the entry as typed (a free name), leaving the field.
fn commit_rename(app: &mut Tern) {
	let Some(r) = app.tree.phone.rename.as_ref() else {
		return;
	};
	if !r.is_ok() {
		touch::haptic(app, Haptic::Error);
		return;
	}
	let (rel, name) = (r.rel.clone(), r.value.clone());
	let old = super::leaf(app, &rel);
	end_rename(app);
	if old == name {
		app.render();
		return;
	}
	let Some((_, from)) = super::abs(app, &rel) else {
		return;
	};
	let to = crate::pathlink::with_file_name(&from, &name);
	app.tree.phone.flash = Some(rows::join(super::parent(&rel), name.as_bytes()));
	filetree::run_op(
		&mut app.session,
		Op::Rename { from, to },
		stencil_i18n::tr!(
			"files_carly.files_phone_acts.rename_old",
			old = stencil_i18n::Arg::display(&old)
		),
		false,
		false,
	);
	app.render();
}

/// Leaves the rename field (the caller renders).
fn end_rename(app: &mut Tern) {
	if app.tree.phone.rename.take().is_some() {
		app.ui.blur();
	}
}

// --------------------------------------------------------------------- lift

/// Actions emitted from `.fb-lift` back to [`Tern`].
#[derive(Clone)]
enum LiftAction {
	Dismiss,
	RunItem(std::rc::Rc<dyn Fn(&mut Tern)>),
	OpenPreview { host: hosts::HostId, path: PathBuf, row: NodeId, pv: NodeId },
}

/// Lifts row `row` into its preview and menu (a medium impact).
pub fn lift(app: &mut Tern, row: NodeId, target: Target) {
	dismiss(app);
	menus::close(app);
	let items = lift_items(app, &target);
	if items.is_empty() {
		return;
	}
	let body = app.ui.body();
	let doc = &mut app.ui;
	let root = doc.create(Tag::Div);
	doc.append(body, root);
	doc.attach_component_sheets(root, "tn-files", &[super::super::FILES]);
	let mut pv = NodeId::default();
	let mut menu = NodeId::default();
	ui!(patch doc, root =>
		<div class="fb-lift" role="dialog" aria-modal="true"
			aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.actions")}>
			<div class="fb-lift-scrim" on:click={LiftAction::Dismiss}/>
			<div ref={&mut pv} class="fb-lift-pv"/>
			<div ref={&mut menu} class="fb-menu" role="menu"/>
		</div>
	);
	app.ui.on_action::<LiftAction>(root, |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			on_lift_action(app, &action);
		});
		true
	});
	app.tree.phone.lift = Some(Lift { root, menu, copying: false });
	fill_menu(&mut app.ui, menu, &items);
	preview(app, row, &target, pv);
	touch::haptic(app, Haptic::Medium);
	app.ui.set_focus_boundary(root, true);
	if let Some(&first) = app.ui.children(menu).first() {
		app.ui.focus(first);
	}
}

fn on_lift_action(app: &mut Tern, action: &LiftAction) -> bool {
	match action {
		LiftAction::Dismiss => dismiss(app),
		LiftAction::RunItem(run) => {
			let Some(lift) = app.tree.phone.lift.as_ref() else {
				return true;
			};
			let before = (lift.root, lift.copying);
			run(app);
			if app
				.tree
				.phone
				.lift
				.as_ref()
				.is_some_and(|l| (l.root, l.copying) == before)
			{
				dismiss_lift(app);
			}
			app.render();
		},
		LiftAction::OpenPreview { host, path, row, pv } => {
			if app.ui.contains(*pv) && app.ui.contains(*row) {
				let at = app.ui.rect(*pv).raw();
				let from = app.ui.rect(*row).raw();
				let side = stencil_ui::gfx::Rect::new(0.0, 0.0, 0.0, 0.0);
				if crate::view::quicklook::open_row(
					app,
					&FileRef { host: *host, path: path.clone() },
					from,
					side,
					false,
				) && let Some((card, _)) = crate::view::quicklook::row_card(app)
				{
					app.ui.add_class(card, "fb-peek");
					app.ui.set_style(
						card,
						stencil_ui::InlineStyle::new()
							.with(stencil_ui::css::Property::Left, at.x)
							.with(stencil_ui::css::Property::Top, at.y)
							.with(stencil_ui::css::Property::Width, at.w)
							.with(stencil_ui::css::Property::Height, at.h),
					);
				}
			}
		},
	}
	true
}

/// One menu row: its label, icon, tone and what it runs.
struct Item {
	/// Label.
	label: String,
	/// Icon.
	icon:  Icon,
	/// Destructive.
	bad:   bool,
	/// A group starts here.
	gap:   bool,
	/// What it runs (after the lift folds away).
	run:   std::rc::Rc<dyn Fn(&mut Tern)>,
}

/// An item running `f`.
fn item(label: &str, icon: Icon, f: impl Fn(&mut Tern) + 'static) -> Item {
	Item { label: label.to_owned(), icon, bad: false, gap: false, run: std::rc::Rc::new(f) }
}

impl Item {
	/// Destructive.
	const fn bad(mut self) -> Self {
		self.bad = true;
		self
	}

	/// Starts a group.
	const fn gap(mut self) -> Self {
		self.gap = true;
		self
	}
}

/// The menu for `target`, grouped: open, hand off, edit, destroy.
fn lift_items(app: &Tern, target: &Target) -> Vec<Item> {
	match target {
		Target::Entry { rel, dir } => {
			let (r1, r2, r3, r4, r5, r6, r7, r8, r9) = (
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
				rel.clone(),
			);
			let dir = *dir;
			let host = app.session.files.root().map_or_default(|r| r.key.host);
			let mut v = vec![item(
				&stencil_i18n::tr!("files_carly.files_menu.open"),
				if dir { Icon::FolderOpen } else { Icon::Open },
				move |app| {
					super::gesture::activate(app, &Target::Entry { rel: r1.clone(), dir });
				},
			)];
			v.push(if dir {
				item(
					&stencil_i18n::tr!("files_carly.files_phone_acts.new_tab_here"),
					Icon::Plus,
					move |app| {
						if let Some((_, p)) = super::abs(app, &r2) {
							super::close(app);
							app.session.new_tab_in(p);
							app.render();
						}
					},
				)
			} else {
				item(
					&stencil_i18n::tr!("files_carly.files_phone_acts.open_in_new_tab"),
					Icon::Plus,
					move |app| {
						if let Some((host, path)) = super::abs(app, &r2) {
							super::close(app);
							file::open_from(
								app,
								file::Open::new(FileRef { host, path }, file::Where::Tab),
								crate::plugins::Origin::Files,
							);
							app.render();
						}
					},
				)
			});
			v.push(
				item(
					&stencil_i18n::tr!("files_carly.files_phone_acts.insert_path_at_prompt"),
					Icon::PathInsert,
					move |app| {
						insert(app, std::slice::from_ref(&r3), true);
					},
				)
				.gap(),
			);
			v.push(item(
				&stencil_i18n::tr!("files_carly.files_phone_acts.copy_path"),
				Icon::Copy,
				move |app| copy_menu(app, &r4),
			));
			v.push(item(
				&stencil_i18n::tr!("files_carly.files_phone_acts.share"),
				Icon::Share,
				move |app| {
					if let Some((_, p)) = super::abs(app, &r5) {
						share(app, &[p], host);
					}
				},
			));
			#[cfg(wasm)]
			if let Some(root) = app.session.files.root()
				&& super::is_downloadable(root, rel)
			{
				let target = FileRef { host, path: root.abs(rel) };
				v.push(item(
					&stencil_i18n::tr!("files_carly.files_menu.download"),
					Icon::Download,
					move |app| crate::view::web_download::enqueue(app, vec![target.clone()]),
				));
			}
			v.push(
				item(
					&stencil_i18n::tr!("files_carly.files_phone_acts.rename"),
					Icon::Pen,
					move |app| rename(app, r6.clone()),
				)
				.gap(),
			);
			v.push(item(
				&stencil_i18n::tr!("files_carly.files_phone_acts.duplicate"),
				Icon::Copy,
				move |app| duplicate(app, &r7),
			));
			v.push(item(
				&stencil_i18n::tr!("files_carly.files_phone_acts.move"),
				Icon::FolderGo,
				move |app| move_picker(app, vec![r8.clone()]),
			));
			v.push(item(&stencil_i18n::tr!("files_carly.files_phone_acts.select"), Icon::Check, {
				let r = rel.clone();
				move |app| select(app, Some(r.clone()))
			}));
			v.push(
				item(
					&stencil_i18n::tr!("files_carly.files_phone_acts.move_to_trash"),
					Icon::Trash,
					move |app| trash(app, vec![r9.clone()], None),
				)
				.bad()
				.gap(),
			);
			v
		},
		Target::Change { path, staged } => super::changed::lift_items(path, *staged)
			.into_iter()
			.map(|(label, icon, bad, f)| Item { label, icon, bad, gap: bad, run: f })
			.collect(),
		other => super::branches::lift_items(app, other)
			.into_iter()
			.map(|(label, icon, bad, f)| Item { label, icon, bad, gap: bad, run: f })
			.collect(),
	}
}

/// Fills the lift's menu with `items` (staggered 30ms apart).
fn fill_menu(doc: &mut Document, menu: NodeId, items: &[Item]) {
	ui!(patch doc, menu =>
		<div class="fb-menu" role="menu">
			for (i, item) in items.iter().enumerate(), key = item.label.clone() {
				<button class="fb-mi tp-press" class:bad={item.bad} class:gap={i > 0 && item.gap}
					type="button" role="menuitem" style:--i={i}
					on:click={LiftAction::RunItem(item.run.clone())}>
					<span class="fb-mi-l">{item.label.as_str()}</span>
					<span class="fb-mi-i" aria-hidden="true"><Icon props={item.icon}/></span>
				</button>
			}
		</div>
	);
}

/// Copy Path ›: the menu turns into Copy Path · Copy Relative Path · Copy
/// Name.
fn copy_menu(app: &mut Tern, rel: &[u8]) {
	let Some((_, abs)) = super::abs(app, rel) else {
		return;
	};
	let rel_s = String::from_utf8_lossy(rel).into_owned();
	let name = super::leaf(app, rel);
	let abs_s = abs.to_string_lossy().into_owned();
	let items = vec![
		item(&stencil_i18n::tr!("files_carly.files_phone_acts.copy_path"), Icon::Copy, move |app| {
			copy_text(app, &abs_s, &stencil_i18n::tr!("files_carly.files_phone_acts.copied_path"));
		}),
		item(
			&stencil_i18n::tr!("files_carly.files_phone_acts.copy_relative_path"),
			Icon::Copy,
			move |app| {
				copy_text(
					app,
					&rel_s,
					&stencil_i18n::tr!("files_carly.files_phone_acts.copied_relative_path"),
				);
			},
		),
		item(&stencil_i18n::tr!("files_carly.files_phone_acts.copy_name"), Icon::Copy, move |app| {
			copy_text(app, &name, &stencil_i18n::tr!("files_carly.files_phone_acts.copied_name"));
		}),
	];
	// The lift stays: this item opens the next menu in its place.
	if let Some(lift) = app.tree.phone.lift.as_mut() {
		lift.copying = true;
		fill_menu(&mut app.ui, lift.menu, &items);
	}
}

/// The lift's preview: a file's head with its changes marked (the peek),
/// a folder's first entries.
fn preview(app: &mut Tern, row: NodeId, target: &Target, pv: NodeId) {
	let file = match target {
		Target::Entry { rel, dir: false } => super::abs(app, rel),
		Target::Change { path, .. } => super::repo(app)
			.map(|repo| (repo.host, stencil_files::proto::join(&repo.root, path.as_bytes()))),
		Target::Entry { rel, dir: true } => {
			folder_preview(app, rel, pv);
			return;
		},
		_ => {
			app.ui.set_attr(pv, "hidden", true);
			return;
		},
	};
	let Some((host, path)) = file else {
		return;
	};
	let root = app.tree.phone.lift.as_ref().map_or(pv, |l| l.root);
	app.ui.after_layout(pv, move |doc| {
		doc.emit(root, LiftAction::OpenPreview { host, path, row, pv });
	});
}

/// A folder's preview: its name, counts and first entries.
fn folder_preview(app: &mut Tern, rel: &[u8], pv: NodeId) {
	let name = super::leaf(app, rel);
	let kids: Vec<(String, bool)> = app
		.session
		.files
		.root()
		.and_then(|r| {
			let n = r.tree.resolve(rel)?;
			(r.tree.load(n) == Load::Loaded).then(|| {
				r.tree
					.kids(n)
					.iter()
					.take(8)
					.map(|&k| (r.tree.name_str(k).into_owned(), r.tree.kind(k).is_dir()))
					.collect()
			})
		})
		.unwrap_or_default();
	let doc = &mut app.ui;
	ui!(patch doc, pv =>
		<div class="fb-lift-pv dir">
			<div class="fb-pv-h"><i:folder/><b>{name.as_str()}</b></div>
			<div class="fb-pv-l">
				for (idx, (n, dir)) in kids.iter().enumerate(), key = idx {
					<div class="fb-pv-r" class:dir={*dir}>{n.as_str()}</div>
				}
			</div>
		</div>
	);
}

/// Closes the lift (and its peek).
fn dismiss_lift(app: &mut Tern) {
	if let Some(l) = app.tree.phone.lift.take() {
		crate::view::quicklook::close(app);
		let root = l.root;
		app.ui.add_class(root, "leave");
		app.ui.after_for(root, 200.0, move |doc| {
			if doc.contains(root) {
				doc.remove(root);
			}
		});
	}
}

/// Closes the lift and a rename (a navigation, Esc, the page closing).
pub fn dismiss(app: &mut Tern) {
	dismiss_lift(app);
	if app.tree.phone.rename.is_some() {
		end_rename(app);
	}
}

// ---------------------------------------------------------- the move picker

/// Actions emitted from the move picker body.
#[derive(Clone)]
enum PickerAction {
	To(Vec<u8>),
	NewFolder,
}

/// Opens the folder picker to move `rels` (it starts in their folder).
pub fn move_picker(app: &mut Tern, rels: Vec<Vec<u8>>) {
	if rels.is_empty() {
		return;
	}
	let from = super::parent(&rels[0]).to_vec();
	let title = match rels.as_slice() {
		[one] => {
			stencil_i18n::tr!("files_carly.files_phone_acts.move_entry", name = super::leaf(app, one))
		},
		many => stencil_i18n::tr!(
			"files_carly.files_phone_acts.count_plural_one_move_item_other_move_items",
			count = many.len()
		),
	};
	let from_label =
		stencil_i18n::tr!("files_carly.files_phone_acts.move_from", folder = super::leaf(app, &from));
	let spec = Spec::new(title)
		.sub(from_label)
		.dismiss(Dismiss::Cancel)
		.large_only()
		.class("fb-pick")
		.skins(&[super::super::FILES])
		.on_close(|app: &mut Tern| app.tree.phone.picker = None);
	phone_sheet::open(app, spec, move |app: &mut Tern, parts| {
		let host = app.ui.create(Tag::Div);
		app.ui.append(parts.page, host);
		app.ui.on_action::<PickerAction>(parts.page, |doc, act| {
			let act = act.clone();
			crate::view::defer(doc, move |app| match &act {
				PickerAction::To(rel) => picker_to(app, rel.clone()),
				PickerAction::NewFolder => picker_new_folder(app),
			});
			true
		});
		app.tree.phone.picker = Some(Picker { moving: rels, dir: from, host });
		phone_sheet::primary(
			&mut app.ui,
			parts.foot,
			&stencil_i18n::tr!("files_carly.files_phone_acts.move_here"),
			|doc| crate::view::defer(doc, move_here),
		);
		fill_picker(app);
	});
}

/// A listing, view setting or destination change can alter the picker.
pub fn sync(app: &mut Tern) {
	if app.tree.phone.picker.is_some() {
		fill_picker(app);
	}
	if let Some((host, dir)) = app
		.tree
		.phone
		.draft
		.as_ref()
		.and_then(|d| d.destination.as_ref())
		&& app.ui.contains(*host)
	{
		fill_dest(app, *host, dir.clone());
	}
}

/// Fills the picker's page: crumbs up, the folder's folders (the moving
/// ones dimmed), New Folder.
fn fill_picker(app: &mut Tern) {
	let Some(p) = app.tree.phone.picker.as_ref() else {
		return;
	};
	let (host, dir, moving) = (p.host, &p.dir, &p.moving);
	let Some(root) = app.session.files.root() else {
		return;
	};
	let tree = &root.tree;
	let node = if dir.is_empty() {
		Some(tree.root())
	} else {
		tree.resolve(dir)
	};
	let mut folders: Vec<(String, Vec<u8>, bool)> = Vec::new();
	let mut ask = None;
	if let Some(n) = node {
		if tree.load(n) == Load::Loaded {
			let view = filetree::view_of(&app.session);
			for &k in tree.kids(n) {
				if tree.kind(k).is_dir() && view.shows(tree, k) {
					let name = tree.name_str(k).into_owned();
					let rel = rows::join(dir, tree.name(k));
					let here = moving.contains(&rel);
					folders.push((name, rel, here));
				}
			}
		} else if tree.load(n) == Load::Unloaded {
			ask = Some(n);
		}
	}
	let root_name = super::root_name(app);
	if let Some(n) = ask {
		app.session
			.files
			.list(n, stencil_files::proto::Prio::Reveal);
	}
	let into = super::leaf(app, dir);
	let mut crumbs = vec![(root_name, Vec::new())];
	let mut at = Vec::new();
	for name in dir.split(|&b| b == b'/').filter(|s| !s.is_empty()) {
		at = rows::join(&at, name);
		crumbs.push((String::from_utf8_lossy(name).into_owned(), at.clone()));
	}
	let doc = &mut app.ui;
	ui!(patch doc, host =>
		<div class="fb-pk-body">
			<div class="fb-pk-crumbs">
				for (i, (name, rel)) in crumbs.iter().enumerate(), key = rel.clone() {
					<span class="fb-c-part">
						if i > 0 {
							<span class="fb-sep" aria-hidden="true">"/"</span>
						}
						if rel == dir {
							<span class="fb-c cur" aria-current="page">{name.as_str()}</span>
						} else {
							<button class="fb-c tp-press" type="button"
								on:click={PickerAction::To(rel.clone())}>{name.as_str()}</button>
						}
					</span>
				}
			</div>
			<div class="fb-pk-list" role="list">
				for (name, rel, here) in &folders, key = rel.clone() {
					<button class="fb-pk-row tp-press" class:src={*here}
						type="button" role="listitem"
						disabled={(*here).then_some(true)}
						on:click={PickerAction::To(rel.clone())}>
						<span class="fb-ic" aria-hidden="true"><i:folder/></span>
						<span class="fb-pk-n">{name.as_str()}</span>
						if *here {
							<span class="fb-pk-s">{stencil_i18n::tr!("files_carly.files_phone_acts.where_they_are_now")}</span>
						} else {
							<span class="fb-chev" aria-hidden="true"><i:chev-r/></span>
						}
					</button>
				}
			</div>
			<button class="fb-pk-new tp-press" type="button" on:click={PickerAction::NewFolder}>
				<i:folder-plus/>
				<span>{stencil_i18n::tr!("files_carly.files_phone_acts.new_folder")}</span>
				<span class="fb-pk-in">{stencil_i18n::tr!("files_carly.files_phone_acts.into_into", into = stencil_i18n::Arg::display(&into))}</span>
			</button>
		</div>
	);
}

/// Shows folder `rel` in the picker.
fn picker_to(app: &mut Tern, rel: Vec<u8>) {
	if let Some(p) = app.tree.phone.picker.as_mut() {
		p.dir = rel;
	}
	fill_picker(app);
}

/// New Folder in the picker: made in the folder it shows, then shown.
fn picker_new_folder(app: &mut Tern) {
	let Some(dir) = app.tree.phone.picker.as_ref().map(|p| p.dir.clone()) else {
		return;
	};
	let name = free(app, &dir, "New Folder");
	let Some((_, path)) = super::abs(app, &rows::join(&dir, name.as_bytes())) else {
		return;
	};
	filetree::run_op(
		&mut app.session,
		Op::Create { path, dir: true },
		stencil_i18n::tr!(
			"files_carly.files_phone_acts.new_folder_name",
			name = stencil_i18n::Arg::display(&name)
		),
		false,
		false,
	);
	picker_to(app, rows::join(&dir, name.as_bytes()));
}

/// `base`, else `base 2`, `base 3`… free in folder `dir`.
#[expect(
	clippy::maybe_infinite_iter,
	reason = "a folder holds finitely many names, so a free one is always found"
)]
fn free(app: &Tern, dir: &[u8], base: &str) -> String {
	if !taken(app, dir, base) {
		return base.to_owned();
	}
	(2u32..)
		.map(|n| format!("{base} {n}"))
		.find(|n| !taken(app, dir, n))
		.unwrap_or_else(|| base.to_owned())
}

/// Move here: the picked entries move into the picker's folder.
fn move_here(app: &mut Tern) {
	let Some(p) = app.tree.phone.picker.take() else {
		return;
	};
	let into_rel = p.dir.clone();
	let items: Vec<PathBuf> = p
		.moving
		.iter()
		.filter(|r| super::parent(r) != into_rel.as_slice())
		.filter_map(|r| super::abs(app, r).map(|(_, p)| p))
		.collect();
	phone_sheet::close(app);
	let Some((_, into)) = super::abs(app, &into_rel) else {
		return;
	};
	if items.is_empty() || items.iter().any(|i| into.starts_with(i)) {
		touch::haptic(app, Haptic::Error);
		return;
	}
	let label = match items.as_slice() {
		[one] => stencil_i18n::tr!(
			"files_carly.files_phone_acts.moved_entry",
			name = one.file_name().map_or_default(|n| n.to_string_lossy()),
			folder = super::leaf(app, &into_rel)
		),
		many => stencil_i18n::tr!(
			"files_carly.files_phone_acts.moved_items",
			count = many.len(),
			folder = super::leaf(app, &into_rel)
		),
	};
	app.tree.phone.picked = None;
	filetree::run_op(&mut app.session, Op::Move { items, into }, label, false, false);
	app.render();
}

// ----------------------------------------------------------------- new sheet

/// + › New File / New Folder: the short sheet over the keyboard.
#[derive(Clone)]
enum NewSheetAction {
	Seg(String),
	Input,
	Create,
	ChooseDest,
}

#[derive(Clone)]
enum DestAction {
	Use(Vec<u8>),
	Open(Vec<u8>),
}

struct DraftForm;

struct FormProps<'a> {
	dir:     bool,
	go:      NodeId,
	path:    &'a str,
	name:    &'a str,
	problem: Option<&'a str>,
}

struct FormControls {
	field: NodeId,
	go:    NodeId,
}

impl RetainedComponent for DraftForm {
	type Action = std::convert::Infallible;
	type Props<'a> = FormProps<'a>;
	type State = FormControls;

	fn mount(doc: &mut Document, parent: NodeId, props: FormProps<'_>) -> (NodeId, FormControls) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		let mut state = FormControls { field: NodeId::default(), go: props.go };
		Self::patch(doc, root, &mut state, props);
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut FormControls, props: FormProps<'_>) {
		let seg = SegmentedBar::default()
			.option("file", stencil_i18n::tr!("files_carly.files_phone_acts.file"))
			.option("folder", stencil_i18n::tr!("files_carly.files_phone_acts.folder"))
			.value(if props.dir { "folder" } else { "file" });
		let mut dest = NodeId::default();
		let mut msg = NodeId::default();
		ui!(patch doc, root =>
			<div class="fb-new-body">
				<SegmentedBar class:mode-seg={true} class:fb-new-seg={true} props={seg}
					on:action={|doc, node, act: &SegmentedAction| {
						let SegmentedAction::Select(v) = act;
						doc.emit(node, NewSheetAction::Seg(v.clone()));
						true
					}}/>
				<input ref={&mut state.field} class="fb-new-f" class:bad={props.problem.is_some()}
					type="text" spellcheck="false" autocapitalize="off" value:sync={props.name}
					aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.name")}
					on:input={NewSheetAction::Input}
					on:keydown={|doc, ev| {
						if ev.key == Some(Key::Enter) {
							ev.prevent();
							doc.emit(ev.current, NewSheetAction::Create);
						}
					}}/>
				<div ref={&mut msg} class="fb-new-msg" role="alert"/>
				<button class="fb-new-dest tp-press" type="button" on:click={NewSheetAction::ChooseDest}>
					<i:folder/>
					<span ref={&mut dest} class="fb-new-p"/>
					<span class="fb-chev" aria-hidden="true"><i:chev-r/></span>
				</button>
			</div>
		);
		doc.toggle_class(state.go, "off", props.problem.is_some());
		patch_new_msg(doc, msg, props.name, props.problem);
		crate::view::place::path(doc, dest, props.path);
	}
}

fn new_sheet(app: &mut Tern, dir: bool) {
	let into = app.tree.phone.dir.clone();
	let spec = Spec::new(stencil_i18n::tr!("files_carly.files_phone_acts.new"))
		.dismiss(Dismiss::Cancel)
		.at(Detent::Medium)
		.class("fb-new")
		.skins(&[super::super::FILES])
		.on_close(|app: &mut Tern| app.tree.phone.draft = None);
	phone_sheet::open(app, spec, move |app: &mut Tern, parts| {
		let page = parts.page;
		let base = if dir {
			"untitled folder"
		} else {
			"untitled.txt"
		};
		let name = free(app, &into, base);
		app.ui.on_action::<NewSheetAction>(page, |doc, act| {
			let act = act.clone();
			crate::view::defer(doc, move |app| match &act {
				NewSheetAction::Seg(v) => {
					touch::haptic(app, Haptic::Selection);
					let folder = v == "folder";
					if let Some(d) = app.tree.phone.draft.as_mut() {
						d.dir = folder;
					}
					check_new(app);
				},
				NewSheetAction::Input => {
					check_new(app);
				},
				NewSheetAction::Create => {
					create(app);
				},
				NewSheetAction::ChooseDest => choose_dest(app),
			});
			true
		});
		let go = phone_sheet::primary(
			&mut app.ui,
			parts.foot,
			&stencil_i18n::tr!("files_carly.files_phone_acts.create"),
			|doc| {
				crate::view::defer(doc, |app| {
					create(app);
				});
			},
		);
		let path = destination(app, &into);
		let form = app.ui.mount_component::<DraftForm>(page, FormProps {
			dir,
			go,
			path: &path,
			name: &name,
			problem: None,
		});
		let field = app
			.ui
			.component_state::<DraftForm>(form)
			.expect("mounted New form")
			.field;
		app.tree.phone.draft = Some(Draft { dir, into, form, destination: None });
		app.ui.focus(field);
		// The caret before the extension: the stem selected, as a rename's.
		let stem = name.find('.').filter(|&i| i > 0).unwrap_or(name.len());
		app.ui
			.select_input_range(field, 0, name[..stem].chars().count());
	});
}

fn patch_new_msg(doc: &mut Document, msg: NodeId, value: &str, problem: Option<&str>) {
	ui!(patch doc, msg =>
		<div class="fb-new-msg" role="alert" hidden={problem.is_none()}>
			match problem {
				None => {},
				Some("taken") => {
					{stencil_i18n::tr!("files_carly.files_phone_acts.there_s_already_a")}
					<code>{value}</code>
					{stencil_i18n::tr!("files_carly.files_phone_acts.here")}
				},
				Some(text) => { {text} },
			}
		</div>
	);
}

fn destination(app: &Tern, into: &[u8]) -> String {
	let root = super::root_name(app);
	if into.is_empty() {
		format!("in {root}/")
	} else {
		format!("in {root}/{}/", String::from_utf8_lossy(into))
	}
}

/// Validate against the chosen directory, not the one the page displays.
fn check_new(app: &mut Tern) -> bool {
	let Some(draft) = app.tree.phone.draft.as_ref() else {
		return false;
	};
	let Some(controls) = app.ui.component_state::<DraftForm>(draft.form) else {
		return false;
	};
	let name = app.ui.input_value(controls.field).to_owned();
	let problem = match validate_name(&name) {
		Err(e) => Some(e.to_string()),
		Ok(()) if taken(app, &draft.into, &name) => Some(String::from("taken")),
		Ok(()) => None,
	};
	let was_valid = !app.ui.has_class(controls.field, "bad");
	let path = destination(app, &draft.into);
	let props = FormProps {
		dir:     draft.dir,
		go:      controls.go,
		path:    &path,
		name:    &name,
		problem: problem.as_deref(),
	};
	app.ui.patch_component::<DraftForm>(draft.form, props);
	if was_valid && problem.is_some() {
		touch::haptic(app, Haptic::Error);
	}
	problem.is_none()
}

/// Create: makes the entry where the draft says; the new row flashes where
/// it sorts.
fn create(app: &mut Tern) {
	if !check_new(app) {
		return;
	}
	let Some(draft) = app.tree.phone.draft.as_ref() else {
		return;
	};
	let Some(controls) = app.ui.component_state::<DraftForm>(draft.form) else {
		return;
	};
	let (dir, into) = (draft.dir, draft.into.clone());
	let name = app.ui.input_value(controls.field).to_owned();
	let rel = rows::join(&into, name.as_bytes());
	let Some((_, path)) = super::abs(app, &rel) else {
		return;
	};
	phone_sheet::close(app);
	let what = if dir { "folder" } else { "file" };
	if !dir {
		app.tree.phone.fresh = Some(rel.clone());
	}
	app.tree.phone.flash = Some(rel);
	if app.tree.phone.dir != into {
		super::push(app, into);
	}
	filetree::run_op(
		&mut app.session,
		Op::Create { path, dir },
		stencil_i18n::tr!(
			"files_carly.files_phone_acts.new_what_name",
			what = stencil_i18n::Arg::display(&what),
			name = stencil_i18n::Arg::display(&name)
		),
		false,
		false,
	);
	app.render();
}

/// The destination: a page of the New sheet listing folders; Use This
/// Folder takes the one shown.
fn choose_dest(app: &mut Tern) {
	let Some(into) = app.tree.phone.draft.as_ref().map(|d| d.into.clone()) else {
		return;
	};
	phone_sheet::push(
		app,
		stencil_i18n::tr!("files_carly.files_phone_acts.where"),
		move |app: &mut Tern, page| {
			let host = app.ui.create(Tag::Div);
			app.ui.append(page, host);
			app.ui.on_action::<DestAction>(host, move |doc, act| {
				let act = act.clone();
				crate::view::defer(doc, move |app| match act {
					DestAction::Use(here) => {
						if let Some(d) = app.tree.phone.draft.as_mut() {
							d.into = here;
							d.destination = None;
						}
						phone_sheet::pop(app);
						check_new(app);
					},
					DestAction::Open(dir) => open_dest(app, host, dir),
				});
				true
			});
			open_dest(app, host, into);
		},
	);
}

fn open_dest(app: &mut Tern, host: NodeId, dir: Vec<u8>) {
	if let Some(root) = app.session.files.root()
		&& let Some(n) = root.tree.resolve(&dir)
		&& root.tree.load(n) == Load::Unloaded
	{
		app.session
			.files
			.list(n, stencil_files::proto::Prio::Reveal);
	}
	if let Some(d) = app.tree.phone.draft.as_mut() {
		d.destination = Some((host, dir.clone()));
	}
	fill_dest(app, host, dir);
}

/// Fills the destination page with folder `dir`'s folders.
fn fill_dest(app: &mut Tern, host: NodeId, dir: Vec<u8>) {
	let folders: Vec<(String, Vec<u8>)> = {
		let Some(root) = app.session.files.root() else {
			return;
		};
		let tree = &root.tree;
		let node = if dir.is_empty() {
			Some(tree.root())
		} else {
			tree.resolve(&dir)
		};
		node
			.filter(|&n| tree.load(n) == Load::Loaded)
			.map_or_default(|n| {
				tree
					.kids(n)
					.iter()
					.filter(|&&k| tree.kind(k).is_dir())
					.map(|&k| {
						let name = tree.name_str(k).into_owned();
						let rel = rows::join(&dir, name.as_bytes());
						(name, rel)
					})
					.collect()
			})
	};
	let label = super::leaf(app, &dir);
	let up = (!dir.is_empty()).then(|| super::parent(&dir).to_vec());
	let doc = &mut app.ui;
	ui!(patch doc, host =>
		<div class="fb-dest-body">
			<div class="ps-group" role="group"
				aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.folders")}>
				<button class="ps-row" type="button" on:click={DestAction::Use(dir.clone())}>
					<Icon props={Icon::Check}/>
					<span class="ps-lbl">{stencil_i18n::tr!(
						"files_carly.files_phone_acts.use_label",
						label = stencil_i18n::Arg::display(&label)
					)}</span>
				</button>
				if let Some(up) = up {
					<button class="ps-row" type="button"
						on:click={DestAction::Open(up.clone())}>
						<Icon props={Icon::Back}/>
						<span class="ps-lbl">{stencil_i18n::tr!("files_carly.files_phone_acts.up_a_folder")}</span>
					</button>
				}
			</div>
			<div class="ps-group" role="group"
				aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.in_this_folder")}>
				for (name, rel) in &folders, key = rel.clone() {
					<button class="ps-row" type="button"
						on:click={DestAction::Open(rel.clone())}>
						<Icon props={Icon::Folder}/>
						<span class="ps-lbl">{name.as_str()}</span>
						<span class="ps-chev" aria-hidden="true"><i:chev-r/></span>
					</button>
				}
			</div>
		</div>
	);
}

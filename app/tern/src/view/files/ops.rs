//! File operations from the tree.
//!
//! The inline rename field and the phantom new entry, trash, copy / cut /
//! paste, undo, the path and terminal helpers and Quick Look, plus the toasts
//! the engines' outcomes become.
//!
//! The rename field is one `input.ft-rename` floating over the row's label
//! inside `.ft-main` (never in the row pool, so recycling can't destroy
//! it), with `div.ft-rename-msg` under it for validation; a new entry is the
//! same field at the row where the item will sort, with `.phantom`. The
//! rows make room ([`Naming`]): the field's fill lets a glass window's
//! desktop through, and would let them through too.

use std::path::{Path, PathBuf};

use stencil_files::{
	model::{Flat, Tree, View},
	ops::{Op, validate_name},
	proto,
};
use stencil_kit::{InlineEdit, InlineEditAction, InlineSelection, TREE_ROW, ToastLevel};
use stencil_ui::{EventKind, NodeId, ScrollBehavior, Tag, css::Property as P};
use stencil_window::{
	ClipboardData,
	system::{DialogResult, MessageBox, MessageKind},
};

use super::{Tern, TreeAction, file, input};
use crate::{
	filetree,
	session::{file::FileRef, hosts},
	view::{
		keymap, phone_sheet,
		touch::{self, Haptic},
	},
};

/// The files view's operation state ([`super::TreeView::ops`]).
#[derive(Default)]
pub struct OpsState {
	/// The rename field showing.
	field: Option<Field>,
	/// The body's scroll listener that keeps the field over its row.
	attached: bool,
	/// Paths copied from the tree (⌘C), pasted by ⌘V.
	copied: Option<(hosts::HostId, Vec<PathBuf>)>,
	/// A remote trash in flight: its host and items (a "no trash" failure
	/// offers a permanent delete).
	trashing: Option<(hosts::HostId, Vec<PathBuf>)>,
	/// Destination held while the window reads the pasteboard for
	/// [`paste_clipboard`].
	pub paste_pending: Option<FileRef>,
	/// Files waiting for the browser, ordered across download actions.
	#[cfg(wasm)]
	pub(in crate::view) downloads: crate::view::web_download::Queue,
}

impl OpsState {
	/// Whether the inline rename or new-entry field is currently open.
	pub(super) const fn is_renaming(&self) -> bool {
		self.field.is_some()
	}

	/// What the open field asks of the rows.
	pub(super) fn naming(&self) -> Option<Naming> {
		self.field.as_ref().map(|f| {
			if f.gap {
				Naming::New(f.row, f.depth)
			} else {
				Naming::Rename(f.row)
			}
		})
	}
}

/// Which rows give way to the open name field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Naming {
	/// The field stands in for this row's label.
	Rename(usize),
	/// The field inserts a row at this index and depth.
	New(usize, u16),
}

/// The inline name field.
struct Field {
	/// `input.ft-rename`.
	input:    NodeId,
	/// `div.ft-rename-msg`.
	msg:      NodeId,
	/// The row it stands at in the tree shown now ([`follow`]).
	row:      usize,
	/// The indentation also determines the path over a new entry.
	depth:    u16,
	/// Tree and row generations at which the entry's place was found.
	revision: (u64, u64),
	/// Whether it has a row of its own there, pushing the others down: a new
	/// entry's, or a renamed one's that no longer shows.
	gap:      bool,
	/// What committing does.
	edit:     Edit,
}

/// What the field edits.
enum Edit {
	/// Renames this entry.
	Rename {
		/// The entry.
		from: PathBuf,
	},
	/// Creates an entry in folder `parent`.
	New {
		/// The folder.
		parent: PathBuf,
		/// A folder rather than a file.
		dir:    bool,
		/// The name it opened with, which places it among the rows.
		name:   String,
	},
}

/// A question asked by a message box.
enum Ask {
	/// Trash these although some are dirty in an editor block.
	TrashDirty {
		/// Where they are.
		host:  hosts::HostId,
		/// What to trash.
		items: Vec<PathBuf>,
	},
	/// Delete these permanently.
	Delete {
		/// Where they are.
		host:  hosts::HostId,
		/// What to delete.
		items: Vec<PathBuf>,
	},
}

/// Why [`confirm_delete`] asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
	/// The host could not trash the items.
	NoTrash,
	/// The user asked to delete them permanently.
	Asked,
}

/// Shows an operation's toast: errors in `--bad`, successes offering
/// **Undo ⌘Z** for 6 s when `undo`. On the phone, an outcome's haptic goes
/// with it and Undo is the phone's toast, in thumb reach.
pub fn toast(app: &mut Tern, text: &str, sub: &str, error: bool, undo: bool) {
	if let Some((host, items)) = app.tree.ops.trashing.take()
		&& error
		&& sub.to_lowercase().contains("trash")
	{
		// The host has no trash: offer the permanent delete instead.
		confirm_delete(app, host, items, Why::NoTrash);
		return;
	}
	if super::super::phone::on(app) {
		let feel = if error {
			Haptic::Error
		} else {
			Haptic::Success
		};
		touch::haptic(app, feel);
		if undo && !error {
			phone_sheet::undo_toast(app, text, |app| self::undo(app, false));
			return;
		}
	}
	if error {
		stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, text, sub);
	} else if undo {
		stencil_kit::toast_action(
			&mut app.ui,
			ToastLevel::Success,
			text,
			sub,
			&stencil_i18n::tr!("files_carly.files_ops.undo"),
			&keymap::chord_label("cmd+z"),
			|doc| {
				crate::view::defer(doc, |app| {
					self::undo(app, false);
				});
			},
		);
	} else {
		stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, text, sub);
	}
}

/// Undoes (or redoes) the last tree operation; beeps when there is none.
pub fn undo(app: &mut Tern, redo: bool) {
	if filetree::undo(&mut app.session, redo) {
		super::sync(app);
	} else {
		app.system.beep();
	}
}

/// Auto-reveal or a pending rename may select a row while a menu is open.
#[derive(Clone, Copy)]
pub(super) enum Destination {
	/// The displayed root, regardless of the selection.
	Root,
	/// The selected folder or file's parent, falling back to the root.
	Cursor,
}

/// The destination folder's row (none for the root) and path.
fn target_dir(app: &Tern, dest: Destination) -> Option<(Option<usize>, PathBuf)> {
	let root = app.session.files.root()?;
	let cursor = match dest {
		Destination::Root => None,
		Destination::Cursor => input::cursor(app),
	};
	let Some(i) = cursor else {
		return Some((None, root.key.path.clone()));
	};
	let (_, path, dir) = super::row_path(app, i)?;
	if dir {
		return Some((Some(i), path));
	}
	let (_, flat, _) = root.shown();
	let depth = flat.get(i)?.depth;
	let parent = (0..i)
		.rev()
		.find(|&k| flat.get(k).is_some_and(|r| r.depth < depth));
	let path = path
		.parent()
		.map_or_else(|| root.key.path.clone(), Path::to_path_buf);
	Some((parent, path))
}

/// ⌘N / ⇧⌘N: a phantom entry named `untitled` / `untitled folder` in
/// rename mode where it will sort.
pub(super) fn new_entry(app: &mut Tern, dir: bool, dest: Destination) {
	commit_open(app);
	let Some((folder, parent)) = target_dir(app, dest) else {
		return;
	};
	if let Some(f) = folder {
		let open = app.session.files.root().is_some_and(|r| {
			let (tree, flat, _) = r.shown();
			flat.get(f).is_some_and(|row| tree.is_open(row.tail))
		});
		if !open {
			input::toggle_row(app, f, false);
		}
	}
	let Some(root) = app.session.files.root() else {
		return;
	};
	let view = filetree::view_of(&app.session);
	let (tree, flat, _) = root.shown();
	let dir_node = folder
		.and_then(|f| flat.get(f))
		.map_or_else(|| tree.root(), |r| r.tail);
	let base = if dir { "untitled folder" } else { "untitled" };
	let name = free_name(base, |n| {
		tree.child(dir_node, n.as_bytes(), true).is_some()
			|| tree.child(dir_node, n.as_bytes(), false).is_some()
	});
	let (row, depth) = new_place(tree, flat, view, folder, dir, &name);
	let label = if dir {
		stencil_i18n::tr!("files_carly.files_ops.new_folder_name")
	} else {
		stencil_i18n::tr!("files_carly.files_ops.new_file_name")
	};
	let edit = Edit::New { parent, dir, name: name.clone() };
	show_field(app, row, depth, &name, &label, dir, edit);
	reveal(app);
}

/// The row and depth at which a new entry `name` sorts in the folder on row
/// `folder` (the root for none).
fn new_place(
	tree: &Tree,
	flat: &Flat,
	view: View,
	folder: Option<usize>,
	dir: bool,
	name: &str,
) -> (usize, u16) {
	let (start, end, depth) = match folder.and_then(|f| flat.get(f).map(|r| (f, r))) {
		Some((f, row)) => (f + 1, flat.subtree_end(f), row.depth + 1),
		None => (0, flat.len(), 0),
	};
	let row = (start..end)
		.find(|&k| {
			flat.get(k).is_some_and(|r| {
				r.depth == depth && view.new_before(tree, dir, name.as_bytes(), r.node)
			})
		})
		.unwrap_or(end);
	(row, depth)
}

/// `base`, else `base 2`, `base 3`… until `taken` says no.
fn free_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
	if !taken(base) {
		return base.to_owned();
	}
	let mut n = 2u32;
	loop {
		let name = format!("{base} {n}");
		if !taken(&name) {
			return name;
		}
		n += 1;
	}
}

/// F2: renames the cursor row.
pub fn rename_cursor(app: &mut Tern) {
	match input::cursor(app) {
		Some(i) => rename_row(app, i),
		None => app.system.beep(),
	}
}

/// Selects the row showing `path` and renames it (a single suffixed paste).
pub fn rename_path(app: &mut Tern, path: &Path) {
	let Some(root) = app.session.files.root() else {
		return;
	};
	let Some(rel) = filetree::under_root(root, root.key.host, path) else {
		return;
	};
	let (tree, flat, _) = root.shown();
	let Some(node) = tree.resolve(&rel) else {
		return;
	};
	let Some(i) = flat.find(tree, node) else {
		return;
	};
	input::select_only(app, i);
	rename_row(app, i);
}

/// Opens the rename field over row `i`.
fn rename_row(app: &mut Tern, i: usize) {
	commit_open(app);
	let Some((_, path, dir)) = super::row_path(app, i) else {
		return;
	};
	let Some(depth) = app
		.session
		.files
		.root()
		.and_then(|r| r.shown().1.get(i))
		.map(|r| r.depth)
	else {
		return;
	};
	let name = path
		.file_name()
		.map_or_default(|n| n.to_string_lossy().into_owned());
	super::scroll_to(app, i, false);
	show_field(
		app,
		i,
		depth,
		&name,
		&stencil_i18n::tr!(
			"files_carly.files_ops.rename_name",
			name = stencil_i18n::Arg::display(&name)
		),
		dir,
		Edit::Rename { from: path },
	);
}

/// Mounts the field over row `row` at indent `depth`.
fn show_field(
	app: &mut Tern,
	row: usize,
	depth: u16,
	name: &str,
	aria: &str,
	dir: bool,
	edit: Edit,
) {
	let body = super::body(app);
	let (Some(main), Some(root)) = (app.ui.parent(body), app.session.files.root()) else {
		return;
	};
	let (tree, flat, _) = root.shown();
	let revision = (tree.generation(), flat.generation());
	let phantom = matches!(edit, Edit::New { .. });
	let doc = &mut app.ui;
	let input = doc.mount_component::<InlineEdit>(
		main,
		InlineEdit::default()
			.value(name)
			.label(aria)
			.class("ft-rename")
			.selection(if dir {
				InlineSelection::All
			} else {
				InlineSelection::Stem
			}),
	);
	doc.on_action::<InlineEditAction>(input, |doc, act| {
		match act {
			InlineEditAction::Input(_) => crate::view::defer(doc, |app| {
				check(app);
			}),
			InlineEditAction::Commit(_) | InlineEditAction::Blur(_) => {
				crate::view::defer(doc, commit);
			},
			InlineEditAction::Cancel => crate::view::defer(doc, |app| {
				close(app);
				super::focus_rows(app);
			}),
			InlineEditAction::Move(..) => {},
		}
		true
	});
	doc.toggle_class(input, "phantom", phantom);
	doc.toggle_class(input, "dir", dir);
	doc.style(input).var("--d", u32::from(depth));
	let msg = doc.create(Tag::Div);
	doc.append(main, msg);
	stencil_ui::ui!(patch doc, msg =>
		<div class="ft-rename-msg" role="alert" hidden="true"/>
	);
	doc.style(msg).var("--d", u32::from(depth));
	if !app.tree.ops.attached {
		app.tree.ops.attached = true;
		app.ui
			.on(body, EventKind::Scroll, |doc, _| crate::view::defer(doc, place));
	}
	app.tree.ops.field = Some(Field { input, msg, row, depth, revision, gap: phantom, edit });
	app.ui.toggle_class(body, "naming", phantom);
	place(app);
	super::rows::fill(app, None);
}

/// Keeps the field at its entry as the tree changes around it, in view if it
/// was. A renamed entry that no longer shows leaves the field a row of its
/// own, so what was typed stays.
pub(super) fn follow(app: &mut Tern) {
	let (Some(field), Some(root)) = (app.tree.ops.field.as_mut(), app.session.files.root()) else {
		return;
	};
	let (tree, flat, _) = root.shown();
	// Scrolling refills the viewport too. Only a changed model needs a search.
	let revision = (tree.generation(), flat.generation());
	if field.revision == revision {
		return;
	}
	field.revision = revision;
	let node = |path: &Path| tree.resolve(&filetree::under_root(root, root.key.host, path)?);
	let (at, phantom) = match &field.edit {
		Edit::Rename { from } => {
			let row = node(from).and_then(|n| flat.find(tree, n));
			(row.and_then(|i| Some((i, flat.get(i)?.depth))), false)
		},
		Edit::New { parent, dir, name } => {
			let view = filetree::view_of(&app.session);
			let at = node(parent).and_then(|n| {
				let folder = if n == tree.root() {
					None
				} else {
					Some(flat.find(tree, n)?)
				};
				Some(new_place(tree, flat, view, folder, *dir, name))
			});
			(at, true)
		},
	};
	let gap = phantom || at.is_none();
	let row = at.map_or_else(|| field.row.min(flat.len()), |(row, _)| row);
	let depth = at.map_or(field.depth, |(_, depth)| depth);
	if (row, gap, depth) == (field.row, field.gap, field.depth) {
		return;
	}
	let (input, msg, old) = (field.input, field.msg, field.row);
	field.row = row;
	field.gap = gap;
	field.depth = depth;
	let body = super::body(app);
	let stride = super::rows::stride(app);
	let top = old as f32 * stride - app.ui.node(body).scroll[1];
	let shown = top > -stride && top < app.ui.client_size(body).h;
	app.ui.style(input).var("--d", u32::from(depth));
	app.ui.style(msg).var("--d", u32::from(depth));
	app.ui.toggle_class(body, "naming", gap);
	place(app);
	if shown {
		reveal(app);
	}
}

/// Scrolls the field into view once the rows are laid out. A new entry's can
/// stand past the last row, where [`super::scroll_to`] has no row to reveal.
fn reveal(app: &mut Tern) {
	let (Some(row), Some(items)) = (app.tree.ops.field.as_ref().map(|f| f.row), super::items(app))
	else {
		return;
	};
	let body = super::body(app);
	let stride = super::rows::stride(app);
	app.ui.after_layout(items, move |doc| {
		let scroll = doc.node(body).scroll[1];
		let top = row as f32 * stride;
		let height = doc.client_size(body).h;
		let inset = doc
			.node(body)
			.style()
			.computed
			.px(P::ScrollPaddingBottom, height);
		let to = scroll.max(top + stride + inset - height).min(top);
		doc.scroll_to(body, 0.0, to, ScrollBehavior::Instant);
		doc.emit(items, TreeAction::RevealDone { row, focus: false });
	});
}

/// Keeps the field over its row as the body scrolls (the field's px are the
/// sheet's: the scroll offset goes over the zoom).
pub(super) fn place(app: &mut Tern) {
	let Some(f) = app.tree.ops.field.as_ref() else {
		return;
	};
	let (input, msg) = (f.input, f.msg);
	let scroll = app.ui.node(super::body(app)).scroll[1] / super::zoom::factor(app);
	let top = f.row as f32 * TREE_ROW - scroll;
	app.ui.style(input).set(P::Top, top);
	app.ui.style(msg).set(P::Top, top + TREE_ROW);
}

/// Why the typed name can't be used; `None` when it can.
fn problem(app: &Tern) -> Option<String> {
	let f = app.tree.ops.field.as_ref()?;
	let name = app.ui.input_value(f.input);
	let root = app.session.files.root()?;
	let (tree, ..) = root.shown();
	let taken = |path: &Path| {
		filetree::under_root(root, root.key.host, path)
			.is_some_and(|rel| tree.resolve(&rel).is_some())
	};
	match &f.edit {
		Edit::Rename { from, .. } => {
			if let Err(e) = validate_name(name) {
				return Some(e.to_string());
			}
			let old = from.file_name().map_or_default(|n| n.to_string_lossy());
			let to = crate::pathlink::with_file_name(from, name);
			(!old.eq_ignore_ascii_case(name) && taken(&to)).then(|| {
				stencil_i18n::tr!(
					"files_carly.files_ops.name_already_exists",
					name = stencil_i18n::Arg::display(&name)
				)
			})
		},
		Edit::New { parent, .. } => {
			for part in name.split('/') {
				if let Err(e) = validate_name(part) {
					return Some(e.to_string());
				}
			}
			taken(&proto::join(parent, name.as_bytes())).then(|| {
				stencil_i18n::tr!(
					"files_carly.files_ops.name_already_exists",
					name = stencil_i18n::Arg::display(&name)
				)
			})
		},
	}
}

/// Shows or hides the validation message; whether the name is usable.
fn check(app: &mut Tern) -> bool {
	let Some(msg) = app.tree.ops.field.as_ref().map(|f| f.msg) else {
		return false;
	};
	let problem = problem(app);
	stencil_ui::ui!(patch &mut app.ui, msg =>
		<div class="ft-rename-msg" role="alert" hidden={problem.is_none()}>
			{problem.as_deref()}
		</div>
	);
	problem.is_none()
}

/// Commits the field (⏎, blur); an unusable name keeps it open on ⏎ and
/// cancels on blur.
fn commit(app: &mut Tern) {
	let Some(input) = app.tree.ops.field.as_ref().map(|f| f.input) else {
		return;
	};
	let blurred = app.ui.focused() != Some(input);
	if !check(app) {
		if blurred {
			close(app);
		} else {
			app.system.beep();
		}
		return;
	}
	let name = app.ui.input_value(input).to_owned();
	let Some(field) = close(app) else { return };
	match field.edit {
		Edit::Rename { from, .. } => {
			let old = from
				.file_name()
				.map_or_default(|n| n.to_string_lossy().into_owned());
			if old != name {
				let to = crate::pathlink::with_file_name(&from, &name);
				filetree::run_op(
					&mut app.session,
					Op::Rename { from, to },
					stencil_i18n::tr!(
						"files_carly.files_ops.rename_old",
						old = stencil_i18n::Arg::display(&old)
					),
					false,
					false,
				);
			}
		},
		Edit::New { parent, dir, .. } => {
			let path = proto::join(&parent, name.as_bytes());
			let what = if dir { "folder" } else { "file" };
			filetree::run_op(
				&mut app.session,
				Op::Create { path, dir },
				stencil_i18n::tr!(
					"files_carly.files_ops.new_what_name",
					what = stencil_i18n::Arg::display(&what),
					name = stencil_i18n::Arg::display(&name)
				),
				!dir,
				false,
			);
		},
	}
	if !blurred {
		super::focus_rows(app);
	}
	super::sync(app);
}

/// Removes the field; what it was.
fn close(app: &mut Tern) -> Option<Field> {
	let field = app.tree.ops.field.take()?;
	app.ui.remove(field.input);
	app.ui.remove(field.msg);
	let body = super::body(app);
	app.ui.remove_class(body, "naming");
	super::rows::fill(app, None);
	Some(field)
}

/// Commits a field left open before another one opens.
fn commit_open(app: &mut Tern) {
	if app.tree.ops.field.is_some() {
		commit(app);
	}
}

/// The normalized selection's paths and host.
pub(super) fn selection(app: &Tern) -> Option<(hosts::HostId, Vec<PathBuf>)> {
	let root = app.session.files.root()?;
	let rows = filetree::top_most(root);
	let paths = if rows.is_empty() {
		input::cursor(app)
			.and_then(|i| super::row_path(app, i))
			.map_or_default(|(_, p, _)| vec![p])
	} else {
		filetree::paths_of(root, rows)
	};
	(!paths.is_empty()).then_some((root.key.host, paths))
}

/// "files.rs" for one path, "3 items" for several.
fn count_label(paths: &[PathBuf]) -> String {
	match paths {
		[one] => one
			.file_name()
			.map_or_default(|n| n.to_string_lossy().into_owned()),
		many => stencil_i18n::tr!(
			"files_carly.files_ops.count_plural_one_item_other_items",
			count = many.len()
		),
	}
}

/// ⌘⌫ / ⌦: moves the selection to the trash, asking first when some of it
/// is dirty in an editor block.
pub fn trash_selection(app: &mut Tern) {
	let Some((host, paths)) = selection(app) else {
		app.system.beep();
		return;
	};
	let dirty = unsaved(app, host, &paths);
	if dirty.is_empty() {
		trash(app, host, paths);
		return;
	}
	let message = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(stencil_i18n::tr!("files_carly.files_ops.move_to_trash").into_owned()),
		message:  stencil_i18n::tr!("files_carly.files_ops.trash_files_with_unsaved_changes")
			.into_owned(),
		detail:   Some(unsaved_warning(&dirty)),
		buttons:  vec![
			stencil_i18n::tr!("files_carly.files_ops.move_to_trash").into_owned(),
			stencil_i18n::tr!("files_carly.files_ops.cancel").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	crate::view::ask::message_box_then(app, message, move |app: &mut Tern, result| {
		answer(app, Ask::TrashDirty { host, items: paths }, &result);
	});
}

/// ⇧⌦: deletes the selection permanently, once confirmed.
pub fn delete_selection(app: &mut Tern) {
	let Some((host, paths)) = selection(app) else {
		app.system.beep();
		return;
	};
	confirm_delete(app, host, paths, Why::Asked);
}

/// The names of the files at or under `paths` on `host` that are dirty in an
/// editor block.
fn unsaved(app: &Tern, host: hosts::HostId, paths: &[PathBuf]) -> Vec<String> {
	app.session
		.file_block_ids()
		.into_iter()
		.filter_map(|id| app.session.pane(id).and_then(|p| p.file()))
		.filter(|b| {
			b.dirty && b.file.host == host && paths.iter().any(|p| b.file.path.starts_with(p))
		})
		.map(|b| {
			b.file
				.path
				.file_name()
				.map_or_default(|n| n.to_string_lossy().into_owned())
		})
		.collect()
}

/// Names the `dirty` files and says their editors hold unsaved changes.
fn unsaved_warning(dirty: &[String]) -> String {
	format!(
		"{}\n\n{}",
		dirty.join("\n"),
		stencil_i18n::tr!("files_carly.files_ops.there_are_unsaved_changes_in_an_editor")
	)
}

/// Moves `items` on `host` to the Trash, asking nothing (the phone's
/// Delete: its toast offers Undo; a host without a Trash asks first).
pub fn trash_paths(app: &mut Tern, host: hosts::HostId, items: Vec<PathBuf>) {
	trash(app, host, items);
}

/// Runs the trash (a remote failure for want of a trash offers a delete).
fn trash(app: &mut Tern, host: hosts::HostId, items: Vec<PathBuf>) {
	let label =
		stencil_i18n::tr!("files_carly.files_ops.moved_items_to_trash", items = count_label(&items));
	app.tree.ops.trashing = (host != hosts::LOCAL).then(|| (host, items.clone()));
	filetree::run_op_on(&mut app.session, host, Op::Trash { items }, label, false, false);
	super::sync(app);
}

/// Asks before deleting `items` on `host` permanently (on the phone, in a
/// sheet that names them, a warning tick as it asks).
fn confirm_delete(app: &mut Tern, host: hosts::HostId, items: Vec<PathBuf>, why: Why) {
	let what = count_label(&items);
	let dirty = unsaved(app, host, &items);
	if super::super::phone::on(app) {
		let spec = phone_sheet::Spec::new(stencil_i18n::tr!(
			"files_carly.files_ops.delete_what_permanently",
			what = stencil_i18n::Arg::display(&what)
		))
		.confirm()
		.class("fb-confirm")
		.skins(&[super::FILES]);
		phone_sheet::open(app, spec, move |app: &mut Tern, parts| {
			let ui = &mut app.ui;
			let body = if why == Why::NoTrash {
				stencil_i18n::tr!(
					"files_carly.files_ops.this_host_has_no_trash_so_this_can_t_be_undone"
				)
			} else {
				stencil_i18n::tr!("files_carly.files_ops.this_can_t_be_undone")
			};
			stencil_ui::ui!(retain ui, parts.page => <p class="fb-cf-body">{body}</p>);
			if !dirty.is_empty() {
				for line in unsaved_warning(&dirty).lines().filter(|l| !l.is_empty()) {
					// One `<p>` each: a retained template would reuse one node.
					let p = ui.create(Tag::P);
					ui.append(parts.page, p);
					stencil_ui::ui!(patch ui, p => <p class="fb-cf-body">{line.to_owned()}</p>);
				}
			}
			let group =
				phone_sheet::group(ui, parts.foot, &stencil_i18n::tr!("files_carly.files_ops.delete"));
			phone_sheet::Row::new(stencil_i18n::tr!(
				"files_carly.files_ops.delete_what",
				what = stencil_i18n::Arg::display(&what)
			))
			.icon(tern_icons::Icon::Trash)
			.destructive()
			.on_click(move |doc| {
				let items = items.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					answer(app, Ask::Delete { host, items }, &DialogResult::Message {
						button:  0,
						checked: false,
					});
				});
			})
			.mount(ui, group);
		});
		touch::haptic(app, Haptic::Warning);
		return;
	}
	let mut detail = if why == Why::NoTrash {
		stencil_i18n::tr!("files_carly.files_ops.this_host_has_no_trash_items", items = what)
	} else if dirty == [what.as_str()] {
		// The warning below names the one item.
		String::new()
	} else {
		what
	};
	if !dirty.is_empty() {
		if !detail.is_empty() {
			detail.push_str("\n\n");
		}
		detail.push_str(&unsaved_warning(&dirty));
	}
	let message = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(stencil_i18n::tr!("files_carly.files_ops.delete").into_owned()),
		message:  stencil_i18n::tr!("files_carly.files_ops.delete_permanently_this_can_t_be_undone")
			.into_owned(),
		detail:   Some(detail),
		buttons:  vec![
			stencil_i18n::tr!("files_carly.files_ops.delete").into_owned(),
			stencil_i18n::tr!("files_carly.files_ops.cancel").into_owned(),
		],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	crate::view::ask::message_box_then(app, message, move |app: &mut Tern, result| {
		answer(app, Ask::Delete { host, items }, &result);
	});
}

/// Message box `ask` answered `result`.
fn answer(app: &mut Tern, ask: Ask, result: &DialogResult) {
	let yes = matches!(result, DialogResult::Message { button: 0, .. });
	match ask {
		Ask::TrashDirty { host, items } if yes => trash(app, host, items),
		Ask::Delete { host, items } if yes => {
			let label =
				stencil_i18n::tr!("files_carly.files_ops.deleted_items", items = count_label(&items));
			filetree::run_op_on(&mut app.session, host, Op::Delete { items }, label, false, false);
			super::sync(app);
		},
		_ => {},
	}
}

/// ⌘C / ⌘X: the selection onto the pasteboard (local files and the paths
/// as text); a cut dims the rows until pasted or Esc.
pub fn copy(app: &mut Tern, cut: bool) {
	let Some((host, paths)) = selection(app) else {
		app.system.beep();
		return;
	};
	app.system.set_clipboard(ClipboardData {
		text: Some(join_paths(&paths)),
		files: if host == hosts::LOCAL {
			paths.clone()
		} else {
			Vec::new()
		},
		..ClipboardData::default()
	});
	if cut {
		app.session.files.cut = Some((host, paths));
		app.tree.ops.copied = None;
	} else {
		app.session.files.cut = None;
		app.tree.ops.copied = Some((host, paths));
	}
	app.session.files.generation += 1;
	super::sync(app);
}

/// Whether ⌘C copied rows on `host` that ⌘V can paste.
pub fn has_copied(app: &Tern, host: Option<hosts::HostId>) -> bool {
	app.tree
		.ops
		.copied
		.as_ref()
		.is_some_and(|(h, _)| Some(*h) == host)
}

/// Paths one per line.
fn join_paths(paths: &[PathBuf]) -> String {
	paths
		.iter()
		.map(|p| p.to_string_lossy())
		.collect::<Vec<_>>()
		.join("\n")
}

/// ⌘V: asks for the pasteboard; [`paste_clipboard`] pastes it.
pub(super) fn paste(app: &mut Tern, dest: Destination) {
	let Some((_, path)) = target_dir(app, dest) else {
		return;
	};
	if let Some(root) = app.session.files.root() {
		app.tree.ops.paste_pending = Some(FileRef { host: root.key.host, path });
	}
}

/// Pastes into the folder chosen before the clipboard read.
///
/// The tree's cut rows move, its copied rows copy (when the pasteboard still
/// holds them), else the pasteboard's files (Finder) copy in on a local root.
pub fn paste_clipboard(app: &mut Tern, dest: FileRef, data: ClipboardData) {
	let FileRef { host, path: into } = dest;
	if app
		.session
		.files
		.root()
		.is_none_or(|root| root.key.host != host)
	{
		return;
	}
	let ours = |paths: &[PathBuf]| data.files.is_empty() || data.files == paths;
	if let Some((h, items)) = app.session.files.cut.clone()
		&& h == host
		&& ours(&items)
	{
		let items: Vec<PathBuf> = items
			.into_iter()
			.filter(|p| p.parent() != Some(into.as_path()))
			.collect();
		if items.is_empty() || items.iter().any(|p| into.starts_with(p)) {
			app.system.beep();
			return;
		}
		let label =
			stencil_i18n::tr!("files_carly.files_ops.moved_items", items = count_label(&items));
		filetree::run_op(&mut app.session, Op::Move { items, into }, label, false, false);
		super::sync(app);
		return;
	}
	match app.tree.ops.copied.clone() {
		Some((h, items)) if h == host && ours(&items) => copy_into(app, items, into),
		_ if data.files.is_empty() => app.system.beep(),
		_ if host != hosts::LOCAL => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&format!("Files on {} can't be pasted on a remote host", hosts::THIS_MACHINE),
			&into.to_string_lossy(),
		),
		_ => copy_into(app, data.files, into),
	}
}

/// Pastes what Files copied (⌘C on the desktop) into folder `into` (the
/// phone's + › Paste).
pub fn paste_copied(app: &mut Tern, into: PathBuf) {
	match app.tree.ops.copied.clone() {
		Some((_, items)) => copy_into(app, items, into),
		None => app.system.beep(),
	}
}

/// Copies `items` into `into`; a single copy whose name was taken (the
/// engine suffixes it) opens rename.
fn copy_into(app: &mut Tern, items: Vec<PathBuf>, into: PathBuf) {
	let rename = matches!(items.as_slice(), [one] if one.parent() == Some(into.as_path())
	|| one.file_name().is_some_and(|name| {
		exists(app, &proto::join(&into, &proto::path_bytes(Path::new(name))))
	}));
	let label = stencil_i18n::tr!("files_carly.files_ops.copied_items", items = count_label(&items));
	filetree::run_op(&mut app.session, Op::Copy { items, into }, label, false, rename);
	super::sync(app);
}

/// Whether the loaded tree has `path`.
fn exists(app: &Tern, path: &Path) -> bool {
	app.session.files.root().is_some_and(|root| {
		filetree::under_root(root, root.key.host, path)
			.is_some_and(|rel| root.shown().0.resolve(&rel).is_some())
	})
}

/// Duplicate (menu): copies each selected entry beside itself.
pub fn duplicate(app: &mut Tern) {
	let Some((_, paths)) = selection(app) else {
		app.system.beep();
		return;
	};
	duplicate_paths(app, paths);
}

/// Copies each of `paths` beside itself.
pub fn duplicate_paths(app: &mut Tern, paths: Vec<PathBuf>) {
	let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
	for p in paths {
		let parent = p.parent().map_or_default(Path::to_path_buf);
		match groups.iter_mut().find(|(g, _)| *g == parent) {
			Some((_, items)) => items.push(p),
			None => groups.push((parent, vec![p])),
		}
	}
	for (into, items) in groups {
		copy_into(app, items, into);
	}
}

/// ⌥⌘C / ⌥⇧⌘C: the selection's paths (relative to the root) as text.
pub fn copy_paths(app: &mut Tern, relative: bool) {
	let Some((_, paths)) = selection(app) else {
		app.system.beep();
		return;
	};
	let base = app
		.session
		.files
		.root()
		.map_or_default(|r| r.key.path.clone());
	let paths: Vec<PathBuf> = if relative {
		paths
			.iter()
			.map(|p| {
				p.strip_prefix(&base)
					.map_or_else(|_| p.clone(), Path::to_path_buf)
			})
			.collect()
	} else {
		paths
	};
	app.system
		.set_clipboard(ClipboardData { text: Some(join_paths(&paths)), ..ClipboardData::default() });
	let what = if paths.len() == 1 { "path" } else { "paths" };
	let text = if relative {
		stencil_i18n::tr!(
			"files_carly.files_ops.copied_relative_what",
			what = stencil_i18n::Arg::display(&what)
		)
	} else {
		stencil_i18n::tr!(
			"files_carly.files_ops.copied_what",
			what = stencil_i18n::Arg::display(&what)
		)
	};
	stencil_kit::toast(&mut app.ui, &text, &paths[0].to_string_lossy());
}

/// The focused pane when it is a terminal block.
fn terminal(app: &Tern) -> Option<u64> {
	app.session
		.focused()
		.filter(|p| p.term.is_some() && p.file().is_none())
		.map(|p| p.id)
}

/// ⌥⏎: types the selection's paths into the focused terminal block
/// (relative to its directory); focus stays in the tree.
pub fn insert_paths(app: &mut Tern) {
	let (Some((_, paths)), Some(id)) = (selection(app), terminal(app)) else {
		app.system.beep();
		return;
	};
	let Some(cwd) = app.session.pane(id).map(|p| p.dir.path.clone()) else {
		return;
	};
	let mut text = crate::browse::insert_text(&cwd, &paths);
	text.push(' ');
	app.paste_into(id, &text, Vec::new());
	app.render();
}

/// ⇧⏎: `cd` into the folder (or the file's folder) in the focused terminal
/// block when it waits at its prompt.
pub fn cd_here(app: &mut Tern) {
	let Some((_, dir)) = target_dir(app, Destination::Cursor) else {
		return;
	};
	let Some(id) = terminal(app) else {
		app.system.beep();
		return;
	};
	let Some(pane) = app.session.pane(id) else {
		return;
	};
	if pane.commands.running.is_some() || !pane.at_prompt() {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&stencil_i18n::tr!(
				"files_carly.files_ops.busy_inserts_the_path_instead",
				keys = stencil_kit::named_chord(&["alt", "enter"])
			),
			"",
		);
		return;
	}
	let line = format!("cd {}\r", crate::browse::insert_text(&pane.dir.path, &[dir]));
	if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) {
		term.write(line.as_bytes());
	}
	app.render();
}

/// ⌘T: a new tab in the folder (or the file's folder).
pub fn new_tab_here(app: &mut Tern) {
	let Some((_, dir)) = target_dir(app, Destination::Cursor) else {
		return;
	};
	app.session.new_tab_in(dir);
	app.render();
}

/// Split here: a shell block beside the focused one in the folder.
pub fn split_here(app: &mut Tern) {
	let Some((_, dir)) = target_dir(app, Destination::Cursor) else {
		return;
	};
	app.session.split_in(crate::layout::Axis::Row, dir);
	app.render();
}

/// ⌥⌘R: the selection in Finder (local roots only).
pub fn reveal_in_finder(app: &mut Tern) {
	match selection(app) {
		Some((hosts::LOCAL, paths)) => app.system.reveal_path(paths[0].clone()),
		_ => app.system.beep(),
	}
}

/// The remote folder Upload Files… uploads into: with `at_cursor` the
/// cursor folder or a cursor file's folder, else the root; `None` on this
/// machine's tree.
#[cfg(desktop)]
pub fn upload_dir(app: &Tern, at_cursor: bool) -> Option<(hosts::HostId, String)> {
	let root = app.session.files.root()?;
	if hosts::on_this_machine(root.key.host) {
		return None;
	}
	let cursor = at_cursor
		.then(|| input::cursor(app).and_then(|i| super::row_path(app, i)))
		.flatten();
	let dir = match cursor {
		Some((_, path, true)) => path,
		Some((_, path, false)) => path
			.parent()
			.map_or_else(|| root.key.path.clone(), Path::to_path_buf),
		None => root.key.path.clone(),
	};
	Some((root.key.host, dir.to_string_lossy().into_owned()))
}

/// Upload Files…: asks for files and folders of this machine and uploads
/// them into [`upload_dir`] (the root's unless `at_cursor`; a local tree
/// beeps).
#[cfg(desktop)]
pub fn upload_files(app: &mut Tern, at_cursor: bool) {
	match upload_dir(app, at_cursor) {
		Some((host, dir)) => crate::view::transfer::pick_upload(app, host, dir, None),
		None => app.system.beep(),
	}
}

/// Whether the tree has a selection the current platform can download.
#[cfg(any(desktop, wasm))]
pub fn can_download(app: &Tern) -> bool {
	#[cfg(desktop)]
	{
		download_selection(app).is_some()
	}
	#[cfg(wasm)]
	{
		if super::super::phone::on(app) {
			super::phone::download_selection(app).is_some()
		} else {
			web_download_rows(app).is_some()
		}
	}
}

/// The selected rows of a remote tree (else the cursor row), as Download
/// takes them; `None` on this machine's tree or with nothing selected.
#[cfg(desktop)]
fn download_selection(app: &Tern) -> Option<(hosts::HostId, Vec<crate::daemon::open::Remote>)> {
	let root = app.session.files.root()?;
	if hosts::on_this_machine(root.key.host) {
		return None;
	}
	let rows = filetree::top_most(root);
	let rows = if rows.is_empty() {
		input::cursor(app).into_iter().collect()
	} else {
		rows
	};
	let files: Vec<_> = rows
		.into_iter()
		.filter_map(|i| super::row_path(app, i))
		.map(|(_, path, dir)| crate::daemon::open::Remote {
			path: path.to_string_lossy().into_owned(),
			dir,
		})
		.collect();
	(!files.is_empty()).then_some((root.key.host, files))
}

/// Download: copies the selection of a remote tree into this machine's
/// Downloads folder (a local tree beeps).
#[cfg(desktop)]
pub fn download(app: &mut Tern) {
	match download_selection(app) {
		Some((host, files)) => crate::view::transfer::download(app, host, files, None),
		None => app.system.beep(),
	}
}

/// Whether the browser can save a tree row listed as `kind`: a file or a
/// link to one, never a folder, socket or device.
#[cfg(wasm)]
pub(super) const fn web_downloadable(kind: stencil_files::listing::Kind) -> bool {
	use stencil_files::listing::Kind;
	matches!(kind, Kind::File | Kind::SymlinkFile)
}

/// The rows Download takes on the web: the whole selection, only when every
/// row of it is a file.
#[cfg(wasm)]
fn web_download_rows(app: &Tern) -> Option<Vec<usize>> {
	let root = app.session.files.root()?;
	let (tree, flat, _) = root.shown();
	let mut rows = filetree::top_most(root);
	if rows.is_empty() {
		rows.push(input::cursor(app)?);
	}
	rows
		.iter()
		.all(|&i| {
			flat
				.get(i)
				.is_some_and(|row| web_downloadable(tree.kind(row.tail)))
		})
		.then_some(rows)
}

/// Gives the selected files to the browser's Downloads flow.
#[cfg(wasm)]
pub fn download(app: &mut Tern) {
	let files = if super::super::phone::on(app) {
		let Some((root, picked)) = super::phone::download_selection(app) else {
			app.system.beep();
			return;
		};
		picked
			.iter()
			.map(|rel| FileRef { host: root.key.host, path: root.abs(rel) })
			.collect()
	} else {
		let Some(rows) = web_download_rows(app) else {
			app.system.beep();
			return;
		};
		rows
			.into_iter()
			.filter_map(|i| super::row_path(app, i))
			.map(|(host, path, _)| FileRef { host, path })
			.collect()
	};
	crate::view::web_download::enqueue(app, files);
}

/// Space: a file glimpses (focus stays) and Space again on it closes the
/// glimpse (Quick Look); a folder toggles.
pub fn toggle_glimpse(app: &mut Tern, row: usize) {
	let Some((host, path, dir)) = super::row_path(app, row) else {
		return;
	};
	if dir {
		input::toggle_row(app, row, false);
		return;
	}
	let file = FileRef { host, path };
	// The glimpse names the file its row links to.
	let shown = file::glimpsed(app).is_some_and(|shown| {
		shown.host == file.host
			&& (shown.path == file.path || shown.path == file::resolve(app, &file))
	});
	if shown {
		crate::view::glimpse::escape(app);
		super::focus_rows(app);
	} else {
		super::activate(app, row, file::Where::Glimpse, false);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn free_names_count_up_from_two() {
		assert_eq!(free_name("untitled", |_| false), "untitled");
		let taken = ["untitled", "untitled 2"];
		assert_eq!(free_name("untitled", |n| taken.contains(&n)), "untitled 3");
	}
}

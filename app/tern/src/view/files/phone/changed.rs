//! The Changed scope (files-browse-04 A): the folder's changed files,
//! grouped Conflicted · Unstaged · Staged, from the repository's working
//! tree (git-changes' data and operations; Files only presents them).
//!
//! Each section's title carries its count and Stage All / Unstage All. Rows
//! are the folder's row anatomy with the file's folder (below the shown one)
//! and `+13 −4` on the fact line. Swipe right stages (Unstage on the Staged
//! side); swipe left shows Discard (asks, files-browse-13) and More (the
//! long-press menu: Stage, Discard…, Show Diff, Open, Copy Path). A tap
//! opens the file's diff in a git block (the git slices' page). While
//! anything is staged the thumb zone's white pill is Commit N files…, which
//! goes to the git block's commit page.

use std::rc::Rc;

use stencil_git::{
	model::{Change, DiffRequest, Scope, WorkingFile},
	ops::Op,
	repo::OpenMode,
	repos::Place,
};
use stencil_ui::ui;
use tern_icons::Icon;

use super::{
	gesture::Target,
	rows::{self, ListRowProps, RowIcon, RowSub, RowTitle, RowTrail},
};
use crate::view::{
	Tern,
	git::{self, Origin},
	phone_sheet::{self, Spec},
	touch::{self, Haptic},
};

/// The repository-relative prefix of the shown folder (`app/tern/`;
/// empty at the repository's root), `None` outside it.
fn here(app: &Tern, repo: &Place) -> Option<String> {
	let mut prefix = super::repo_prefix(app, repo)?;
	let dir = String::from_utf8_lossy(&app.tree.phone.dir);
	if !dir.is_empty() {
		prefix.push_str(&dir);
		prefix.push('/');
	}
	Some(prefix)
}

/// The changed files under the shown folder.
fn under<'a>(files: &'a [WorkingFile], prefix: &'a str) -> impl Iterator<Item = &'a WorkingFile> {
	files.iter().filter(move |f| f.path.starts_with(prefix))
}

/// Whether `f` is unmerged.
fn conflicted(f: &WorkingFile) -> bool {
	f.conflict.is_some()
		|| f.unstaged == Some(Change::Conflicted)
		|| f.staged == Some(Change::Conflicted)
}

/// The shown folder's changed files, and everything staged in the
/// repository (what a commit takes).
pub fn counts(app: &Tern, place: &Place) -> (usize, usize) {
	let Some(repo) = app.session.repos.get(place) else {
		return (0, 0);
	};
	let files = &repo.snap.working.files;
	let staged = files
		.iter()
		.filter(|f| f.staged.is_some() && !conflicted(f))
		.count();
	let Some(prefix) = here(app, place) else {
		return (0, staged);
	};
	(under(files, &prefix).count(), staged)
}

/// The sections of the shown folder: (title, staged side, files).
fn sections(
	files: &[WorkingFile],
	prefix: &str,
) -> [(std::borrow::Cow<'static, str>, bool, Vec<WorkingFile>); 3] {
	let mut c = Vec::new();
	let mut u = Vec::new();
	let mut s = Vec::new();
	for f in under(files, prefix) {
		if conflicted(f) {
			c.push(f.clone());
			continue;
		}
		if f.unstaged.is_some() {
			u.push(f.clone());
		}
		if f.staged.is_some() {
			s.push(f.clone());
		}
	}
	[
		(stencil_i18n::tr!("files_carly.files_phone_changed.conflicted"), false, c),
		(stencil_i18n::tr!("files_carly.files_phone_changed.unstaged"), false, u),
		(stencil_i18n::tr!("files_carly.files_phone_changed.staged"), true, s),
	]
}

/// One section of [`ChangedView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ChangedGroup {
	pub title:  String,
	pub action: Option<(String, bool, Vec<String>)>,
	pub rows:   Vec<ListRowProps>,
}

/// Declarative props for the Changed scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChangedView {
	Calm(String),
	Groups { place: Place, groups: Vec<ChangedGroup> },
}

/// Builds the Changed scope's view model.
pub(super) fn view(app: &Tern, repo: Option<&Place>) -> ChangedView {
	let Some(place) = repo.cloned() else {
		return ChangedView::Calm(
			stencil_i18n::tr!("files_carly.files_phone_changed.not_a_git_checkout").into_owned(),
		);
	};
	let Some(prefix) = here(app, &place) else {
		return ChangedView::Calm(
			stencil_i18n::tr!("files_carly.files_phone_changed.not_a_git_checkout").into_owned(),
		);
	};
	let Some(snap) = app
		.session
		.repos
		.get(&place)
		.map(|r| r.snap.working.files.clone())
	else {
		return ChangedView::Calm(
			stencil_i18n::tr!("files_carly.files_phone_changed.reading_the_repository").into_owned(),
		);
	};
	let sections = sections(&snap, &prefix);
	if sections.iter().all(|g| g.2.is_empty()) {
		return ChangedView::Calm(
			stencil_i18n::tr!("files_carly.files_phone_changed.no_changes_here").into_owned(),
		);
	}
	let groups = sections
		.into_iter()
		.enumerate()
		.filter(|(_, (_, _, files))| !files.is_empty())
		.map(|(index, (title, staged, files))| {
			let action = (index != 0).then(|| {
				let label = if staged {
					stencil_i18n::tr!("files_carly.files_phone_changed.unstage_all")
				} else {
					stencil_i18n::tr!("files_carly.files_phone_changed.stage_all")
				};
				let paths = files.iter().map(|f| f.path.clone()).collect();
				(label.into_owned(), staged, paths)
			});
			let rows = files
				.iter()
				.map(|f| row_props(&prefix, f, staged))
				.collect();
			ChangedGroup { title: title.into_owned(), action, rows }
		})
		.collect();
	ChangedView::Groups { place, groups }
}

/// Runs Stage All / Unstage All for a group.
pub(super) fn stage_group(app: &mut Tern, place: &Place, staged: bool, paths: Vec<String>) {
	touch::haptic(app, Haptic::Medium);
	let op = if staged {
		Op::Unstage(paths)
	} else {
		Op::Stage(paths)
	};
	git::run(app, &Origin::repo(place.clone()), op);
	app.render();
}

/// Props for one changed file's row.
fn row_props(prefix: &str, f: &WorkingFile, staged: bool) -> ListRowProps {
	let rel = f.path.strip_prefix(prefix).unwrap_or(&f.path);
	let (dir, name) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
	let stat = if staged {
		f.staged_stat
	} else {
		f.unstaged_stat
	};
	let new = !staged && f.unstaged == Some(Change::Untracked);
	let chip = if staged {
		f.staged.map(|c| match c {
			Change::Added | Change::Copied => ("A", "a"),
			Change::Deleted => ("D", "d"),
			_ => ("M", "a"),
		})
	} else {
		rows::chip_of(&WorkingFile { staged: None, ..f.clone() })
	};
	let mut classes = Vec::new();
	if chip.is_some_and(|c| c.1 == "m") {
		classes.push("m");
	}
	if chip.is_some_and(|c| c.1 == "a") {
		classes.push("a");
	}
	if chip.is_some_and(|c| c.1 == "c" || c.1 == "d") {
		classes.push("c");
	}
	if chip.is_some_and(|c| c.1 == "u") {
		classes.push("u");
	}
	let kind = f
		.unstaged
		.or(f.staged)
		.map_or("changed", Change::as_str)
		.to_owned();
	ListRowProps {
		target: Target::Change { path: f.path.clone(), staged },
		aria_label: format!("{name}, {}", if staged { "staged" } else { "unstaged" }),
		data_name: Some(name.to_owned()),
		classes,
		picked: None,
		icon: RowIcon::Entry(name.to_owned(), false, false),
		title: RowTitle::File { name: name.to_owned(), dir: false },
		sub: RowSub::Changed { dir: dir.to_owned(), new, stat, kind },
		trail: RowTrail { chip, ..RowTrail::default() },
	}
}

/// Stages (`on`) or unstages `path`.
pub fn stage(app: &mut Tern, path: &str, on: bool) {
	let Some(root) = super::repo(app) else {
		return;
	};
	let op = if on {
		Op::Stage(vec![path.to_owned()])
	} else {
		Op::Unstage(vec![path.to_owned()])
	};
	git::run(app, &Origin::repo(root), op);
	app.render();
}

/// Asks before discarding `path`'s unstaged changes, naming exactly what
/// goes (a warning tick as it asks).
pub fn confirm_discard(app: &mut Tern, path: &str) {
	let Some(root) = super::repo(app) else {
		return;
	};
	let Some(f) = app.session.repos.get(&root).and_then(|r| {
		r.snap
			.working
			.files
			.iter()
			.find(|f| f.path == path)
			.cloned()
	}) else {
		return;
	};
	let name = path.rsplit('/').next().unwrap_or(path).to_owned();
	let new = f.unstaged == Some(Change::Untracked);
	let (body, action) = match f.unstaged_stat {
		_ if new => (
			format!(
				"{name} is new and untracked: discarding deletes it. The Trash can't bring it back."
			),
			stencil_i18n::tr!(
				"files_carly.files_phone_changed.delete_name",
				name = stencil_i18n::Arg::display(&name)
			),
		),
		Some((a, d)) => (
			format!(
				"{} added and {} removed go back to the last commit. The Trash can't bring them back.",
				rows::count(a as usize, "line", "lines"),
				rows::count(d as usize, "line", "lines"),
			),
			format!("Discard {} in {name}", rows::count((a + d) as usize, "line", "lines")),
		),
		None => (
			stencil_i18n::tr!(
				"files_carly.files_phone_changed.\
				 its_changes_go_back_to_the_last_commit_the_trash_can_t"
			)
			.into_owned(),
			stencil_i18n::tr!(
				"files_carly.files_phone_changed.discard_changes_to_name",
				name = stencil_i18n::Arg::display(&name)
			),
		),
	};
	let spec = Spec::new(stencil_i18n::tr!(
		"files_carly.files_phone_changed.discard_changes_to_path",
		path = stencil_i18n::Arg::display(&path)
	))
	.confirm()
	.class("fb-confirm")
	.skins(&[super::super::FILES]);
	let path = path.to_owned();
	phone_sheet::open(app, spec, move |app: &mut Tern, parts| {
		let ui = &mut app.ui;
		ui!(retain ui, parts.page => <p class="fb-cf-body">{body.clone()}</p>);
		let group = phone_sheet::group(
			ui,
			parts.foot,
			&stencil_i18n::tr!("files_carly.files_phone_changed.discard"),
		);
		let root = root.clone();
		phone_sheet::Row::new(action)
			.icon(Icon::Undo)
			.destructive()
			.on_click(move |doc| {
				let root = root.clone();
				let path = path.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					git::run(app, &Origin::repo(root), Op::Discard(vec![path]));
					app.render();
				});
			})
			.mount(ui, group);
	});
	touch::haptic(app, Haptic::Warning);
}

/// Opens `path`'s diff (its staged or worktree side) in a git block on the
/// repository, the page going with the pane it covered.
pub fn show_diff(app: &mut Tern, path: &str, staged: bool) {
	let Some(root) = super::repo(app) else {
		return;
	};
	let old_path = app
		.session
		.repos
		.get(&root)
		.and_then(|r| r.snap.working.files.iter().find(|f| f.path == path))
		.and_then(|f| f.old_path.clone());
	let Some(id) = git::reveal(app, &root) else {
		return;
	};
	super::close(app);
	let request = DiffRequest {
		path: path.to_owned(),
		old_path,
		scope: if staged {
			Scope::Staged
		} else {
			Scope::Unstaged
		},
		whitespace: Default::default(),
	};
	app.session.repos.with(&root, |repo, _| {
		repo.select_wip();
		repo.open_file(request, OpenMode::Diff);
	});
	app.session.focus(id);
	app.render();
}

/// Commit N files…: the git block's commit page (the git slices'), with
/// what is staged.
pub fn commit(app: &mut Tern) {
	let Some(root) = super::repo(app) else {
		return;
	};
	if counts(app, &root).1 == 0 {
		return;
	}
	let Some(id) = git::reveal(app, &root) else {
		return;
	};
	super::close(app);
	git::changes::focus_composer(app, &Origin { root, block: Some(id) });
}

/// One long-press menu row of a changed file: label, icon, tone and action.
type LiftItem = (String, Icon, bool, Rc<dyn Fn(&mut Tern)>);

/// The long-press menu of a changed file.
pub fn lift_items(path: &str, staged: bool) -> Vec<LiftItem> {
	let p = path.to_owned();
	let mut v: Vec<LiftItem> = Vec::new();
	{
		let p = p.clone();
		v.push(if staged {
			(
				stencil_i18n::tr!("files_carly.files_phone_changed.unstage").into_owned(),
				Icon::Minus,
				false,
				Rc::new(move |app: &mut Tern| stage(app, &p, false)),
			)
		} else {
			(
				stencil_i18n::tr!("files_carly.files_phone_changed.stage").into_owned(),
				Icon::Plus,
				false,
				Rc::new(move |app: &mut Tern| stage(app, &p, true)),
			)
		});
	}
	{
		let p = p.clone();
		v.push((
			stencil_i18n::tr!("files_carly.files_phone_changed.show_diff").into_owned(),
			Icon::Diff,
			false,
			Rc::new(move |app: &mut Tern| show_diff(app, &p, staged)),
		));
	}
	{
		let p = p.clone();
		v.push((
			stencil_i18n::tr!("files_carly.files_phone_changed.open").into_owned(),
			Icon::Open,
			false,
			Rc::new(move |app: &mut Tern| {
				if let Some(root) = super::repo(app) {
					let path = stencil_files::proto::join(&root.root, p.as_bytes());
					let file = crate::session::file::FileRef { host: root.host, path };
					let (label, restore) = super::back_to(app);
					let back = crate::view::file::phone::Return { label, restore: Some(restore) };
					crate::view::file::phone::open_page(
						app,
						file,
						None,
						crate::plugins::Origin::Files,
						Some(back),
					);
					app.render();
				}
			}),
		));
	}
	{
		let p = p.clone();
		v.push((
			stencil_i18n::tr!("files_carly.files_phone_changed.copy_path").into_owned(),
			Icon::Copy,
			false,
			Rc::new(move |app: &mut Tern| {
				app.system.set_clipboard(stencil_window::ClipboardData {
					text: Some(p.clone()),
					..Default::default()
				});
				touch::haptic(app, Haptic::Success);
				stencil_kit::toast(
					&mut app.ui,
					&stencil_i18n::tr!("files_carly.files_phone_changed.copied_path"),
					&p,
				);
			}),
		));
	}
	if !staged {
		v.push((
			stencil_i18n::tr!("files_carly.files_phone_changed.discard_2").into_owned(),
			Icon::Undo,
			true,
			Rc::new(move |app: &mut Tern| confirm_discard(app, &p)),
		));
	}
	v
}

#[cfg(test)]
mod tests {
	use super::*;

	fn file(path: &str, staged: Option<Change>, unstaged: Option<Change>) -> WorkingFile {
		WorkingFile {
			path: path.to_owned(),
			old_path: None,
			staged,
			unstaged,
			staged_stat: None,
			unstaged_stat: None,
			conflict: None,
			staged_stamp: 0,
			unstaged_stamp: 0,
		}
	}

	#[test]
	fn a_file_changed_on_both_sides_shows_in_both_and_a_conflict_alone() {
		let files = vec![
			file("src/a.rs", Some(Change::Modified), Some(Change::Modified)),
			file("src/b.rs", Some(Change::Conflicted), Some(Change::Conflicted)),
			file("lib/c.rs", None, Some(Change::Untracked)),
		];
		let [(_, _, c), (_, _, u), (_, _, s)] = sections(&files, "src/");
		assert_eq!(c.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/b.rs"]);
		assert_eq!(u.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/a.rs"]);
		assert_eq!(s.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/a.rs"]);
		let [_, (_, _, all), _] = sections(&files, "");
		assert_eq!(all.len(), 2, "untracked counts as unstaged, the conflict stays apart");
	}
}

//! The working tree's sheet: its changes to stage and the commit composer.
//!
//! Unstaged and staged lists ([`wip`], rows from [`files`], shared with the
//! commit inspector) with the [`composer`] docked under them. It shows in a
//! git block's inspector while a working-tree row of its graph is selected
//! (the block's own working tree or a linked worktree's), and in the Files
//! pane's Changes tab (the repository the pane follows,
//! [`git::focused_root`]).
//!
//! Clicking a file opens its diff: in the block's diff surface when the
//! sheet is that block's own working tree, else in a git block on the
//! repository (one drawn in the tab, else a new one beside the focused
//! pane); the diff surface stages lines.
//!
//! The sheet patches its header and body only when its model changes,
//! list rows only when
//! their window, marks or items change, and the composer's fields only
//! when the repository's composer stamp moves (or, in a field without
//! focus, when another sheet's composer edited the message), so a render
//! never overwrites what the user is typing.
//!
//! DOM (`div.ki` in the block's `.gb-inspector`, or `div.ki.gb-changes` in
//! the pane's `div.ft-tab.changes`), `.ki-wip` while it shows a working
//! tree:
//!
//! ```text
//! div.ki.ki-wip
//!   div.ki-head     eyebrow · Path / Tree · stash
//!   div.ki-scroll   operation and AI staging banners · Unstaged · Staged
//!   div.ki-foot     the composer
//! ```

pub(super) mod composer;
pub mod files;
mod phone;
mod sheets;
mod swipe;
pub(super) mod wip;

use stencil_git::{
	ops::Op,
	repo::Selection,
	repos::{Opening, Place},
};
use stencil_i18n::tr;
use stencil_kit::Empty;
use stencil_ui::{NodeId, Tag, ui};
use tern_icons::Icon;

use self::files::Sheet;
pub(super) use self::sheets::sync_peek;
use super::{Origin, dialog::Form, fmt, inspector};
use crate::{
	filetree::FilesTab,
	view::{Tern, files::tab_body, git},
};

/// A sheet's mounted parts: the Changes tab's, or a git block
/// inspector's (its commit frames use the header and lists too).
#[derive(Default)]
pub struct Panel {
	/// The repository shown, once open.
	pub(in crate::view::git) root: Option<Place>,
	/// `.ki-head`: eyebrow and actions.
	pub(in crate::view::git) head: NodeId,
	/// `.ki-foot`: the composer host.
	pub(in crate::view::git) foot: NodeId,
	/// The file lists (and the `.ki-scroll` they are in).
	pub(in crate::view::git) lists: files::Lists,
	/// Lifetime of the composer across list and header rebuilds.
	composer: Option<NodeId>,
	/// The live AI staging section in the keyed working-tree list.
	staging: Option<NodeId>,
}

impl Panel {
	/// Forgets what the body showed (the sheet is rebuilding); the
	/// composer stays.
	pub(in crate::view::git) fn clear(&mut self) {
		self.lists.clear();
		self.staging = None;
	}
}

/// All sheet layouts share one key scope under the scroll or actions
/// host. Keep a section by role, including virtual lists across refreshes.
pub(in crate::view::git) fn reconcile_slots(
	doc: &mut stencil_ui::Document,
	container: NodeId,
	specs: &[(&'static str, Tag)],
) -> Vec<NodeId> {
	let mut slots = Vec::with_capacity(specs.len());
	doc.patch_key_scope::<Panel, _>(container, |doc, sections| {
		let mut cursor = doc.patch_cursor(container);
		for &(name, tag) in specs {
			sections.item(doc, container, &mut cursor, name, |doc, _, old, _| {
				let slot = old.unwrap_or_else(|| doc.create(tag));
				slots.push(slot);
				slot
			});
		}
	});
	slots
}

/// The mounted Changes tab.
#[derive(Default)]
pub struct Changes {
	/// Its sheet; the repository is the followed checkout's, once open.
	pub(in crate::view::git) panel: Panel,
	/// The phone's row being swiped, or resting open on its actions.
	swipe: Option<swipe::Swipe>,
	/// A row whose swipe just ended: its lift's click opens nothing.
	swallow: Option<NodeId>,
	/// The phone's open file sheet, waiting for its first hunk.
	peek: Option<sheets::PeekHost>,
}

/// What a working-tree sheet shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::view::git) enum View {
	/// The repository is being found or read.
	Opening,
	/// It could not open.
	Failed(String),
	/// Git refused access due to dubious repository ownership.
	Untrusted {
		/// Directory path to add to `safe.directory`.
		path:    std::path::PathBuf,
		/// Git's dubious-ownership refusal message.
		message: String,
	},
	/// The working tree.
	Wip(wip::WipFrame),
}

/// Mounts the tab's header, body and footer into the pane's Changes host.
pub fn mount(app: &mut Tern) {
	let host = tab_body(app, FilesTab::Changes);
	let mut head = NodeId::default();
	let mut scroll = NodeId::default();
	let mut foot = NodeId::default();
	let root = ui!(retain &mut app.ui, host =>
		<div class="ki gb-changes ki-wip">
			<div ref={&mut head} class="ki-head"/>
			<div ref={&mut scroll} class="ki-scroll"/>
			<div ref={&mut foot} class="ki-foot"/>
		</div>
	);
	let _ = stencil_kit::Scrollbar::attach(&mut app.ui, root, scroll);
	app.ui.attach_component_sheets(root, "tn-git-changes", &[
		git::GRAPH,
		git::INSPECTOR,
		git::PHONE,
	]);
	let c = &mut app.git.changes;
	c.panel.head = head;
	c.panel.lists.scroll = scroll;
	c.panel.foot = foot;
}

/// Syncs the tab with the followed repository while it shows.
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("git_changes_sync").entered();
	if !app.ui.contains(app.git.changes.panel.head)
		|| !crate::view::files::is_open(app)
		|| crate::view::files::tab(app) != FilesTab::Changes
	{
		app.git.changes.panel.root = None;
		return;
	}
	let next = git::focused_root(app).map(|dir| follow(app, dir, Sheet::Changes));
	app.git.changes.panel.root = next
		.as_ref()
		.map(|(root, _)| root)
		.filter(|root| app.session.repos.get(root).is_some())
		.cloned();
	// Repository changes reset the scroll and composer. A status refresh
	// patches the same sheet, preserving the field, list focus and offset.
	struct Subject;
	let scroll = app.git.changes.panel.lists.scroll;
	let subject = next
		.as_ref()
		.map(|(root, view)| (root.clone(), std::mem::discriminant(view)));
	let moved = app.ui.memo::<Subject, _>(scroll, subject, |doc, scroll| {
		doc.scroll_to(scroll, 0.0, 0.0, stencil_ui::ScrollBehavior::Instant);
	});
	let phone = crate::view::phone::on(app);
	if app
		.ui
		.memo::<View, _>(scroll, (phone, next.clone()), |doc, scroll| {
			doc.toggle_class(scroll, "enter", moved);
		}) {
		rebuild(app, next.as_ref(), moved);
	}
	sync_sheet(app, Sheet::Changes);
	files::refill(app, Sheet::Changes);
}

/// Brings `sheet`'s composer (there while it shows a read working tree)
/// and AI staging progress up to date.
pub(in crate::view::git) fn sync_sheet(app: &mut Tern, sheet: Sheet) {
	composer::sync(app, sheet);
	wip::sync_staging(app, sheet);
}

/// Opens the repository at (or around) `dir` and builds its frame for `sheet`.
pub(in crate::view::git) fn follow(app: &mut Tern, dir: Place, sheet: Sheet) -> (Place, View) {
	match app.session.repos.open(&dir) {
		// A provisional (cached) snapshot refuses changes: the lists show
		// once the repository is read.
		Opening::Open(root) => {
			let filter = sheet.panel(app).map_or_default(|p| p.lists.filter.clone());
			let staged_picked = if crate::view::phone::on(app) {
				Vec::new()
			} else {
				files::picked_paths(app, sheet, &files::ListKind::Staged)
			};
			let view = app.session.repos.get(&root).map_or(View::Opening, |repo| {
				if let Some(untrusted) = &repo.untrusted {
					View::Untrusted {
						path:    untrusted.path.clone(),
						message: untrusted.message.clone(),
					}
				} else if repo.ready {
					View::Wip(wip::frame(repo, &app.session.settings.git, &filter, staged_picked, sheet))
				} else {
					View::Opening
				}
			});
			(root, view)
		},
		Opening::Finding => (dir, View::Opening),
		Opening::Failed(error) => (dir, View::Failed(error)),
	}
}

/// Rebuilds the header and body for `next`; `moved` (another repository)
/// scrolls to the top, animates the body in and remounts the composer,
/// else the body stays where it was scrolled.
fn rebuild(app: &mut Tern, next: Option<&(Place, View)>, moved: bool) {
	let _span = tracing::trace_span!("git_changes_rebuild").entered();
	let host = tab_body(app, FilesTab::Changes);
	let kept = if moved {
		None
	} else {
		git::keep(&mut app.ui, host)
	};
	let p = &mut app.git.changes.panel;
	p.clear();
	let (head, scroll) = (p.head, p.lists.scroll);
	if moved {
		composer::unmount(app, Sheet::Changes);
	}
	let offset = git::KeptScroll::new(&app.ui, scroll, moved);
	if let Some((root, view)) = next {
		// No branch tag: the pane is narrow, and the Refs tab and the
		// block's toolbar name the branch.
		let acts = inspector::eyebrow(
			&mut app.ui,
			head,
			Icon::Diff,
			&tr!("git.changes_mod.working_tree"),
			"",
		);
		mount_view(app, Sheet::Changes, acts, root, view);
	} else {
		inspector::clear_head(&mut app.ui, head);
		reconcile_slots(&mut app.ui, scroll, &[]);
	}
	offset.restore(&mut app.ui);
	// The control focus was on (a list, a button) takes it again.
	git::refocus(&mut app.ui, host, kept);
}

/// Mounts `view` of `root`'s working tree into `sheet`'s body (cleared):
/// a card while it opens or when it cannot, else the lists; `acts`, the
/// header's actions group, takes the working tree's buttons.
pub(in crate::view::git) fn mount_view(
	app: &mut Tern,
	sheet: Sheet,
	acts: NodeId,
	root: &Place,
	view: &View,
) {
	match view {
		View::Opening => {
			reconcile_slots(&mut app.ui, acts, &[]);
			card(app, sheet, &tr!("git.changes_mod.reading_the_repository"), &fmt::root(root));
		},
		View::Failed(error) => {
			reconcile_slots(&mut app.ui, acts, &[]);
			if let Some(untrusted) = stencil_git::model::detect_untrusted_repo(error, &root.root) {
				untrusted_card(app, sheet, root.clone(), untrusted.path, error);
			} else {
				card(app, sheet, &git::cannot_open(), error);
			}
		},
		View::Untrusted { path, message } => {
			reconcile_slots(&mut app.ui, acts, &[]);
			untrusted_card(app, sheet, root.clone(), path.clone(), message);
		},
		View::Wip(w) => wip::mount(app, sheet, acts, w),
	}
}

/// A calm card in `sheet`'s body offering 1-click trust for a dubious-ownership
/// repository refusal.
fn untrusted_card(
	app: &mut Tern,
	sheet: Sheet,
	dir: Place,
	safe_path: std::path::PathBuf,
	detail: &str,
) {
	let Some(scroll) = sheet.panel(app).map(|p| p.lists.scroll) else {
		return;
	};
	let slots = reconcile_slots(&mut app.ui, scroll, &[("card", Tag::Div)]);
	let mut empty_node = None;
	let props = Empty::default()
		.icon(Icon::ShieldAlert)
		.title(tr!("git.mod.untrusted_repository"))
		.body(detail)
		.skin(stencil_kit::EmptySkin {
			root: "ki-empty",
			icon: "ring",
			title: "t",
			body: "s",
			..Default::default()
		});
	ui!(patch &mut app.ui, slots[0] =>
		<div><Empty ref={&mut empty_node} props={props}/></div>
	);
	if let Some(empty) = empty_node
		&& let Some(actions) = app.ui.component_state::<Empty>(empty).map(|st| st.actions)
	{
		ui!(patch &mut app.ui, actions =>
			<div>
				<button class="btn sm accent" on:click={move |ui, _| {
					let dir = dir.clone();
					let safe_path = safe_path.clone();
					crate::view::defer(ui, move |app| {
						app.session.repos.trust_repository(&dir, safe_path, false);
						app.render();
					});
				}}>
					{tr!("git.dialog.trust_repository")}
				</button>
			</div>
		);
	}
}

/// A calm card in `sheet`'s body: `title` over `sub`.
fn card(app: &mut Tern, sheet: Sheet, title: &str, sub: &str) {
	let Some(scroll) = sheet.panel(app).map(|p| p.lists.scroll) else {
		return;
	};
	let slots = reconcile_slots(&mut app.ui, scroll, &[("card", Tag::Div)]);
	let props = Empty::default()
		.title(title)
		.body(sub)
		.skin(stencil_kit::EmptySkin {
			root: "ki-empty",
			title: "t",
			body: "s",
			..Default::default()
		});
	ui!(patch &mut app.ui, slots[0] =>
		<div><Empty props={props}/></div>
	);
}

/// Whether `sheet` shows a read working tree (its lists and composer).
fn shows_wip(app: &Tern, sheet: Sheet) -> bool {
	match sheet {
		Sheet::Changes => sheet.repo(app).is_some_and(|repo| repo.ready),
		Sheet::Block(id) => matches!(inspector::tree_view(app, id), Some(View::Wip(_))),
	}
}

/// Shows `origin`'s working tree, selected in its repository; returns the
/// sheet it shows in.
///
/// That is the inspector of a git block on the repository (the origin's,
/// else one drawn in the tab); without one, or while focus is in the
/// Changes tab showing the repository, the Changes tab.
pub fn show(app: &mut Tern, origin: &Origin) -> Sheet {
	let in_tab = has_focus(app) && app.git.changes.panel.root.as_ref() == Some(&origin.root);
	let block = origin
		.block
		.or_else(|| git::block_for(app, &origin.root))
		.filter(|_| !in_tab);
	if let Some(id) = block {
		app.render();
		Sheet::Block(id)
	} else {
		crate::view::files::show_tab(app, FilesTab::Changes);
		Sheet::Changes
	}
}

/// `c`: selects the working tree, shows it ([`show`]) and focuses the
/// commit summary.
pub fn focus_composer(app: &mut Tern, origin: &Origin) {
	app.session.repos.with(&origin.root, |repo, _| {
		if repo.sel != Selection::Wip {
			repo.select_wip();
		}
	});
	let sheet = show(app, origin);
	if let Sheet::Block(id) = sheet {
		app.session.focus(id);
		app.render();
	}
	if let Some(summary) = composer::summary(app, sheet) {
		app.ui.focus(summary);
	}
}

/// Whether keyboard focus is in the Changes tab.
pub fn has_focus(app: &Tern) -> bool {
	let host = tab_body(app, FilesTab::Changes);
	app.ui.contains(app.git.changes.panel.head)
		&& app
			.ui
			.focused()
			.is_some_and(|f| f == host || app.ui.ancestors(f).any(|a| a == host))
}

/// Asks before discarding the lines picked in git block `id`'s diff.
pub fn confirm_rows(app: &mut Tern, id: u64) {
	if crate::view::phone::on(app) {
		sheets::discard_rows(app, id);
	} else if let Some(origin) = Origin::block(app, id) {
		super::dialog::open(app, &origin, Form::DiscardRows);
	}
}

/// Asks before discarding the unstaged changes of `paths` in `origin`'s
/// repository.
pub fn confirm_discard(app: &mut Tern, origin: &Origin, paths: &[String]) {
	if crate::view::phone::on(app) {
		sheets::discard_files(app, origin, paths);
		return;
	}
	let title = if let [one] = paths {
		tr!("git.changes.discard_changes_to_value", value = fmt::split_path(one).1)
	} else {
		tr!("git.changes.discard_changes_to_count", count = paths.len())
	};
	super::dialog::open(app, origin, Form::Confirm {
		title,
		body: tr!("git.changes.discard_warning").into_owned(),
		action: tr!("git.changes.discard").into_owned(),
		danger: true,
		op: Op::Discard(paths.to_vec()),
	});
}

#[cfg(test)]
mod tests {
	use std::{
		path::{Path, PathBuf},
		process::Command,
		rc::Rc,
		time::{Duration, Instant},
	};

	use stencil_git::{
		model::{Worktree, WorktreeKind},
		repo::RepoSession,
	};
	use stencil_ui::{InputEvent, Key, Modifiers, ScrollBehavior};

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// A throwaway repository: one commit, then `staged.txt` staged.
	struct TempRepo(PathBuf);

	impl TempRepo {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("gb-changes-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).expect("temp dir");
			let repo = Self(dir);
			repo.git(&["init", "-q", "-b", "main"]);
			repo.git(&["config", "user.name", "Test"]);
			repo.git(&["config", "user.email", "test@example.com"]);
			repo.git(&["config", "commit.gpgsign", "false"]);
			std::fs::write(repo.0.join("a.txt"), "a\n").expect("write");
			repo.git(&["add", "a.txt"]);
			repo.git(&["commit", "-q", "-m", "first"]);
			std::fs::write(repo.0.join("staged.txt"), "new\n").expect("write");
			repo.git(&["add", "staged.txt"]);
			repo
		}

		fn git(&self, args: &[&str]) -> String {
			let out = Command::new("git")
				.args(args)
				.current_dir(&self.0)
				.output()
				.expect("git runs");
			assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
			String::from_utf8_lossy(&out.stdout).into_owned()
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A headless window whose block starts in `root`, the Files pane on
	/// the Changes tab once the repository is read.
	fn changes_app(root: &Path) -> Tern {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, root.to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		crate::view::files::show_tab(&mut app, FilesTab::Changes);
		// Opening the closed pane slides it in from beyond the window's left
		// edge on the document clock, which stands still here: run the clock
		// past the slide so the pane stands where a click finds its controls.
		app.ui.update(app.ui.now + 1000.0);
		app.drain_deferred();
		settle(&mut app, |app| app.git.changes.panel.composer.is_some());
		app
	}

	/// Polls background results until `done` holds.
	fn settle(app: &mut Tern, done: impl Fn(&Tern) -> bool) {
		let start = Instant::now();
		while !done(app) {
			assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for the worker");
			std::thread::sleep(Duration::from_millis(10));
			app.poll();
			app.render();
		}
	}

	fn shown_repo(app: &Tern) -> &RepoSession {
		let root = app
			.git
			.changes
			.panel
			.root
			.as_ref()
			.expect("the tab shows a repository");
		app.session.repos.get(root).expect("the repository is open")
	}

	fn input(app: &mut Tern, event: InputEvent) {
		app.ui.handle_input(event);
		app.drain_deferred();
	}

	#[test]
	fn checkout_counts_follow_the_source_snapshot_and_open_the_checkout_review() {
		let source = TempRepo::new("checkout-source");
		source.git(&["commit", "-qm", "start clean"]);
		let checkout = TempRepo::new("checkout-task");
		std::fs::write(checkout.0.join("task.txt"), "checkout edit\n").unwrap();
		let mut app = changes_app(&source.0);
		let pane = app.session.focus_id().unwrap();
		let dir = app.session.pane(pane).unwrap().dir.path.clone();
		let root = app.git.changes.panel.root.clone().unwrap();
		let row = |name: &str, path: PathBuf, kind, changes| Worktree {
			name: name.to_owned(),
			path,
			branch: None,
			head: None,
			changes,
			diff_counts: stencil_git::model::DiffCounts::default(),
			locked: false,
			locked_reason: None,
			prunable: false,
			kind,
		};
		let selector = ".ki-checkouts .ki-row";
		assert!(app.ui.query_all(selector).unwrap().is_empty());

		app.session.repos.with(&root, |repo, _| {
			Rc::make_mut(&mut repo.snap).worktrees = vec![
				row("task", checkout.0.clone(), WorktreeKind::Checkout, 2),
				row("finished", root.root.join("finished"), WorktreeKind::Checkout, 1),
				row("clean", root.root.join("clean"), WorktreeKind::Checkout, 0),
				row("linked", root.root.join("linked"), WorktreeKind::Linked, 4),
			];
		});
		app.render();
		let rows = app.ui.query_all(selector).unwrap();
		assert_eq!(rows.len(), 2);
		let task = rows[0];
		let label = |app: &Tern, node| {
			app.ui
				.attr(node, "aria-label")
				.unwrap()
				.text()
				.unwrap()
				.to_string()
		};
		assert_eq!(label(&app, task), "task · 2 changed files");

		checkout.git(&["commit", "-qm", "finish staged work"]);
		app.session.repos.with(&root, |repo, _| {
			let trees = &mut Rc::make_mut(&mut repo.snap).worktrees;
			trees[0].changes = 1;
			trees[1].changes = 0;
		});
		app.render();
		assert_eq!(app.ui.query_all(selector).unwrap(), [task]);
		assert_eq!(label(&app, task), "task · 1 changed file");

		assert!(app.ui.click(task));
		app.drain_deferred();
		let review = app.session.glimpse().unwrap().pane;
		settle(&mut app, |app| {
			git::review::showing(app, review)
				.is_some_and(|shown| shown.path.as_deref() == Some("task.txt"))
		});
		assert_eq!(git::root(&app, review), Some(root.at(checkout.0.canonicalize().unwrap())));
		assert_eq!(app.session.pane(pane).unwrap().dir.path, dir);
		assert!(source.git(&["status", "--porcelain"]).is_empty());
	}

	/// A window on clean `source` whose Changes tab opened the review of
	/// `checkout` (a staged and a new file) from its Checkouts row, and that
	/// review.
	fn checkout_review(source: &TempRepo, checkout: &TempRepo) -> (Tern, u64) {
		source.git(&["commit", "-qm", "start clean"]);
		std::fs::write(checkout.0.join("task.txt"), "checkout edit\n").unwrap();
		let mut app = changes_app(&source.0);
		let root = app.git.changes.panel.root.clone().unwrap();
		app.session.repos.with(&root, |repo, _| {
			Rc::make_mut(&mut repo.snap).worktrees = vec![Worktree {
				name:          "task".to_owned(),
				path:          checkout.0.clone(),
				branch:        None,
				head:          None,
				changes:       2,
				locked:        false,
				diff_counts:   Default::default(),
				locked_reason: None,
				prunable:      false,
				kind:          WorktreeKind::Checkout,
			}];
		});
		app.render();
		let row = app.ui.query_all(".ki-checkouts .ki-row").unwrap()[0];
		assert!(app.ui.click(row));
		app.drain_deferred();
		let review = app.session.glimpse().unwrap().pane;
		settle(&mut app, |app| {
			git::review::showing(app, review)
				.is_some_and(|shown| shown.path.as_deref() == Some("task.txt"))
		});
		(app, review)
	}

	/// A primary click at viewport point (`x`, `y`), as the mouse makes it.
	fn click_at(app: &mut Tern, x: f32, y: f32) {
		use stencil_ui::{Pointer, PointerButton};

		let button = PointerButton::Primary;
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		input(app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.poll();
		app.render();
		app.drain_deferred();
	}

	#[test]
	fn a_press_in_the_files_pane_keeps_the_checkout_review_open() {
		let source = TempRepo::new("checkout-press-source");
		let checkout = TempRepo::new("checkout-press-task");
		let (mut app, review) = checkout_review(&source, &checkout);

		// An empty spot of the Files pane, between its lists and the composer.
		let r = app.ui.rect(app.tree.root).raw();
		click_at(&mut app, r.x + r.w / 2.0, r.y + r.h / 2.0);
		assert_eq!(app.session.glimpse().map(|g| g.pane), Some(review));
	}

	/// The rows are virtual and none mounts here: Enter on the focused list
	/// opens its row through the `open` a click on it reaches.
	#[test]
	fn a_changes_row_opened_under_a_checkout_review_shows_in_that_review() {
		use stencil_git::{
			model::{DiffRequest, Scope},
			repo::OpenMode,
		};

		let source = TempRepo::new("checkout-row-source");
		let checkout = TempRepo::new("checkout-row-task");
		let (mut app, review) = checkout_review(&source, &checkout);
		let root = git::root(&app, review).unwrap();

		// Another repository's file is not the review's to show.
		let request = DiffRequest {
			path:       "staged.txt".to_owned(),
			old_path:   None,
			scope:      Scope::Staged,
			whitespace: Default::default(),
		};
		let elsewhere = root.at(source.0.clone());
		assert!(!git::review::show(&mut app, &elsewhere, &request, OpenMode::Diff));

		// The tab follows the review's checkout: its lists are Unstaged
		// (`task.txt`, which the review opened on), then Staged (`staged.txt`).
		let lists = ".gb-changes .ki-list";
		settle(&mut app, |app| {
			app.git.changes.panel.root.as_ref() == Some(&root)
				&& app.ui.query_all(lists).unwrap().len() == 2
		});
		let list = app.ui.query_all(lists).unwrap()[1];
		app.ui.focus(list);
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.render();
		input(&mut app, InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		assert_eq!(app.session.glimpse().map(|g| g.pane), Some(review));
		settle(&mut app, |app| {
			git::review::showing(app, review)
				.is_some_and(|shown| shown.path.as_deref() == Some("staged.txt"))
		});
		assert_eq!(app.session.glimpse().map(|g| g.pane), Some(review));
		assert_eq!(git::review::showing(&app, review).unwrap().side, Some("staged"));
	}

	#[test]
	fn stage_all_includes_changes_in_different_folders() {
		use stencil_ui::{Pointer, PointerButton};

		let repo = TempRepo::new("stage-all");
		for folder in ["one", "two"] {
			let dir = repo.0.join(folder);
			std::fs::create_dir(&dir).unwrap();
			std::fs::write(dir.join("new.txt"), "new").unwrap();
		}
		let mut app = changes_app(&repo.0);
		settle(&mut app, |app| shown_repo(app).snap.working.unstaged().count() == 2);
		let stage = app.ui.query_all(".ki-stage-all").unwrap()[0];
		let r = app.ui.rect(stage).raw();
		let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
		let button = PointerButton::Primary;
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		settle(&mut app, |app| shown_repo(app).snap.working.staged().count() == 3);
		assert_eq!(
			repo.git(&["diff", "--cached", "--name-only"]),
			"one/new.txt\nstaged.txt\ntwo/new.txt\n"
		);
	}

	#[test]
	fn changes_hover_shows_a_dirty_gitlink_instead_of_reading_the_directory() {
		use crate::session::file::FileRef;

		let repo = TempRepo::new("dirty-link");
		let child = TempRepo::new("child");
		repo.git(&[
			"-c",
			"protocol.file.allow=always",
			"submodule",
			"add",
			"--quiet",
			child.0.to_str().unwrap(),
			"nested",
		]);
		repo.git(&["commit", "-qm", "add submodule"]);
		std::fs::write(repo.0.join("nested/new.txt"), "new").unwrap();
		let mut app = changes_app(&repo.0);
		settle(&mut app, |app| shown_repo(app).snap.working.unstaged().count() == 1);
		let root = &shown_repo(&app).root;
		let link = FileRef::local(root.join("nested"));
		let oid = child.git(&["rev-parse", "HEAD"]);
		assert_eq!(
			files::submodule_preview(&app, &link),
			Some(format!("Subproject commit {}-dirty\n", oid.trim()))
		);
		assert!(files::submodule_preview(&app, &FileRef::local(root.join("a.txt"))).is_none());
	}

	fn summary_field(app: &Tern) -> NodeId {
		composer::summary(app, Sheet::Changes).expect("the working tree mounts the composer")
	}

	#[test]
	fn renders_rewrite_the_fields_only_when_the_stamp_moves() {
		let repo = TempRepo::new("stamp");
		let mut app = changes_app(&repo.0);
		let field = summary_field(&app);
		app.ui.focus(field);
		input(&mut app, InputEvent::Text(String::from("fix: typed")));
		assert_eq!(shown_repo(&app).composer.summary, "fix: typed");

		// The repository's value moving without a stamp change (a render
		// racing the user's typing) leaves the field alone.
		let root = app.git.changes.panel.root.clone().expect("a repository");
		app.session
			.repos
			.with(&root, |r, _| r.composer.summary = String::from("stale"));
		app.render();
		app.render();
		assert_eq!(app.ui.input_value(field), "fix: typed");

		// Prefill / AI / clearing bump the stamp: the field follows.
		app.session.repos.with(&root, |r, _| {
			r.composer.summary = String::from("prefilled");
			r.composer.stamp += 1;
		});
		app.render();
		assert_eq!(app.ui.input_value(field), "prefilled");
	}

	#[test]
	fn cmd_enter_commits_the_staged_files_and_clears_the_composer() {
		let repo = TempRepo::new("commit");
		let mut app = changes_app(&repo.0);
		let field = summary_field(&app);
		app.ui.focus(field);
		input(&mut app, InputEvent::Text(String::from("add staged file")));
		let meta = Modifiers { primary: true, ..Modifiers::default() };
		input(&mut app, InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     meta,
			repeat:   false,
			physical: Default::default(),
		});
		settle(&mut app, |app| {
			let r = shown_repo(app);
			r.composer.summary.is_empty() && r.running.is_empty()
		});
		app.render();
		assert_eq!(app.ui.input_value(field), "");
		assert_eq!(repo.git(&["log", "-1", "--format=%s"]).trim(), "add staged file");
		assert_eq!(repo.git(&["status", "--porcelain"]).trim(), "");
	}

	/// A description without a summary keeps Commit off and the note says
	/// why; typing a summary turns Commit on and the note goes. A pasted
	/// line break in the summary becomes a space.
	#[test]
	fn commit_off_says_why() {
		let repo = TempRepo::new("why");
		let mut app = changes_app(&repo.0);
		let one = |app: &Tern, selector: &str| {
			let found = app.ui.query_all(selector).expect("selector");
			assert_eq!(found.len(), 1, "{selector}");
			found[0]
		};
		let (note, commit, body) =
			(one(&app, ".ki-cm-note"), one(&app, ".ki-commit"), one(&app, ".ki-desc"));
		assert!(!app.ui.has_class(note, "show"), "an empty form generates the message");

		app.ui.focus(body);
		input(&mut app, InputEvent::Text(String::from("Why it changed")));
		assert!(app.ui.has_class(note, "show"));
		assert_eq!(app.ui.text_content(note), "Add a summary to commit.");
		assert!(app.ui.attr(commit, "disabled").is_some());

		let field = summary_field(&app);
		app.ui.focus(field);
		input(&mut app, InputEvent::Paste(String::from("fix: one\nline")));
		assert_eq!(app.ui.input_value(field), "fix: one line");
		assert_eq!(shown_repo(&app).composer.summary, "fix: one line");
		assert!(!app.ui.has_class(note, "show"));
		assert!(app.ui.attr(commit, "disabled").is_none());
	}

	/// Staging from the focused Unstaged list rebuilds the tab with the
	/// list keeping the keys, and the tab stays where it was scrolled.
	#[test]
	fn staging_from_the_focused_list_keeps_the_scroll() {
		let repo = TempRepo::new("scroll");
		for i in 0..80 {
			std::fs::write(repo.0.join(format!("f{i:02}.txt")), "x\n").expect("write");
		}
		let mut app = changes_app(&repo.0);
		let staged = |app: &Tern| {
			shown_repo(app)
				.snap
				.working
				.files
				.iter()
				.filter(|f| f.staged.is_some())
				.count()
		};
		settle(&mut app, |app| shown_repo(app).snap.working.files.len() == 81);
		let scroll = app.git.changes.panel.lists.scroll;
		let list = app.ui.query_all(".ki-list").expect("selector")[0];
		app.ui.focus(list);
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.render();
		app.ui
			.scroll_to(scroll, 0.0, 600.0, ScrollBehavior::Instant);
		app.render();
		let before = app.ui.node(scroll).scroll[1];
		assert!(before > 500.0, "the tab scrolls: {before}");

		input(&mut app, InputEvent::KeyDown {
			key:      Key::Char('s'),
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		settle(&mut app, |app| staged(app) == 2);
		assert_eq!(app.ui.node(scroll).scroll[1], before);
	}
}

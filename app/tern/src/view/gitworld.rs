//! World commands for git blocks (see `world`): the screens scenarios stage
//! over a repository. Commands other than `git open` act on the focused
//! git block, else the newest git block of the current tab.
//!
//! `state.git_blocks.blocks[]` describes the blocks ([`state`]).

use std::{
	fmt,
	path::{Path, PathBuf},
	rc::Rc,
	str::FromStr,
};

use serde_json::{Value, json};
#[cfg(desktop)]
use stencil_git::fixture;
use stencil_git::{
	ai_stage::Outcome,
	model::{DiffDoc, DiffRequest, Head, ReviewSource, RowKind, Scope, Snapshot, Whitespace},
	rebase::RebaseMode,
	repo::{AiAsk, AiPanel, AiStaging, AiState, Open, OpenMode, RepoSession, Selection, Travel},
};
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_window::grammar::{Arg, Grammar, OnOff};

use super::{
	Tern,
	fixture::Fixture,
	git::{self, GitView, Origin, changes, dialog, diff, editor, graph, menus, peek, refs},
};
use crate::{filetree::FilesTab, session::Pane};

/// Settle after a command (ms): animations, then the theme.
const SETTLED_MS: f64 = 450.0;

/// The folder of the session's scratch directory
/// ([`crate::session::scratch_dir`]) the git fixtures are built in.
#[cfg(desktop)]
const FIXTURE_DIR: &str = "git-fixture";

/// A `git` world command (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Git {
	/// Opens a git block on the `orbit` fixture repository.
	///
	/// The repository is [`fixture::repo`], in the session's scratch
	/// directory ([`FIXTURE_DIR`]). A git block on it already in the tab takes
	/// focus instead. Settles once the repository was read (as every `git
	/// open` does). Where git runs in process: the fixture is made here.
	#[cfg(desktop)]
	#[op("git open fixture")]
	#[op("git open")]
	Open,
	/// Opens a git block on the `brand-kit` fixture repository: a changed
	/// image, SVG and 3D model.
	///
	/// The repository is [`fixture::media`], beside `git open fixture`'s.
	#[cfg(desktop)]
	#[op("git open media")]
	OpenMedia,
	/// Opens a git block on the repository containing a directory.
	///
	/// A relative path resolves like other fixtures.
	#[op("git open {dir}")]
	OpenDir(Fixture),
	/// Selects the working tree, nothing, graph rows or a revision.
	///
	/// Settles once the detail loaded.
	#[op("git select {target}")]
	Select(Target),
	/// Focuses the graph's search with a query.
	#[op("git search {query...}")]
	Search(String),
	/// Shows the repository as if not read yet.
	///
	/// The snapshot is emptied and the selection cleared.
	#[op("git loading")]
	Loading,
	/// Opens a path's whole file on the diff surface.
	///
	/// The path defaults as `git diff`'s does.
	#[op("git diff [{path}] file")]
	DiffFile(Option<String>),
	/// Opens a path's history on the diff surface.
	///
	/// The path defaults as `git diff`'s does.
	#[op("git diff [{path}] history")]
	DiffHistory(Option<String>),
	/// Opens a path's change on the diff surface.
	///
	/// The path defaults to the first changed working-tree file, else the
	/// selected commit's first file; a working-tree path selects the working
	/// tree. Settles once loaded. (After the `file` and `history` forms, whose
	/// last words would otherwise read as paths.)
	#[op("git diff [{path}]")]
	Diff(Option<String>),
	/// Finds text in the open diff, or in the whole file when that is open
	/// (settling once its matches are counted).
	#[op("git find {query...}")]
	Find(String),
	/// Picks the open diff's first changed rows.
	#[op("git pick {rows}")]
	Pick(usize),
	/// Reviews the git block's repository (a review over the tab, or the one
	/// there): its working tree, its checked-out branch against its base, or
	/// graph rows as commits, as the Branch widget, the source switcher and
	/// a commit menu's Review do. Settles once read.
	#[op("git review {source}")]
	Review(ReviewOf),
	/// Reveals unchanged lines around the open diff's current hunk, as Z does.
	#[op("git context more")]
	ContextMore,
	/// Reveals every unchanged line of the open diff, or folds them again, as
	/// ⇧Z does.
	#[op("git context all")]
	ContextAll,
	/// Switches a diff preference of Preferences › Git.
	#[op("git set {option} {on}")]
	Set(Toggle, OnOff),
	/// Sets how diffs treat whitespace.
	#[op("git whitespace {mode}")]
	Whitespace(DiffWhitespace),
	/// Shows a canned AI answer on `HEAD`, or the working tree's AI staging
	/// banner.
	#[op("git ai {canned}")]
	Ai(Ai),
	/// Shows a tab of the Files pane.
	///
	/// Settles once the pane has nothing on its way (its root's listing and
	/// status read).
	#[op("git tab {tab}")]
	Tab(Tab),
	/// Folds a section of the Refs tab.
	#[op("git refs fold {section}")]
	RefsFold(refs::Kind),
	/// Unfolds a section of the Refs tab.
	#[op("git refs unfold {section}")]
	RefsUnfold(refs::Kind),
	/// Filters the Refs tab; no text clears the filter.
	#[op("git refs filter {text...}")]
	RefsFilter(String),
	/// Opens a partly filled form dialog by name.
	///
	/// The forms are [`git::dialog::demo`]'s: `branch`, `rename`, `tag`,
	/// `message`, `remote`, `remote-url`, `init`, `clone`, `patch`, `stash`,
	/// `confirm`, `discard`, `ai-stage`.
	#[op("git dialog {form}")]
	Dialog(String),
	/// Opens a context menu where a right click would.
	#[op("git menu {kind}")]
	Menu(MenuKind),
	/// Opens the peek of the selected commit (else `HEAD`), as Space or a
	/// force click does.
	#[op("git peek")]
	Peek,
	/// Settles once the repository was read and the selection's detail, the
	/// open file (a Markdown diff shown rendered: its whole file) and a
	/// previewed file (the phone's file sheet) loaded, and a phone merge or
	/// branch delete (or its Undo) landed.
	///
	/// Loaded files are highlighted and their images shown. With no git
	/// block, once the focused pane's repository (the Files pane's Changes
	/// tab) was read.
	#[op("git wait")]
	Wait,
}

/// What `git select` selects.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Target {
	/// The working tree (the Files pane's Changes tab shows it).
	#[op("wip")]
	Wip,
	/// Nothing.
	#[op("none")]
	None,
	/// Graph row `n` (0-based), scrolled to.
	#[op("{row}")]
	Row(usize),
	/// Graph rows `a` through `b`.
	#[op("{rows}")]
	Rows(RowSpan),
	/// A revision: `HEAD`, a branch, a tag, `stash@{n}` or a commit id
	/// prefix with a letter in it (all-digit words are rows).
	#[op("{rev}")]
	Rev(String),
}

/// What `git review` reviews.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum ReviewOf {
	/// The working tree.
	#[op("wip")]
	Wip,
	/// The checked-out branch against its base.
	#[op("branch")]
	Branch,
	/// Graph row `n`'s commit (0-based).
	#[op("{row}")]
	Row(usize),
	/// The commits of graph rows `a` through `b`, as one change.
	#[op("{rows}")]
	Rows(RowSpan),
}

/// Graph rows `first` through `last`, spelled `first..last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowSpan {
	/// The first row (0-based).
	pub first: usize,
	/// The last row.
	pub last:  usize,
}

impl FromStr for RowSpan {
	type Err = String;

	fn from_str(text: &str) -> Result<Self, String> {
		let (first, last) = text
			.split_once("..")
			.ok_or_else(|| String::from("expected <a>..<b>"))?;
		let row = |n: &str| n.parse::<usize>().map_err(|e| e.to_string());
		Ok(Self { first: row(first)?, last: row(last)? })
	}
}

impl fmt::Display for RowSpan {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}..{}", self.first, self.last)
	}
}

impl Arg for RowSpan {}

/// A diff preference `git set` switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Toggle {
	/// Side-by-side diffs.
	#[op("split")]
	Split,
	/// Pictures side by side instead of under the before/after slider.
	#[op("image-split")]
	ImageSplit,
	/// Wrapped lines.
	#[op("wrap")]
	Wrap,
	/// File lists as a tree.
	#[op("tree")]
	Tree,
	/// Markdown diffs rendered.
	#[op("rendered")]
	Rendered,
	/// Inline git blame in diffs and file views.
	#[op("blame")]
	Blame,
}

/// How `git whitespace` has diffs treat whitespace ([`Whitespace`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum DiffWhitespace {
	/// Every byte counts.
	#[op("exact")]
	Exact,
	/// Lines are compared ignoring whitespace.
	#[op("ignore-space")]
	IgnoreSpace,
	/// Changes that only move whitespace around or touch imports show as
	/// context.
	#[op("ignore-formatting")]
	IgnoreFormatting,
}

impl DiffWhitespace {
	/// The diff setting.
	const fn whitespace(self) -> Whitespace {
		match self {
			Self::Exact => Whitespace::Exact,
			Self::IgnoreSpace => Whitespace::IgnoreSpace,
			Self::IgnoreFormatting => Whitespace::IgnoreFormatting,
		}
	}
}

/// A canned AI state `git ai` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Ai {
	/// An explanation of `HEAD`.
	#[op("explain")]
	Explain,
	/// A proposed message for `HEAD`.
	#[op("message")]
	Message,
	/// The working tree's AI staging, running.
	#[op("staging")]
	Staging,
	/// The working tree's AI staging, finished.
	#[op("staged")]
	Staged,
}

/// The Files pane tab `git tab` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Tab {
	/// The file tree.
	#[op("files")]
	Files,
	/// Staging and the commit composer.
	#[op("changes")]
	Changes,
	/// The ref digest.
	#[op("refs")]
	Refs,
}

impl Tab {
	/// The Files pane's tab.
	const fn files_tab(self) -> FilesTab {
		match self {
			Self::Files => FilesTab::Files,
			Self::Changes => FilesTab::Changes,
			Self::Refs => FilesTab::Refs,
		}
	}
}

/// Whose context menu `git menu` opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum MenuKind {
	/// The selected commit (else `HEAD`).
	#[op("commit")]
	Commit,
	/// The current branch.
	#[op("branch")]
	Branch,
	/// The first tag.
	#[op("tag")]
	Tag,
	/// The newest stash.
	#[op("stash")]
	Stash,
	/// The first changed working-tree file.
	#[op("file")]
	File,
	/// The picked diff rows.
	#[op("rows")]
	Rows,
}

impl Git {
	/// Runs it and settles.
	///
	/// # Errors
	/// No git block (or repository) to act on, or nothing for the command
	/// to show.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let _span = tracing::trace_span!("git_world_command").entered();
		let dir = match self {
			#[cfg(desktop)]
			Self::Open => Some(fixture::repo(&crate::session::scratch_dir().join(FIXTURE_DIR))),
			#[cfg(desktop)]
			Self::OpenMedia => Some(fixture::media(&crate::session::scratch_dir().join(FIXTURE_DIR))),
			Self::OpenDir(dir) => Some(Ok(dir.path().to_owned())),
			_ => None,
		};
		if let Some(dir) = dir {
			return open(app, dir.map_err(CommandError::Failed)?);
		}
		if matches!(self, Self::Wait) {
			app.render();
			return Ok(Settle::Until { done: settled, then: SETTLED_MS });
		}
		let (id, origin) = need(app)?;
		match self {
			#[cfg(desktop)]
			Self::Open | Self::OpenMedia => {},
			Self::OpenDir(_) | Self::Wait => {},
			Self::Select(target) => return select(app, id, &origin, target),
			Self::Search(query) => {
				git::with_repo(app, id, |repo, _| {
					repo.close_file();
					repo.open_search();
					repo.set_search(query);
				});
				app.render();
				graph::focus_search(app, id);
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Loading => {
				git::with_repo(app, id, |repo, _| {
					repo.clear_selection();
					repo.set_snapshot(Rc::new(Snapshot::default()));
					repo.ready = false;
				});
			},
			Self::Diff(path) | Self::DiffFile(path) | Self::DiffHistory(path) => {
				let mode = match self {
					Self::DiffFile(_) => OpenMode::File,
					Self::DiffHistory(_) => OpenMode::History,
					_ => OpenMode::Diff,
				};
				let request = git::repo(app, id)
					.ok_or_else(not_open)
					.and_then(|repo| request(repo, path.as_deref()))?;
				let wip = matches!(request.scope, Scope::Staged | Scope::Unstaged);
				git::with_repo(app, id, |repo, _| {
					if wip {
						repo.select_wip();
					}
					repo.open_file(request, mode);
				});
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Find(query) => {
				let mode = git::repo(app, id)
					.and_then(|r| r.open.as_ref())
					.map(|o| o.mode)
					.ok_or_else(|| {
						CommandError::Failed(tr!("stage.gitworld.git_find_no_file_is_open").into_owned())
					})?;
				if mode == OpenMode::File {
					editor::search(app, id, query);
					// The match count runs on a worker.
					app.render();
					return Ok(Settle::Until { done: found, then: SETTLED_MS });
				}
				diff::open_search(app, id);
				git::with_repo(app, id, |repo, _| repo.set_diff_search(Some(query.as_str())));
			},
			Self::Pick(n) => {
				let rows = git::repo(app, id)
					.and_then(|r| r.open.as_ref())
					.and_then(|o| o.doc.as_deref())
					.map(|doc| changed_rows(doc, *n))
					.ok_or_else(|| {
						CommandError::Failed(tr!("stage.gitworld.git_pick_no_diff_is_open").into_owned())
					})?;
				git::with_repo(app, id, |repo, _| {
					for row in rows {
						repo.pick_row(row, false, true);
					}
				});
			},
			Self::Review(of) => {
				let source = review_source(git::repo(app, id).ok_or_else(not_open)?, of)?;
				git::review::open(app, &origin.root, source);
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::ContextMore | Self::ContextAll => {
				if git::repo(app, id).and_then(|r| r.open.as_ref()).is_none() {
					return Err(CommandError::Failed(
						tr!("stage.gitworld.git_context_no_diff_is_open").into_owned(),
					));
				}
				if matches!(self, Self::ContextAll) {
					diff::toggle_all_context(app, id);
				} else {
					diff::expand_context(app, id);
				}
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Set(toggle, on) => {
				let prefs = &mut app.session.settings.git;
				let setting = match toggle {
					Toggle::Split => &mut prefs.diff_split,
					Toggle::ImageSplit => &mut prefs.diff_image_split,
					Toggle::Wrap => &mut prefs.diff_wrap,
					Toggle::Tree => &mut prefs.path_tree,
					Toggle::Rendered => &mut prefs.diff_markdown_rendered,
					Toggle::Blame => &mut prefs.diff_blame,
				};
				*setting = on.on();
				app.session.save_settings();
				diff::media::layout(app, id);
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Whitespace(mode) => {
				let ws = mode.whitespace();
				app.session.settings.git.diff_whitespace = ws;
				app.session.save_settings();
				app.session.repos.set_whitespace(ws);
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Ai(canned) => return ai(app, id, &origin, *canned),
			Self::Tab(tab) => {
				super::files::show_tab(app, tab.files_tab());
				app.render();
				return Ok(Settle::Until { done: super::filesworld::settled, then: SETTLED_MS });
			},
			Self::RefsFold(kind) => refs::set_folded(app, *kind, true),
			Self::RefsUnfold(kind) => refs::set_folded(app, *kind, false),
			Self::RefsFilter(text) => refs::filter(app, text),
			Self::Dialog(name) => {
				if !dialog::demo(app, &origin, name) {
					return Err(CommandError::Failed(format!("no dialog form {name:?}")));
				}
			},
			Self::Menu(kind) => {
				app.render();
				menu(app, id, &origin, *kind)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Peek => {
				app.render();
				let commit = shown_commit(app, id).ok_or_else(|| {
					CommandError::Failed(tr!("stage.gitworld.git_peek_no_commits").into_owned())
				})?;
				let row = graph::row_of(app, id, &commit).ok_or_else(|| {
					CommandError::Failed(tr!("stage.gitworld.git_peek_the_commit_s_row").into_owned())
				})?;
				let r = app.ui.rect(row).raw();
				if !peek::open(app, id, &commit, row, r.x + r.w * 0.3) {
					return Err(CommandError::Failed(String::from(
						"git peek: the commit is not loaded",
					)));
				}
				return Ok(Settle::After(SETTLED_MS));
			},
		}
		app.render();
		Ok(Settle::After(SETTLED_MS))
	}
}

/// The git block commands act on: the focused one, else the newest in the
/// current tab.
fn block(app: &Tern) -> Option<u64> {
	let s = &app.session;
	if let Some(pane) = s.focused().filter(|p| p.git().is_some()) {
		return Some(pane.id);
	}
	s.tab()?
		.visible()
		.into_iter()
		.filter(|&id| s.pane(id).and_then(Pane::git).is_some())
		.max()
}

/// The git block commands act on and its repository as an origin.
fn need(app: &Tern) -> Result<(u64, Origin), CommandError> {
	block(app)
		.and_then(|id| Origin::block(app, id).map(|origin| (id, origin)))
		.ok_or_else(|| {
			CommandError::Failed(tr!("stage.gitworld.no_git_block_git_open_first").into_owned())
		})
}

/// What `git review` asks of `repo` reviews (`None`: its working tree).
fn review_source(repo: &RepoSession, of: &ReviewOf) -> Result<Option<ReviewSource>, CommandError> {
	let row = |n: usize| {
		repo
			.snap
			.commits
			.get(n)
			.map(|c| c.id.clone())
			.ok_or_else(|| CommandError::Failed(format!("git review: no graph row {n}")))
	};
	Ok(match of {
		ReviewOf::Wip => None,
		ReviewOf::Branch => {
			let tip = repo.snap.head.branch().ok_or_else(|| {
				CommandError::Failed(
					tr!("stage.gitworld.git_review_branch_head_is_detached").into_owned(),
				)
			})?;
			Some(ReviewSource::Branch { tip: tip.to_owned(), base: None })
		},
		ReviewOf::Row(n) => Some(ReviewSource::Commit(row(*n)?)),
		// Graph rows run newest first.
		ReviewOf::Rows(span) => {
			Some(ReviewSource::Range { oldest: row(span.last)?, newest: row(span.first)? })
		},
	})
}

/// The error for a block whose repository is not open.
fn not_open() -> CommandError {
	CommandError::Failed(tr!("stage.gitworld.the_git_block_s_repository_is").into_owned())
}

/// `git open`: a git block on the repository containing `dir` (one in the
/// tab takes focus).
fn open(app: &mut Tern, dir: PathBuf) -> Result<Settle<Tern>, CommandError> {
	let dir = stencil_git::repos::Place::local(dir);
	let root = git::block_root(app, &dir).map_err(CommandError::Failed)?;
	match git::block_for(app, &root) {
		Some(id) => app.session.focus(id),
		None => {
			app.session.open_git(root);
		},
	}
	app.render();
	Ok(Settle::Until { done: settled, then: SETTLED_MS })
}

/// `git select`: selects `target` in block `id`'s repository.
fn select(
	app: &mut Tern,
	id: u64,
	origin: &Origin,
	target: &Target,
) -> Result<Settle<Tern>, CommandError> {
	let repo = git::repo(app, id).ok_or_else(not_open)?;
	let row = |n: usize| {
		repo
			.snap
			.commits
			.get(n)
			.map(|c| c.id.clone())
			.ok_or_else(|| CommandError::Failed(format!("git select: no graph row {n}")))
	};
	match target {
		Target::Wip => {
			git::with_repo(app, id, |repo, _| {
				repo.close_file();
				repo.select_wip();
			});
			changes::show(app, origin);
		},
		Target::None => git::with_repo(app, id, |repo, _| repo.clear_selection()),
		Target::Row(n) => {
			let commit = row(*n)?;
			git::with_repo(app, id, |repo, _| {
				repo.close_file();
				repo.jump(&commit);
			});
		},
		Target::Rows(span) => {
			let (first, last) = (row(span.first)?, row(span.last)?);
			git::with_repo(app, id, |repo, _| {
				repo.close_file();
				repo.select_commit(&first, false, false);
				repo.select_commit(&last, true, false);
			});
		},
		Target::Rev(rev) => {
			let (commit, stash) = resolve(repo, rev)
				.ok_or_else(|| CommandError::Failed(format!("git select: no revision {rev:?}")))?;
			git::with_repo(app, id, |repo, _| {
				repo.close_file();
				if stash {
					repo.inspect(&commit);
				} else {
					repo.jump(&commit);
				}
			});
		},
	}
	app.render();
	Ok(Settle::Until { done: settled, then: SETTLED_MS })
}

/// The commit `rev` names in `repo` (`HEAD`, a branch, a tag,
/// `stash@{n}`, an id prefix), and whether it is a stash's (inspected
/// rather than found in the graph).
fn resolve(repo: &RepoSession, rev: &str) -> Option<(String, bool)> {
	let snap = &repo.snap;
	if rev == "HEAD" {
		return snap.head.oid().map(|oid| (oid.to_owned(), false));
	}
	if let Some(n) = rev
		.strip_circumfix("stash@{", '}')
		.and_then(|n| n.parse::<usize>().ok())
	{
		return snap
			.stashes
			.iter()
			.find(|s| s.index == n)
			.map(|s| (s.target.clone(), true));
	}
	let named = snap
		.branches
		.iter()
		.find(|b| b.name == rev)
		.map(|b| b.target.clone())
		.or_else(|| {
			snap
				.tags
				.iter()
				.find(|t| t.name == rev)
				.map(|t| t.target.clone())
		});
	named
		.or_else(|| {
			rev.chars()
				.all(|c| c.is_ascii_hexdigit())
				.then(|| rev.to_owned())
		})
		.map(|commit| (commit, false))
}

/// What `git diff` opens: `path` (or the first changed file) in the
/// working tree, else in the selected commit or range.
fn request(repo: &RepoSession, path: Option<&str>) -> Result<DiffRequest, CommandError> {
	let request = |path: &str, old_path: Option<String>, scope: Scope| DiffRequest {
		path: path.to_owned(),
		old_path,
		scope,
		whitespace: Whitespace::default(),
	};
	let wanted = |p: &str| path.is_none_or(|want| want == p);
	if let Some(f) = repo.snap.working.files.iter().find(|f| wanted(&f.path)) {
		let scope = if f.unstaged.is_some() {
			Scope::Unstaged
		} else {
			Scope::Staged
		};
		return Ok(request(&f.path, f.old_path.clone(), scope));
	}
	if let Some(detail) = &repo.detail
		&& let Some(f) = detail.files.iter().find(|f| wanted(&f.path))
	{
		return Ok(request(&f.path, f.old_path.clone(), Scope::Commit(detail.id.clone())));
	}
	if let Some(range) = &repo.range
		&& let Some(f) = range.files.iter().find(|f| wanted(&f.path))
	{
		let scope = Scope::Range { oldest: range.oldest.clone(), newest: range.newest.clone() };
		return Ok(request(&f.path, f.old_path.clone(), scope));
	}
	Err(CommandError::Failed(match path {
		Some(path) => format!("git diff: {path} is neither changed nor in the selected commits"),
		None => String::from("git diff: nothing changed and no commit selected (git select first)"),
	}))
}

/// The indices of `doc`'s first `n` changed rows.
fn changed_rows(doc: &DiffDoc, n: usize) -> Vec<usize> {
	doc.rows
		.iter()
		.enumerate()
		.filter(|(_, r)| matches!(r.kind, RowKind::Added | RowKind::Deleted | RowKind::Changed))
		.map(|(i, _)| i)
		.take(n)
		.collect()
}

/// `git ai`: a canned AI answer on `HEAD`, or the AI staging banner.
fn ai(app: &mut Tern, id: u64, origin: &Origin, canned: Ai) -> Result<Settle<Tern>, CommandError> {
	let instruction = String::from("the login redirect fix and its tests");
	let (task, state) = match canned {
		Ai::Explain => (
			AiAsk::Explain,
			AiState::Text(String::from(
				"This commit **moves the graph layout** off the UI thread.\n\n- `layout()` now runs \
				 in the worker\n- rows are cached per snapshot\n\nNo behavior changes for users.",
			)),
		),
		Ai::Message => (AiAsk::Recompose, AiState::Message {
			summary: String::from("refactor(graph): compute lane layout on the worker"),
			body:    String::from(
				"Move layout() into the worker so large histories\nno longer block the UI thread.",
			),
		}),
		Ai::Staging | Ai::Staged => {
			let staging = if canned == Ai::Staging {
				AiStaging::shown(instruction, String::from("Judging 7/12 changes…"), None)
			} else {
				let outcome = Outcome {
					matched_files: 2,
					total_files:   5,
					staged_hunks:  3,
					total_hunks:   11,
					whole_files:   1,
				};
				AiStaging::shown(instruction, String::new(), Some(Ok(outcome)))
			};
			git::with_repo(app, id, |repo, _| {
				repo.close_file();
				repo.select_wip();
				repo.staging = Some(staging);
			});
			changes::show(app, origin);
			app.render();
			return Ok(Settle::After(SETTLED_MS));
		},
	};
	let head = git::repo(app, id)
		.and_then(|r| r.snap.head.oid().map(str::to_owned))
		.ok_or_else(|| {
			CommandError::Failed(tr!("stage.gitworld.git_ai_head_has_no_commit").into_owned())
		})?;
	git::with_repo(app, id, |repo, _| {
		repo.close_file();
		repo.select_commit(&head, false, false);
		repo.ai = Some(AiPanel { task, commit: Some(head.clone()), state });
	});
	app.render();
	Ok(Settle::Until { done: settled, then: SETTLED_MS })
}

/// The selected commit of block `id`, else `HEAD`'s.
fn shown_commit(app: &Tern, id: u64) -> Option<String> {
	let repo = git::repo(app, id)?;
	match &repo.sel {
		Selection::Commits { ids, .. } => ids.first().cloned(),
		_ => repo.snap.head.oid().map(str::to_owned),
	}
}

/// `git menu`: opens `kind`'s context menu where a right click would.
fn menu(app: &mut Tern, id: u64, origin: &Origin, kind: MenuKind) -> Result<(), CommandError> {
	let missing = |what: &str| CommandError::Failed(format!("git menu: {what}"));
	let repo = git::repo(app, id).ok_or_else(not_open)?;
	let snap = Rc::clone(&repo.snap);
	let block = git::view(app, id).map(|v| v.regions.graph);
	let area = block.map_or_default(|b| app.ui.rect(b).raw());
	let (x, y) = (area.x + area.w * 0.4, area.y + area.h * 0.3);
	match kind {
		MenuKind::Commit => {
			let commit = shown_commit(app, id).ok_or_else(|| missing("no commits"))?;
			let (x, y) = graph::row_of(app, id, &commit)
				.map(|row| app.ui.rect(row).raw())
				.map_or((x, y), |r| (r.x + r.w * 0.4, r.y + r.h));
			menus::commit(app, origin, &commit, x, y);
		},
		MenuKind::Branch => {
			let name = snap
				.head
				.branch()
				.ok_or_else(|| missing("HEAD is detached"))?;
			menus::branch(app, origin, name, None, x, y);
		},
		MenuKind::Tag => {
			let tag = snap.tags.first().ok_or_else(|| missing("no tags"))?;
			menus::tag(app, origin, &tag.name, x, y);
		},
		MenuKind::Stash => {
			let stash = snap.stashes.first().ok_or_else(|| missing("no stashes"))?;
			menus::stash(app, origin, stash.index, x, y);
		},
		MenuKind::File => {
			let file = snap
				.working
				.files
				.first()
				.ok_or_else(|| missing("nothing changed"))?;
			let scope = if file.unstaged.is_some() {
				menus::FileScope::Unstaged
			} else {
				menus::FileScope::Staged
			};
			menus::file(app, origin, &file.path, scope, x, y);
		},
		MenuKind::Rows => {
			let picked = git::repo(app, id)
				.and_then(|r| r.open.as_ref())
				.is_some_and(|o| !o.rows.is_empty());
			if !picked {
				return Err(missing("no diff rows picked (git pick first)"));
			}
			let surface = git::view(app, id).map(|v| v.regions.surface);
			let r = surface.map_or(area, |s| app.ui.rect(s).raw());
			menus::rows(app, id, r.x + r.w * 0.5, r.y + r.h * 0.4);
		},
	}
	Ok(())
}

/// Whether the git block commands act on has its repository read, the
/// selection's detail, the open file (highlighted, images on screen) and a
/// previewed file loaded, with no undoable operation landing, or failed to
/// open it.
fn settled(app: &Tern) -> bool {
	let Some(id) = block(app) else {
		return git::focused_settled(app);
	};
	if git::view(app, id).and_then(GitView::failed).is_some() {
		return true;
	}
	let Some(repo) = git::repo(app, id) else {
		return false;
	};
	let detail = match &repo.sel {
		Selection::Commits { ids, .. } if ids.len() > 1 => repo.range.is_some(),
		Selection::Commits { .. } => repo.detail.is_some(),
		Selection::None | Selection::Wip => true,
		Selection::Worktree(root) => git::root(app, id).is_some_and(|own| {
			let linked = stencil_git::repos::Place::new(own.host, root.clone());
			app.session.repos.get(&linked).is_some_and(|r| r.ready)
		}),
	};
	// A review's source reads in the background.
	let review = repo.reviews_read();
	repo.ready
		&& detail
		&& review
		&& !git::landing(app)
		&& repo
			.peek
			.as_ref()
			.is_none_or(|p| p.doc.is_some() || p.error.is_some() || p.unsupported)
		&& repo.open.as_ref().is_none_or(|open| {
			open_loaded(open)
				&& blame_settled(app, id, repo, open)
				&& match open.mode {
					OpenMode::File => editor::settled(app, id),
					OpenMode::Diff | OpenMode::History => {
						diff::lit(app, id) != Some(false)
							&& diff::media::settled(app, id)
							&& diff::rendered::settled(app, id)
					},
				}
		})
}

/// Whether inline git blame for `open` is not needed or has loaded for its
/// current revision.
fn blame_settled(app: &Tern, id: u64, repo: &RepoSession, open: &Open) -> bool {
	if !app.session.settings.git.diff_blame
		|| crate::view::phone::on(app)
		|| open.error.is_some()
		|| !diff::blame_fits(app, id, open)
	{
		return true;
	}
	let blameable = match open.mode {
		OpenMode::File => open
			.file
			.as_ref()
			.is_some_and(|f| !f.binary && !f.text.is_empty()),
		OpenMode::Diff | OpenMode::History => {
			!diff::rendered::shown(app, id)
				&& open.doc.as_ref().is_some_and(|d| {
					!d.binary && d.assets.is_none() && d.rows.iter().any(|r| r.new.is_some())
				})
		},
	};
	if !blameable {
		return true;
	}
	let rev = open.blame_rev();
	open.blame_requested.as_ref() == Some(&rev) && !repo.blame_in_flight()
}

/// Whether the git block commands act on is [`settled`] and its whole
/// file's find bar has counted its matches.
fn found(app: &Tern) -> bool {
	settled(app) && block(app).is_none_or(|id| editor::find_counted(app, id))
}

/// Whether the open file's current mode has its content (or failed).
fn open_loaded(o: &Open) -> bool {
	o.error.is_some()
		|| match o.mode {
			OpenMode::Diff => o.doc.is_some(),
			OpenMode::File => o.file.is_some(),
			OpenMode::History => {
				o.history.as_ref().is_some_and(|h| h.is_empty())
					|| o.picked.as_ref().is_some_and(|id| {
						o.doc
							.as_ref()
							.is_some_and(|d| d.request.scope == Scope::Commit(id.clone()))
					})
			},
		}
}

/// `commit:<id>`, `range`, `staged`, `unstaged`.
fn scope_name(scope: &Scope) -> String {
	match scope {
		Scope::Commit(id) => format!("commit:{id}"),
		Scope::Range { .. } | Scope::Compare { .. } => String::from("range"),
		Scope::Staged => String::from("staged"),
		Scope::Unstaged => String::from("unstaged"),
	}
}

/// Reads one repository's live status and capped history without scanning other
/// blocks.
pub fn read(app: &Tern, id: u64, caps: &super::read::Caps) -> Value {
	let Some(view) = app.stage.registered::<crate::view::git::GitView>(id) else {
		return json!({ "ready": false });
	};
	let Some(repo) = app.session.repos.get(&view.root) else {
		return json!({ "root": view.root.root, "ready": false });
	};
	read_repo(&view.root.root, repo, caps)
}

/// What [`read`] says of `repo`, from memory, its lists capped.
fn read_repo(root: &Path, repo: &RepoSession, caps: &super::read::Caps) -> Value {
	let mut value = json!({ "root": root, "ready": false });
	let snap = &repo.snap;
	value["ready"] = json!(repo.ready);
	value["provisional"] = json!(snap.provisional);
	value["running"] = json!(repo.running.iter().map(|p| &p.label).collect::<Vec<_>>());
	if !repo.has_snapshot() {
		return value;
	}
	value["head"] = match &snap.head {
		Head::Branch { name, oid } => json!({ "branch": name, "oid": oid, "detached": false }),
		Head::Detached { oid } => json!({ "branch": null, "oid": oid, "detached": true }),
	};
	value["upstream"] = json!(
		snap
			.branches
			.iter()
			.find(|b| b.remote.is_none() && Some(b.name.as_str()) == snap.head.branch())
			.and_then(|b| b.upstream.as_ref().map(|name| json!({
				"name": name, "ahead": b.ahead, "behind": b.behind,
			})))
	);
	value["operation"] = json!(snap.operation.as_ref().map(|o| o.kind.as_str()));
	value["selection"] = match &repo.sel {
		Selection::None => json!({ "kind": "none" }),
		Selection::Wip => json!({ "kind": "wip" }),
		Selection::Worktree(root) => {
			json!({ "kind": "worktree", "root": root.display().to_string() })
		},
		Selection::Commits { ids, .. } => {
			let shown = &ids[..ids.len().min(caps.rows)];
			json!({ "kind": "commits", "ids": shown, "count": ids.len() })
		},
	};
	value["open"] = json!(repo.open.as_ref().map(|o| json!({
		"path": o.request.path, "mode": format!("{:?}", o.mode).to_lowercase(),
	})));
	#[derive(Clone, Copy)]
	enum Side {
		Staged,
		Unstaged,
	}
	let status = |side: Side| {
		let change = |f: &stencil_git::model::WorkingFile| match side {
			Side::Staged => f.staged,
			Side::Unstaged => f.unstaged,
		};
		let files = snap.working.files.iter().filter(|f| change(f).is_some());
		let total = files.clone().count();
		let rows: Vec<_> = files
			.take(caps.rows)
			.map(|f| {
				json!({
					"path": f.path, "old_path": f.old_path, "change": change(f).map(|c| c.as_str()),
				})
			})
			.collect();
		(rows, total)
	};
	let (staged, staged_total) = status(Side::Staged);
	let (unstaged, unstaged_total) = status(Side::Unstaged);
	value["staged_more"] = json!(staged_total.saturating_sub(staged.len()));
	value["unstaged_more"] = json!(unstaged_total.saturating_sub(unstaged.len()));
	value["staged"] = json!(staged);
	value["unstaged"] = json!(unstaged);
	let conflicts = snap.working.files.iter().filter(|f| {
		f.conflict.is_some()
			|| f.staged == Some(stencil_git::model::Change::Conflicted)
			|| f.unstaged == Some(stencil_git::model::Change::Conflicted)
	});
	let total = conflicts.clone().count();
	let conflicts: Vec<_> = conflicts.take(caps.rows).map(|f| &f.path).collect();
	value["conflicts_more"] = json!(total.saturating_sub(conflicts.len()));
	value["conflicts"] = json!(conflicts);
	if let Some(merge) = &repo.merge {
		value["resolving"] = json!({
			"path": merge.path,
			"unresolved": merge.doc.as_ref().map(|doc| doc.unresolved_count(merge.binary_selection)),
		});
	}
	if let Some(rebase) = &repo.rebase {
		value["rebase"] = json!({
			"mode": match rebase.mode {
				RebaseMode::Rebase => "rebase",
				RebaseMode::CherryPick => "cherry-pick",
			},
			"steps": rebase.steps.len(),
			"onto": (!rebase.base.is_empty()).then_some(rebase.base.as_str()),
			"auto_stash": rebase.auto_stash,
		});
	}
	let from = caps
		.from
		.unwrap_or(1)
		.saturating_sub(1)
		.min(snap.commits.len());
	let commits: Vec<_> = snap
		.commits
		.iter()
		.skip(from)
		.take(caps.rows)
		.map(|c| {
			json!({
				"id": c.id, "subject": super::read::prefix(&c.subject, caps.chars),
				"author": super::read::prefix(&c.author, caps.chars), "time": c.time,
				"subject_clipped": super::read::prefix(&c.subject, caps.chars).len() < c.subject.len(),
			})
		})
		.collect();
	value["first"] = json!(from + 1);
	value["total"] = json!(snap.commits.len());
	value["more"] = json!(snap.commits.len().saturating_sub(from + commits.len()));
	value["has_more"] = json!(snap.has_more);
	value["commits"] = json!(commits);
	value["stashes"] = json!(snap.stashes.len());
	value
}

/// Every git block for `state.git_blocks.blocks[]`.
///
/// Each has its repository (head,
/// counts, selection, open file, search, running operations, undo and
/// travel), whether it has focus, its file view and image compare; then
/// the window's dialog, peek, Files tab and Refs tab.
pub fn state(app: &Tern) -> Value {
	let focused = block(app);
	let blocks: Vec<Value> = app
		.stage
		.registered_entries::<GitView>()
		.map(|(id, view)| {
			let repo = app.session.repos.get(&view.root).map(|r| {
				let snap = &r.snap;
				let head = match &snap.head {
					Head::Branch { name, oid } => {
						json!({ "branch": name, "oid": oid, "detached": false })
					},
					Head::Detached { oid } => json!({ "branch": null, "oid": oid, "detached": true }),
				};
				let selection = match &r.sel {
					Selection::None => json!({ "kind": "none" }),
					Selection::Wip => json!({ "kind": "wip" }),
					Selection::Worktree(root) => {
						json!({ "kind": "worktree", "root": root.display().to_string() })
					},
					Selection::Commits { ids, .. } => json!({ "kind": "commits", "ids": ids }),
				};
				let open = r.open.as_ref().map(|o| {
					json!({
						"path": o.request.path,
						"scope": scope_name(&o.request.scope),
						"mode": format!("{:?}", o.mode).to_lowercase(),
						"loaded": o.doc.is_some() || o.file.is_some() || o.history.is_some(),
						"error": o.error,
						"picked": o.rows.len(),
					})
				});
				json!({
					"name": snap.name,
					"path": r.root.display().to_string(),
					"ready": r.ready,
					"head": head,
					"commits": snap.commits.len(),
					"has_more": snap.has_more,
					"branches": snap.branches.iter().filter(|b| b.remote.is_none()).count(),
					"remote_branches": snap.branches.iter().filter(|b| b.remote.is_some()).count(),
					"tags": snap.tags.len(),
					"stashes": snap.stashes.len(),
					"staged": snap.working.staged().count(),
					"unstaged": snap.working.unstaged().count(),
					"operation": snap.operation.as_ref().map(|o| o.kind.as_str()),
					"selection": selection,
					"open": open,
					"search": r.search.as_ref().map(|q| q.query.clone()),
					"running": r.running.iter().map(|p| p.label.clone()).collect::<Vec<_>>(),
					"undo": r.undo.len(),
					"redo": r.redo.len(),
					"back": r.can_travel(Travel::Back),
					"forward": r.can_travel(Travel::Forward),
				})
			});
			json!({
				"id": id,
				"focused": focused == Some(id),
				"repo": repo,
				"editor": editor::state(app, id),
				"media": diff::media::state(app, id),
			})
		})
		.collect();
	let tab = match super::files::tab(app) {
		FilesTab::Files => Tab::Files,
		FilesTab::Changes => Tab::Changes,
		FilesTab::Refs => Tab::Refs,
	};
	json!({
		"blocks": blocks,
		"dialog": dialog::is_open(app),
		"peek": peek::root(app).is_some_and(|p| app.ui.contains(p)),
		"files_tab": tab.to_string(),
		"refs": refs::state(app),
	})
}

#[cfg(test)]
mod tests {
	use super::{Git, RowSpan, Target};

	#[test]
	fn world_commands_print_back_as_they_parse() {
		for text in [
			"git open",
			"git open fixture",
			"git open media",
			"git open \"fixtures/repo\"",
			"git select wip",
			"git select none",
			"git select 3",
			"git select 0..2",
			"git select \"stash@{0}\"",
			"git search \"fix\"",
			"git loading",
			"git diff",
			"git diff \"src/lib.rs\" file",
			"git diff history",
			"git find \"lanes\"",
			"git pick 3",
			"git context more",
			"git context all",
			"git set split on",
			"git set image-split on",
			"git set tree off",
			"git set blame on",
			"git set blame off",
			"git whitespace ignore-formatting",
			"git ai staged",
			"git tab changes",
			"git refs fold tags",
			"git refs unfold remotes",
			"git refs filter \"v0\"",
			"git refs filter",
			"git dialog branch",
			"git menu rows",
			"git peek",
			"git wait",
		] {
			let git: Git = text.parse().expect(text);
			assert_eq!(git.to_string().parse::<Git>(), Ok(git), "{text}");
		}
	}

	#[test]
	fn digits_select_rows_and_other_words_revisions() {
		let parse = |text: &str| format!("git select {text}").parse::<Git>().unwrap();
		assert_eq!(parse("12"), Git::Select(Target::Row(12)));
		assert_eq!(parse("0..2"), Git::Select(Target::Rows(RowSpan { first: 0, last: 2 })));
		assert_eq!(parse("1..x"), Git::Select(Target::Rev(String::from("1..x"))));
		assert_eq!(parse("v0.1.0"), Git::Select(Target::Rev(String::from("v0.1.0"))));
	}

	#[test]
	fn diff_modes_are_last_words_and_paths_are_optional() {
		let parse = |text: &str| text.parse::<Git>().unwrap();
		assert_eq!(parse("git diff"), Git::Diff(None));
		assert_eq!(parse("git diff history"), Git::DiffHistory(None));
		let path = Some(String::from("src/lib.rs"));
		assert_eq!(parse("git diff \"src/lib.rs\""), Git::Diff(path.clone()));
		assert_eq!(parse("git diff \"src/lib.rs\" file"), Git::DiffFile(path));
	}

	struct DummyEngine;

	impl stencil_git::worker::Engine for DummyEngine {
		fn submit(&self, _job: stencil_git::worker::Job) -> u64 {
			1
		}

		fn drain(&self) -> Vec<(u64, stencil_git::worker::Event)> {
			Vec::new()
		}
	}

	fn ready_session(snap: super::Snapshot) -> super::RepoSession {
		let root = std::path::PathBuf::from("/repo");
		let mut session = super::RepoSession::with_engine(
			stencil_git::repos::Place::local(root),
			Box::new(DummyEngine),
			stencil_git::model::RefVisibility::default(),
		);
		session.set_snapshot(std::rc::Rc::new(snap));
		session.ready = true;
		session
	}

	fn base_snapshot() -> super::Snapshot {
		super::Snapshot {
			path: std::path::PathBuf::from("/repo"),
			name: String::from("repo"),
			head: super::Head::Branch {
				name: String::from("main"),
				oid:  Some(String::from("1111111111111111111111111111111111111111")),
			},
			..super::Snapshot::default()
		}
	}

	#[test]
	fn read_lists_conflicts_and_names_what_is_open_without_its_text() {
		use stencil_git::{
			merge::{ConflictChunk, ConflictKind, ConflictStamp, MergeDoc, MergeHunk, SideMeta},
			model::{Change, Conflict, WorkingFile},
			rebase::{RebaseMode, RebaseSession, RebaseStep},
			repo::MergeSession,
		};

		let caps = crate::view::read::Caps { rows: 20, ..crate::view::read::Caps::default() };
		let mut snap = base_snapshot();
		for i in 0..22 {
			snap.working.files.push(WorkingFile {
				path:           format!("src/file_{i:02}.rs"),
				old_path:       None,
				staged:         Some(Change::Conflicted),
				unstaged:       Some(Change::Conflicted),
				staged_stat:    None,
				unstaged_stat:  None,
				conflict:       Some(Conflict::BothModified),
				staged_stamp:   0,
				unstaged_stamp: 0,
			});
		}
		let mut session = ready_session(snap);
		let ids: Vec<String> = (0..25).map(|i| format!("{i:040x}")).collect();
		session.sel = super::Selection::Commits { anchor: ids[0].clone(), ids };
		let value = super::read_repo(&session.root, &session, &caps);
		assert_eq!(value["conflicts"].as_array().unwrap().len(), 20);
		assert_eq!(value["conflicts"][0], "src/file_00.rs");
		assert_eq!(value["conflicts_more"], 2);
		assert_eq!(value["selection"]["ids"].as_array().unwrap().len(), 20);
		assert_eq!(value["selection"]["count"], 25);
		assert!(value.get("resolving").is_none());
		assert!(value.get("rebase").is_none());

		let mut merge = MergeSession::loading(String::from("src/file_00.rs"));
		merge.doc = Some(MergeDoc {
			path:          String::from("src/file_00.rs"),
			operation:     None,
			left:          SideMeta::default(),
			right:         SideMeta::default(),
			eol:           stencil_git::merge::LineEnding::Lf,
			final_newline: true,
			encoding:      stencil_git::Encoding::Utf8,
			kind:          ConflictKind::Text {
				hunks: vec![MergeHunk::Conflict(ConflictChunk {
					left_lines: vec![String::from("our secret")],
					right_lines: vec![String::from("their secret")],
					..ConflictChunk::default()
				})],
			},
			stamp:         ConflictStamp::default(),
			edited:        false,
		});
		session.merge = Some(merge);
		let mut rebase = RebaseSession::new_loading(
			1,
			RebaseMode::Rebase,
			String::from("main"),
			None,
			None,
			String::from("main"),
			0,
			1,
			true,
		);
		rebase.set_steps(vec![RebaseStep::new("aaaa", "first"), RebaseStep::new("bbbb", "second")]);
		session.rebase = Some(rebase);
		let value = super::read_repo(&session.root, &session, &caps);
		assert_eq!(
			value["resolving"],
			serde_json::json!({ "path": "src/file_00.rs", "unresolved": 1 })
		);
		assert_eq!(
			value["rebase"],
			serde_json::json!({ "mode": "rebase", "steps": 2, "onto": "main", "auto_stash": true })
		);
		assert!(!value.to_string().contains("secret"));
	}
}

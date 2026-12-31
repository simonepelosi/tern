//! Form dialogs: a centered glass card over a dimmed backdrop.
//!
//! A form acts on a repository ([`Origin`]): its operations run there, its
//! copy names that repository's commits and branches. Clone and Create
//! repository make a new one; the git block on it opens once git finishes
//! (from the repositories' poll).
//!
//! Every form has a title line (icon, title, what it acts on), its fields,
//! an inline error line and a footer (keyboard hint, Cancel, the primary
//! action). The first field takes focus; Enter submits (⌘Enter from a
//! multi-line field, where Enter breaks the line), Esc or a press on the
//! backdrop cancels. Fields validate as they change: format problems show at
//! once, missing required values once the user tried to submit; the primary
//! button dims while the form cannot submit.
//!
//! Paths use the [`pathpick`](super::pathpick) picker kept open under the
//! field (create, clone into, save patch).

use std::{
	path::{Path, PathBuf},
	rc::Rc,
};

use stencil_git::{
	diagnostics::ssh_url_hint,
	merge::ConflictSide,
	model::{DiffRequest, Head, Oid, PullMode, Scope, Snapshot, WorktreeKind, short},
	ops::{AuthInput, AuthPromptKind, Op},
	repo::{OpenMode, RepoSession, RowAction, Travel},
	repos::Place,
};
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_kit::{
	Dialog as KitDialog, DialogHandle, DialogSize, FieldAction, Side as DialogSide, SubmitPolicy,
	TextArea, TextAreaAction, TextField,
};
use stencil_ui::{Document, Event, EventKind, Key, NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	Origin,
	pathpick::{self, Kind, Picker},
};
use crate::{
	browse::Source,
	session::hosts::{HostId, LOCAL, on_this_machine},
	view::Tern,
};

/// A form to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Form {
	/// New branch at a commit (HEAD when `None`), checked out.
	CreateBranch {
		/// Start point.
		at: Option<Oid>,
	},
	/// Rename a local branch.
	RenameBranch {
		/// Current name.
		name: String,
	},
	/// New tag at a commit (lightweight, or annotated with a message).
	CreateTag {
		/// The commit.
		at: Oid,
	},
	/// Rewrite HEAD's message.
	EditMessage {
		/// Current subject.
		summary: String,
		/// Current body.
		body:    String,
	},
	/// Squash a linear commit chain ending at HEAD (`oldest..=newest`) into
	/// one commit.
	Squash {
		/// Oldest commit in the chain.
		oldest:  Oid,
		/// Newest commit in the chain (`HEAD`).
		newest:  Oid,
		/// Number of commits being squashed.
		count:   usize,
		/// Prefilled combined subject.
		summary: String,
		/// Prefilled combined body.
		body:    String,
	},
	/// Add a remote (URL, GitHub or Gitea).
	AddRemote,
	/// Create a repository in a directory.
	InitRepo,
	/// Clone a URL into a directory.
	Clone,
	/// Save a commit as a patch file.
	SavePatch {
		/// The commit.
		id: Oid,
	},
	/// Save a list's changes under a folder as a patch file.
	SaveChanges {
		/// Which changes.
		scope: Scope,
		/// The folder.
		path:  String,
	},
	/// Stash with a message.
	Stash,
	/// Confirm a destructive operation.
	Confirm {
		/// Headline.
		title:  String,
		/// Explanation.
		body:   String,
		/// Confirm button label.
		action: String,
		/// Red confirm button.
		danger: bool,
		/// What confirming runs.
		op:     Op,
	},
	/// Confirm resolving conflicted files by taking one side, which replaces
	/// what was edited in them.
	TakeSide {
		/// The conflicted files.
		paths: Vec<String>,
		/// The side to take.
		side:  ConflictSide,
	},
	/// Confirm discarding the picked diff rows.
	DiscardRows,
	/// Stage the unstaged changes an instruction describes, judged by the
	/// AI ([`stencil_git::ai_stage`]).
	AiStage,
	/// Confirm saving or discarding dirty inline file edits before navigating
	/// away (`Save` / `Don't Save` / `Cancel`).
	UnsavedChanges {
		/// Git block holding the dirty inline editor.
		block: u64,
		/// Repository-relative path of the dirty file.
		path:  String,
		/// Action to run after saving or discarding.
		after: AfterUnsaved,
	},
	/// Warn that the inline-edited file changed on disk outside Tern
	/// (`Reload from Disk` / `Overwrite`).
	ExternalModified {
		/// Git block holding the inline editor.
		block: u64,
		/// Repository-relative path of the modified file.
		path:  String,
	},
	/// Warn that closing the window or quitting drops the picks and edits of
	/// conflicts not saved yet.
	UnsavedConflicts {
		/// The files in conflict.
		paths: Vec<String>,
		/// What goes on once they are given up.
		after: AfterUnsaved,
	},
	/// Confirm adding an untrusted repository to git's global `safe.directory`.
	TrustRepo {
		/// The repository place to open or reload once trusted.
		dir:        Place,
		/// The directory path git refused for dubious ownership.
		path:       PathBuf,
		/// Open a git block on the repository once trusted.
		open_block: bool,
	},
	/// Prompt for ephemeral credentials, personal access token, or SSH/GPG
	/// passphrase to retry one failed operation.
	AuthPrompt {
		/// The failed operation to retry.
		op:     Op,
		/// What git asked for.
		kind:   AuthPromptKind,
		/// Git's stderr summary explaining why authentication is needed or
		/// failed.
		detail: String,
	},
	/// Bulk-select and delete merged or gone-upstream local branches.
	BranchCleanup,
	/// Add a Git submodule (`git submodule add`).
	AddSubmodule,
	/// Edit an existing submodule's configured remote URL (`git submodule
	/// set-url`).
	EditSubmoduleUrl {
		/// Submodule repository-relative path.
		path: String,
		/// Current configured remote URL (empty when unknown).
		url:  String,
	},
	/// Stage and commit a submodule's updated pointer in the superproject.
	CommitSubmodule {
		/// Submodule repository-relative path.
		path: String,
	},
	/// Add a linked Git worktree (`git worktree add`).
	AddWorktree {
		/// Optional initial branch or commit target.
		target: Option<String>,
	},
	/// Set or unset a local branch's upstream tracking branch.
	SetUpstream {
		/// Local branch short name.
		branch:  String,
		/// Current upstream (`origin/main`), if any.
		current: Option<String>,
	},
	/// Edit an existing remote's fetch and optional push URLs.
	EditRemote {
		/// Remote name.
		name:     String,
		/// Current fetch URL.
		url:      String,
		/// Current distinct push URL, if any.
		push_url: Option<String>,
	},
	/// Convert or re-annotate a local tag with a message.
	AnnotateTag {
		/// Tag name.
		name:    String,
		/// Existing annotation subject/message, if any.
		message: String,
	},
	/// Edit the message of a stash.
	EditStashMessage {
		/// Its index when the form opened.
		index:   usize,
		/// Its commit.
		target:  Oid,
		/// Current stash message.
		message: String,
	},
	/// Create a local branch from a stash (`git stash branch`).
	CreateBranchFromStash {
		/// Its index when the form opened.
		index:  usize,
		/// Its commit.
		target: Oid,
	},
	/// Apply a patch file to the working tree (`git apply`).
	ApplyPatch,
}

/// Action deferred behind the Unsaved File Changes confirmation alert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfterUnsaved {
	/// Close the open diff/file surface.
	CloseFile,
	/// Open another file in the diff surface.
	OpenFile {
		/// Requested diff/file.
		request: DiffRequest,
		/// Surface mode.
		mode:    OpenMode,
	},
	/// Switch surface mode (`Diff` / `File` / `History`).
	SetMode(OpenMode),
	/// Step to the previous or next file.
	StepFile {
		/// Direction (`-1` or `+1`).
		delta: isize,
		/// Whether to land on the last hunk when stepping backward.
		last:  bool,
	},
	/// Toggle between staged and unstaged scope.
	ToggleScope,
	/// Run a git operation (e.g. branch checkout, reset, discard, stash, merge).
	RunOp(Op),
	/// Run a pull with an optional pull mode override.
	Pull(Option<PullMode>),
	/// Run a pull with `mode` and then retry `op` on git block `block` once
	/// the pull succeeds.
	PullAndRetryPush {
		/// Git block id hosting the toolbar prompt.
		block: u64,
		/// Pull mode to execute first.
		mode:  PullMode,
		/// Push op to retry after the pull succeeds.
		op:    Op,
	},
	/// Close a pane, tab, session, or window via `view::guard::close`.
	CloseTarget(crate::view::guard::Target),
	/// Step back or forward in git block navigation history.
	Travel {
		/// Git block id.
		block: u64,
		/// Direction.
		way:   Travel,
	},
	/// Close the open file and jump to a commit in the graph.
	Jump {
		/// Target commit OID or prefix.
		target: String,
	},
	/// Close the open file and select the working tree.
	ShowWip,
	/// Take a git block to another repository (a submodule, a linked worktree)
	/// and optionally inspect a commit.
	OpenSubmodule {
		/// Git block id.
		block:  u64,
		/// The repository's place.
		place:  Place,
		/// Optional commit OID to inspect once the repository is open.
		commit: Option<Oid>,
	},
	/// Take a git block back to the repository it showed before.
	GitBack {
		/// Git block id.
		block: u64,
	},
	/// Open a conflicted file in the resolver.
	OpenConflict {
		/// Repository-relative path.
		path: String,
	},
	/// Jump to the pinned branch in the graph.
	JumpPinned,
	/// Go on with quitting.
	Quit,
	/// Open Interactive Rebase of `HEAD` onto `base`.
	InteractiveRebase {
		/// Base ref or OID (`None` for root).
		base:  Option<String>,
		/// Display label for `base`.
		label: String,
	},
	/// Open Interactive Cherry-Pick of these commits.
	InteractiveCherryPick(Vec<Oid>),
	/// Check out `source` and open Interactive Rebase onto `target`.
	InteractiveRebaseBranch {
		/// Local branch name to check out and rebase.
		source:       String,
		/// Base ref or OID to rebase onto.
		target:       String,
		/// Display label for `target`.
		target_label: String,
	},
}

/// If `origin`'s repository has a dirty inline-edited file, opens the
/// **Unsaved File Changes** alert (`Save` / `Don't Save` / `Cancel`) and
/// returns `true` so the caller pauses `after`. Returns `false` when clean.
pub fn guard_unsaved(app: &mut Tern, origin: &Origin, after: AfterUnsaved) -> bool {
	let Some((block, path)) = super::editor::dirty_block_for(app, &origin.root) else {
		return false;
	};
	open(app, origin, Form::UnsavedChanges { block, path, after });
	true
}

/// Asks about the conflicts of window `app` with picks or edits not saved
/// yet, once per close or quit: `after` goes on when they are given up.
pub fn guard_conflicts(app: &mut Tern, after: AfterUnsaved) -> bool {
	if std::mem::take(&mut app.git.dialog.conflicts_dropped) {
		return false;
	}
	let Some((root, paths)) = unsaved_conflicts(app) else {
		return false;
	};
	open(app, &Origin::repo(root), Form::UnsavedConflicts { paths, after });
	true
}

/// A repository of window `app` with unsaved conflict picks or edits, and the
/// files they are in.
fn unsaved_conflicts(app: &Tern) -> Option<(Place, Vec<String>)> {
	let repos = &app.session.repos;
	let mut first = None;
	let mut paths = Vec::new();
	for root in repos.roots() {
		let Some(repo) = repos.get(root) else {
			continue;
		};
		let before = paths.len();
		paths.extend(repo.unsaved_conflicts().map(str::to_owned));
		if first.is_none() && paths.len() > before {
			first = Some(root.clone());
		}
	}
	first.map(|root| (root, paths))
}

/// The git block of window `app` with unsaved inline edits (shown, or put
/// aside when their file left the surface), and their file.
fn dirty_block(app: &Tern) -> Option<(Origin, u64, String)> {
	use crate::view::guard::{self, Target};

	guard::blocks(app, Target::Window)
		.into_iter()
		.find_map(|id| {
			let (root, path) = super::editor::unsaved(app, id)?;
			Some((Origin { root, block: Some(id) }, id, path))
		})
}

/// A quit begins: conflicts an earlier one gave up are asked about again.
pub fn start_quit(app: &mut Tern) {
	app.git.dialog.conflicts_dropped = false;
}

/// Asks about what quitting would lose in window `app`: unsaved inline edits,
/// then unsaved conflicts. True while it asks or saves; the answer goes on
/// with the quit.
pub fn guard_quit(app: &mut Tern) -> bool {
	if quit_waits(app) {
		return true;
	}
	if let Some((origin, block, path)) = dirty_block(app) {
		open(app, &origin, Form::UnsavedChanges { block, path, after: AfterUnsaved::Quit });
		return true;
	}
	let dropped = app.git.dialog.conflicts_dropped;
	let asks = guard_conflicts(app, AfterUnsaved::Quit);
	app.git.dialog.conflicts_dropped = dropped;
	asks
}

/// Whether a quit waits for an answer here, or for the save it asked for.
pub fn quit_waits(app: &Tern) -> bool {
	super::editor::saving_for_quit(app)
		|| matches!(
			app.git.dialog.form,
			Some(
				Form::UnsavedChanges { .. }
					| Form::UnsavedConflicts { .. }
					| Form::ExternalModified { .. }
			)
		)
}

/// Whether [`guard_quit`] would ask.
pub fn quit_loses(app: &Tern) -> bool {
	dirty_block(app).is_some()
		|| (!app.git.dialog.conflicts_dropped && unsaved_conflicts(app).is_some())
}

/// Opens the form that edits `HEAD`'s message on `origin`'s repository. Its
/// fields wait for the commit's detail when that is not loaded: the
/// description must not be lost.
pub fn edit_message(app: &mut Tern, origin: &Origin) {
	let Some((head, detail)) = app.session.repos.get(&origin.root).and_then(|r| {
		let head = r.snap.head.oid()?.to_owned();
		let detail = r.detail.clone().filter(|d| d.id == head);
		Some((head, detail))
	}) else {
		return;
	};
	if let Some(detail) = detail {
		open(app, origin, Form::EditMessage {
			summary: detail.subject.clone(),
			body:    detail.body.clone(),
		});
		return;
	}
	app.session
		.repos
		.with(&origin.root, |repo, _| repo.select_commit(&head, false, false));
	open(app, origin, Form::EditMessage { summary: String::new(), body: String::new() });
	app.git.dialog.loading = true;
	revalidate(app);
}

/// Fills the message form [`edit_message`] opened once the commit's detail is
/// there.
fn fill_message(app: &mut Tern) {
	if !app.git.dialog.loading {
		return;
	}
	let Some(detail) = repo(app)
		.and_then(|r| r.detail.clone())
		.filter(|d| app.git.dialog.head.as_deref() == Some(d.id.as_str()))
	else {
		return;
	};
	app.git.dialog.loading = false;
	for (f, text) in [(F::Summary, &detail.subject), (F::Body, &detail.body)] {
		if let Some(node) = field(app, f) {
			app.ui.set_input_value(node, text);
		}
	}
	revalidate(app);
}

/// Reason a local branch qualifies for the Branch Cleanup wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupReason {
	/// Upstream tracking branch was deleted (`[gone]`).
	Gone,
	/// Branch tip is reachable from `HEAD` (already merged).
	Merged,
}

/// One candidate row in the Branch Cleanup wizard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupBranch {
	/// Local branch name.
	pub name:   String,
	/// Why it is safe to clean up.
	pub reason: CleanupReason,
}

/// Branch names never offered for deletion in the Branch Cleanup wizard.
const PROTECTED_BRANCHES: &[&str] = &["main", "master", "develop"];

/// Collects local branches eligible for bulk cleanup.
///
/// Excludes the current branch, protected/default branches (`main`, `master`,
/// `develop`, and any remote `HEAD` target branch), and any branch checked out
/// in a linked worktree, keeping branches whose upstream is gone or whose tip
/// commit is an ancestor of `HEAD`.
#[must_use]
pub fn cleanup_candidates(snap: &Snapshot) -> Vec<CleanupBranch> {
	let head_oid = snap.head.oid();
	let mut ancestors: HashSet<&str> = HashSet::default();
	if let Some(oid) = head_oid {
		let by_id: stencil_hash::HashMap<&str, &[String]> = snap
			.commits
			.iter()
			.map(|c| (c.id.as_str(), c.parents.as_slice()))
			.collect();
		let mut stack = vec![oid];
		while let Some(cur) = stack.pop() {
			if ancestors.insert(cur)
				&& let Some(parents) = by_id.get(cur)
			{
				for p in *parents {
					if !ancestors.contains(p.as_str()) {
						stack.push(p.as_str());
					}
				}
			}
		}
	}
	let checked_out: HashSet<&str> = snap
		.worktrees
		.iter()
		.filter(|w| w.kind == WorktreeKind::Linked)
		.filter_map(|w| w.branch.as_deref())
		.collect();
	let mut protected: HashSet<&str> = PROTECTED_BRANCHES.iter().copied().collect();
	for name in &snap.default_branches {
		protected.insert(name.as_str());
	}
	for b in &snap.branches {
		if b.remote.is_some() && b.short() == "HEAD" && !b.target.is_empty() {
			for other in &snap.branches {
				if other.remote == b.remote && other.short() != "HEAD" && other.target == b.target {
					protected.insert(other.short());
				}
			}
		}
	}
	let mut out = Vec::new();
	for b in &snap.branches {
		if b.remote.is_some()
			|| b.current
			|| checked_out.contains(b.name.as_str())
			|| protected.contains(b.name.as_str())
		{
			continue;
		}
		if b.gone {
			out.push(CleanupBranch { name: b.name.clone(), reason: CleanupReason::Gone });
		} else if !b.target.is_empty() && ancestors.contains(b.target.as_str()) {
			out.push(CleanupBranch { name: b.name.clone(), reason: CleanupReason::Merged });
		}
	}
	out
}

/// Parses the optional shallow-clone depth field.
pub fn parse_clone_depth(raw: &str) -> Result<Option<u32>, std::borrow::Cow<'static, str>> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	match raw.parse::<u32>() {
		Ok(n) if n > 0 => Ok(Some(n)),
		_ => Err(tr!("git.dialog.depth_must_be_positive")),
	}
}

/// Where Add Remote's URL comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Provider {
	/// A fetch URL (and optional push URL).
	#[default]
	Url,
	/// `owner/repo` on github.com.
	GitHub,
	/// `owner/repo` on a Gitea host.
	Gitea,
}

impl Provider {
	/// Every provider in strip order.
	const ALL: [Self; 3] = [Self::Url, Self::GitHub, Self::Gitea];

	/// The strip label.
	const fn label(self) -> &'static str {
		match self {
			Self::Url => "URL",
			Self::GitHub => "GitHub",
			Self::Gitea => "Gitea",
		}
	}
}

/// A form field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum F {
	/// Branch, tag or remote name.
	Name,
	/// Tag or stash message.
	Message,
	/// Commit subject.
	Summary,
	/// Commit body.
	Body,
	/// Fetch or clone URL.
	Url,
	/// Push URL.
	PushUrl,
	/// Gitea host.
	Host,
	/// `owner/repo`.
	Slug,
	/// A path (create, patch file, submodule, worktree).
	Path,
	/// Clone destination.
	Dest,
	/// Auth username (optional when using a token).
	Username,
	/// Masked password, token, or SSH/GPG passphrase.
	Secret,
	/// Optional shallow clone depth (`--depth`).
	Depth,
	/// Worktree target branch or commit.
	Target,
}

/// The open dialog.
#[derive(Default)]
pub struct Dialog {
	/// The open form.
	form:               Option<Form>,
	/// The repository the open form acts on.
	origin:             Option<Origin>,
	/// Text fields by role.
	fields:             Vec<(F, NodeId)>,
	/// The mounted kit dialog.
	handle:             Option<DialogHandle>,
	/// Add Remote's (and the phone Clone's) provider.
	provider:           Provider,
	/// Values without a mounted editor: inactive providers and, on the
	/// phone, the destination chosen in the folder sheet.
	draft:              Vec<(F, String)>,
	/// Selected branch names in [`Form::BranchCleanup`].
	cleanup_selected:   HashSet<String>,
	/// Cached [`cleanup_candidates`] for [`Form::BranchCleanup`], keyed by
	/// `(Rc::as_ptr(&r.snap) as usize, r.history())`.
	cleanup_cache:      Option<(usize, u64, Rc<Vec<CleanupBranch>>)>,
	/// The user edited the clone destination (stop deriving it).
	dest_touched:       bool,
	/// A submit was attempted (missing values now show).
	tried:              bool,
	/// The field last typed in: a validation message shows under it.
	edited:             Option<F>,
	/// Path pickers in the form.
	pub(super) pickers: Vec<Picker>,
	/// What held focus when the dialog opened (it returns there on close).
	prior:              Option<NodeId>,
	/// `HEAD` when the form opened: the commit whose message
	/// [`Form::EditMessage`] rewrites, whatever is committed meanwhile.
	head:               Option<Oid>,
	/// [`Form::EditMessage`] waits for the commit's message.
	loading:            bool,
	/// The user gave up the unsaved conflicts for the close or quit under way.
	conflicts_dropped:  bool,
	/// The phone's “Check out after creating” switch is off (remembered
	/// while Tern runs; on by default).
	no_checkout:        bool,
}

/// Returns [`cleanup_candidates`] for the open dialog's repository, reusing
/// the cached list when the repository snapshot has not changed.
fn cached_cleanup_candidates(app: &mut Tern) -> Rc<Vec<CleanupBranch>> {
	let Some((snap_ptr, history)) = repo(app).map(|r| (Rc::as_ptr(&r.snap) as usize, r.history()))
	else {
		app.git.dialog.cleanup_cache = None;
		return Rc::new(Vec::new());
	};
	if let Some((cached_snap, cached_history, cached)) = &app.git.dialog.cleanup_cache
		&& *cached_snap == snap_ptr
		&& *cached_history == history
	{
		return Rc::clone(cached);
	}
	let computed = Rc::new(repo(app).map_or_default(|r| cleanup_candidates(&r.snap)));
	app.git.dialog.cleanup_cache = Some((snap_ptr, history, Rc::clone(&computed)));
	computed
}

/// Opens `form` on `origin`'s repository (replacing any open dialog and
/// closing the open menu).
pub fn open(app: &mut Tern, origin: &Origin, form: Form) {
	crate::view::menus::close(app);
	close(app);
	let (cleanup_selected, cleanup_cache) = if matches!(form, Form::BranchCleanup) {
		app.session.repos.get(&origin.root).map_or_default(|r| {
			let candidates = Rc::new(cleanup_candidates(&r.snap));
			let selected = candidates.iter().map(|c| c.name.clone()).collect();
			let cache = Some((Rc::as_ptr(&r.snap) as usize, r.history(), candidates));
			(selected, cache)
		})
	} else {
		(HashSet::default(), None)
	};
	let prior = app.ui.focused();
	let head = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.snap.head.oid().map(str::to_owned));
	let d = &mut app.git.dialog;
	d.head = head;
	d.loading = false;
	d.prior = prior;
	d.form = Some(form);
	d.origin = Some(origin.clone());
	d.provider = Provider::Url;
	d.draft.clear();
	d.cleanup_selected = cleanup_selected;
	d.cleanup_cache = cleanup_cache;
	d.dest_touched = false;
	d.tried = false;
	d.edited = None;
	build(app);
	app.render();
}

/// Whether a dialog shows.
pub const fn is_open(app: &Tern) -> bool {
	app.git.dialog.form.is_some()
}

/// Closes the dialog without acting; focus returns where it was when the
/// dialog opened.
pub fn close(app: &mut Tern) {
	let secrets: Vec<NodeId> = app
		.git
		.dialog
		.fields
		.iter()
		.filter_map(|&(role, node)| (role == F::Secret).then_some(node))
		.collect();
	for node in secrets {
		if app.ui.contains(node) {
			app.ui.set_input_value(node, "");
		}
	}
	let d = &mut app.git.dialog;
	d.form = None;
	d.origin = None;
	d.pickers.clear();
	d.fields.clear();
	d.draft.clear();
	d.cleanup_selected.clear();
	d.cleanup_cache = None;
	d.edited = None;
	let prior = d.prior.take();
	if let Some(handle) = d.handle.take() {
		handle.close(&mut app.ui);
		crate::view::stage::return_focus(app, prior);
	}
}

/// Opens a partly filled sample of form `name` on `origin`'s repository
/// (screenshots).
///
/// Names: `branch` (with a malformed name), `rename`, `tag`, `message`,
/// `remote` (GitHub), `remote-url`, `init`, `clone` (URL typed), `patch`,
/// `stash`, `confirm`, `discard`, `ai-stage`. Returns false for an unknown
/// name.
pub fn demo(app: &mut Tern, origin: &Origin, name: &str) -> bool {
	let head = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.snap.commits.first())
		.map(|c| (c.id.clone(), c.subject.clone()));
	let (id, subject) = head.unwrap_or_default();
	let branch = app
		.session
		.repos
		.get(&origin.root)
		.map_or_default(head_name);
	let form = match name {
		"branch" => Form::CreateBranch { at: Some(id) },
		"rename" => Form::RenameBranch { name: branch },
		"tag" => Form::CreateTag { at: id },
		"message" => Form::EditMessage {
			summary: subject,
			body:    tr!("git.dialog.explain_the_why_here").into_owned(),
		},
		"remote" | "remote-url" => Form::AddRemote,
		"init" => Form::InitRepo,
		"clone" => Form::Clone,
		"patch" => Form::SavePatch { id },
		"stash" => Form::Stash,
		"confirm" => Form::Confirm {
			title:  tr!("git.dialog.delete_branch_2", branch = stencil_i18n::Arg::display(&branch)),
			body:   tr!("git.dialog.the_branch_is_removed_locally_its").into_owned(),
			action: tr!("git.dialog.delete_branch").into_owned(),
			danger: true,
			op:     Op::DeleteBranches(vec![branch]),
		},
		"discard" => Form::DiscardRows,
		"ai-stage" => Form::AiStage,
		_ => return false,
	};
	open(app, origin, form);
	let type_into = |app: &mut Tern, f: F, text: &str| {
		if let Some(node) = field(app, f) {
			app.ui.set_input_value(node, text);
			changed(app, f);
		}
	};
	match name {
		"branch" => {
			type_into(app, F::Name, "feature/new login");
			app.git.dialog.tried = true;
			revalidate(app);
		},
		"remote" => {
			switch_provider(app, Provider::GitHub);
			type_into(app, F::Name, "upstream");
			type_into(app, F::Slug, "rust-lang/rust");
		},
		"remote-url" => type_into(app, F::Url, "git@github.com:owner/repo.git"),
		"clone" => type_into(app, F::Url, "https://github.com/rust-lang/rustlings.git"),
		"ai-stage" => type_into(app, F::Message, "the login redirect fix and its tests"),
		_ => {},
	}
	app.render();
	true
}

/// Removes a dialog whose form was dropped, mounts one that was set.
pub fn sync(app: &mut Tern) {
	match (&app.git.dialog.form, app.git.dialog.handle) {
		(None, Some(_)) => close(app),
		(Some(_), None) => build(app),
		_ => {},
	}
	fill_message(app);
}

// ------------------------------------------------------------------ build

/// What a form's card says and asks.
struct Spec {
	/// Header icon.
	icon:   Icon,
	/// Title.
	title:  String,
	/// What it acts on.
	sub:    String,
	/// Primary button label.
	action: String,
	/// Red primary button.
	danger: bool,
	/// Render as a centered alert ([`KitDialog::alert`]).
	alert:  bool,
	/// Card width class (`wide` for path pickers).
	wide:   bool,
	/// Explanation paragraph (confirmations).
	body:   Option<String>,
	/// A note under the fields.
	note:   Option<(Icon, String)>,
}

/// The repository the open form acts on, once open.
fn repo(app: &Tern) -> Option<&RepoSession> {
	let origin = app.git.dialog.origin.as_ref()?;
	app.session.repos.get(&origin.root)
}

/// `short · subject` of commit `id`.
fn commit_line(app: &Tern, id: &str) -> String {
	let subject = subject_of(app, id);
	if subject.is_empty() {
		short(id).to_owned()
	} else {
		format!("{} · {subject}", short(id))
	}
}

/// The subject of commit `id`, if loaded.
fn subject_of(app: &Tern, id: &str) -> String {
	repo(app)
		.and_then(|r| r.snap.commits.iter().find(|c| c.id == id))
		.map_or_default(|c| c.subject.clone())
}

/// `repo`'s HEAD branch name (or short id).
fn head_name(repo: &RepoSession) -> String {
	match &repo.snap.head {
		Head::Branch { name, .. } => name.clone(),
		Head::Detached { oid } => short(oid).to_owned(),
	}
}

/// HEAD's branch name (or short id).
fn head_label(app: &Tern) -> String {
	repo(app).map_or_default(head_name)
}

/// The folder new paths start in: the parent of the repository root the
/// form acts on, else the folder it names when that is no repository root
/// (Clone and Create repository from a pane's directory), else the home
/// directory (tilde form, trailing `/`). New repositories are made on the
/// form's host: there an open repository's parent, else the folder named.
fn start_dir(app: &Tern) -> String {
	let home = host_home(app);
	let here = on_this_machine(host(app));
	app.git
		.dialog
		.origin
		.as_ref()
		.and_then(|o| {
			let root = &o.root.root;
			if here {
				if pathpick::is_repo(root) {
					root.parent()
				} else {
					root.is_dir().then_some(root.as_path())
				}
			} else if app.session.repos.get(&o.root).is_some() {
				root.parent()
			} else {
				Some(root.as_path()).filter(|dir| dir.is_absolute())
			}
		})
		.map(|dir| pathpick::tilde(dir, Some(&home)))
		.map_or_else(
			|| String::from("~/"),
			|dir| {
				if dir.ends_with('/') {
					dir
				} else {
					format!("{dir}/")
				}
			},
		)
}

/// The card's copy for `form`. The phone's form sheet names its header
/// button with the bare verb beside the title (git-repo-10: “New branch”,
/// Create), where the desktop's footer button names the object too.
fn spec(app: &Tern, form: &Form) -> Spec {
	let phone = crate::view::phone::on(app);
	const fn verb<'a>(phone: bool, desktop: &'a str, mobile: &'a str) -> &'a str {
		if phone { mobile } else { desktop }
	}
	let base = |icon, title: &str, sub: String, action: &str| Spec {
		icon,
		title: title.to_owned(),
		sub,
		action: action.to_owned(),
		danger: false,
		alert: false,
		wide: false,
		body: None,
		note: None,
	};
	match form {
		Form::CreateBranch { at } => {
			let sub = at.as_deref().map_or_else(
				|| tr!("git.dialog.from_head_value", value = head_label(app)),
				|id| tr!("git.dialog.at_value", value = commit_line(app, id)),
			);
			Spec {
				note: Some((Icon::Check, tr!("git.dialog.checked_out_right_after_it_is").into_owned())),
				..base(
					Icon::Branch,
					&tr!("git.dialog.new_branch"),
					sub,
					verb(phone, &tr!("git.dialog.create_branch"), &tr!("git.dialog.create")),
				)
			}
		},
		Form::RenameBranch { name } => {
			base(Icon::Pen, &tr!("git.dialog.rename_branch"), name.clone(), &tr!("git.dialog.rename"))
		},
		Form::CreateTag { at } => {
			let signed = app.session.settings.git.sign_tags_by_default;
			Spec {
				note: signed.then(|| {
					(Icon::Lock, tr!("git.dialog.signed_with_your_gpg_key_preferences").into_owned())
				}),
				..base(
					Icon::Tag,
					&tr!("git.dialog.new_tag"),
					tr!("git.dialog.at_value", value = commit_line(app, at)),
					verb(phone, &tr!("git.dialog.create_tag"), &tr!("git.dialog.create")),
				)
			}
		},
		Form::EditMessage { .. } => {
			let head = app
				.git
				.dialog
				.head
				.as_deref()
				.map(|id| short(id).to_owned());
			Spec {
				note: Some((
					Icon::Info,
					tr!("git.dialog.rewrites_head_pushed_history_needs_a").into_owned(),
				)),
				..base(
					Icon::Message,
					&tr!("git.dialog.edit_commit_message"),
					tr!(
						"git.dialog.head_value",
						value = stencil_i18n::Arg::display(&head.unwrap_or_default())
					),
					verb(phone, &tr!("git.dialog.save_message"), &tr!("git.dialog.save")),
				)
			}
		},
		Form::Squash { oldest, newest, count, .. } => Spec {
			note: Some((Icon::Info, tr!("git.dialog.squash_note").into_owned())),
			..base(
				Icon::Layers,
				&tr!("git.dialog.squash_commits", count = *count),
				format!("{}..{}", short(oldest), short(newest)),
				&tr!("git.dialog.squash"),
			)
		},
		Form::AddRemote => {
			let name = repo(app).map_or_default(|r| r.snap.name.clone());
			base(
				Icon::Globe,
				&tr!("git.dialog.add_remote"),
				name,
				verb(phone, &tr!("git.dialog.add_remote"), &tr!("git.dialog.add")),
			)
		},
		Form::InitRepo => {
			let branch = app.session.settings.git.default_branch_name.clone();
			Spec {
				wide: true,
				note: Some((Icon::Info, tr!("git.dialog.missing_folders_are_created").into_owned())),
				..base(
					Icon::Plus,
					&tr!("git.dialog.create_repository"),
					tr!("git.dialog.git_init_first_branch", branch = &branch),
					&tr!("git.dialog.create"),
				)
			}
		},
		Form::Clone => Spec {
			wide: true,
			..base(
				Icon::Download,
				&tr!("git.dialog.clone_repository"),
				tr!("git.dialog.https_or_ssh").into_owned(),
				&tr!("git.dialog.clone"),
			)
		},
		Form::SavePatch { id } => Spec {
			wide: true,
			..base(
				Icon::File,
				&tr!("git.dialog.save_patch"),
				commit_line(app, id),
				&tr!("git.dialog.save"),
			)
		},
		Form::SaveChanges { path, .. } => {
			let is_dir = app
				.git
				.dialog
				.origin
				.as_ref()
				.is_some_and(|o| on_this_machine(o.root.host) && o.root.root.join(path).is_dir());
			Spec {
				wide: true,
				..base(
					Icon::File,
					&tr!("git.dialog.save_patch"),
					if is_dir {
						format!("{path}/")
					} else {
						path.clone()
					},
					&tr!("git.dialog.save"),
				)
			}
		},
		Form::Stash => {
			let n = repo(app).map_or_default(|r| r.snap.working.files.len());
			Spec {
				note: Some((Icon::Info, tr!("git.dialog.untracked_files_are_included").into_owned())),
				..base(
					Icon::Stash,
					&tr!("git.dialog.stash_changes"),
					tr!("git.dialog.count_plural_one_changed_file_other", count = n),
					&tr!("git.dialog.stash"),
				)
			}
		},
		Form::Confirm { title, body, action, danger, op } => Spec {
			danger: *danger,
			body: Some(body.clone()),
			note: no_undo(app, op).then(no_undo_note),
			..base(if *danger { Icon::Warn } else { Icon::Info }, title, String::new(), action)
		},
		Form::TakeSide { paths, side } => Spec {
			danger: true,
			body: Some(tr!("git.dialog.take_side_body").into_owned()),
			..base(
				Icon::Warn,
				&tr!("git.dialog.take_side_title", value = super::menus::names_line(paths)),
				String::new(),
				&match side {
					ConflictSide::Ours => tr!("git.merge.take_current"),
					ConflictSide::Theirs => tr!("git.merge.take_incoming"),
					ConflictSide::Base => tr!("git.merge.keep_base_version"),
					ConflictSide::Delete => tr!("git.merge.delete_file"),
				},
			)
		},
		Form::AiStage => {
			let n = repo(app).map_or_default(|r| r.snap.working.unstaged().count());
			Spec {
				note: Some((Icon::Info, tr!("git.dialog.ai_stage_hint").into_owned())),
				..base(
					Icon::Wand,
					&tr!("git.dialog.stage_with_ai"),
					tr!("git.dialog.count_plural_one_unstaged_file_other", count = n),
					verb(phone, &tr!("git.dialog.stage_matches"), &tr!("git.dialog.stage")),
				)
			}
		},
		Form::DiscardRows => {
			let (n, path) = repo(app)
				.and_then(|r| r.open.as_ref())
				.map_or_default(|o| (o.line_selection().len(), o.request.path.clone()));
			Spec {
				danger: true,
				body: Some(tr!("git.dialog.the_picked_lines_are_reverted_in").into_owned()),
				note: Some(no_undo_note()),
				..base(
					Icon::Trash,
					&tr!("git.dialog.discard_count", count = n),
					path,
					&tr!("git.dialog.discard"),
				)
			}
		},
		Form::UnsavedChanges { path, .. } => Spec {
			body: Some(tr!("git.dialog.unsaved_changes_body").into_owned()),
			..base(
				Icon::Warn,
				&tr!("git.dialog.unsaved_changes_title"),
				path.clone(),
				&tr!("git.dialog.save"),
			)
		},
		Form::UnsavedConflicts { paths, .. } => Spec {
			alert: true,
			danger: true,
			body: Some(tr!("git.dialog.unsaved_conflicts_body", value = paths.join(", "))),
			..base(
				Icon::Warn,
				&tr!("git.dialog.unsaved_conflicts_title"),
				String::new(),
				&tr!("git.dialog.discard"),
			)
		},
		Form::ExternalModified { path, .. } => Spec {
			body: Some(tr!("git.dialog.external_modified_body").into_owned()),
			..base(
				Icon::Warn,
				&tr!("git.dialog.external_modified_title"),
				path.clone(),
				&tr!("git.dialog.reload_from_disk"),
			)
		},
		Form::TrustRepo { path, .. } => Spec {
			alert: true,
			body: Some(tr!(
				"git.dialog.trust_repository_body",
				path = stencil_i18n::Arg::display(&path.display())
			)),
			..base(
				Icon::ShieldAlert,
				&tr!("git.dialog.trust_repository_title"),
				String::new(),
				&tr!("git.dialog.trust_repository"),
			)
		},
		Form::AuthPrompt { kind, .. } => {
			let repo_name = repo(app).map_or_default(|r| r.snap.name.clone());
			let note = Some((Icon::Lock, tr!("git.dialog.auth_ephemeral_note").into_owned()));
			match kind {
				AuthPromptKind::Credentials { host, .. } => Spec {
					note,
					..base(
						Icon::KeyRound,
						&tr!("git.dialog.auth_required"),
						host.clone().unwrap_or(repo_name),
						&tr!("git.dialog.authenticate"),
					)
				},
				AuthPromptKind::SshPassphrase { key } => Spec {
					note,
					..base(
						Icon::Key,
						&tr!("git.dialog.ssh_passphrase_title"),
						key.clone().unwrap_or(repo_name),
						&tr!("git.dialog.continue"),
					)
				},
				AuthPromptKind::GpgPassphrase => Spec {
					note,
					..base(
						Icon::Lock,
						&tr!("git.dialog.gpg_passphrase_title"),
						repo_name,
						&tr!("git.dialog.continue"),
					)
				},
			}
		},
		Form::BranchCleanup => {
			let count = app.git.dialog.cleanup_selected.len();
			let action = if count > 0 {
				tr!("git.dialog.delete_selected_count", count = count)
			} else {
				tr!("git.dialog.delete_branches").into_owned()
			};
			Spec {
				danger: true,
				note: Some((Icon::Info, tr!("git.dialog.branch_cleanup_note").into_owned())),
				..base(
					Icon::Trash,
					&tr!("git.dialog.branch_cleanup"),
					tr!("git.dialog.branch_cleanup_sub").into_owned(),
					&action,
				)
			}
		},
		Form::AddSubmodule => {
			let name = repo(app).map_or_default(|r| r.snap.name.clone());
			base(
				Icon::Layers,
				&tr!("git.dialog.add_submodule"),
				name,
				&tr!("git.dialog.add_submodule_action"),
			)
		},
		Form::EditSubmoduleUrl { path, .. } => base(
			Icon::Link,
			&tr!("git.dialog.edit_submodule_url"),
			path.clone(),
			&tr!("git.dialog.save"),
		),
		Form::CommitSubmodule { path } => Spec {
			note: Some((Icon::Info, tr!("git.dialog.commit_submodule_note").into_owned())),
			..base(
				Icon::Commit,
				&tr!("git.dialog.commit_submodule"),
				path.clone(),
				&tr!("git.dialog.commit"),
			)
		},
		Form::AddWorktree { target } => {
			let sub = target.clone().unwrap_or_else(|| head_label(app));
			Spec {
				wide: true,
				..base(
					Icon::Folder,
					&tr!("git.dialog.add_worktree"),
					sub,
					&tr!("git.dialog.add_worktree_action"),
				)
			}
		},
		Form::SetUpstream { branch, .. } => Spec {
			note: Some((Icon::Info, tr!("git.dialog.set_upstream_note").into_owned())),
			..base(
				Icon::Branch,
				&tr!("git.dialog.set_upstream"),
				branch.clone(),
				verb(phone, &tr!("git.dialog.set_upstream"), &tr!("git.dialog.save")),
			)
		},
		Form::EditRemote { name, .. } => {
			base(Icon::Globe, &tr!("git.dialog.edit_remote"), name.clone(), &tr!("git.dialog.save"))
		},
		Form::AnnotateTag { name, .. } => Spec {
			note: Some((Icon::Info, tr!("git.dialog.annotate_tag_note").into_owned())),
			..base(Icon::Tag, &tr!("git.dialog.annotate_tag"), name.clone(), &tr!("git.dialog.save"))
		},
		Form::EditStashMessage { index, .. } => base(
			Icon::Stash,
			&tr!("git.dialog.edit_stash_message"),
			format!("stash@{{{index}}}"),
			&tr!("git.dialog.save"),
		),
		Form::CreateBranchFromStash { index, .. } => Spec {
			note: Some((Icon::Info, tr!("git.dialog.create_branch_from_stash_note").into_owned())),
			..base(
				Icon::Branch,
				&tr!("git.dialog.create_branch_from_stash"),
				format!("stash@{{{index}}}"),
				verb(phone, &tr!("git.dialog.create_branch"), &tr!("git.dialog.create")),
			)
		},
		Form::ApplyPatch => Spec {
			wide: true,
			note: Some((Icon::Info, tr!("git.dialog.apply_patch_note").into_owned())),
			..base(
				Icon::File,
				&tr!("git.dialog.apply_patch"),
				head_label(app),
				&tr!("git.dialog.apply"),
			)
		},
	}
}

/// Whether discarding files in `origin`'s repository keeps no backup for Undo:
/// it does with auto-stash on, once there is a commit and outside a merge or
/// another operation.
pub(super) fn discard_is_final(app: &Tern, origin: &Origin) -> bool {
	!app.session.settings.git.auto_stash
		|| app
			.session
			.repos
			.get(&origin.root)
			.is_none_or(|r| r.snap.operation.is_some() || r.snap.is_unborn())
}

/// Whether confirming `op` loses uncommitted work without an Undo. Discarded
/// lines and deleted files never have a backup.
fn no_undo(app: &Tern, op: &Op) -> bool {
	match op {
		Op::Discard(_) | Op::UnstageAndDiscard(_) => app
			.git
			.dialog
			.origin
			.as_ref()
			.is_none_or(|origin| discard_is_final(app, origin)),
		Op::DiscardLines { .. } | Op::DeleteFile(_) | Op::DeleteFiles(_) => true,
		_ => false,
	}
}

/// The note under a confirmation nothing undoes.
fn no_undo_note() -> (Icon, String) {
	(Icon::Info, tr!("git.dialog.no_undo").into_owned())
}

/// Hand the value back to its editor as the provider becomes active.
fn take_draft(app: &mut Tern, f: F) -> String {
	let draft = &mut app.git.dialog.draft;
	let Some(at) = draft.iter().position(|(g, _)| *g == f) else {
		return String::new();
	};
	draft.swap_remove(at).1
}

/// Typed actions emitted by controls inside the open dialog card.
#[derive(Clone)]
enum DialogAction {
	SwitchProvider(Provider),
	ApplyPrefix(Option<String>),
	ToggleNoCheckout(NodeId),
	ToggleCleanup(String),
	SelectAllCleanup(bool),
	FieldChanged(F),
	OpenFolders,
}

/// Handles a [`DialogAction`] emitted from inside the open dialog card.
fn handle_action(app: &mut Tern, act: &DialogAction) {
	match act {
		DialogAction::SwitchProvider(p) => switch_provider(app, *p),
		DialogAction::ApplyPrefix(prefix) => {
			let Some(node) = field(app, F::Name) else {
				return;
			};
			let text = app.ui.input_value(node).to_owned();
			let leaf = text
				.rsplit_once('/')
				.map_or(text.as_str(), |(_, l)| l)
				.to_owned();
			let next = match prefix {
				Some(p) => format!("{p}{leaf}"),
				None => String::new(),
			};
			app.ui.set_input_value(node, &next);
			stencil_kit::focus::focus(&mut app.ui, node);
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Selection);
			revalidate(app);
		},
		DialogAction::ToggleNoCheckout(node) => {
			let off = !app.git.dialog.no_checkout;
			app.git.dialog.no_checkout = off;
			ui!(patch &mut app.ui, *node =>
				<button aria-checked={if off { "false" } else { "true" }}/>
			);
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Selection);
		},
		DialogAction::ToggleCleanup(name) => {
			let sel = &mut app.git.dialog.cleanup_selected;
			if !sel.remove(name.as_str()) {
				sel.insert(name.clone());
			}
			if let Some(handle) = app.git.dialog.handle {
				cleanup_fields(app, handle.body);
				let count = app.git.dialog.cleanup_selected.len();
				if let Some(primary) = handle.primary {
					let label = if count > 0 {
						tr!("git.dialog.delete_selected_count", count = count)
					} else {
						tr!("git.dialog.delete_branches").into_owned()
					};
					app.ui.set_text(primary, &label);
				}
			}
			revalidate(app);
		},
		DialogAction::SelectAllCleanup(select_all) => {
			let next = if *select_all {
				cached_cleanup_candidates(app)
					.iter()
					.map(|c| c.name.clone())
					.collect()
			} else {
				HashSet::default()
			};
			app.git.dialog.cleanup_selected = next;
			if let Some(handle) = app.git.dialog.handle {
				cleanup_fields(app, handle.body);
				let count = app.git.dialog.cleanup_selected.len();
				if let Some(primary) = handle.primary {
					let label = if count > 0 {
						tr!("git.dialog.delete_selected_count", count = count)
					} else {
						tr!("git.dialog.delete_branches").into_owned()
					};
					app.ui.set_text(primary, &label);
				}
			}
			revalidate(app);
		},
		DialogAction::FieldChanged(f) => changed(app, *f),
		DialogAction::OpenFolders => {
			let Some(handle) = app.git.dialog.handle else {
				return;
			};
			let (dir, _) = pathpick::split(&value(app, F::Dest));
			let pick = move |app: &mut Tern, dir: String| {
				if app.git.dialog.handle != Some(handle) {
					return;
				}
				let (_, leaf) = pathpick::split(&value(app, F::Dest));
				set_destination(app, format!("{dir}{leaf}"));
				if !app.git.dialog.dest_touched {
					derive_dest(app);
				}
				revalidate(app);
			};
			super::folders::open(app, host_source(app), &dir, pick);
		},
	}
}

/// Mounts the card for the open form and focuses its first field.
fn build(app: &mut Tern) {
	let Some(form) = app.git.dialog.form.clone() else {
		return;
	};
	if let Some(handle) = app.git.dialog.handle.take() {
		handle.close(&mut app.ui);
	}
	app.git.dialog.fields.clear();
	app.git.dialog.pickers.clear();
	let s = spec(app, &form);
	let ui = &mut app.ui;
	let body = ui.body();
	let mut dialog = KitDialog::new(s.title.clone())
		.icon(s.icon)
		.danger(s.danger)
		.dismiss_on_backdrop()
		.primary(s.action.clone(), |doc| crate::view::defer(doc, submit))
		.on_close(|doc| {
			crate::view::defer(doc, |app| {
				close(app);
				app.render();
			});
		});
	match &form {
		Form::UnsavedChanges { .. } => {
			dialog = dialog.subtitle(s.sub.clone()).alert().button(
				tr!("git.dialog.dont_save"),
				DialogSide::Trail,
				|doc| crate::view::defer(doc, dont_save),
			);
		},
		Form::ExternalModified { .. } => {
			dialog = dialog.subtitle(s.sub.clone()).alert().button(
				tr!("git.dialog.overwrite"),
				DialogSide::Trail,
				|doc| crate::view::defer(doc, overwrite_disk),
			);
		},
		_ if s.alert => {
			dialog = dialog.alert();
		},
		_ => {
			dialog = dialog.subtitle(s.sub.clone()).size(if s.wide {
				DialogSize::Md
			} else {
				DialogSize::Sm
			});
		},
	}
	let handle = dialog.open(ui, body);
	ui.set_attr(handle.layer, "id", "dlg");
	ui.attach_component_sheets(handle.layer, stencil_kit::DIALOG_HOST, &[
		super::DIALOG,
		super::REPO_PHONE,
	]);
	if !s.alert {
		ui.add_class(handle.card, "dlg-card");
		ui.toggle_class(handle.card, "wide", s.wide);
		ui.toggle_class(handle.card, "dlg-wrap-sub", matches!(form, Form::BranchCleanup));
		ui.add_class(handle.body, "dlg-body");
		ui.add_class(handle.foot, "dlg-foot");
		ui.on(handle.card, EventKind::KeyDown, keydown);
	}
	ui.on_action::<DialogAction>(handle.card, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_action(app, &act));
		true
	});
	if !s.alert
		&& crate::view::phone::on(app)
		&& !matches!(
			form,
			Form::Confirm { .. }
				| Form::TakeSide { .. }
				| Form::DiscardRows
				| Form::UnsavedChanges { .. }
				| Form::UnsavedConflicts { .. }
				| Form::ExternalModified { .. }
		) {
		header_actions(&mut app.ui, &handle);
	}
	let ui = &mut app.ui;
	app.git.dialog.handle = Some(handle);
	let fields = handle.body;
	if let Some(text) = &s.body {
		ui!(retain ui, fields => <p class="dlg-text">{text.clone()}</p>);
	}
	fill(app, fields, &form);
	if let Some((icon, text)) = s.note {
		ui!(retain &mut app.ui, fields => <div class="dlg-note"><i:{icon}/><span>{text}</span></div>);
	}
	let first = app.git.dialog.fields.first().map(|(_, n)| *n);
	match first {
		Some(node) => stencil_kit::focus::focus(&mut app.ui, node),
		None if !s.alert => app.ui.focus(handle.card),
		None => {},
	}
	revalidate(app);
}

/// The phone's form sheet (git-repo-10): Cancel leads its header and the
/// primary action trails it, over the fields and above the keyboard; the
/// foot and × go (`.gp-hacts`, git-repo-phone.css).
fn header_actions(ui: &mut Document, handle: &DialogHandle) {
	let find = |ui: &Document, parent: NodeId, class: &str| {
		ui.children(parent)
			.iter()
			.copied()
			.find(|&c| ui.has_class(c, class))
	};
	let Some(head) = find(ui, handle.card, "mdl-head") else {
		return;
	};
	if let Some(cancel) = find(ui, handle.foot, "mdl-cancel") {
		let first = ui.children(head).first().copied();
		ui.insert_before(head, cancel, first);
	}
	if let Some(primary) = handle.primary {
		ui.append(head, primary);
	}
	ui.add_class(handle.card, "gp-hacts");
}

/// Mounts `form`'s fields into `parent`; returns whether one is
/// multi-line (Enter breaks lines, ⌘Enter submits).
fn fill(app: &mut Tern, parent: NodeId, form: &Form) -> bool {
	match form {
		Form::CreateBranch { at } => {
			input(
				app,
				parent,
				F::Name,
				&tr!("git.dialog.branch_name"),
				&tr!("git.dialog.feature_my_change"),
				"",
			);
			if crate::view::phone::on(app) {
				phone_branch_extras(app, parent, at.as_deref());
			}
			false
		},
		Form::RenameBranch { name } => {
			input(app, parent, F::Name, &tr!("git.dialog.new_name"), "", name);
			false
		},
		Form::CreateTag { .. } => {
			input(app, parent, F::Name, &tr!("git.dialog.tag_name"), "v1.0.0", "");
			textarea(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.message"),
				&tr!("git.dialog.optional_makes_an_annotated_tag"),
				"",
			);
			true
		},
		Form::EditMessage { summary, body } | Form::Squash { summary, body, .. } => {
			input(
				app,
				parent,
				F::Summary,
				&tr!("git.dialog.summary"),
				&tr!("git.dialog.describe_the_change"),
				summary,
			);
			textarea(
				app,
				parent,
				F::Body,
				&tr!("git.dialog.description"),
				&tr!("git.dialog.why_and_anything_reviewers_should_know"),
				body,
			);
			true
		},
		Form::AddRemote => {
			remote_fields(app, parent);
			false
		},
		Form::InitRepo => {
			let source = host_source(app);
			picker(app, parent, F::Path, &tr!("git.dialog.folder"), "~/", Kind::Dir, source);
			false
		},
		Form::Clone if crate::view::phone::on(app) => {
			phone_clone_fields(app, parent);
			false
		},
		Form::Clone => {
			input(
				app,
				parent,
				F::Url,
				&tr!("git.dialog.repository_url"),
				"https://github.com/owner/repo.git",
				"",
			);
			preview(app, parent);
			input(
				app,
				parent,
				F::Depth,
				&tr!("git.dialog.shallow_depth"),
				&tr!("git.dialog.shallow_depth_placeholder"),
				"",
			);
			let start = start_dir(app);
			let source = host_source(app);
			picker(app, parent, F::Dest, &tr!("git.dialog.clone_into"), &start, Kind::Dir, source);
			false
		},
		Form::SavePatch { id } => {
			let file = format!("~/{}", patch_file(short(id), &subject_of(app, id)));
			picker(app, parent, F::Path, &tr!("git.dialog.save_to"), &file, Kind::File, Source::Local);
			false
		},
		Form::SaveChanges { path, .. } => {
			let file = format!("~/{}.patch", super::fmt::split_path(path).1);
			picker(app, parent, F::Path, &tr!("git.dialog.save_to"), &file, Kind::File, Source::Local);
			false
		},
		Form::Stash => {
			let head = head_label(app);
			input(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.message"),
				&tr!("git.dialog.wip_on_head", head = stencil_i18n::Arg::display(&head)),
				"",
			);
			false
		},
		Form::AiStage => {
			textarea(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.what_should_be_staged"),
				&tr!("git.dialog.e_g_the_login_redirect_fix"),
				"",
			);
			true
		},
		Form::Confirm { .. }
		| Form::TakeSide { .. }
		| Form::DiscardRows
		| Form::UnsavedChanges { .. }
		| Form::UnsavedConflicts { .. }
		| Form::ExternalModified { .. }
		| Form::TrustRepo { .. } => false,
		Form::AuthPrompt { kind, detail, .. } => {
			if let Some(summary) = auth_detail_line(detail) {
				ui!(retain &mut app.ui, parent => <div class="dlg-err">{summary}</div>);
			}
			match kind {
				AuthPromptKind::Credentials { password_only, .. } => {
					if !password_only {
						input(
							app,
							parent,
							F::Username,
							&tr!("git.dialog.username"),
							&tr!("git.dialog.username_placeholder"),
							"",
						);
					}
					secret_input(
						app,
						parent,
						F::Secret,
						&tr!("git.dialog.password_or_token"),
						&tr!("git.dialog.password_or_token_placeholder"),
					);
				},
				AuthPromptKind::SshPassphrase { .. } => {
					secret_input(
						app,
						parent,
						F::Secret,
						&tr!("git.dialog.passphrase"),
						&tr!("git.dialog.ssh_passphrase_placeholder"),
					);
				},
				AuthPromptKind::GpgPassphrase => {
					secret_input(
						app,
						parent,
						F::Secret,
						&tr!("git.dialog.passphrase"),
						&tr!("git.dialog.gpg_passphrase_placeholder"),
					);
				},
			}
			false
		},
		Form::BranchCleanup => {
			cleanup_fields(app, parent);
			false
		},
		Form::AddSubmodule => {
			input(
				app,
				parent,
				F::Url,
				&tr!("git.dialog.submodule_url"),
				"https://github.com/owner/repo.git",
				"",
			);
			input(app, parent, F::Path, &tr!("git.dialog.submodule_path"), "vendor/lib", "");
			false
		},
		Form::EditSubmoduleUrl { url, .. } => {
			input(
				app,
				parent,
				F::Url,
				&tr!("git.dialog.submodule_url"),
				"https://github.com/owner/repo.git",
				url,
			);
			preview(app, parent);
			false
		},
		Form::CommitSubmodule { path } => {
			input(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.commit_message"),
				&tr!("git.dialog.commit_submodule_placeholder", path = path),
				"",
			);
			false
		},
		Form::AddWorktree { target } => {
			let start = start_dir(app);
			let source = host_source(app);
			picker(
				app,
				parent,
				F::Path,
				&tr!("git.dialog.worktree_folder"),
				&start,
				Kind::Dir,
				source,
			);
			let initial_target = target.clone().unwrap_or_else(|| head_label(app));
			input(app, parent, F::Target, &tr!("git.dialog.worktree_target"), "main", &initial_target);
			input(
				app,
				parent,
				F::Name,
				&tr!("git.dialog.worktree_new_branch"),
				&tr!("git.dialog.optional_new_branch"),
				"",
			);
			false
		},
		Form::SetUpstream { current, .. } => {
			input(
				app,
				parent,
				F::Target,
				&tr!("git.dialog.upstream_branch"),
				"origin/main",
				current.as_deref().unwrap_or_default(),
			);
			false
		},
		Form::EditRemote { url, push_url, .. } => {
			input(
				app,
				parent,
				F::Url,
				&tr!("git.dialog.fetch_url"),
				"https://host/owner/repo.git",
				url,
			);
			input(
				app,
				parent,
				F::PushUrl,
				&tr!("git.dialog.push_url"),
				&tr!("git.dialog.optional_same_as_fetch"),
				push_url.as_deref().unwrap_or_default(),
			);
			preview(app, parent);
			false
		},
		Form::AnnotateTag { message, .. } => {
			textarea(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.message"),
				&tr!("git.dialog.tag_annotation_placeholder"),
				message,
			);
			true
		},
		Form::EditStashMessage { message, .. } => {
			input(
				app,
				parent,
				F::Message,
				&tr!("git.dialog.message"),
				&tr!("git.dialog.stash_message_placeholder"),
				message,
			);
			false
		},
		Form::CreateBranchFromStash { .. } => {
			input(
				app,
				parent,
				F::Name,
				&tr!("git.dialog.branch_name"),
				&tr!("git.dialog.feature_my_change"),
				"",
			);
			false
		},
		Form::ApplyPatch => {
			let source = host_source(app);
			picker(app, parent, F::Path, &tr!("git.dialog.patch_file"), "~/", Kind::File, source);
			false
		},
	}
}

/// Renders the Branch Cleanup candidate checklist with Select All / Clear
/// toggles.
fn cleanup_fields(app: &mut Tern, parent: NodeId) {
	let candidates = cached_cleanup_candidates(app);
	let selected = &app.git.dialog.cleanup_selected;
	let all_selected =
		!candidates.is_empty() && candidates.iter().all(|c| selected.contains(&c.name));
	ui!(retain &mut app.ui, parent =>
		<div class="dlg-cleanup">
			if candidates.is_empty() {
				<div class="dlg-empty">{tr!("git.dialog.no_branches_to_clean")}</div>
			} else {
				<div class="dlg-cl-bar">
					<span class="dlg-cl-cnt">{tr!("git.dialog.cleanup_count", selected = selected.len(), total = candidates.len())}</span>
					<button class="btn sm" type="button"
						on:click={DialogAction::SelectAllCleanup(!all_selected)}>
						{if all_selected { tr!("git.dialog.clear") } else { tr!("git.dialog.select_all") }}
					</button>
				</div>
				<div class="dlg-cl-list" role="group">
					for c in candidates.iter(), key = c.name.clone() {
						<button class="dlg-cl-row" type="button"
							class:on={selected.contains(&c.name)}
							on:click={DialogAction::ToggleCleanup(c.name.clone())}>
							<span class="ki-cb" class:on={selected.contains(&c.name)}><i:check/></span>
							<span class="nm">{c.name.as_str()}</span>
							<span class="rsn">{match c.reason {
								CleanupReason::Gone => tr!("git.dialog.cleanup_gone"),
								CleanupReason::Merged => tr!("git.dialog.cleanup_merged"),
							}}</span>
						</button>
					}
				</div>
			}
		</div>
	);
}

/// The phone's New branch extras under the name: prefix chips from the
/// existing branch folders (a tap puts the prefix in front of the name) and
/// Clear, the commit it starts at, and a remembered “Check out after
/// creating” switch.
fn phone_branch_extras(app: &mut Tern, parent: NodeId, at: Option<&str>) {
	let (prefixes, start) = match repo(app) {
		Some(r) => {
			let mut p: Vec<String> = r
				.snap
				.branches
				.iter()
				.filter(|b| b.remote.is_none())
				.filter_map(|b| b.name.split_once('/').map(|(f, _)| format!("{f}/")))
				.collect();
			p.sort();
			p.dedup();
			let at = at
				.map(str::to_owned)
				.or_else(|| r.snap.head.oid().map(str::to_owned));
			(p, at)
		},
		None => (Vec::new(), None),
	};
	let start = start.map_or_default(|id| commit_line(app, &id));
	let on = !app.git.dialog.no_checkout;
	let chips = prefixes.into_iter().map(Some).chain([None]).map(|prefix| {
		let label = prefix
			.clone()
			.unwrap_or_else(|| tr!("git.dialog.clear").into_owned());
		(prefix, label)
	});
	let fx = ui!(retain &mut app.ui, parent =>
		<div class="gp-fx">
			<div class="gp-fchips">
				for (prefix, label) in chips, key = prefix.clone() {
					<button class="gp-fchip tp-press tp-btn"
						on:click={DialogAction::ApplyPrefix(prefix)}>{label}</button>
				}
			</div>
			<div class="dlg-lbl">{tr!("git.dialog.starts_at")}</div>
			<div class="gp-fcard">
				<div class="gp-frow"><i:commit/><span>{start}</span></div>
				<button class="gp-frow gp-fsw" role="switch"
					aria-checked={if on { "true" } else { "false" }}
					on:click={|doc: &mut stencil_ui::Document, ev: &mut Event| doc.emit(ev.current, DialogAction::ToggleNoCheckout(ev.current))}>
					<span>{tr!("git.dialog.check_out_after_creating")}</span>
					<span class="ps-sw" aria-hidden="true"><i/></span>
				</button>
			</div>
		</div>
	);
	let _ = fx;
}

/// Add Remote: the provider strip, its Name, then the provider's fields and
/// the resolved URL.
fn remote_fields(app: &mut Tern, parent: NodeId) {
	provider_strip(app, parent);
	let name = take_draft(app, F::Name);
	input(app, parent, F::Name, &tr!("git.dialog.name"), "origin", &name);
	provider_fields(app, parent, false);
}

/// The phone's Clone (git-repo-11): the provider strip, the provider's
/// fields and the resolved URL, then Clone into: a row naming the folder
/// that opens the folder picker sheet ([`super::folders`]).
fn phone_clone_fields(app: &mut Tern, parent: NodeId) {
	provider_strip(app, parent);
	provider_fields(app, parent, true);
	if !app.git.dialog.draft.iter().any(|(f, _)| *f == F::Dest) {
		let start = start_dir(app);
		app.git.dialog.draft.push((F::Dest, start));
	}
	phone_destination(app, parent);
}

fn phone_destination(app: &mut Tern, parent: NodeId) {
	let Some((_, dest)) = app.git.dialog.draft.iter().find(|(f, _)| *f == F::Dest) else {
		return;
	};
	ui!(retain &mut app.ui, parent =>
		<div class="dlg-field">
			<div class="dlg-lbl">{tr!("git.dialog.clone_into")}</div>
			<button class="gp-fcard gp-into tp-press tp-btn" on:click={DialogAction::OpenFolders}>
				<span class="gp-into-ic"><i:folder/></span>
				<span class="gp-into-p">{dest.as_str()}</span>
				<span class="gp-into-c">{tr!("git.dialog.change")}<i:chev-r/></span>
			</button>
		</div>
	);
}

/// Add Remote's and the phone Clone's provider strip: URL, GitHub, Gitea.
fn provider_strip(app: &mut Tern, parent: NodeId) {
	let current = app.git.dialog.provider;
	let ui = &mut app.ui;
	let providers = Provider::ALL.into_iter().map(|provider| {
		let icon = match provider {
			Provider::Url => Icon::Link,
			Provider::GitHub => Icon::Globe,
			Provider::Gitea => Icon::Box,
		};
		(provider, icon)
	});
	let strip = ui!(retain ui, parent =>
		<div class="dlg-seg" role="tablist" aria-label={tr!("git.dialog.provider")}>
			for (provider, icon) in providers, key = provider.label() {
				<button class:on={provider == current} role="tab"
					aria-selected={if provider == current { "true" } else { "false" }}
					on:click={DialogAction::SwitchProvider(provider)}>
					<i:{icon}/>{provider.label()}
				</button>
			}
		</div>
	);
	stencil_kit::focus::roving(ui, strip, stencil_kit::focus::Axis::Row);
}

/// The chosen provider's fields and, for GitHub and Gitea, the URL they
/// resolve to: a fetch and push URL for a remote, one URL for a `clone`.
fn provider_fields(app: &mut Tern, parent: NodeId, clone: bool) {
	let current = app.git.dialog.provider;
	match current {
		Provider::Url if clone => {
			let url = take_draft(app, F::Url);
			let placeholder = "https://github.com/owner/repo.git";
			input(app, parent, F::Url, &tr!("git.dialog.repository_url"), placeholder, &url);
		},
		Provider::Url => {
			let url = take_draft(app, F::Url);
			input(
				app,
				parent,
				F::Url,
				&tr!("git.dialog.fetch_url"),
				"https://host/owner/repo.git",
				&url,
			);
			let push = take_draft(app, F::PushUrl);
			input(
				app,
				parent,
				F::PushUrl,
				&tr!("git.dialog.push_url"),
				&tr!("git.dialog.optional_same_as_fetch"),
				&push,
			);
		},
		Provider::GitHub => {
			let slug = take_draft(app, F::Slug);
			input(app, parent, F::Slug, &tr!("git.dialog.repository"), "owner/repo", &slug);
		},
		Provider::Gitea => {
			let host = take_draft(app, F::Host);
			input(app, parent, F::Host, &tr!("git.dialog.host"), "https://gitea.example.com", &host);
			let slug = take_draft(app, F::Slug);
			input(app, parent, F::Slug, &tr!("git.dialog.repository"), "owner/repo", &slug);
		},
	}
	preview(app, parent);
}

fn preview(app: &mut Tern, parent: NodeId) {
	if let Some(resolved) = provider_url(app) {
		let empty = resolved.is_err();
		let url =
			resolved.unwrap_or_else(|_| tr!("git.dialog.the_resolved_url_shows_here").into_owned());
		ui!(retain &mut app.ui, parent =>
			<div class="dlg-preview" class:empty={empty}><i:link/><span>{url}</span></div>
		);
		return;
	}
	if matches!(
		app.git.dialog.form,
		Some(Form::AddRemote | Form::EditRemote { .. } | Form::EditSubmoduleUrl { .. } | Form::Clone)
	) {
		let hint = ssh_url_hint(&value(app, F::Url));
		let has_hint = hint.is_some();
		let text = hint.map_or_default(|h| match h.user {
			Some(user) => format!("{user}@{} · {}", h.host, h.message),
			None => format!("{} · {}", h.host, h.message),
		});
		ui!(retain &mut app.ui, parent =>
			<div class="dlg-ssh-hint" hidden={!has_hint}>
				<i:key/><span>{text}</span>
			</div>
		);
	}
}

/// The URL GitHub's or Gitea's fields name (`None` for URL, which has its
/// own fields), or what to fix.
fn provider_url(app: &Tern) -> Option<Result<String, Problem>> {
	Some(match app.git.dialog.provider {
		Provider::Url => return None,
		Provider::GitHub => {
			let slug = value(app, F::Slug);
			if slug.is_empty() {
				return Some(Err(blank(tr!("git.dialog.enter_owner_repo"))));
			}
			github_url(&slug).ok_or_else(|| bad(tr!("git.dialog.use_the_owner_repo_form")))
		},
		Provider::Gitea => {
			let (host, slug) = (value(app, F::Host), value(app, F::Slug));
			if host.is_empty() {
				return Some(Err(blank(tr!("git.dialog.enter_the_gitea_host"))));
			}
			if slug.is_empty() {
				return Some(Err(blank(tr!("git.dialog.enter_owner_repo"))));
			}
			gitea_url(&host, &slug).ok_or_else(|| bad(tr!("git.dialog.use_the_owner_repo_form")))
		},
	})
}

/// Switches Add Remote's provider, keeping what was typed.
fn switch_provider(app: &mut Tern, provider: Provider) {
	if app.git.dialog.provider == provider {
		return;
	}
	let dialog = &mut app.git.dialog;
	dialog.draft.extend(
		dialog
			.fields
			.drain(..)
			.map(|(f, node)| (f, app.ui.input_value(node).to_owned())),
	);
	dialog.provider = provider;
	let on_strip = app
		.ui
		.focused()
		.is_some_and(|f| app.ui.closest(f, ".dlg-seg").is_some());
	build(app);
	// Arrowing along the strip rebuilt the card: focus stays on the strip.
	if on_strip && let Some(handle) = app.git.dialog.handle {
		let chosen = app
			.ui
			.tab_stops(handle.card)
			.into_iter()
			.find(|&n| app.ui.closest(n, ".dlg-seg").is_some());
		if let Some(tab) = chosen {
			stencil_kit::focus::focus(&mut app.ui, tab);
		}
	}
}

/// Per-validation feedback bubbles from the native editor through its kit
/// frame to the labeled field, which owns the inline alert.
struct Feedback {
	error: Option<String>,
	count: Option<usize>,
}

fn frame_feedback(doc: &mut Document, frame: NodeId, feedback: &Feedback) -> bool {
	ui!(patch doc, frame => <div class:bad={feedback.error.is_some()}/>);
	false
}

fn field_feedback(doc: &mut Document, field: NodeId, feedback: &Feedback) -> bool {
	if let Some(n) = feedback.count {
		summary_label(doc, field, n);
	}
	ui!(retain doc, field =>
		<div class="dlg-err" role="alert" hidden={feedback.error.is_none()}>
			{feedback.error.as_deref().unwrap_or_default()}
		</div>
	);
	true
}

fn summary_label(doc: &mut Document, field: NodeId, n: usize) -> NodeId {
	ui!(retain doc, field =>
		<div class="dlg-lbl">
			{tr!("git.dialog.summary")}
			<span class="dlg-count" class:over={n > 72}>{format!("{n}/72")}</span>
		</div>
	)
}

/// A labeled single-line field.
fn input(
	app: &mut Tern,
	parent: NodeId,
	f: F,
	label: &str,
	placeholder: &str,
	value: &str,
) -> NodeId {
	input_field(app, parent, f, label, placeholder, value, false)
}

/// A labeled single-line field (`secret` masks input and suppresses Cut/Copy
/// and spelling suggestions in its context menu).
fn input_field(
	app: &mut Tern,
	parent: NodeId,
	f: F,
	label: &str,
	placeholder: &str,
	value: &str,
	secret: bool,
) -> NodeId {
	let optional = match f {
		F::PushUrl | F::Username => true,
		F::Message => matches!(app.git.dialog.form, Some(Form::CreateTag { .. } | Form::Stash)),
		F::Name => matches!(app.git.dialog.form, Some(Form::AddWorktree { .. })),
		F::Target => matches!(app.git.dialog.form, Some(Form::SetUpstream { .. })),
		F::Depth => matches!(app.git.dialog.form, Some(Form::Clone)),
		_ => false,
	};
	let doc = &mut app.ui;
	let field_div = doc.create(Tag::Div);
	doc.append(parent, field_div);
	let mut field_node = NodeId::default();
	ui!(patch doc, field_div =>
		<div class="dlg-field">
			if f == F::Summary {
				{|doc, field| summary_label(doc, field, value.trim().chars().count())}
			} else {
				<div class="dlg-lbl">{label}if optional { <em>{tr!("git.dialog.optional")}</em> }</div>
			}
			<TextField ref={&mut field_node} class="dlg-in"
				on:action={move |doc, node, act| {
					if matches!(act, FieldAction::Input(_)) {
						doc.emit(node, DialogAction::FieldChanged(f));
						return true;
					}
					false
				}}
				value={value} placeholder={placeholder} label={label}/>
		</div>
	);
	doc.receive_action(field_node, frame_feedback);
	doc.receive_action(field_div, field_feedback);
	let input_node = doc
		.component_state::<TextField>(field_node)
		.expect("mounted dialog TextField")
		.field()
		.input;
	super::menus::attach_text_field_menu(doc, input_node, secret);
	app.git.dialog.fields.push((f, input_node));
	input_node
}

/// A labeled masked single-line input for passwords, tokens and passphrases.
fn secret_input(app: &mut Tern, parent: NodeId, f: F, label: &str, placeholder: &str) -> NodeId {
	let node = input_field(app, parent, f, label, placeholder, "", true);
	app.ui.set_secret(node, true);
	node
}

/// A labeled multi-line field.
fn textarea(
	app: &mut Tern,
	parent: NodeId,
	f: F,
	label: &str,
	placeholder: &str,
	value: &str,
) -> NodeId {
	let doc = &mut app.ui;
	let field_div = doc.create(Tag::Div);
	doc.append(parent, field_div);
	let mut area_node = NodeId::default();
	ui!(patch doc, field_div =>
		<div class="dlg-field">
			<div class="dlg-lbl">{label}</div>
			<TextArea ref={&mut area_node} class="dlg-in"
				on:action={move |doc, node, act| {
					if matches!(act, TextAreaAction::Input(_)) {
						doc.emit(node, DialogAction::FieldChanged(f));
						return true;
					}
					false
				}}
				value={value} placeholder={placeholder} label={label}
				spellcheck={false} min-rows={4} max-rows={10} submit-policy={SubmitPolicy::Never}/>
		</div>
	);
	doc.receive_action(area_node, frame_feedback);
	doc.receive_action(field_div, field_feedback);
	let input_node = doc
		.component_state::<TextArea>(area_node)
		.expect("mounted dialog TextArea")
		.area()
		.input;
	doc.add_class(input_node, "dlg-area");
	super::menus::attach_text_field_menu(doc, input_node, false);
	app.git.dialog.fields.push((f, input_node));
	input_node
}

/// The host the form makes repositories on: its repository's (or pane's).
fn host(app: &Tern) -> HostId {
	app.git
		.dialog
		.origin
		.as_ref()
		.map_or(LOCAL, |o| o.root.host)
}

/// Where the form's new repositories' folders are listed: its host's.
fn host_source(app: &Tern) -> Source {
	app.session.source_on(host(app))
}

/// The home directory paths on the form's host start at: this user's here,
/// `~` (expanded there) on a remote host.
fn host_home(app: &Tern) -> PathBuf {
	if on_this_machine(host(app)) {
		crate::session::home_dir()
	} else {
		PathBuf::from("~")
	}
}

/// A labeled path picker (list kept open under the field) listing
/// `source`'s folders.
fn picker(
	app: &mut Tern,
	parent: NodeId,
	f: F,
	label: &str,
	value: &str,
	kind: Kind,
	source: Source,
) {
	let doc = &mut app.ui;
	let field = doc.create(Tag::Div);
	doc.append(parent, field);
	ui!(patch doc, field => <div class="dlg-field"><div class="dlg-lbl">{label}</div></div>);
	doc.receive_action(field, field_feedback);
	let placeholder = if kind == Kind::Dir {
		"~/path/to/folder"
	} else {
		"~/path/to/file"
	};
	let opts =
		pathpick::Opts { value, placeholder, kind, inline: true, source, on_change: Rc::new(picked) };
	let picker = pathpick::mount(app, field, &opts);
	super::menus::attach_text_field_menu(&mut app.ui, picker.input, false);
	app.git.dialog.fields.push((f, picker.input));
	app.git.dialog.pickers.push(picker);
}

/// A picker's text changed (the user edited or completed it).
fn picked(app: &mut Tern, _text: &str) {
	app.git.dialog.dest_touched = true;
	revalidate(app);
}

/// A text field changed.
fn changed(app: &mut Tern, f: F) {
	// On the phone a ref name fixes itself as it is typed: a space types a
	// dash.
	let naming = matches!(
		app.git.dialog.form,
		Some(
			Form::CreateBranch { .. }
				| Form::RenameBranch { .. }
				| Form::CreateTag { .. }
				| Form::CreateBranchFromStash { .. }
		)
	);
	if f == F::Name
		&& naming
		&& crate::view::phone::on(app)
		&& let Some(node) = field(app, F::Name)
	{
		let text = app.ui.input_value(node).to_owned();
		if text.contains(' ') {
			app.ui.set_input_value(node, &text.replace(' ', "-"));
		}
	}
	app.git.dialog.edited = Some(f);
	let d = &app.git.dialog;
	if matches!(f, F::Url | F::Slug | F::Host)
		&& matches!(d.form, Some(Form::Clone))
		&& !d.dest_touched
	{
		derive_dest(app);
	}
	revalidate(app);
}

/// Clone: points the destination at `<parent>/<repo name>` for the typed
/// URL, or the one GitHub's or Gitea's fields resolve to (until the user
/// edits the destination).
fn derive_dest(app: &mut Tern) {
	let url = match provider_url(app) {
		Some(url) => url.unwrap_or_default(),
		None => value(app, F::Url),
	};
	let (mut parent, _) = pathpick::split(&value(app, F::Dest));
	if let Some(name) = repo_name(&url) {
		parent.push_str(&name);
	}
	set_destination(app, parent);
}

fn set_destination(app: &mut Tern, text: String) {
	if let Some(dest) = field(app, F::Dest) {
		app.ui.set_input_value(dest, &text);
		pathpick::refresh(app, dest);
	} else if let Some((_, path)) = app.git.dialog.draft.iter_mut().find(|(f, _)| *f == F::Dest) {
		*path = text;
	}
}

/// The node of field `f`.
fn field(app: &Tern, f: F) -> Option<NodeId> {
	app.git
		.dialog
		.fields
		.iter()
		.find(|(g, _)| *g == f)
		.map(|(_, n)| *n)
}

/// The trimmed text of field `f` (empty when absent).
fn value(app: &Tern, f: F) -> String {
	if let Some(input) = field(app, f) {
		return app.ui.input_value(input).trim().to_owned();
	}
	if f == F::Dest
		&& let Some((_, path)) = app.git.dialog.draft.iter().find(|(g, _)| *g == f)
	{
		return path.trim().to_owned();
	}
	String::new()
}

// ------------------------------------------------------------- validation

/// What a valid form does.
enum Submit {
	/// Run a git operation in the form's repository.
	Op(Op),
	/// `git init` this directory (on its host).
	Init(Place),
	/// Clone the URL into the directory (on its host), with optional shallow
	/// depth.
	Clone(String, Place, Option<u32>),
	/// Resolve these conflicted files by taking one side.
	TakeSide { paths: Vec<String>, side: ConflictSide },
	/// Discard the picked diff rows.
	DiscardRows,
	/// Start AI staging with this instruction.
	AiStage(String),
	/// Save inline edits then continue with `after`.
	SaveAndContinue { block: u64, after: AfterUnsaved },
	/// Give up the unsaved conflicts then continue with `after`.
	DropConflicts { after: AfterUnsaved },
	/// Reload inline-edited file from disk.
	ReloadFromDisk { block: u64 },
	/// Trust a repository in global `safe.directory` and reload/open it.
	TrustRepo { dir: Place, path: PathBuf, open_block: bool },
	/// Retry an operation once with ephemeral credentials or passphrase.
	AuthOp { op: Op, auth: AuthInput },
}

/// Why a form cannot submit.
struct Problem {
	/// What to fix.
	text:  String,
	/// A required value is missing (shown only after a submit attempt).
	blank: bool,
}

/// A missing required value.
fn blank(text: impl Into<String>) -> Problem {
	Problem { text: text.into(), blank: true }
}

/// An invalid value.
fn bad(text: impl Into<String>) -> Problem {
	Problem { text: text.into(), blank: false }
}

/// Validates the open form.
fn check(app: &Tern) -> Result<Submit, Problem> {
	let Some(form) = &app.git.dialog.form else {
		return Err(blank(""));
	};
	let repo = repo(app);
	let local_exists = |name: &str| {
		repo.is_some_and(|r| {
			r.snap
				.branches
				.iter()
				.any(|b| b.remote.is_none() && b.name == name)
		})
	};
	let home = Some(crate::session::home_dir());
	let here = on_this_machine(host(app));
	let host_path = |f: F| pathpick::expand(&value(app, f), Some(&host_home(app)));
	match form {
		Form::CreateBranch { at } => {
			let name = value(app, F::Name);
			ref_name(&name, &tr!("git.dialog.name_the_branch"))?;
			if local_exists(&name) {
				return Err(bad(tr!("git.dialog.a_branch_named_name_already_exists", name = &name)));
			}
			Ok(Submit::Op(Op::CreateBranch { name, at: at.clone() }))
		},
		Form::RenameBranch { name: from } => {
			let to = value(app, F::Name);
			ref_name(&to, &tr!("git.dialog.enter_the_new_name"))?;
			if to == *from {
				return Err(blank(tr!("git.dialog.enter_a_different_name")));
			}
			if local_exists(&to) {
				return Err(bad(tr!("git.dialog.a_branch_named_to_already_exists", to = &to)));
			}
			Ok(Submit::Op(Op::RenameBranch { from: from.clone(), to }))
		},
		Form::CreateTag { at } => {
			let name = value(app, F::Name);
			ref_name(&name, &tr!("git.dialog.name_the_tag"))?;
			if repo.is_some_and(|r| r.snap.tags.iter().any(|t| t.name == name)) {
				return Err(bad(tr!("git.dialog.a_tag_named_name_already_exists", name = &name)));
			}
			let message = value(app, F::Message);
			let message = (!message.is_empty()).then_some(message);
			Ok(Submit::Op(Op::CreateTag { name, at: at.clone(), message }))
		},
		Form::EditMessage { .. } => {
			if app.git.dialog.loading {
				return Err(blank(tr!("git.mod.still_loading_the_repository")));
			}
			let summary = value(app, F::Summary);
			if summary.is_empty() {
				return Err(blank(tr!("git.dialog.write_a_summary")));
			}
			let body =
				field(app, F::Body).map_or_default(|n| app.ui.input_value(n).trim_end().to_owned());
			// An older Tern on another host knows only `Reword`, which rewrites
			// whatever `HEAD` is: enough while it has not moved.
			let moved = repo.and_then(|r| r.snap.head.oid()) != app.git.dialog.head.as_deref();
			Ok(Submit::Op(match &app.git.dialog.head {
				Some(sha) if here || moved => Op::RewordCommit { sha: sha.clone(), summary, body },
				_ => Op::Reword { summary, body },
			}))
		},
		Form::Squash { oldest, newest, .. } => {
			let summary = value(app, F::Summary);
			if summary.is_empty() {
				return Err(blank(tr!("git.dialog.write_a_summary")));
			}
			let body =
				field(app, F::Body).map_or_default(|n| app.ui.input_value(n).trim_end().to_owned());
			Ok(Submit::Op(Op::Squash {
				oldest: oldest.clone(),
				newest: newest.clone(),
				summary,
				body,
			}))
		},
		Form::AddRemote => {
			let name = value(app, F::Name);
			let name = if name.is_empty() {
				"origin".to_owned()
			} else {
				name
			};
			if let Some(problem) = ref_name_error(&name) {
				return Err(bad(problem));
			}
			if repo.is_some_and(|r| r.snap.remotes.iter().any(|x| x.name == name)) {
				return Err(bad(tr!("git.dialog.a_remote_named_name_already_exists", name = &name)));
			}
			let (url, push_url) = if let Some(url) = provider_url(app) {
				(url?, None)
			} else {
				let url = value(app, F::Url);
				if url.is_empty() {
					return Err(blank(tr!("git.dialog.enter_the_fetch_url")));
				}
				let push = value(app, F::PushUrl);
				if url.contains(char::is_whitespace) || push.contains(char::is_whitespace) {
					return Err(bad(tr!("git.dialog.urls_can_t_contain_spaces")));
				}
				(url, (!push.is_empty()).then_some(push))
			};
			Ok(Submit::Op(Op::AddRemote { name, url, push_url }))
		},
		Form::InitRepo => {
			if value(app, F::Path).is_empty() {
				return Err(blank(tr!("git.dialog.choose_a_folder")));
			}
			let dir = host_path(F::Path);
			// A remote host checks its own disk.
			if here && dir.is_file() {
				return Err(bad(tr!("git.dialog.that_is_a_file")));
			}
			if here && pathpick::is_repo(&dir) {
				return Err(bad(tr!("git.dialog.already_a_git_repository_open_it")));
			}
			Ok(Submit::Init(Place::new(host(app), dir)))
		},
		Form::Clone => {
			let url = match provider_url(app) {
				Some(url) => url?,
				None => value(app, F::Url),
			};
			if url.is_empty() {
				return Err(blank(tr!("git.dialog.enter_the_repository_url")));
			}
			if url.contains(char::is_whitespace) {
				return Err(bad(tr!("git.dialog.urls_can_t_contain_spaces")));
			}
			if value(app, F::Dest).is_empty() {
				return Err(blank(tr!("git.dialog.choose_where_to_clone")));
			}
			let dest = host_path(F::Dest);
			// A remote host refuses a non-empty destination itself.
			if here
				&& (dest.is_file() || std::fs::read_dir(&dest).is_ok_and(|mut d| d.next().is_some()))
			{
				return Err(bad(tr!(
					"git.dialog.value_exists_and_is_not_empty",
					value = pathpick::tilde(&dest, home.as_deref())
				)));
			}
			let depth = parse_clone_depth(&value(app, F::Depth)).map_err(bad)?;
			Ok(Submit::Clone(url, Place::new(host(app), dest), depth))
		},
		Form::SavePatch { id } => {
			Ok(Submit::Op(Op::SavePatch { id: id.clone(), dest: patch_dest(app)? }))
		},
		Form::SaveChanges { scope, path } => Ok(Submit::Op(Op::SaveChanges {
			scope: scope.clone(),
			path:  path.clone(),
			dest:  patch_dest(app)?,
		})),
		Form::Stash => {
			let message = value(app, F::Message);
			Ok(Submit::Op(Op::Stash((!message.is_empty()).then_some(message))))
		},
		Form::Confirm { op, .. } => Ok(Submit::Op(op.clone())),
		Form::TakeSide { paths, side } => Ok(Submit::TakeSide { paths: paths.clone(), side: *side }),
		Form::DiscardRows => Ok(Submit::DiscardRows),
		Form::UnsavedChanges { block, after, .. } => {
			Ok(Submit::SaveAndContinue { block: *block, after: after.clone() })
		},
		Form::UnsavedConflicts { after, .. } => Ok(Submit::DropConflicts { after: after.clone() }),
		Form::ExternalModified { block, .. } => Ok(Submit::ReloadFromDisk { block: *block }),
		Form::AiStage => {
			let instruction = value(app, F::Message);
			if instruction.is_empty() {
				return Err(blank(tr!("git.dialog.describe_the_changes_to_stage")));
			}
			Ok(Submit::AiStage(instruction))
		},
		Form::TrustRepo { dir, path, open_block } => Ok(Submit::TrustRepo {
			dir:        dir.clone(),
			path:       path.clone(),
			open_block: *open_block,
		}),
		Form::AuthPrompt { op, kind, .. } => {
			// Passwords and passphrases must not be trimmed.
			let secret =
				field(app, F::Secret).map_or_default(|node| app.ui.input_value(node).to_owned());
			if secret.is_empty() {
				let msg = match kind {
					AuthPromptKind::Credentials { .. } => tr!("git.dialog.enter_password_or_token"),
					AuthPromptKind::SshPassphrase { .. } | AuthPromptKind::GpgPassphrase => {
						tr!("git.dialog.enter_passphrase")
					},
				};
				return Err(blank(msg));
			}
			let username = match kind {
				AuthPromptKind::Credentials { password_only: false, .. } => value(app, F::Username),
				_ => String::new(),
			};
			if secret.contains(['\r', '\n', '\0']) || username.contains(['\r', '\n', '\0']) {
				return Err(bad(tr!("git.dialog.auth_no_newlines")));
			}
			Ok(Submit::AuthOp {
				op:   op.clone(),
				auth: AuthInput { kind: kind.clone(), username, secret },
			})
		},
		Form::BranchCleanup => {
			// Only what the list still offers: a branch picked before may have
			// been checked out or committed to since.
			let branches: Vec<String> = repo
				.map_or_default(|r| cleanup_candidates(&r.snap))
				.into_iter()
				.map(|c| c.name)
				.filter(|name| app.git.dialog.cleanup_selected.contains(name))
				.collect();
			if branches.is_empty() {
				return Err(blank(tr!("git.dialog.select_at_least_one_branch")));
			}
			Ok(Submit::Op(Op::DeleteBranches(branches)))
		},
		Form::AddSubmodule => {
			let url = value(app, F::Url);
			if url.is_empty() {
				return Err(blank(tr!("git.dialog.enter_the_repository_url")));
			}
			if url.contains(char::is_whitespace) {
				return Err(bad(tr!("git.dialog.urls_can_t_contain_spaces")));
			}
			let path = value(app, F::Path);
			if path.is_empty() {
				return Err(blank(tr!("git.dialog.enter_submodule_path")));
			}
			if path.starts_with('-') {
				return Err(bad(tr!("git.dialog.names_can_t_start_with")));
			}
			Ok(Submit::Op(Op::SubmoduleAdd { url, path }))
		},
		Form::EditSubmoduleUrl { path, .. } => {
			let url = value(app, F::Url);
			if url.is_empty() {
				return Err(blank(tr!("git.dialog.enter_the_repository_url")));
			}
			if url.contains(char::is_whitespace) {
				return Err(bad(tr!("git.dialog.urls_can_t_contain_spaces")));
			}
			Ok(Submit::Op(Op::SubmoduleEditUrl { path: path.clone(), url }))
		},
		Form::CommitSubmodule { path } => {
			let message = value(app, F::Message);
			if message.is_empty() {
				return Err(blank(tr!("git.dialog.enter_commit_message")));
			}
			Ok(Submit::Op(Op::SubmoduleCommit { path: path.clone(), message }))
		},
		Form::AddWorktree { .. } => {
			if value(app, F::Path).is_empty() {
				return Err(blank(tr!("git.dialog.choose_a_folder")));
			}
			let path = host_path(F::Path);
			let target = value(app, F::Target);
			if target.is_empty() {
				return Err(blank(tr!("git.dialog.enter_worktree_target")));
			}
			let new_branch = value(app, F::Name);
			let new_branch = if new_branch.is_empty() {
				None
			} else {
				if let Some(problem) = ref_name_error(&new_branch) {
					return Err(bad(problem));
				}
				Some(new_branch)
			};
			Ok(Submit::Op(Op::WorktreeAdd { path, target, new_branch }))
		},
		Form::SetUpstream { branch, current } => {
			let upstream = value(app, F::Target);
			if upstream.is_empty() {
				if current.is_none() {
					return Err(blank(tr!("git.dialog.enter_upstream_branch")));
				}
				return Ok(Submit::Op(Op::SetUpstream { branch: branch.clone(), upstream: None }));
			}
			if let Some(problem) = ref_name_error(&upstream) {
				return Err(bad(problem));
			}
			Ok(Submit::Op(Op::SetUpstream { branch: branch.clone(), upstream: Some(upstream) }))
		},
		Form::EditRemote { name, .. } => {
			let url = value(app, F::Url);
			if url.is_empty() {
				return Err(blank(tr!("git.dialog.enter_the_fetch_url")));
			}
			let push = value(app, F::PushUrl);
			if url.contains(char::is_whitespace) || push.contains(char::is_whitespace) {
				return Err(bad(tr!("git.dialog.urls_can_t_contain_spaces")));
			}
			Ok(Submit::Op(Op::EditRemote {
				name: name.clone(),
				url,
				push_url: (!push.is_empty()).then_some(push),
			}))
		},
		Form::AnnotateTag { name, .. } => {
			let message =
				field(app, F::Message).map_or_default(|n| app.ui.input_value(n).trim().to_owned());
			if message.is_empty() {
				return Err(blank(tr!("git.dialog.enter_tag_message")));
			}
			Ok(Submit::Op(Op::AnnotateTag { name: name.clone(), message }))
		},
		Form::EditStashMessage { target, .. } => {
			let message = value(app, F::Message);
			if message.is_empty() {
				return Err(blank(tr!("git.dialog.enter_stash_message")));
			}
			Ok(Submit::Op(Op::EditStashMessage { target: target.clone(), message }))
		},
		Form::CreateBranchFromStash { target, .. } => {
			let name = value(app, F::Name);
			ref_name(&name, &tr!("git.dialog.name_the_branch"))?;
			if local_exists(&name) {
				return Err(bad(tr!("git.dialog.a_branch_named_name_already_exists", name = &name)));
			}
			Ok(Submit::Op(Op::CreateBranchFromStash { target: target.clone(), name }))
		},
		Form::ApplyPatch => {
			let text = value(app, F::Path);
			if text.is_empty() || text.ends_with('/') {
				return Err(blank(tr!("git.dialog.choose_patch_file")));
			}
			let path = host_path(F::Path);
			let resolved = if here
				&& path.is_relative()
				&& let Some(origin) = &app.git.dialog.origin
			{
				origin.root.root.join(&path)
			} else {
				path
			};
			if here && resolved.is_dir() {
				return Err(bad(tr!("git.dialog.that_is_a_folder_name_a")));
			}
			if here && !resolved.is_file() {
				return Err(bad(tr!("git.dialog.patch_file_not_found")));
			}
			Ok(Submit::Op(Op::ApplyPatch(resolved)))
		},
	}
}

/// Checks a branch or tag name: missing (`missing` shown after a submit
/// attempt) or malformed.
fn ref_name(name: &str, missing: &str) -> Result<(), Problem> {
	if name.is_empty() {
		return Err(blank(missing));
	}
	ref_name_error(name).map_or(Ok(()), |problem| Err(bad(problem)))
}

/// Why `name` is not a valid branch, tag or remote name (`git
/// check-ref-format` rules), or `None` when it is.
pub fn ref_name_error(name: &str) -> Option<std::borrow::Cow<'static, str>> {
	if name.is_empty() {
		return Some(tr!("git.dialog.enter_a_name"));
	}
	if name.chars().any(char::is_whitespace) {
		return Some(tr!("git.dialog.names_can_t_contain_spaces"));
	}
	if name
		.chars()
		.any(|c| c.is_control() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
	{
		return Some(tr!("git.dialog.names_can_t_contain_or"));
	}
	if name.starts_with('-') {
		return Some(tr!("git.dialog.names_can_t_start_with"));
	}
	if name.starts_with('/') || name.ends_with('/') || name.contains("//") {
		return Some(tr!("git.dialog.slashes_only_go_between_words"));
	}
	if name.contains("..") {
		return Some(tr!("git.dialog.names_can_t_contain"));
	}
	if name == "@" || name.contains("@{") {
		return Some(tr!("git.dialog.names_can_t_contain_2", token = "@{").into());
	}
	if name.ends_with('.') {
		return Some(tr!("git.dialog.names_can_t_end_with"));
	}
	if name.split('/').any(|part| part.starts_with('.')) {
		return Some(tr!("git.dialog.parts_can_t_start_with"));
	}
	// Git rejects exactly `.lock` (case-sensitive), not a file extension.
	#[expect(
		clippy::case_sensitive_file_extension_comparisons,
		reason = "git's rule is case-sensitive"
	)]
	let locked = name.split('/').any(|part| part.ends_with(".lock"));
	if locked {
		return Some(tr!("git.dialog.parts_can_t_end_with_lock"));
	}
	None
}

/// `<host>/<owner>/<repo>.git` for an `owner/repo` slug (a full URL passes
/// through with `.git`), or `None` without an owner.
pub fn hosted_url(host: &str, slug: &str) -> Option<String> {
	let slug = slug.trim().trim_matches('/');
	if slug.is_empty() {
		return None;
	}
	if slug.contains("://") || slug.starts_with("git@") {
		return Some(format!("{}.git", slug.trim_end_matches(".git")));
	}
	let (owner, repo) = slug.split_once('/')?;
	if owner.is_empty() || repo.is_empty() || slug.contains(char::is_whitespace) {
		return None;
	}
	Some(format!("{}/{}.git", host.trim_end_matches('/'), slug.trim_end_matches(".git")))
}

/// The GitHub HTTPS URL for `owner/repo`.
pub fn github_url(slug: &str) -> Option<String> {
	hosted_url("https://github.com", slug)
}

/// The Gitea URL for `owner/repo` on `host` (HTTPS when no scheme is given).
pub fn gitea_url(host: &str, slug: &str) -> Option<String> {
	let host = host.trim().trim_end_matches('/');
	if host.is_empty() {
		return None;
	}
	let host = if host.contains("://") {
		host.to_owned()
	} else {
		format!("https://{host}")
	};
	hosted_url(&host, slug)
}

/// The directory name a clone of `url` gets (`…/owner/repo.git` → `repo`).
pub fn repo_name(url: &str) -> Option<String> {
	let url = url.trim().trim_end_matches('/');
	let url = url
		.strip_suffix(".git")
		.unwrap_or(url)
		.trim_end_matches('/');
	let name = url.rsplit(['/', ':']).next()?;
	(!name.is_empty() && !url.ends_with(':')).then(|| name.to_owned())
}

/// A file-name slug of a commit subject: lowercase ASCII letters and
/// digits, runs of anything else as one `-`, at most 52 characters.
pub fn patch_slug(subject: &str) -> String {
	let mut slug = String::new();
	for c in subject.chars() {
		if c.is_ascii_alphanumeric() {
			slug.push(c.to_ascii_lowercase());
		} else if !slug.is_empty() && !slug.ends_with('-') {
			slug.push('-');
		}
		if slug.len() >= 52 {
			break;
		}
	}
	slug.trim_end_matches('-').to_owned()
}

/// The patch file the Save patch forms' path field names, on this machine.
fn patch_dest(app: &Tern) -> Result<PathBuf, Problem> {
	let text = value(app, F::Path);
	if text.is_empty() || text.ends_with('/') {
		return Err(blank(tr!("git.dialog.name_the_patch_file")));
	}
	let dest = pathpick::expand(&text, Some(&crate::session::home_dir()));
	if dest.is_dir() {
		return Err(bad(tr!("git.dialog.that_is_a_folder_name_a")));
	}
	if !dest.parent().is_some_and(Path::is_dir) {
		return Err(bad(tr!("git.dialog.the_folder_does_not_exist")));
	}
	Ok(dest)
}

/// The default patch file name for commit `short` with `subject`.
pub fn patch_file(short: &str, subject: &str) -> String {
	let slug = patch_slug(subject);
	if slug.is_empty() {
		format!("{short}.patch")
	} else {
		format!("{short}-{slug}.patch")
	}
}

/// Shows the current problem (missing values only after a submit attempt),
/// dims the primary button, updates the counter and URL preview.
fn revalidate(app: &mut Tern) {
	let Some(handle) = app.git.dialog.handle else {
		return;
	};
	let result = check(app);
	let invalid = result.is_err();
	let mut shown = result
		.err()
		.filter(|p| !p.blank || app.git.dialog.tried)
		.map(|p| p.text);
	preview(app, handle.body);
	phone_destination(app, handle.body);
	let d = &app.git.dialog;
	let target = d
		.edited
		.and_then(|f| field(app, f))
		.or_else(|| d.fields.first().map(|&(_, n)| n));
	let doc = &mut app.ui;
	for &(role, input) in &d.fields {
		let error = if Some(input) == target {
			shown.take()
		} else {
			None
		};
		let count = (role == F::Summary).then(|| doc.input_value(input).trim().chars().count());
		doc.patch_attr(input, "aria-invalid", error.is_some().then_some("true"));
		doc.emit(input, Feedback { error, count });
	}
	handle.set_error(doc, shown.as_deref());
	if !matches!(d.form, Some(Form::TrustRepo { .. } | Form::UnsavedConflicts { .. }))
		&& let Some(primary) = handle.primary
	{
		ui!(patch doc, primary => <button class="dlg-go" class:dim={invalid}/>);
	}
}

// ---------------------------------------------------------------- actions

/// Submits the form: acts and closes, or shows why not.
fn submit(app: &mut Tern) {
	app.git.dialog.tried = true;
	let checked = check(app);
	let Some(origin) = app.git.dialog.origin.clone() else {
		return;
	};
	let Ok(submit) = checked else {
		revalidate(app);
		shake(app);
		return;
	};
	let checkout_too = crate::view::phone::on(app) && !app.git.dialog.no_checkout;
	close(app);
	match submit {
		Submit::Op(Op::CreateBranch { name, at }) if checkout_too => {
			super::run(app, &origin, Op::CreateBranch { name: name.clone(), at });
			super::run(app, &origin, Op::Checkout(name));
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Success);
		},
		Submit::Op(op) => super::run(app, &origin, op),
		Submit::TakeSide { paths, side } => {
			for path in paths {
				super::run(app, &origin, Op::TakeConflictSide { path, side });
			}
		},
		Submit::Init(dir) => app.session.repos.init(dir),
		Submit::Clone(url, dest, depth) => {
			app.session.repos.clone_repo_with_depth(url, dest, depth);
		},
		Submit::DiscardRows => app
			.session
			.repos
			.with(&origin.root, |repo, notes| repo.apply_rows(RowAction::Discard, notes)),
		Submit::AiStage(instruction) => app.session.repos.ai_stage(&origin.root, &instruction),
		Submit::SaveAndContinue { block, after } => {
			super::editor::save_then(app, block, &origin, after);
		},
		Submit::DropConflicts { after } => {
			app.git.dialog.conflicts_dropped = true;
			run_after_unsaved(app, &origin, after);
		},
		Submit::ReloadFromDisk { block } => super::editor::reload_from_disk(app, block),
		Submit::TrustRepo { dir, path, open_block } => {
			app.session.repos.trust_repository(&dir, path, open_block);
		},
		Submit::AuthOp { op, auth } => {
			app.session.repos.run_with_auth(&origin.root, op, auth);
		},
	}
	app.render();
}

/// Discards dirty inline edits and runs the pending navigation/checkout.
fn dont_save(app: &mut Tern) {
	let Some(origin) = app.git.dialog.origin.clone() else {
		return;
	};
	let Some(Form::UnsavedChanges { block, after, .. }) = app.git.dialog.form.clone() else {
		return;
	};
	close(app);
	super::editor::discard_edits(app, block);
	run_after_unsaved(app, &origin, after);
	app.render();
}

/// Forces overwriting the externally modified file on disk with the inline
/// buffer.
fn overwrite_disk(app: &mut Tern) {
	let Some(Form::ExternalModified { block, .. }) = app.git.dialog.form.clone() else {
		return;
	};
	close(app);
	super::editor::save(app, block, true);
	app.render();
}

/// Executes `after` once dirty inline edits were saved or discarded.
pub(super) fn run_after_unsaved(app: &mut Tern, origin: &Origin, after: AfterUnsaved) {
	match after {
		AfterUnsaved::CloseFile => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.close_file());
		},
		AfterUnsaved::OpenFile { request, mode } => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.open_file(request, mode));
		},
		AfterUnsaved::SetMode(mode) => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.set_mode(mode));
			if mode != OpenMode::History {
				let file = mode == OpenMode::File;
				if app.session.settings.git.diff_file_view != file {
					app.session.settings.git.diff_file_view = file;
					app.session.save_settings();
				}
			}
		},
		AfterUnsaved::StepFile { delta, last } => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.step_file(delta, last);
			});
		},
		AfterUnsaved::ToggleScope => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.toggle_scope());
		},
		AfterUnsaved::RunOp(op) => super::run(app, origin, op),
		AfterUnsaved::Pull(mode) => {
			app.session.repos.pull(&origin.root, mode);
		},
		AfterUnsaved::PullAndRetryPush { block, mode, op } => {
			super::prompt::start_pull_and_retry(app, block, origin, mode, op);
		},
		AfterUnsaved::CloseTarget(target) => {
			crate::view::guard::close(app, target);
		},
		AfterUnsaved::Travel { block, way } => {
			super::travel::go(app, block, way);
		},
		AfterUnsaved::Jump { target } => {
			if origin.block.is_none() {
				super::reveal(app, &origin.root);
			}
			app.session.repos.with(&origin.root, |repo, _| {
				repo.close_file();
				repo.jump(&target);
			});
		},
		AfterUnsaved::ShowWip => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.close_file();
				repo.select_wip();
			});
			super::changes::show(app, origin);
		},
		AfterUnsaved::OpenSubmodule { block, place, commit } => {
			super::navigate_and_inspect(app, block, &place, commit);
		},
		AfterUnsaved::GitBack { block } => super::back(app, block),
		AfterUnsaved::OpenConflict { path } => {
			if origin.block.is_none() {
				super::reveal(app, &origin.root);
			}
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.open_conflict(&path));
		},
		AfterUnsaved::JumpPinned => super::jump_pinned(app, origin),
		AfterUnsaved::Quit => crate::view::windows::quit::go_on(app),
		AfterUnsaved::InteractiveRebase { base, label } => {
			super::rebase::start_interactive(app, origin, base, label);
		},
		AfterUnsaved::InteractiveCherryPick(shas) => {
			super::rebase::start_cherry_pick(app, origin, shas);
		},
		AfterUnsaved::InteractiveRebaseBranch { source, target, target_label } => {
			super::rebase::start_interactive_branch(app, origin, &source, target, target_label);
		},
	}
}

/// Nudges the card sideways (a submit that cannot go through).
fn shake(app: &mut Tern) {
	if let Some(handle) = app.git.dialog.handle {
		stencil_kit::motion::shake(&mut app.ui, handle.card);
	}
}

/// Concise single-line summary of git's auth error for the prompt card,
/// stripping any embedded `user[:pass]@` URL credentials.
fn auth_detail_line(detail: &str) -> Option<String> {
	let line = detail
		.lines()
		.map(str::trim)
		.find(|line| !line.is_empty())?;
	let mut out = String::with_capacity(line.len());
	let mut rest = line;
	while let Some(scheme_end) = rest.find("://") {
		let prefix_end = scheme_end + 3;
		out.push_str(&rest[..prefix_end]);
		let tail = &rest[prefix_end..];
		let authority_end = tail
			.find(|c: char| c.is_whitespace() || matches!(c, '/' | '\'' | '"'))
			.unwrap_or(tail.len());
		let authority = &tail[..authority_end];
		out.push_str(
			authority
				.rfind('@')
				.map_or(authority, |at| &authority[at + 1..]),
		);
		rest = &tail[authority_end..];
	}
	out.push_str(rest);
	Some(out)
}

/// Enter submits (⌘Enter in a multi-line field), Esc cancels.
fn keydown(doc: &mut Document, ev: &mut Event) {
	let cmd = ev.mods.primary || ev.mods.secondary;
	match ev.key {
		Some(Key::Enter) if !cmd => {
			if doc.closest(ev.target, "textarea").is_some()
				|| doc.closest(ev.target, "button").is_some()
			{
				return;
			}
			ev.prevent();
			ev.stop();
			crate::view::defer(doc, submit);
		},
		_ => {},
	}
}

#[cfg(test)]
mod tests {
	use super::{
		gitea_url, github_url, hosted_url, patch_file, patch_slug, ref_name_error, repo_name,
	};

	#[test]
	fn github_and_gitea_urls_from_slugs() {
		assert_eq!(
			github_url("rust-lang/rust").as_deref(),
			Some("https://github.com/rust-lang/rust.git")
		);
		assert_eq!(
			github_url(" /owner/repo.git/ ").as_deref(),
			Some("https://github.com/owner/repo.git")
		);
		assert_eq!(github_url("owner"), None, "needs owner/repo");
		assert_eq!(github_url("owner/"), None);
		assert_eq!(github_url(""), None);
		assert_eq!(
			github_url("git@github.com:owner/repo").as_deref(),
			Some("git@github.com:owner/repo.git"),
			"full URLs pass through"
		);
		assert_eq!(
			gitea_url("gitea.example.com", "team/app").as_deref(),
			Some("https://gitea.example.com/team/app.git")
		);
		assert_eq!(
			gitea_url("http://git.local:3000/", "a/b").as_deref(),
			Some("http://git.local:3000/a/b.git")
		);
		assert_eq!(gitea_url("  ", "a/b"), None);
		assert_eq!(hosted_url("https://h", "a b/c"), None, "no spaces");
	}

	#[test]
	fn branch_names_follow_check_ref_format() {
		for ok in ["main", "feature/login", "fix-12", "v1.2.0", "user/ada/wip", "a.b"] {
			assert_eq!(ref_name_error(ok), None, "{ok}");
		}
		for bad in [
			"",
			"my branch",
			"tab\there",
			"-lead",
			"/lead",
			"trail/",
			"a//b",
			"a..b",
			"a~1",
			"a^",
			"a:b",
			"what?",
			"st*r",
			"br[",
			"back\\slash",
			"@",
			"a@{1}",
			"end.",
			".hidden",
			"x/.dot",
			"x.lock",
			"a.lock/b",
		] {
			assert!(ref_name_error(bad).is_some(), "{bad:?} should be rejected");
		}
		assert_eq!(ref_name_error("my branch").as_deref(), Some("Names can't contain spaces"));
	}

	#[test]
	fn clone_directory_names() {
		assert_eq!(repo_name("https://github.com/owner/repo.git").as_deref(), Some("repo"));
		assert_eq!(repo_name("https://github.com/owner/repo/").as_deref(), Some("repo"));
		assert_eq!(repo_name("git@github.com:owner/tool.git").as_deref(), Some("tool"));
		assert_eq!(repo_name("git@host:solo").as_deref(), Some("solo"));
		assert_eq!(repo_name("/srv/git/project/.git").as_deref(), Some("project"));
		assert_eq!(repo_name(""), None);
		assert_eq!(repo_name("git@host:"), None);
	}

	#[test]
	fn patch_file_names_slug_the_subject() {
		assert_eq!(
			patch_slug("Fix: crash when opening repo (#12)"),
			"fix-crash-when-opening-repo-12"
		);
		assert_eq!(patch_slug("  --Leading and trailing!!  "), "leading-and-trailing");
		assert_eq!(patch_slug("Ünïcode ✨ only"), "n-code-only");
		assert_eq!(patch_slug("日本語"), "");
		let long = patch_slug(&"word ".repeat(30));
		assert!(long.len() <= 52 && !long.ends_with('-'), "{long}");
		assert_eq!(patch_file("2c109ef", "Add remote form"), "2c109ef-add-remote-form.patch");
		assert_eq!(patch_file("2c109ef", "!!!"), "2c109ef.patch");
	}

	#[test]
	fn cleanup_candidates_find_merged_and_gone_and_skip_active_or_worktree_branches() {
		use stencil_git::model::{Branch, Commit, Head, Snapshot, Worktree, WorktreeKind};

		let head_oid = "a".repeat(40);
		let parent_oid = "b".repeat(40);
		let unmerged_oid = "c".repeat(40);
		let mk_branch =
			|name: &str, target: &str, current: bool, gone: bool, remote: Option<&str>| Branch {
				name: name.to_owned(),
				remote: remote.map(str::to_owned),
				target: target.to_owned(),
				upstream: None,
				ahead: 0,
				behind: 0,
				gone,
				current,
			};
		let mk_commit = |id: &str, parents: Vec<String>| Commit {
			id: id.to_owned(),
			subject: String::new(),
			summary: String::new(),
			author: String::new(),
			email: String::new(),
			time: 0,
			parents,
			refs: Vec::new(),
			local: false,
			signature: None,
			co_authors: Vec::new(),
		};
		let snap = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(head_oid.clone()) },
			commits: vec![
				mk_commit(&head_oid, vec![parent_oid.clone()]),
				mk_commit(&parent_oid, Vec::new()),
			],
			branches: vec![
				mk_branch("main", &head_oid, true, false, None),
				mk_branch("feat/merged", &parent_oid, false, false, None),
				mk_branch("feat/gone", &unmerged_oid, false, true, None),
				mk_branch("feat/active", &unmerged_oid, false, false, None),
				mk_branch("feat/in-wt", &parent_oid, false, false, None),
				mk_branch("origin/old", &parent_oid, false, true, Some("origin")),
			],
			worktrees: vec![Worktree {
				name:          String::from("wt"),
				path:          std::path::PathBuf::from("/tmp/wt"),
				branch:        Some(String::from("feat/in-wt")),
				head:          Some(parent_oid),
				changes:       0,
				diff_counts:   Default::default(),
				locked:        false,
				locked_reason: None,
				prunable:      false,
				kind:          WorktreeKind::Linked,
			}],
			..Snapshot::default()
		};
		let list = super::cleanup_candidates(&snap);
		assert_eq!(list, vec![
			super::CleanupBranch {
				name:   String::from("feat/merged"),
				reason: super::CleanupReason::Merged,
			},
			super::CleanupBranch {
				name:   String::from("feat/gone"),
				reason: super::CleanupReason::Gone,
			},
		]);
	}

	#[test]
	fn cleanup_candidates_never_include_protected_or_remote_head_branches_from_feature_branch() {
		use stencil_git::model::{Branch, Commit, Head, Snapshot};

		let feature_oid = "a".repeat(40);
		let base_oid = "b".repeat(40);
		let older_oid = "c".repeat(40);
		let mk_branch =
			|name: &str, target: &str, current: bool, gone: bool, remote: Option<&str>| Branch {
				name: name.to_owned(),
				remote: remote.map(str::to_owned),
				target: target.to_owned(),
				upstream: None,
				ahead: 0,
				behind: 0,
				gone,
				current,
			};
		let mk_commit = |id: &str, parents: Vec<String>| Commit {
			id: id.to_owned(),
			subject: String::new(),
			summary: String::new(),
			author: String::new(),
			email: String::new(),
			time: 0,
			parents,
			refs: Vec::new(),
			local: false,
			signature: None,
			co_authors: Vec::new(),
		};
		let snap = Snapshot {
			head: Head::Branch { name: String::from("feat/work"), oid: Some(feature_oid.clone()) },
			commits: vec![
				mk_commit(&feature_oid, vec![base_oid.clone()]),
				mk_commit(&base_oid, vec![older_oid.clone()]),
				mk_commit(&older_oid, Vec::new()),
			],
			branches: vec![
				mk_branch("feat/work", &feature_oid, true, false, None),
				mk_branch("main", &base_oid, false, false, None),
				mk_branch("master", &base_oid, false, false, None),
				mk_branch("develop", &base_oid, false, true, None),
				mk_branch("trunk", &base_oid, false, false, None),
				mk_branch("feat/merged", &older_oid, false, false, None),
				mk_branch("origin/HEAD", &base_oid, false, false, Some("origin")),
				mk_branch("origin/trunk", &base_oid, false, false, Some("origin")),
			],
			..Snapshot::default()
		};
		let list = super::cleanup_candidates(&snap);
		assert_eq!(list, vec![super::CleanupBranch {
			name:   String::from("feat/merged"),
			reason: super::CleanupReason::Merged,
		}]);
	}

	#[test]
	fn parse_clone_depth_handles_empty_positive_and_invalid_values() {
		assert_eq!(super::parse_clone_depth("").unwrap(), None);
		assert_eq!(super::parse_clone_depth("   ").unwrap(), None);
		assert_eq!(super::parse_clone_depth("1").unwrap(), Some(1));
		assert_eq!(super::parse_clone_depth(" 50 ").unwrap(), Some(50));
		assert!(super::parse_clone_depth("0").is_err());
		assert!(super::parse_clone_depth("-3").is_err());
		assert!(super::parse_clone_depth("abc").is_err());
	}

	#[test]
	fn submodule_edit_url_and_commit_dialogs_validate_and_emit_ops() {
		use stencil_git::{ops::Op, repos::Place};

		use crate::{session::Session, settings::Settings, view::Tern};

		let dir = tempfile::tempdir().expect("tempdir");
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let origin = super::Origin::repo(Place::local(dir.path().to_path_buf()));

		super::open(&mut app, &origin, super::Form::EditSubmoduleUrl {
			path: String::from("vendor/lib"),
			url:  String::from("https://github.com/team/lib.git"),
		});
		assert!(matches!(
			super::check(&app),
			Ok(super::Submit::Op(Op::SubmoduleEditUrl { path, url }))
				if path == "vendor/lib" && url == "https://github.com/team/lib.git"
		));
		let url_node = super::field(&app, super::F::Url).expect("url field");
		app.ui.set_input_value(url_node, "https://bad url");
		assert!(super::check(&app).is_err());
		app.ui.set_input_value(url_node, "   ");
		assert!(super::check(&app).is_err());

		super::open(&mut app, &origin, super::Form::CommitSubmodule {
			path: String::from("vendor/lib"),
		});
		assert!(super::check(&app).is_err(), "empty commit message rejected");
		let msg_node = super::field(&app, super::F::Message).expect("message field");
		app.ui.set_input_value(msg_node, "Bump vendor/lib");
		assert!(matches!(
			super::check(&app),
			Ok(super::Submit::Op(Op::SubmoduleCommit { path, message }))
				if path == "vendor/lib" && message == "Bump vendor/lib"
		));
	}
}

//! The repository as the UI sees it: plain data read by [`crate::read`],
//! diffed by [`crate::diff`] and mutated through [`crate::ops::Op`].
//!
//! Paths are repository-relative with `/` separators; object ids are full
//! 40-hex strings ([`Oid`]); times are Unix seconds.

use serde::{Deserialize, Serialize};
use stencil_hash::HashSet;
use stencil_i18n::tr;

/// A full hex object id.
pub type Oid = String;

/// Everything the graph, sidebar and status views show for one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
	/// The worktree root.
	pub path:             std::path::PathBuf,
	/// The worktree directory name.
	pub name:             String,
	/// What `HEAD` points at.
	pub head:             Head,
	/// Local branches, then remote-tracking branches, each sorted by name.
	pub branches:         Vec<Branch>,
	/// Configured remotes, sorted by name.
	pub remotes:          Vec<Remote>,
	/// Tags, sorted by name.
	pub tags:             Vec<Tag>,
	/// Stash entries, newest (`stash@{0}`) first.
	pub stashes:          Vec<Stash>,
	/// The repository's other working trees: linked worktrees (not the one
	/// this snapshot reads), then its ovnfs checkouts by name.
	pub worktrees:        Vec<Worktree>,
	/// Submodules from `git submodule status`.
	pub submodules:       Vec<Submodule>,
	/// History in `--date-order` (children before parents), newest first.
	pub commits:          Vec<Commit>,
	/// Lanes for [`Self::commits`], row for row.
	pub layout:           crate::graph::Layout,
	/// Index and worktree status.
	pub working:          Working,
	/// The history walk stopped at `limit` with older commits left.
	pub has_more:         bool,
	/// The commit count the walk was asked for.
	pub limit:            usize,
	/// Digest of every ref and its upstream, `HEAD`, the stash and the
	/// worktree list: equal digests mean history is unchanged and only
	/// status needs re-reading.
	pub refs_sig:         u64,
	/// An operation git is in the middle of (merge, rebase, …).
	pub operation:        Option<Operation>,
	/// A cached or history-only preview. Status may be missing or stale;
	/// mutations wait for the complete snapshot.
	pub provisional:      bool,
	/// Whether the repository's `commit.gpgsign` config is enabled.
	#[serde(default)]
	pub commit_gpgsign:   bool,
	/// Pre-populated commit `(subject, body)` from a pending merge/squash
	/// message or `commit.template`, with comment lines stripped.
	#[serde(default)]
	pub commit_template:  Option<(String, String)>,
	/// The repository is a shallow clone (`.git/shallow` exists).
	#[serde(default)]
	pub shallow:          bool,
	/// Short default branch names resolved from symbolic `refs/remotes/*/HEAD`
	/// refs (e.g. `main`, `trunk`), sorted and deduplicated.
	#[serde(default)]
	pub default_branches: Vec<String>,
}

impl Snapshot {
	/// Number of unmerged paths in the working tree or active operation.
	pub fn conflict_count(&self) -> usize {
		let working = self
			.working
			.files
			.iter()
			.filter(|f| f.staged == Some(Change::Conflicted) || f.unstaged == Some(Change::Conflicted))
			.count();
		let op = self.operation.as_ref().map_or(0, |op| op.conflicts.len());
		working.max(op)
	}

	/// The synthetic WIP-slot node kind for this snapshot
	/// ([`crate::graph::wip_node_type`]).
	pub fn wip_node_type(&self) -> Option<crate::graph::WipNodeType> {
		crate::graph::wip_node_type(
			self.head.oid().is_some(),
			self.working.is_dirty(),
			self.conflict_count(),
			self.operation.is_some(),
		)
	}

	/// Compacted parent commit SHAs for the synthetic WIP-slot node:
	/// `[head_sha, incoming_sha]` for a merge conflict, `[head_sha]` for
	/// ordinary working-tree changes.
	pub fn wip_parents(&self) -> Vec<&str> {
		let Some(kind) = self.wip_node_type() else {
			return Vec::new();
		};
		let incoming = self
			.operation
			.as_ref()
			.and_then(|op| op.incoming.as_deref());
		crate::graph::wip_parents(kind, self.head.oid(), incoming)
	}

	/// Whether this repository has an unborn `HEAD` with no commits yet
	/// (for example, right after `git init`).
	pub const fn is_unborn(&self) -> bool {
		self.head.is_unborn() && self.commits.is_empty()
	}
}

/// What `HEAD` points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Head {
	/// A local branch; `oid` is `None` while the branch is unborn (a fresh
	/// repository without commits).
	Branch {
		/// Short branch name (`main`).
		name: String,
		/// Its commit.
		oid:  Option<Oid>,
	},
	/// A detached commit.
	Detached {
		/// The commit.
		oid: Oid,
	},
}

impl Default for Head {
	fn default() -> Self {
		Self::Branch { name: String::from("main"), oid: None }
	}
}

impl Head {
	/// The commit `HEAD` resolves to, if any.
	pub fn oid(&self) -> Option<&str> {
		match self {
			Self::Branch { oid, .. } => oid.as_deref(),
			Self::Detached { oid } => Some(oid),
		}
	}

	/// The checked-out branch's short name (`None` when detached).
	pub fn branch(&self) -> Option<&str> {
		match self {
			Self::Branch { name, .. } => Some(name),
			Self::Detached { .. } => None,
		}
	}

	/// Whether `HEAD` points to an unborn branch (no commits yet).
	pub const fn is_unborn(&self) -> bool {
		matches!(self, Self::Branch { oid: None, .. })
	}

	/// The full ref name (`refs/heads/<name>` or `"HEAD"` when detached).
	pub fn full_name(&self) -> String {
		match self {
			Self::Branch { name, .. } => format!("refs/heads/{name}"),
			Self::Detached { .. } => String::from("HEAD"),
		}
	}
}

/// A local or remote-tracking branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
	/// Short name: `feature/x` locally, `origin/feature/x` for remotes.
	pub name:     String,
	/// The remote a remote-tracking branch belongs to (`None` for locals).
	pub remote:   Option<String>,
	/// The tip commit.
	pub target:   Oid,
	/// A local branch's upstream (`origin/main`), if configured.
	pub upstream: Option<String>,
	/// Commits on this branch not on its upstream.
	pub ahead:    u32,
	/// Commits on the upstream not on this branch.
	pub behind:   u32,
	/// The upstream is configured but no longer exists (`[gone]`).
	pub gone:     bool,
	/// Checked out in this worktree.
	pub current:  bool,
}

impl Branch {
	/// The name without the remote prefix (`origin/main` → `main`).
	pub fn short(&self) -> &str {
		match &self.remote {
			Some(remote) => self
				.name
				.strip_prefix(remote.as_str())
				.and_then(|rest| rest.strip_prefix('/'))
				.unwrap_or(&self.name),
			None => &self.name,
		}
	}

	/// The full ref name (`refs/heads/<name>` or `refs/remotes/<name>`).
	pub fn full_name(&self) -> String {
		match &self.remote {
			Some(_) => format!("refs/remotes/{}", self.name),
			None => format!("refs/heads/{}", self.name),
		}
	}
}

/// A configured remote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
	/// Its name (`origin`).
	pub name:     String,
	/// `remote.<name>.url`.
	pub url:      String,
	/// `remote.<name>.pushurl`, when it differs from the fetch URL.
	pub push_url: Option<String>,
}

/// A tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
	/// Its name.
	pub name:      String,
	/// The commit it peels to.
	pub target:    Oid,
	/// An annotated tag object (else lightweight).
	pub annotated: bool,
	/// An annotated tag's message subject.
	pub subject:   Option<String>,
}

impl Tag {
	/// The full ref name (`refs/tags/<name>`).
	pub fn full_name(&self) -> String {
		format!("refs/tags/{}", self.name)
	}
}

/// A stash entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stash {
	/// `N` in `stash@{N}`.
	pub index:   usize,
	/// Its message (`WIP on main: 1a2b3c4 subject`).
	pub message: String,
	/// The stash commit.
	pub target:  Oid,
	/// The commit it was taken on (its first parent).
	pub base:    Oid,
	/// When it was taken.
	pub time:    i64,
}

/// Per-change-type counts of a working tree, rendered in strict display order
/// (`modified`, `added`, `deleted`, `renamed`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffCounts {
	/// Modified, type-changed or conflicted files.
	pub modified: usize,
	/// Added or untracked files.
	pub added:    usize,
	/// Deleted files.
	pub deleted:  usize,
	/// Renamed or copied files.
	pub renamed:  usize,
}

impl DiffCounts {
	/// Whether every count is zero.
	pub const fn is_empty(self) -> bool {
		self.modified == 0 && self.added == 0 && self.deleted == 0 && self.renamed == 0
	}

	/// Total counted files across all categories.
	pub const fn total(self) -> usize {
		self.modified + self.added + self.deleted + self.renamed
	}

	/// Categorizes every file in `working` once into modified, added, deleted
	/// or renamed.
	pub fn from_working(working: &Working) -> Self {
		let mut out = Self::default();
		for f in &working.files {
			match (f.staged, f.unstaged) {
				(Some(Change::Renamed | Change::Copied), _)
				| (_, Some(Change::Renamed | Change::Copied)) => out.renamed += 1,
				(Some(Change::Deleted), _) | (_, Some(Change::Deleted)) => out.deleted += 1,
				(Some(Change::Added), _) | (_, Some(Change::Added | Change::Untracked)) => {
					out.added += 1;
				},
				(Some(_), _) | (_, Some(_)) => out.modified += 1,
				(None, None) => {},
			}
		}
		out
	}
}

/// Another working tree of the repository: a linked worktree or an ovnfs
/// checkout ([`WorktreeKind`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
	/// A linked worktree's directory name, with as many parent directories
	/// as tell it from the repository's other worktrees of that name
	/// (`.tree/pi`, `weft/pi`); a checkout's name in ovnfs.
	pub name:          String,
	/// Its root.
	pub path:          std::path::PathBuf,
	/// The branch checked out there (`None` when detached).
	pub branch:        Option<String>,
	/// Its `HEAD` commit; a checkout's only once the repository has that
	/// commit (a snapshot fetches it).
	pub head:          Option<Oid>,
	/// Changed paths there (its WIP row shows when non-zero); 0 until
	/// the first count arrives. A checkout's are
	/// among the paths it changed since it was opened, not the edits it
	/// started with.
	pub changes:       usize,
	/// Per-change-type breakdown for [`Self::changes`].
	#[serde(default)]
	pub diff_counts:   DiffCounts,
	/// `git worktree lock`ed.
	pub locked:        bool,
	/// Optional lock reason reported by `git worktree list --porcelain`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub locked_reason: Option<String>,
	/// Worktree directory is missing on disk (`prunable`).
	#[serde(default)]
	pub prunable:      bool,
	/// What it is.
	#[serde(default)]
	pub kind:          WorktreeKind,
}

/// What a [`Worktree`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorktreeKind {
	/// A `git worktree`: it shares the repository's refs and objects.
	#[default]
	Linked,
	/// An ovnfs checkout: a copy-on-write copy of the folder with a git
	/// directory of its own, so its branch and commits are not the
	/// repository's (`crate::ovnfs`).
	Checkout,
}

/// A submodule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submodule {
	/// Path in the superproject.
	pub path:     String,
	/// The recorded or checked-out commit.
	pub oid:      Oid,
	/// State from `git submodule status`.
	pub state:    SubmoduleState,
	/// `git describe` of the checked-out commit, when known.
	pub describe: Option<String>,
	/// Configured remote URL from `.gitmodules`, when present.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub url:      Option<String>,
	/// Working tree inside the submodule has uncommitted changes.
	#[serde(default)]
	pub dirty:    bool,
	/// Submodule was newly staged in the index.
	#[serde(default)]
	pub added:    bool,
	/// Submodule working directory is missing on disk.
	#[serde(default)]
	pub deleted:  bool,
}

impl Submodule {
	/// Maps this submodule's state into the 7-state Slot-1
	/// [`crate::refs::SubmoduleStatus`].
	pub const fn detailed_status(&self) -> crate::refs::SubmoduleStatus {
		use crate::refs::SubmoduleStatus;
		if self.deleted {
			return SubmoduleStatus::DeletedFolder;
		}
		if self.added {
			return if matches!(self.state, SubmoduleState::Uninitialized) {
				SubmoduleStatus::AddedUninitialized
			} else {
				SubmoduleStatus::AddedInitialized
			};
		}
		match self.state {
			SubmoduleState::Uninitialized => SubmoduleStatus::Uninitialized,
			SubmoduleState::Conflicted => SubmoduleStatus::Dirty,
			SubmoduleState::Modified => SubmoduleStatus::OutOfSync,
			SubmoduleState::Current if self.dirty => SubmoduleStatus::Dirty,
			SubmoduleState::Current => SubmoduleStatus::InSync,
		}
	}
}

/// A submodule's state (`git submodule status` prefix).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubmoduleState {
	/// Checked out at the recorded commit (` `).
	Current,
	/// Not initialized (`-`).
	Uninitialized,
	/// Checked out at another commit (`+`).
	Modified,
	/// Merge conflicts (`U`).
	Conflicted,
}

/// A merge, rebase, cherry-pick or revert git stopped in the middle of.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
	/// Which operation.
	pub kind:      OperationKind,
	/// Unmerged paths.
	pub conflicts: Vec<String>,
	/// Incoming commit being merged, rebased, cherry-picked or reverted
	/// (`MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD` or `REVERT_HEAD`).
	#[serde(default)]
	pub incoming:  Option<Oid>,
}

/// The kind of an in-progress [`Operation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
	/// `MERGE_HEAD` exists.
	Merge,
	/// `rebase-merge/` or `rebase-apply/` exists.
	Rebase,
	/// `CHERRY_PICK_HEAD` exists.
	CherryPick,
	/// `REVERT_HEAD` exists.
	Revert,
}

impl OperationKind {
	/// Git subcommand and machine-readable name (`cherry-pick`).
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Merge => "merge",
			Self::Rebase => "rebase",
			Self::CherryPick => "cherry-pick",
			Self::Revert => "revert",
		}
	}

	/// The localized label for display.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		tr!(match self {
			Self::Merge => "operation.merge",
			Self::Rebase => "operation.rebase",
			Self::CherryPick => "operation.cherry-pick",
			Self::Revert => "operation.revert",
		})
	}
}

/// Cryptographic signature verification status from `git log --format=%G?`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SignatureStatus {
	/// `N`: no signature.
	#[default]
	None,
	/// `G`: valid (good) signature.
	Good,
	/// `B`: bad signature.
	Bad,
	/// `U`: good signature with unknown validity.
	GoodUnknown,
	/// `X`: good signature that has expired.
	Expired,
	/// `Y`: good signature made by an expired key.
	ExpiredKey,
	/// `R`: good signature made by a revoked key.
	RevokedKey,
	/// `E`: signature cannot be checked (for example a missing key).
	CannotCheck,
}

impl SignatureStatus {
	/// Parses git's `%G?` status code.
	pub fn parse(code: &str) -> Self {
		match code.trim() {
			"G" => Self::Good,
			"B" => Self::Bad,
			"U" => Self::GoodUnknown,
			"X" => Self::Expired,
			"Y" => Self::ExpiredKey,
			"R" => Self::RevokedKey,
			"E" => Self::CannotCheck,
			_ => Self::None,
		}
	}

	/// Whether the commit carries a signature (`%G?` != `N`).
	pub const fn is_signed(self) -> bool {
		!matches!(self, Self::None)
	}

	/// Whether verification succeeded with trusted validity (`G`).
	pub const fn is_good(self) -> bool {
		matches!(self, Self::Good)
	}

	/// Whether verification failed outright (`B` or `R`).
	pub const fn is_bad(self) -> bool {
		matches!(self, Self::Bad | Self::RevokedKey)
	}

	/// Stable lowercase name for CSS classes and structured output.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Good => "good",
			Self::Bad => "bad",
			Self::GoodUnknown => "unknown",
			Self::Expired => "expired",
			Self::ExpiredKey => "expired-key",
			Self::RevokedKey => "revoked",
			Self::CannotCheck => "cannot-check",
		}
	}
}

/// Commit signature metadata (`%G?`, `%GS`, `%GK`, `%GF`), covering both
/// GPG and SSH signatures.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
	/// Verification outcome (`%G?`).
	pub status:      SignatureStatus,
	/// Signer identity (`%GS`), when known.
	#[serde(default)]
	pub signer:      String,
	/// Key id (`%GK`), when present.
	#[serde(default)]
	pub key_id:      String,
	/// Primary key fingerprint (`%GF`: GPG fingerprint or SSH `SHA256:...`).
	#[serde(default)]
	pub fingerprint: String,
}

impl Signature {
	/// Builds a [`Signature`] from raw `git log` `%G?`, `%GS`, `%GK`, `%GF`
	/// fields; returns `None` when unsigned (`N` or empty).
	pub fn parse(status: &str, signer: &str, key_id: &str, fingerprint: &str) -> Option<Self> {
		let status = SignatureStatus::parse(status);
		status.is_signed().then(|| Self {
			status,
			signer: signer.trim().to_owned(),
			key_id: key_id.trim().to_owned(),
			fingerprint: fingerprint.trim().to_owned(),
		})
	}

	/// Whether this signature appears to be an SSH signature rather than GPG.
	pub fn is_ssh(&self) -> bool {
		self.fingerprint.starts_with("SHA256:")
			|| self.fingerprint.starts_with("MD5:")
			|| self.key_id.starts_with("SHA256:")
			|| self.key_id.starts_with("MD5:")
	}
}

/// A co-author parsed from a `Co-authored-by: Name <email>` commit trailer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CoAuthor {
	/// Display name.
	pub name:  String,
	/// Email address.
	pub email: String,
}

/// Parses `Co-authored-by: Name <email>` trailers from a commit message body,
/// preserving first-seen order and deduplicating by case-insensitive email.
pub fn parse_co_authors(body: &str) -> Vec<CoAuthor> {
	let mut out = Vec::new();
	let mut seen = stencil_hash::HashSet::default();
	for line in body.lines() {
		let trimmed = line.trim();
		let Some(prefix) = trimmed.get(..15) else {
			continue;
		};
		if !prefix.eq_ignore_ascii_case("co-authored-by:") {
			continue;
		}
		let rest = trimmed[15..].trim();
		let Some(without_end) = rest.strip_suffix('>') else {
			continue;
		};
		let Some((name_raw, email_raw)) = without_end.rsplit_once('<') else {
			continue;
		};
		let email = email_raw.trim();
		if email.is_empty() || email.contains(char::is_whitespace) {
			continue;
		}
		let name = name_raw.trim();
		let name = if name.is_empty() {
			email.split('@').next().unwrap_or(email)
		} else {
			name
		};
		if seen.insert(email.to_ascii_lowercase()) {
			out.push(CoAuthor { name: name.to_owned(), email: email.to_owned() });
		}
	}
	out
}

/// One commit of the graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
	/// Full id.
	pub id:         Oid,
	/// First line of the message.
	pub subject:    String,
	/// First non-empty body line (shown dimmed after the subject).
	pub summary:    String,
	/// Author name.
	pub author:     String,
	/// Author email.
	pub email:      String,
	/// Author time.
	pub time:       i64,
	/// Parent ids, first parent first.
	pub parents:    Vec<Oid>,
	/// Branch, tag, worktree and detached-`HEAD` labels at this commit.
	pub refs:       Vec<RefLabel>,
	/// Not reachable from any remote-tracking branch (unpushed).
	pub local:      bool,
	/// Cryptographic signature (GPG or SSH), when signed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub signature:  Option<Box<Signature>>,
	/// Co-author display names parsed from `Co-authored-by:` trailers.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub co_authors: Vec<String>,
}

impl Commit {
	/// The 7-character abbreviation.
	pub fn short(&self) -> &str {
		short(&self.id)
	}
}

/// The 7-character abbreviation of `id`.
pub fn short(id: &str) -> &str {
	id.get(..7).unwrap_or(id)
}

/// A label on a commit row.
///
/// A local branch and the remote-tracking branches of the same short name
/// at the same commit collapse into one [`RefKind::Branch`] label listing
/// the remotes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefLabel {
	/// What it labels.
	pub kind:     RefKind,
	/// Short name (a branch without its remote prefix, a tag, a worktree).
	pub name:     String,
	/// A local branch of this name points here.
	pub local:    bool,
	/// Remotes whose `<remote>/<name>` points here.
	pub remotes:  Vec<String>,
	/// The checked-out branch (or the detached `HEAD` label).
	pub head:     bool,
	/// A [`RefKind::Worktree`] label of an ovnfs checkout
	/// ([`WorktreeKind::Checkout`]), not of a linked worktree.
	#[serde(default)]
	pub checkout: bool,
}

/// The kind of a [`RefLabel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefKind {
	/// Local and/or remote-tracking branches.
	Branch,
	/// A tag.
	Tag,
	/// The `HEAD` of a linked worktree or an ovnfs checkout.
	Worktree,
	/// A detached `HEAD`.
	Head,
}

/// How a path changed on one side of the status, or in a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Change {
	/// New file.
	Added,
	/// Edited.
	Modified,
	/// Removed.
	Deleted,
	/// Moved (possibly edited); the old path is alongside.
	Renamed,
	/// Copied from another path.
	Copied,
	/// File type changed (file ↔ symlink ↔ submodule).
	TypeChanged,
	/// Unmerged.
	Conflicted,
	/// Not tracked (worktree side only).
	Untracked,
}

impl Change {
	/// The one-letter marker file rows show.
	pub const fn marker(self) -> &'static str {
		match self {
			Self::Added | Self::Untracked => "A",
			Self::Modified => "M",
			Self::Deleted => "D",
			Self::Renamed => "R",
			Self::Copied => "C",
			Self::TypeChanged => "T",
			Self::Conflicted => "!",
		}
	}

	/// Stable lowercase name for CSS classes and structured output (`added`, …).
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Added => "added",
			Self::Modified => "modified",
			Self::Deleted => "deleted",
			Self::Renamed => "renamed",
			Self::Copied => "copied",
			Self::TypeChanged => "typechange",
			Self::Conflicted => "conflicted",
			Self::Untracked => "untracked",
		}
	}

	/// The localized label for display.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		tr!(match self {
			Self::Added => "change.added",
			Self::Modified => "change.modified",
			Self::Deleted => "change.deleted",
			Self::Renamed => "change.renamed",
			Self::Copied => "change.copied",
			Self::TypeChanged => "change.type-changed",
			Self::Conflicted => "change.conflicted",
			Self::Untracked => "change.untracked",
		})
	}
}

/// One path of the status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingFile {
	/// Path.
	pub path:           String,
	/// The source of a rename or copy.
	pub old_path:       Option<String>,
	/// Index change against `HEAD`.
	pub staged:         Option<Change>,
	/// Worktree change against the index.
	pub unstaged:       Option<Change>,
	/// `(added, removed)` lines of the staged change (`None`: unchanged in
	/// the index, or binary).
	#[serde(default)]
	pub staged_stat:    Option<(u32, u32)>,
	/// `(added, removed)` lines of the unstaged change, including untracked
	/// text files. `None` when unchanged or a line count is unavailable.
	#[serde(default)]
	pub unstaged_stat:  Option<(u32, u32)>,
	/// How an unmerged path conflicts (`None` unless both sides are
	/// [`Change::Conflicted`]).
	#[serde(default)]
	pub conflict:       Option<Conflict>,
	/// What the staged change was read from (the `HEAD` and index objects,
	/// hashed): another stamp, another staged change. 0 unread (a host
	/// running an older Tern).
	#[serde(default)]
	pub staged_stamp:   u64,
	/// What the unstaged change was read from (the index object and the
	/// worktree file's size and modification time, hashed): another stamp,
	/// the file may have changed. 0 unread.
	#[serde(default)]
	pub unstaged_stamp: u64,
}

impl WorkingFile {
	/// The stamp of its change in `scope` ([`Self::staged_stamp`],
	/// [`Self::unstaged_stamp`]); 0 for a commit's or range's.
	pub const fn stamp(&self, scope: &Scope) -> u64 {
		match scope {
			Scope::Staged => self.staged_stamp,
			Scope::Unstaged => self.unstaged_stamp,
			Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => 0,
		}
	}
}

/// How an unmerged path conflicts: the status `XY` pairs `DD AU UD UA DU AA
/// UU` (every other pair is an ordinary change).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Conflict {
	/// `DD`: deleted on both sides.
	BothDeleted,
	/// `AU`: added by us.
	AddedByUs,
	/// `UD`: deleted by them.
	DeletedByThem,
	/// `UA`: added by them.
	AddedByThem,
	/// `DU`: deleted by us.
	DeletedByUs,
	/// `AA`: added on both sides.
	BothAdded,
	/// `UU`: modified on both sides.
	BothModified,
}

impl Conflict {
	/// The conflict a status `XY` pair names, `None` for ordinary pairs.
	pub const fn from_xy(xy: &[u8]) -> Option<Self> {
		Some(match xy {
			b"DD" => Self::BothDeleted,
			b"AU" => Self::AddedByUs,
			b"UD" => Self::DeletedByThem,
			b"UA" => Self::AddedByThem,
			b"DU" => Self::DeletedByUs,
			b"AA" => Self::BothAdded,
			b"UU" => Self::BothModified,
			_ => return None,
		})
	}

	/// Lowercase description (`both modified`, …), as `git status` words it.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::BothDeleted => "both deleted",
			Self::AddedByUs => "added by us",
			Self::DeletedByThem => "deleted by them",
			Self::AddedByThem => "added by them",
			Self::DeletedByUs => "deleted by us",
			Self::BothAdded => "both added",
			Self::BothModified => "both modified",
		}
	}
}

/// Index and worktree status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Working {
	/// Changed paths, sorted by path.
	pub files: Vec<WorkingFile>,
}

impl Working {
	/// Paths with index changes.
	pub fn staged(&self) -> impl Iterator<Item = &WorkingFile> {
		self.files.iter().filter(|f| f.staged.is_some())
	}

	/// Paths with worktree changes.
	pub fn unstaged(&self) -> impl Iterator<Item = &WorkingFile> {
		self.files.iter().filter(|f| f.unstaged.is_some())
	}

	/// Whether anything changed (the graph shows a WIP row).
	pub const fn is_dirty(&self) -> bool {
		!self.files.is_empty()
	}
}

/// A path changed by a commit or range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
	/// Path (the new path of a rename).
	pub path:     String,
	/// The old path of a rename or copy.
	pub old_path: Option<String>,
	/// How it changed.
	pub change:   Change,
	/// Added lines (0 for binary files).
	pub adds:     u32,
	/// Removed lines (0 for binary files).
	pub dels:     u32,
	/// Binary content.
	pub binary:   bool,
	/// What the change is (its modes and blob ids, hashed): another stamp,
	/// another change. 0 unread.
	#[serde(default)]
	pub stamp:    u64,
}

/// A commit's full metadata and changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDetail {
	/// Full id.
	pub id:              Oid,
	/// First message line.
	pub subject:         String,
	/// The rest of the message, trimmed.
	pub body:            String,
	/// Author name.
	pub author:          String,
	/// Author email.
	pub email:           String,
	/// Author time.
	pub time:            i64,
	/// Committer name.
	pub committer:       String,
	/// Committer email.
	pub committer_email: String,
	/// Commit time.
	pub commit_time:     i64,
	/// Parent ids.
	pub parents:         Vec<Oid>,
	/// Changes against the first parent (the empty tree for a root).
	pub files:           Vec<FileChange>,
	/// Every path in the commit's tree (requested with "View all files").
	pub tree:            Option<Vec<String>>,
	/// Conflict paths recorded in a merge commit's message.
	pub conflicts:       Vec<String>,
	/// Cryptographic signature (GPG or SSH), when signed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub signature:       Option<Signature>,
	/// Co-authors parsed from `Co-authored-by:` trailers in the message body.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub co_authors:      Vec<CoAuthor>,
}

/// The combined change of a commit selection.
///
/// Represents either an inclusive contiguous range (`oldest^` against `newest`,
/// `ids` empty) or an explicit non-contiguous batch of selected commits (`ids`
/// populated, newest first).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeDetail {
	/// The oldest selected commit.
	pub oldest:       Oid,
	/// The newest selected commit.
	pub newest:       Oid,
	/// Changed paths.
	pub files:        Vec<FileChange>,
	/// Exact selected ids for a non-contiguous batch (empty for contiguous
	/// ranges).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ids:          Vec<Oid>,
	/// For a non-contiguous batch, the newest selected commit that modified
	/// each path in `files` (parallel to `files`; empty for contiguous
	/// ranges).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub file_commits: Vec<Oid>,
}

/// What a review reads instead of the working tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReviewSource {
	/// Branch (or any ref) `tip` against where it forked from `base`:
	/// their merge base against `tip`, as a pull request shows it. `base`
	/// `None`: the default branch (the `origin` remote's `HEAD`, else
	/// `main` or `master`), or the tip's upstream when it is that branch.
	Branch {
		/// The branch reviewed.
		tip:  String,
		/// The branch it is compared with.
		base: Option<String>,
	},
	/// One commit against its first parent.
	Commit(Oid),
	/// Commits `oldest` through `newest` as one change: `oldest^` against
	/// `newest`.
	Range {
		/// The oldest commit.
		oldest: Oid,
		/// The newest commit.
		newest: Oid,
	},
}

/// A review source as read: the scope its files' diffs open in and the
/// files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDetail {
	/// What was asked for.
	pub source:  ReviewSource,
	/// The trees its diffs compare.
	pub scope:   Scope,
	/// The branch a branch source was compared with (`origin/main`).
	pub base:    Option<String>,
	/// Commits in it.
	pub commits: u32,
	/// Changed paths.
	pub files:   Vec<FileChange>,
}

/// Which two trees a diff compares.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scope {
	/// A commit against its first parent.
	Commit(Oid),
	/// `oldest^` against `newest`.
	Range {
		/// Oldest selected commit.
		oldest: Oid,
		/// Newest selected commit.
		newest: Oid,
	},
	/// `HEAD` against the index.
	Staged,
	/// The index against the worktree.
	Unstaged,
	/// `base` against `tip`: a branch's change since it forked (`base` is
	/// its merge base with the branch it is compared with).
	Compare {
		/// The base commit.
		base: Oid,
		/// The tip commit.
		tip:  Oid,
	},
}

/// A request for one file's diff.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DiffRequest {
	/// The path (new side).
	pub path:       String,
	/// The old path of a rename.
	pub old_path:   Option<String>,
	/// Which trees.
	pub scope:      Scope,
	/// How whitespace-only changes count.
	pub whitespace: Whitespace,
}

/// How a diff treats whitespace, cycled exact → ignore whitespace →
/// ignore formatting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Whitespace {
	/// Every byte counts.
	#[default]
	Exact,
	/// Lines are compared ignoring whitespace (`git diff -w`); rows no longer
	/// match git's view of the file, so nothing can be staged by hunk or line.
	IgnoreSpace,
	/// Exact alignment, but change blocks that only move whitespace around
	/// (indentation, line splits and joins, blank lines) or only touch import
	/// statements (Rust, TypeScript/JavaScript, Go) show as context.
	IgnoreFormatting,
}

impl Whitespace {
	/// The next mode in the cycle.
	#[must_use]
	pub const fn next(self) -> Self {
		match self {
			Self::Exact => Self::IgnoreSpace,
			Self::IgnoreSpace => Self::IgnoreFormatting,
			Self::IgnoreFormatting => Self::Exact,
		}
	}

	/// Extra `git diff` arguments for this mode.
	pub const fn diff_args(self) -> &'static [&'static str] {
		match self {
			Self::IgnoreSpace => &["--ignore-all-space"],
			Self::Exact | Self::IgnoreFormatting => &[],
		}
	}

	/// Whether rows stay 1:1 with git's diff (hunk and line staging work).
	pub const fn patchable(self) -> bool {
		!matches!(self, Self::IgnoreSpace)
	}

	/// A short label for toolbars (`Exact`, `Ignore whitespace`, …).
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		tr!(match self {
			Self::Exact => "whitespace.exact",
			Self::IgnoreSpace => "whitespace.ignore-space",
			Self::IgnoreFormatting => "whitespace.ignore-formatting",
		})
	}
}

/// A file's permission/mode change parsed from a diff header (`old mode` →
/// `new mode`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeChange {
	/// Previous octal mode (e.g. `"100644"`).
	pub old: String,
	/// New octal mode (e.g. `"100755"`).
	pub new: String,
}

/// A gitlink / submodule commit pointer change (`Subproject commit <old>` →
/// `<new>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmoduleDiff {
	/// Recorded commit before the change (`None` when newly added).
	pub old:   Option<Oid>,
	/// Recorded or checked-out commit after the change (`None` when removed).
	pub new:   Option<Oid>,
	/// The submodule worktree has uncommitted changes (`-dirty` suffix).
	pub dirty: bool,
}

/// One file's diff, aligned for side-by-side display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffDoc {
	/// What was asked for.
	pub request:     DiffRequest,
	/// Old side label (`a/path`, `HEAD`, `index`, a short id).
	pub old_label:   String,
	/// New side label.
	pub new_label:   String,
	/// Rows: `@@` separators, context, and changes paired old ↔ new.
	pub rows:        Vec<DiffRow>,
	/// Hunks in order.
	pub hunks:       Vec<Hunk>,
	/// Either side is binary (no rows).
	pub binary:      bool,
	/// Added lines.
	pub adds:        u32,
	/// Removed lines.
	pub dels:        u32,
	/// Rows are git's own diff, so hunks and lines can be staged from them
	/// (false under [`Whitespace::IgnoreSpace`] and for commit diffs).
	pub patchable:   bool,
	/// The sides as media or placeholders when either is not diffable text
	/// (an image, a binary, too large, a missing LFS object).
	pub assets:      Option<Box<crate::asset::Assets>>,
	/// File mode change (`old mode` → `new mode`), when present in the header.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mode_change: Option<ModeChange>,
	/// Submodule commit pointer change, when the diff is a gitlink change.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub submodule:   Option<SubmoduleDiff>,
}

/// One aligned row of a [`DiffDoc`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffRow {
	/// What the row shows.
	pub kind: RowKind,
	/// The old-side line (`None` on the added side of a pair, on `Hunk`
	/// rows and for pure additions).
	pub old:  Option<Line>,
	/// The new-side line.
	pub new:  Option<Line>,
}

/// The kind of a [`DiffRow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowKind {
	/// Unchanged on both sides.
	Context,
	/// A removed line paired with the added line replacing it.
	Changed,
	/// An added line with no counterpart.
	Added,
	/// A removed line with no counterpart.
	Deleted,
	/// A hunk separator (neither side has a line).
	Hunk,
}

impl DiffRow {
	/// The pick of this row's lines for line staging.
	pub fn pick(&self) -> LineSel {
		LineSel {
			old:  self.old.as_ref().map(|l| l.no),
			new:  self.new.as_ref().map(|l| l.no),
			text: self
				.new
				.as_ref()
				.or(self.old.as_ref())
				.map(|l| l.source().to_owned()),
		}
	}
}

/// One side's line in a [`DiffRow`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
	/// 1-based line number on its side.
	pub no:    u32,
	/// Text with tabs expanded to 4-column stops, without the newline.
	pub text:  String,
	/// The bounding changed byte range within `text` for paired lines
	/// (intraline).
	pub mark:  Option<(usize, usize)>,
	/// Token/word-level changed byte ranges within `text` for paired lines.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub marks: Vec<(usize, usize)>,
	/// The text with its tabs, as the patch has it, when `text` expanded
	/// any (`None`: `text` is the patch's).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub raw:   Option<Box<str>>,
}

impl Line {
	/// The line as the patch has it: tabs kept, no trailing CR.
	pub fn source(&self) -> &str {
		self.raw.as_deref().unwrap_or(&self.text)
	}

	/// Token-level intraline ranges when available, else the single bounding
	/// [`Self::mark`] span.
	pub fn effective_marks(&self) -> &[(usize, usize)] {
		if self.marks.is_empty() {
			self.mark.as_slice()
		} else {
			&self.marks
		}
	}
}

/// A hunk of a [`DiffDoc`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
	/// Index of its `RowKind::Hunk` row.
	pub row:       usize,
	/// The `@@ -a,b +c,d @@ context` line.
	pub header:    String,
	/// First old line.
	pub old_start: u32,
	/// Old line count.
	pub old_lines: u32,
	/// First new line.
	pub new_start: u32,
	/// New line count.
	pub new_lines: u32,
}

/// A changed row picked for line staging: the old and new line numbers
/// travel together so a replacement is never split.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineSel {
	/// The removed line, if any.
	pub old:  Option<u32>,
	/// The added line, if any.
	pub new:  Option<u32>,
	/// The line as it was shown (the added one, else the removed one),
	/// without its line ending: numbers alone name another line once the file
	/// changed. `None` checks nothing.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub text: Option<String>,
}

/// A revision of a file for the file view.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Rev {
	/// The worktree file.
	Worktree,
	/// The index entry.
	Index,
	/// A commit's tree.
	Commit(Oid),
}

/// A whole file at one revision, decoded for the code view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDoc {
	/// Path.
	pub path:   String,
	/// Revision.
	pub rev:    Rev,
	/// The text (empty when binary).
	#[serde(with = "crate::wire::rope")]
	pub text:   stencil_textbuf::Rope,
	/// How it is stored: encoding, byte order mark, line endings.
	#[serde(with = "crate::wire::meta")]
	pub stored: stencil_textbuf::encoding::Meta,
	/// The decode replaced invalid bytes with U+FFFD.
	pub lossy:  bool,
	/// Its size in bytes.
	pub size:   u64,
	/// Binary content.
	pub binary: bool,
	/// The versions its changes show against.
	pub bases:  FileBases,
}

/// The stored versions a whole file's changes are shown against.
///
/// As the code view's git bases take them: the index first, then `HEAD`. A
/// worktree file gets both (its unstaged changes, else its staged ones);
/// an index or commit revision gets its diff's old side as both (the
/// parent's version, or `HEAD`'s for the index); a version that does not
/// exist there is empty (every line added).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBases {
	/// Compared first (`None`: nothing to compare with).
	#[serde(with = "crate::wire::rope_opt")]
	pub index: Option<stencil_textbuf::Rope>,
	/// Compared when the text equals `index`.
	#[serde(with = "crate::wire::rope_opt")]
	pub head:  Option<stencil_textbuf::Rope>,
}

/// How `git pull` integrates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PullMode {
	/// Fetch every remote without integrating.
	FetchAll,
	/// `--ff`: fast-forward when possible, else merge.
	#[default]
	FastForward,
	/// `--ff-only`.
	FastForwardOnly,
	/// `--no-ff --no-edit`: always create a merge commit.
	Merge,
	/// `--rebase`.
	Rebase,
}

impl PullMode {
	/// Every mode in menu order.
	pub const ALL: [Self; 5] =
		[Self::FetchAll, Self::FastForward, Self::FastForwardOnly, Self::Merge, Self::Rebase];

	/// The menu label.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		tr!(match self {
			Self::FetchAll => "pull-mode.fetch-all",
			Self::FastForward => "pull-mode.fast-forward",
			Self::FastForwardOnly => "pull-mode.fast-forward-only",
			Self::Merge => "pull-mode.merge",
			Self::Rebase => "pull-mode.rebase",
		})
	}
}

/// `git reset` modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResetMode {
	/// Move `HEAD` only.
	Soft,
	/// Move `HEAD` and reset the index.
	Mixed,
	/// Move `HEAD`, reset index and worktree.
	Hard,
}

impl ResetMode {
	/// The flag name (`soft`).
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Soft => "soft",
			Self::Mixed => "mixed",
			Self::Hard => "hard",
		}
	}
}

/// `git lfs` subcommands the toolbar offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LfsOp {
	/// `git lfs checkout`.
	Checkout,
	/// `git lfs pull`.
	Pull,
	/// `git lfs push --all <remote>`.
	Push,
	/// `git lfs prune`.
	Prune,
}

impl LfsOp {
	/// Every operation in menu order.
	pub const ALL: [Self; 4] = [Self::Checkout, Self::Pull, Self::Push, Self::Prune];

	/// The subcommand name.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Checkout => "checkout",
			Self::Pull => "pull",
			Self::Push => "push",
			Self::Prune => "prune",
		}
	}
}

/// Repository preferences the settings pages show.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepoPrefs {
	/// Patterns `.gitattributes` routes through `filter=lfs`.
	pub lfs_patterns:  Vec<String>,
	/// `git lfs install` has configured the LFS filter.
	pub lfs_installed: bool,
	/// Sparse-checkout paths, one per line (`None` when sparse checkout is
	/// disabled).
	pub sparse:        Option<String>,
}

/// Whether repository-relative `path` lies outside the active sparse-checkout
/// cone listed by `git sparse-checkout list`.
pub fn is_outside_sparse_cone(sparse_list: &str, path: &str) -> bool {
	let path = path.trim_start_matches('/');
	// Root-level files are always present in Git's sparse-checkout cone mode.
	if path.is_empty() || !path.contains('/') {
		return false;
	}
	let mut any_pattern = false;
	for raw in sparse_list
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('!'))
	{
		any_pattern = true;
		let pat = raw.trim_matches('/');
		if pat.is_empty() || pat == "*" || pat == "**" {
			return false;
		}
		if path == pat
			|| path
				.strip_prefix(pat)
				.is_some_and(|rest| rest.starts_with('/'))
		{
			return false;
		}
	}
	any_pattern
}

/// One undoable change.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Record {
	/// `HEAD` (and its branch) moved.
	Head {
		/// Commit before.
		before: Oid,
		/// Commit after.
		after:  Oid,
		/// `soft`, `mixed` or `hard`.
		mode:   ResetMode,
		/// What moved it (`commit`, `merge`, …) for toasts.
		label:  String,
	},
	/// `HEAD` switched branches or detached.
	Checkout {
		/// Branch name or commit id before.
		previous: String,
		/// Branch name or commit id after.
		target:   String,
	},
	/// A branch was created (and checked out).
	BranchCreate {
		/// Its name.
		branch:   String,
		/// Its commit.
		target:   Oid,
		/// What was checked out before (branch name or commit id).
		previous: String,
	},
	/// Branches were deleted.
	BranchDelete {
		/// Each one's name and tip.
		branches:  Vec<(String, Oid)>,
		/// What those that tracked an upstream tracked, set again on undo
		/// (none in a record from an older Tern; an older one ignores them).
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		upstreams: Vec<Upstream>,
	},
	/// A branch was renamed.
	BranchRename {
		/// Old name.
		from: String,
		/// New name.
		to:   String,
	},
	/// Worktree files were discarded (backed up in a detached stash commit).
	Discard {
		/// Stash commit OID holding the discarded tracked/untracked state.
		stash: Oid,
		/// Repository-relative paths that were discarded.
		#[serde(default)]
		paths: Vec<String>,
	},
}

/// A local branch's upstream: its `branch.<name>.remote` and
/// `branch.<name>.merge`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
	/// The branch.
	pub branch: String,
	/// Its remote (`origin`; `.` for a local branch).
	pub remote: String,
	/// The ref it merges there (`refs/heads/main`).
	pub merge:  String,
}

impl Record {
	/// Toast text for undoing (`Undid commit`).
	pub fn undo_label(&self) -> String {
		self.action_label(false)
	}

	/// Toast text for redoing (`Redid commit`).
	pub fn redo_label(&self) -> String {
		self.action_label(true)
	}

	fn action_label(&self, redo: bool) -> String {
		match self {
			Self::Head { label, .. } => {
				let name = match label.as_str() {
					"amend" => tr!("record.amend"),
					"commit" => tr!("record.commit"),
					"reword" => tr!("record.reword"),
					"fast-forward" => tr!("record.fast-forward"),
					"merge" => tr!("operation.merge"),
					"rebase" => tr!("operation.rebase"),
					"cherry-pick" => tr!("operation.cherry-pick"),
					"revert" => tr!("operation.revert"),
					"reset" => tr!("record.reset"),
					"pull" => tr!("record.pull"),
					other => std::borrow::Cow::Borrowed(other),
				};
				tr!("record.head", redo = redo, name = name)
			},
			Self::Checkout { target, .. } => {
				tr!("record.checkout", redo = redo, target = short(target))
			},
			Self::BranchCreate { branch, .. } => {
				tr!("record.create-branch", redo = redo, branch = branch)
			},
			Self::BranchDelete { branches, .. } => match branches.as_slice() {
				[(branch, _)] => tr!("record.delete-branch", redo = redo, branch = branch),
				all => tr!("record.delete-branches", redo = redo, count = all.len()),
			},
			Self::BranchRename { from, to } => {
				tr!("record.rename", redo = redo, from = from, to = to)
			},
			Self::Discard { paths, .. } => match paths.as_slice() {
				[path] => tr!("record.discard-file", redo = redo, path = path),
				all => tr!("record.discard-files", redo = redo, count = all.len()),
			},
		}
	}
}

/// One side of a streamed diff (`stream`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	/// The original (base) text.
	Old,
	/// The updated (target) text.
	New,
}

/// Observable ingestion state of a streamed diff (`stream`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Progress {
	/// Complete old-side lines.
	pub old_lines:           usize,
	/// Complete new-side lines.
	pub new_lines:           usize,
	/// Leading complete lines equal on both sides.
	pub stable_common_lines: usize,
	/// The old side finished loading.
	pub old_done:            bool,
	/// The new side finished loading.
	pub new_done:            bool,
	/// Either side has a NUL in its first 8000 bytes.
	pub binary:              bool,
	/// Either side exceeds [`crate::asset::MAX_FILE_BYTES`].
	pub too_large:           bool,
}

impl Progress {
	/// Both sides finished loading.
	pub const fn done(&self) -> bool {
		self.old_done && self.new_done
	}
}

/// Lines that completed since the last update, as display text (decoded,
/// CR dropped, tabs expanded — the text of the final [`DiffDoc`]'s lines).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Update {
	/// Index of the first old line in `old_lines`.
	pub old_offset: usize,
	/// New complete old-side lines.
	pub old_lines:  Vec<String>,
	/// Index of the first new line in `new_lines`.
	pub new_offset: usize,
	/// New complete new-side lines.
	pub new_lines:  Vec<String>,
	/// State after these lines.
	pub progress:   Progress,
}

/// One tracked file's unstaged change, cut into hunks that can be staged
/// independently (AI staging judges each on its own).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHunks {
	/// The file.
	pub path:    String,
	/// Git reported binary content: no hunks, staged whole.
	pub binary:  bool,
	/// The worktree deletes the file.
	pub deleted: bool,
	/// Its hunks in order.
	pub hunks:   Vec<HunkLines>,
}

/// One hunk of a [`FileHunks`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkLines {
	/// Its changed lines as picks for line staging.
	pub lines:  Vec<LineSel>,
	/// Its removed and added lines with their `-`/`+` prefixes (no
	/// context), decoded lossily.
	pub change: String,
}

/// Prefix for Git co-author commit trailers.
const CO_AUTHOR_PREFIX: &str = "Co-authored-by:";

/// Collects up to `limit` distinct commit authors (`Name <email>`) from
/// `commits`, preserving recency order and deduplicating case-insensitively by
/// email.
pub fn recent_authors(commits: &[Commit], limit: usize) -> Vec<CoAuthor> {
	let mut seen = stencil_hash::HashSet::default();
	let mut out = Vec::new();
	for commit in commits {
		if out.len() >= limit {
			break;
		}
		let name = commit.author.trim();
		let email = commit.email.trim();
		if name.is_empty() || email.is_empty() {
			continue;
		}
		if seen.insert(email.to_ascii_lowercase()) {
			out.push(CoAuthor { name: name.to_owned(), email: email.to_owned() });
		}
	}
	out
}

/// Formats `author` as a `Co-authored-by: Name <email>` trailer line.
pub fn format_co_author_trailer(author: &CoAuthor) -> String {
	format!("{CO_AUTHOR_PREFIX} {} <{}>", author.name.trim(), author.email.trim())
}

/// Whether `body` already includes a `Co-authored-by:` trailer for `author`.
pub fn has_co_author(body: &str, author: &CoAuthor) -> bool {
	let needle = format!("<{}>", author.email.trim()).to_ascii_lowercase();
	body.lines().any(|line| {
		let trimmed = line.trim_start();
		trimmed
			.get(..CO_AUTHOR_PREFIX.len())
			.is_some_and(|prefix| prefix.eq_ignore_ascii_case(CO_AUTHOR_PREFIX))
			&& trimmed.to_ascii_lowercase().contains(&needle)
	})
}

/// Extracts an active `Co-authored-by:` query on the line containing `caret`.
///
/// Returns `(line_start, line_end, query)` (with byte offset `caret`) while the
/// user is typing a co-author trailer, stopping once `>` completes the email.
pub fn co_author_query(body: &str, caret: usize) -> Option<(usize, usize, String)> {
	let caret = body.floor_char_boundary(caret.min(body.len()));
	let line_start = body[..caret].rfind('\n').map_or(0, |i| i + 1);
	let line_end = body[caret..].find('\n').map_or(body.len(), |i| caret + i);
	let before = &body[line_start..caret];
	let trimmed = before.trim_start();
	let prefix = trimmed.get(..CO_AUTHOR_PREFIX.len())?;
	if !prefix.eq_ignore_ascii_case(CO_AUTHOR_PREFIX) {
		return None;
	}
	let rest = &trimmed[CO_AUTHOR_PREFIX.len()..];
	if rest.contains('>') {
		return None;
	}
	Some((line_start, line_end, rest.trim_start().to_owned()))
}

/// Replaces `body[line_start..line_end]` with the formatted `Co-authored-by:`
/// trailer for `author`, returning `(updated_body, new_caret_byte_offset)`.
pub fn apply_co_author_completion(
	body: &str,
	line_start: usize,
	line_end: usize,
	author: &CoAuthor,
) -> (String, usize) {
	let start = body.floor_char_boundary(line_start.min(body.len()));
	let end = body
		.floor_char_boundary(line_end.min(body.len()))
		.max(start);
	let trailer = format_co_author_trailer(author);
	let mut out = String::with_capacity(body.len() + trailer.len());
	out.push_str(&body[..start]);
	out.push_str(&trailer);
	let new_caret = out.len();
	out.push_str(&body[end..]);
	(out, new_caret)
}

/// Appends a `Co-authored-by:` trailer for `author` to `body` (no-op if already
/// present), keeping trailers grouped at the foot of the message.
pub fn append_co_author_trailer(body: &str, author: &CoAuthor) -> String {
	if has_co_author(body, author) {
		return body.to_owned();
	}
	let trailer = format_co_author_trailer(author);
	let trimmed = body.trim_end();
	if trimmed.is_empty() {
		return trailer;
	}
	let ends_with_co_author = trimmed.lines().last().is_some_and(|line| {
		line
			.trim_start()
			.get(..CO_AUTHOR_PREFIX.len())
			.is_some_and(|prefix| prefix.eq_ignore_ascii_case(CO_AUTHOR_PREFIX))
	});
	if ends_with_co_author {
		format!("{trimmed}\n{trailer}")
	} else {
		format!("{trimmed}\n\n{trailer}")
	}
}

/// A repository git refused to open or read because of `safe.directory`
/// ownership checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntrustedRepo {
	/// The directory git named in its dubious-ownership refusal (or the
	/// looked-up path as fallback).
	pub path:    std::path::PathBuf,
	/// Git's refusal message.
	pub message: String,
}

/// Detects git's `dubious ownership in repository` / `safe.directory` refusal.
///
/// Inspects `stderr` and returns a structured [`UntrustedRepo`] naming the
/// directory git rejected, falling back to `fallback` when no path can be
/// parsed.
pub fn detect_untrusted_repo(stderr: &str, fallback: &std::path::Path) -> Option<UntrustedRepo> {
	let lower = stderr.to_ascii_lowercase();
	if !lower.contains("dubious ownership in repository") && !lower.contains("safe.directory") {
		return None;
	}
	let path = parse_dubious_ownership_path(stderr).unwrap_or_else(|| fallback.to_path_buf());
	Some(UntrustedRepo { path, message: stderr.trim().to_owned() })
}

/// Whether `path` is a concrete, non-wildcard, option-safe directory path
/// extracted from git's dubious-ownership stderr (rejects `*`, option-like
/// `-...` strings, relative paths, and NUL or control characters).
pub fn is_valid_safe_directory_path(path: &std::path::Path) -> bool {
	let Some(raw) = path.to_str() else {
		return false;
	};
	let trimmed = raw.trim();
	if trimmed.is_empty()
		|| trimmed == "*"
		|| trimmed.starts_with('-')
		|| raw.chars().any(|c| c == '\0' || c.is_control())
	{
		return false;
	}
	path.is_absolute() || raw.starts_with('/')
}

/// Extracts the repository path from git's dubious-ownership stderr message.
pub fn parse_dubious_ownership_path(stderr: &str) -> Option<std::path::PathBuf> {
	let lower = stderr.to_ascii_lowercase();
	if let Some(at) = lower.find("dubious ownership in repository at ") {
		let rest = &stderr[at + "dubious ownership in repository at ".len()..];
		if let Some(path) = extract_quoted_or_line(rest) {
			let candidate = std::path::PathBuf::from(path);
			if is_valid_safe_directory_path(&candidate) {
				return Some(candidate);
			}
		}
	}
	if let Some(at) = lower.find("safe.directory ") {
		let rest = &stderr[at + "safe.directory ".len()..];
		if let Some(path) = extract_quoted_or_line(rest) {
			let candidate = std::path::PathBuf::from(path);
			if is_valid_safe_directory_path(&candidate) {
				return Some(candidate);
			}
		}
	}
	None
}

/// Reads a single- or double-quoted path at the start of `text`, or the rest
/// of the line when unquoted.
fn extract_quoted_or_line(text: &str) -> Option<&str> {
	let trimmed = text.trim_start();
	for quote in ['\'', '"'] {
		if let Some(rest) = trimmed.strip_prefix(quote) {
			let line = rest.lines().next().unwrap_or(rest);
			let clause = line
				.find(" To add an exception")
				.map_or(line, |at| &line[..at]);
			let end = clause.rfind(quote)?;
			let path = clause[..end].trim();
			return (!path.is_empty()).then_some(path);
		}
	}
	let line = trimmed
		.lines()
		.next()
		.unwrap_or("")
		.trim()
		.trim_end_matches('.');
	(!line.is_empty()).then_some(line)
}

/// Per-repository commit-graph ref visibility and pinned-branch state.
///
/// Soloing overrides hiding: when any ref or remote is soloed (or
/// [`Self::smart_branches`] is active), only the soloed set enters the graph
/// rev-walk; otherwise every non-hidden ref enters it. The currently
/// checked-out branch is never hidden by type or folder exclusion.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefVisibility {
	/// Hide local branches (`refs/heads/*`), except the checked-out branch.
	pub exclude_heads:           bool,
	/// Hide all remote-tracking branches (`refs/remotes/*`).
	pub exclude_remotes:         bool,
	/// Hide all tags (`refs/tags/*`).
	pub exclude_tags:            bool,
	/// Explicitly hidden full ref names (`refs/heads/…`, `refs/remotes/…`,
	/// `refs/tags/…`).
	pub exclude_refs:            Vec<String>,
	/// Explicitly hidden remote names (`origin`, …).
	pub exclude_remotes_by_name: Vec<String>,
	/// Explicitly soloed full ref names.
	pub solo_refs:               Vec<String>,
	/// Explicitly soloed remote names.
	pub solo_remotes:            Vec<String>,
	/// Auto-solo `HEAD`, the default branch (`main`/`master`) and recently
	/// checked-out/active branches.
	pub smart_branches:          bool,
	/// Full ref name pinned to column 0 (`refs/heads/main`,
	/// `refs/remotes/origin/main`, …).
	pub pinned_branch:           Option<String>,
}

impl RefVisibility {
	/// Soloing overrides hiding in the graph rev-walk:
	/// `is_soloing ? is_soloed : !is_hidden`.
	pub const fn ref_visible(is_soloing: bool, is_soloed: bool, is_hidden: bool) -> bool {
		if is_soloing { is_soloed } else { !is_hidden }
	}

	/// Whether solo mode is active (explicitly soloed refs/remotes or Smart
	/// Branches).
	pub const fn is_soloing(&self) -> bool {
		self.smart_branches || !self.solo_refs.is_empty() || !self.solo_remotes.is_empty()
	}

	/// Whether any visibility filter (hiding, soloing or Smart Branches) is
	/// active.
	pub const fn is_filtered(&self) -> bool {
		self.is_soloing()
			|| self.exclude_heads
			|| self.exclude_remotes
			|| self.exclude_tags
			|| !self.exclude_refs.is_empty()
			|| !self.exclude_remotes_by_name.is_empty()
	}

	/// Whether a filter or a pinned branch is active.
	pub const fn is_active(&self) -> bool {
		self.is_filtered() || self.pinned_branch.is_some()
	}

	/// Whether every field is at its default (nothing hidden, soloed or pinned).
	pub const fn is_default(&self) -> bool {
		!self.is_active()
	}

	/// Whether `full_name` (or its `remote`) is explicitly soloed.
	pub fn is_ref_soloed(&self, full_name: &str, remote: Option<&str>) -> bool {
		self.solo_refs.iter().any(|r| r == full_name)
			|| remote.is_some_and(|rem| self.solo_remotes.iter().any(|r| r == rem))
	}

	/// Whether `full_name` (or its `remote` / ref type) is hidden; the
	/// checked-out branch (`is_current_head`) is never hidden.
	pub fn is_ref_hidden(
		&self,
		full_name: &str,
		remote: Option<&str>,
		is_current_head: bool,
	) -> bool {
		if is_current_head {
			return false;
		}
		if self.exclude_refs.iter().any(|r| r == full_name) {
			return true;
		}
		if full_name.starts_with("refs/heads/") {
			return self.exclude_heads;
		}
		if full_name.starts_with("refs/remotes/") {
			return self.exclude_remotes
				|| remote.is_some_and(|rem| self.exclude_remotes_by_name.iter().any(|r| r == rem));
		}
		if full_name.starts_with("refs/tags/") {
			return self.exclude_tags;
		}
		false
	}

	/// Whether `branch` enters the graph rev-walk under this visibility state
	/// (and optional Smart Branches ref set).
	pub fn is_branch_visible(&self, branch: &Branch, smart_set: Option<&HashSet<String>>) -> bool {
		let prefix = if branch.remote.is_some() {
			"refs/remotes/"
		} else {
			"refs/heads/"
		};
		let matches_branch = |r: &String| r.strip_prefix(prefix) == Some(branch.name.as_str());
		if self.is_soloing() {
			if self.solo_refs.iter().any(matches_branch)
				|| branch
					.remote
					.as_deref()
					.is_some_and(|rem| self.solo_remotes.iter().any(|r| r == rem))
			{
				return true;
			}
			return self.smart_branches
				&& smart_set.is_some_and(|set| {
					if set.len() <= 16 {
						set.iter().any(matches_branch)
					} else {
						set.contains(&branch.full_name())
					}
				});
		}
		if branch.current {
			return true;
		}
		if let Some(rem) = branch.remote.as_deref() {
			if self.exclude_remotes || self.exclude_remotes_by_name.iter().any(|r| r == rem) {
				return false;
			}
		} else if self.exclude_heads {
			return false;
		}
		!self.exclude_refs.iter().any(matches_branch)
	}

	/// Whether `tag` enters the graph rev-walk under this visibility state.
	pub fn is_tag_visible(&self, tag: &Tag) -> bool {
		let matches_tag = |r: &String| r.strip_prefix("refs/tags/") == Some(tag.name.as_str());
		if self.is_soloing() {
			return self.solo_refs.iter().any(matches_tag);
		}
		if self.exclude_tags {
			return false;
		}
		!self.exclude_refs.iter().any(matches_tag)
	}

	/// Whether remote `remote` is hidden as a whole.
	pub fn is_remote_hidden(&self, remote: &str) -> bool {
		self.exclude_remotes || self.exclude_remotes_by_name.iter().any(|r| r == remote)
	}

	/// Whether remote `remote` is explicitly soloed.
	pub fn is_remote_soloed(&self, remote: &str) -> bool {
		self.solo_remotes.iter().any(|r| r == remote)
	}

	/// Whether `full_name` is the pinned branch.
	pub fn is_pinned(&self, full_name: &str) -> bool {
		self.pinned_branch.as_deref() == Some(full_name)
	}

	/// Short display name for [`Self::pinned_branch`].
	pub fn pinned_display_name(&self) -> Option<&str> {
		let full = self.pinned_branch.as_deref()?;
		Some(
			full
				.strip_prefix("refs/heads/")
				.or_else(|| full.strip_prefix("refs/remotes/"))
				.or_else(|| full.strip_prefix("refs/tags/"))
				.unwrap_or(full),
		)
	}

	/// Resolves [`Self::pinned_branch`] to its tip commit id in the snapshot.
	pub fn pinned_oid<'a>(
		&self,
		head: &'a Head,
		branches: &'a [Branch],
		tags: &'a [Tag],
	) -> Option<&'a str> {
		let full = self.pinned_branch.as_deref()?;
		if full == "HEAD" {
			return head.oid();
		}
		if let Some(local) = full.strip_prefix("refs/heads/")
			&& let Some(b) = branches
				.iter()
				.find(|b| b.remote.is_none() && b.name == local)
		{
			return Some(b.target.as_str());
		}
		if let Some(remote_name) = full.strip_prefix("refs/remotes/")
			&& let Some(b) = branches
				.iter()
				.find(|b| b.remote.is_some() && b.name == remote_name)
		{
			return Some(b.target.as_str());
		}
		if let Some(tag_name) = full.strip_prefix("refs/tags/")
			&& let Some(t) = tags.iter().find(|t| t.name == tag_name)
		{
			return Some(t.target.as_str());
		}
		None
	}

	/// Toggles explicit hiding of `full_name`.
	pub fn toggle_hide_ref(&mut self, full_name: &str) {
		toggle_item(&mut self.exclude_refs, full_name);
	}

	/// Toggles explicit hiding of all `full_names` (e.g. a branch folder's
	/// non-current branches): if all are already hidden, unhides them; else
	/// hides all.
	pub fn toggle_hide_refs(&mut self, full_names: &[String]) {
		if full_names.is_empty() {
			return;
		}
		let all_hidden = full_names
			.iter()
			.all(|name| self.exclude_refs.iter().any(|r| r == name));
		if all_hidden {
			self
				.exclude_refs
				.retain(|r| !full_names.iter().any(|name| name == r));
		} else {
			for name in full_names {
				if !self.exclude_refs.iter().any(|r| r == name) {
					self.exclude_refs.push(name.clone());
				}
			}
		}
	}

	/// Toggles explicit soloing of `full_name`.
	pub fn toggle_solo_ref(&mut self, full_name: &str) {
		self.smart_branches = false;
		toggle_item(&mut self.solo_refs, full_name);
	}

	/// Toggles explicit soloing of all `full_names` (folder solo): if all
	/// are already soloed, removes them; else adds all.
	pub fn toggle_solo_refs(&mut self, full_names: &[String]) {
		if full_names.is_empty() {
			return;
		}
		self.smart_branches = false;
		let all_soloed = full_names
			.iter()
			.all(|name| self.solo_refs.iter().any(|r| r == name));
		if all_soloed {
			self
				.solo_refs
				.retain(|r| !full_names.iter().any(|name| name == r));
		} else {
			for name in full_names {
				if !self.solo_refs.iter().any(|r| r == name) {
					self.solo_refs.push(name.clone());
				}
			}
		}
	}

	/// Toggles hiding of all branches on `remote`.
	pub fn toggle_hide_remote(&mut self, remote: &str) {
		toggle_item(&mut self.exclude_remotes_by_name, remote);
	}

	/// Toggles soloing of all branches on `remote`.
	pub fn toggle_solo_remote(&mut self, remote: &str) {
		self.smart_branches = false;
		toggle_item(&mut self.solo_remotes, remote);
	}

	/// Pins `full_name` to column 0, or unpins it when already pinned.
	pub fn toggle_pin(&mut self, full_name: &str) {
		if self.pinned_branch.as_deref() == Some(full_name) {
			self.pinned_branch = None;
		} else {
			self.pinned_branch = Some(full_name.to_owned());
		}
	}

	/// Clears the pinned branch.
	pub fn unpin(&mut self) {
		self.pinned_branch = None;
	}

	/// Toggles Smart Branches mode; enabling it clears manual solo overrides.
	pub fn toggle_smart_branches(&mut self) {
		self.smart_branches = !self.smart_branches;
		if self.smart_branches {
			self.solo_refs.clear();
			self.solo_remotes.clear();
		}
	}

	/// Clears soloing and Smart Branches, returning to the hide filter (if any).
	pub fn clear_solo(&mut self) {
		self.solo_refs.clear();
		self.solo_remotes.clear();
		self.smart_branches = false;
	}

	/// Clears every hide, solo and Smart Branches filter while preserving
	/// [`Self::pinned_branch`].
	pub fn reset_filters(&mut self) {
		self.exclude_heads = false;
		self.exclude_remotes = false;
		self.exclude_tags = false;
		self.exclude_refs.clear();
		self.exclude_remotes_by_name.clear();
		self.solo_refs.clear();
		self.solo_remotes.clear();
		self.smart_branches = false;
	}

	/// Number of explicit solo targets (`solo_refs + solo_remotes`).
	pub const fn solo_count(&self) -> usize {
		self.solo_refs.len() + self.solo_remotes.len()
	}
}

/// Inserts `item` into `list` if absent, or removes every occurrence if
/// present.
fn toggle_item(list: &mut Vec<String>, item: &str) {
	let before = list.len();
	list.retain(|entry| entry != item);
	if list.len() == before {
		list.push(item.to_owned());
	}
}

#[cfg(test)]
mod tests {
	use std::path::{Path, PathBuf};

	use super::*;

	fn commit(author: &str, email: &str) -> Commit {
		Commit {
			id:         "0".repeat(40),
			subject:    String::new(),
			summary:    String::new(),
			author:     author.to_owned(),
			email:      email.to_owned(),
			time:       0,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	#[test]
	fn parses_all_signature_status_codes() {
		let cases = [
			("G", SignatureStatus::Good, true, true, false),
			("B", SignatureStatus::Bad, true, false, true),
			("U", SignatureStatus::GoodUnknown, true, false, false),
			("X", SignatureStatus::Expired, true, false, false),
			("Y", SignatureStatus::ExpiredKey, true, false, false),
			("R", SignatureStatus::RevokedKey, true, false, true),
			("E", SignatureStatus::CannotCheck, true, false, false),
			("N", SignatureStatus::None, false, false, false),
			("", SignatureStatus::None, false, false, false),
			("?", SignatureStatus::None, false, false, false),
		];
		for (code, expected, signed, good, bad) in cases {
			let status = SignatureStatus::parse(code);
			assert_eq!(status, expected, "code={code:?}");
			assert_eq!(status.is_signed(), signed, "signed code={code:?}");
			assert_eq!(status.is_good(), good, "good code={code:?}");
			assert_eq!(status.is_bad(), bad, "bad code={code:?}");
		}
	}

	#[test]
	fn co_author_collection_deduplicates_and_filters() {
		let commits = vec![
			commit("Ada Lovelace", "ada@example.com"),
			commit("Grace Hopper", "grace@example.com"),
			commit("Ada L.", "ADA@EXAMPLE.COM"),
			commit("", "empty@example.com"),
			commit("Alan Turing", "alan@example.com"),
		];
		let authors = recent_authors(&commits, 10);
		assert_eq!(authors, vec![
			CoAuthor { name: "Ada Lovelace".into(), email: "ada@example.com".into() },
			CoAuthor { name: "Grace Hopper".into(), email: "grace@example.com".into() },
			CoAuthor { name: "Alan Turing".into(), email: "alan@example.com".into() },
		]);
		assert_eq!(recent_authors(&commits, 2).len(), 2);

		assert_eq!(
			format_co_author_trailer(&authors[0]),
			"Co-authored-by: Ada Lovelace <ada@example.com>"
		);
	}

	#[test]
	fn co_author_query_completion_and_append() {
		let ada = CoAuthor { name: "Ada Lovelace".into(), email: "ada@example.com".into() };
		let grace = CoAuthor { name: "Grace Hopper".into(), email: "grace@example.com".into() };

		let body = "Explain why.\n\nCo-authored-by: ad";
		assert_eq!(co_author_query(body, body.len()), Some((14, body.len(), String::from("ad"))));
		let (done, caret) = apply_co_author_completion(body, 14, body.len(), &ada);
		assert_eq!(done, "Explain why.\n\nCo-authored-by: Ada Lovelace <ada@example.com>");
		assert_eq!(caret, done.len());
		assert_eq!(co_author_query(&done, done.len()), None);

		let appended = append_co_author_trailer(&done, &grace);
		assert_eq!(
			appended,
			"Explain why.\n\nCo-authored-by: Ada Lovelace <ada@example.com>\nCo-authored-by: Grace \
			 Hopper <grace@example.com>"
		);
		assert_eq!(append_co_author_trailer(&appended, &ada), appended);
		assert_eq!(
			append_co_author_trailer("", &ada),
			"Co-authored-by: Ada Lovelace <ada@example.com>"
		);
	}

	#[test]
	fn parses_gpg_and_ssh_signatures() {
		assert_eq!(Signature::parse("N", "", "", ""), None);
		let gpg = Signature::parse(
			"G",
			"Ada Lovelace <ada@example.com>",
			"4AEE18F83AFDEB23",
			"E83426EB949B29148896DF5FD1E6F5E4",
		)
		.expect("signed");
		assert_eq!(gpg.status, SignatureStatus::Good);
		assert_eq!(gpg.signer, "Ada Lovelace <ada@example.com>");
		assert_eq!(gpg.key_id, "4AEE18F83AFDEB23");
		assert!(!gpg.is_ssh());

		let ssh = Signature::parse(
			"G",
			"grace@example.com",
			"SHA256:abcdef1234567890",
			"SHA256:abcdef1234567890",
		)
		.expect("ssh signed");
		assert!(ssh.is_ssh());
		assert_eq!(ssh.status, SignatureStatus::Good);
	}

	#[test]
	fn parses_co_authored_by_trailers() {
		let body = "\
Implemented the new parser.

Signed-off-by: Main Author <main@example.com>
Co-authored-by: Ada Lovelace <ada@example.com>
co-authored-by: Grace Hopper <grace@example.com>
Co-Authored-By: Ada Duplicate <ADA@example.com>
Co-authored-by: Malformed Line Without Email
Co-authored-by: Bad Email <not valid>
Co-authored-by: <solo@example.com>
";
		let co = parse_co_authors(body);
		assert_eq!(co, vec![
			CoAuthor { name: "Ada Lovelace".into(), email: "ada@example.com".into() },
			CoAuthor { name: "Grace Hopper".into(), email: "grace@example.com".into() },
			CoAuthor { name: "solo".into(), email: "solo@example.com".into() },
		]);
	}

	#[test]
	fn detects_dubious_ownership_and_extracts_path() {
		let stderr = "fatal: detected dubious ownership in repository at '/home/me/src/repo'\nTo \
		              add an exception for this directory, call:\n\n\tgit config --global --add \
		              safe.directory /home/me/src/repo\n";
		let info = detect_untrusted_repo(stderr, Path::new("/fallback")).expect("untrusted");
		assert_eq!(info.path, PathBuf::from("/home/me/src/repo"));

		// Paths with spaces in single quotes on a flattened one-line refusal.
		let spaced = "detected dubious ownership in repository at '/Users/me/My Project' To add an \
		              exception for this directory, call: git config --global --add safe.directory \
		              /Users/me/My Project";
		let info = detect_untrusted_repo(spaced, Path::new("/fallback")).expect("untrusted");
		assert_eq!(info.path, PathBuf::from("/Users/me/My Project"));

		// Paths containing apostrophes / single quotes must not truncate.
		let apostrophe_multi = "fatal: detected dubious ownership in repository at \
		                        '/Users/o'connor/repo'\nTo add an exception for this directory, \
		                        call:\n\n\tgit config --global --add safe.directory \
		                        /Users/o'connor/repo\n";
		let info =
			detect_untrusted_repo(apostrophe_multi, Path::new("/fallback")).expect("untrusted");
		assert_eq!(info.path, PathBuf::from("/Users/o'connor/repo"));

		let apostrophe_flat = "detected dubious ownership in repository at '/Users/o'connor/My \
		                       Repo' To add an exception for this directory, call: git config \
		                       --global --add safe.directory '/Users/o'connor/My Repo'";
		let info = detect_untrusted_repo(apostrophe_flat, Path::new("/fallback")).expect("untrusted");
		assert_eq!(info.path, PathBuf::from("/Users/o'connor/My Repo"));

		// Windows MSYS paths (leading slash) are accepted as valid safe.directory
		// paths.
		assert!(is_valid_safe_directory_path(Path::new("/c/Users/me/repo")));

		// Safe-directory hint only (no quoted "at '...'").
		let hint_only = "git config --global --add safe.directory /srv/repos/app\n";
		let info = detect_untrusted_repo(hint_only, Path::new("/fallback")).expect("untrusted");
		assert_eq!(info.path, PathBuf::from("/srv/repos/app"));

		// Wildcards, relative paths, option-like flags, and control chars are
		// rejected.
		assert_eq!(parse_dubious_ownership_path("git config --global --add safe.directory *"), None);
		assert_eq!(
			parse_dubious_ownership_path("git config --global --add safe.directory relative/path"),
			None
		);
		assert_eq!(
			parse_dubious_ownership_path("git config --global --add safe.directory --unset-all"),
			None
		);
		assert_eq!(
			parse_dubious_ownership_path("dubious ownership in repository at '/srv/a\nb'"),
			None
		);

		// Unrelated errors return None.
		assert_eq!(detect_untrusted_repo("fatal: not a git repository", Path::new("/x")), None);
	}

	#[test]
	fn snapshot_reports_unborn_head() {
		let mut snap = Snapshot::default();
		assert!(snap.head.is_unborn());
		assert!(snap.is_unborn());
		snap.head = Head::Branch { name: String::from("main"), oid: Some("a".repeat(40)) };
		assert!(!snap.head.is_unborn());
		assert!(!snap.is_unborn());
	}
}

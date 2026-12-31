//! Git preferences: what Preferences › Git edits and the git block views
//! restore.
//!
//! Covers the git, identity (profiles), SSH, signing, external editor,
//! notification, encoding and AI settings plus the layout the git
//! views keep (graph columns, inspector width, diff modes, path tree, folded
//! Refs sections). Tern persists them inside its own settings file (under
//! `git`); every field defaults when absent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use stencil_settings::settings;

use crate::{
	Encoding, GitConfig, Identity, Ssh,
	ai::{Ai, AiPrompts},
	graph::{DEFAULT_COLUMN_ORDER, GraphColumn, normalize_column_order},
	model::{PullMode, RefVisibility, Whitespace},
};

/// Visual density of the commit graph's lanes and commit nodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphDensity {
	/// Spacious lanes (`18px` pitch), `16px` node avatars (`20px` outer), `2px`
	/// lines, `10px` merge nodes and `24px` edge gutters.
	#[default]
	Rich,
	/// Tight lanes (`10px` pitch), `10px` compact nodes, `1px` lines and
	/// `10px` edge gutters.
	Compact,
}

impl GraphDensity {
	/// Switches between [`Self::Rich`] and [`Self::Compact`].
	pub const fn toggle(self) -> Self {
		match self {
			Self::Rich => Self::Compact,
			Self::Compact => Self::Rich,
		}
	}
}

/// The smallest initial history depth (Preferences › Git).
pub const MIN_INITIAL_COMMITS: usize = 200;

/// How changed file lists render their rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileListMode {
	/// File name with dim directory beside it.
	#[default]
	Path,
	/// Full repository-relative path in one line.
	FullPath,
	/// Collapsible directory tree.
	Tree,
}

/// Where a git block's detail/inspector panel docks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectorDock {
	/// Docked to the right of the commit graph.
	#[default]
	Right,
	/// Docked below the commit graph.
	Bottom,
}

/// A named commit identity (Preferences › Git › Profiles).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
	/// Profile name shown in the selector; unique.
	pub name:     String,
	/// Author and committer used while this profile is selected.
	pub identity: Identity,
}

/// How commit timestamps format in the graph's date column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DateFormat {
	/// Relative time (`5m ago`, `2h ago`, `3d ago`).
	Relative,
	/// Compact date (`14:07` today, `Mar 4` this year, `Mar 4, 2024` before).
	#[default]
	Short,
	/// ISO 8601 (`2026-03-04 14:07`).
	Iso,
	/// User-supplied custom pattern ([`GitSettings::date_format_custom`]).
	Custom,
}

/// Default visible commit graph columns (`Author` and `Changes` default to
/// hidden).
pub fn default_visible_columns() -> Vec<GraphColumn> {
	vec![
		GraphColumn::Ref,
		GraphColumn::Graph,
		GraphColumn::Message,
		GraphColumn::Datetime,
		GraphColumn::Sha,
	]
}

/// Deduplicates `raw` preserving order and guarantees at least one visible
/// column (falling back to `[GraphColumn::Message]`).
fn normalize_visible_columns(raw: Vec<GraphColumn>) -> Vec<GraphColumn> {
	let mut out = Vec::with_capacity(raw.len());
	for col in raw {
		if !out.contains(&col) {
			out.push(col);
		}
	}
	if out.is_empty() {
		out.push(GraphColumn::Message);
	}
	out
}

/// Every persisted git preference and piece of restored git view state.
#[settings]
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GitSettings {
	// Fetching and history.
	/// Background fetch interval in minutes (0 disables auto-fetch).
	pub auto_fetch_minutes:  u16 = 5,
	/// `fetch --prune` stale remote-tracking branches.
	pub auto_prune:          bool = true,
	/// After each auto-fetch, fast-forward checkouts' default branch to
	/// their remote's when nothing can be lost (`fastforward`).
	pub fast_forward_default: bool = false,
	/// Branch name for new repositories.
	pub default_branch_name: String = String::from("main"),
	/// How the toolbar's Pull button integrates.
	pub pull_mode:           PullMode = PullMode::FastForward,
	/// Initial history depth (at least [`MIN_INITIAL_COMMITS`]).
	pub initial_commits:     usize = 500,
	/// Load older history while scrolling near the bottom.
	pub lazy_load_commits:    bool = true,
	/// Automatically stash uncommitted changes before pull, checkout, merge,
	/// rebase, cherry-pick, revert and squash, then pop them afterward.
	pub auto_stash:           bool = true,
	/// Stash uncommitted worktree changes before interactive rebase and pop
	/// afterwards.
	pub auto_stash_on_rebase: bool = true,

	// Profiles.
	/// Commit identities.
	pub profiles: Vec<Profile>,
	/// The selected [`Profile::name`]; `None` uses git's own configuration.
	pub profile:  Option<String>,

	// SSH.
	/// Use the system SSH agent and `~/.ssh/config`.
	pub use_local_ssh_agent: bool = true,
	/// Private key path used when not using the agent.
	pub ssh_private_key:     String,
	/// Public key path (the one "Copy public key" reads).
	pub ssh_public_key:      String,

	// External tools.
	/// Editor command (`code --wait`); empty: the system handler.
	pub external_editor:         String,
	/// External diff tool name (`meld`, `opendiff`) or command line; empty uses
	/// `git difftool`.
	pub external_diff_tool:      String,
	/// External 3-way merge tool command (`meld $LOCAL $BASE $REMOTE -o $MERGED`
	/// or a tool name); empty uses `git mergetool`.
	pub external_merge_tool:     String,
	/// Remove `<file>.orig` backups after an external merge tool resolves a file.
	pub delete_orig_after_merge: bool = true,

	// Commit signing.
	/// `gpg.program`.
	pub gpg_program:             String = String::from("gpg"),
	/// Signing key id (empty: git's default key).
	pub gpg_key_id:              String,
	/// `commit -S` by default.
	pub sign_commits_by_default: bool,
	/// `tag -s` by default.
	pub sign_tags_by_default:    bool,

	// Notifications.
	/// Note when an operation succeeds.
	pub notify_operation_success: bool = true,
	/// Note when an operation fails.
	pub notify_operation_failure: bool = true,

	// Executable.
	/// Run [`Self::git_executable`] instead of `git` from `PATH`.
	pub use_git_executable: bool,
	/// Custom git executable.
	pub git_executable:     String = String::from("git"),

	// Graph columns.
	/// Commit-graph lane and node density (`rich` or `compact`).
	pub graph_density:      GraphDensity = GraphDensity::Rich,
	/// Collapse the graph Author column to circular avatars only.
	pub author_avatar_only: bool,
	/// How commit dates format in the graph.
	pub date_format:        DateFormat = DateFormat::Short,
	/// Custom date format pattern when [`Self::date_format`] is
	/// [`DateFormat::Custom`].
	pub date_format_custom: String = String::from("YYYY-MM-DD HH:mm"),

	// Repository defaults.
	/// Blob text encoding for diffs and the file view.
	pub encoding: Encoding = Encoding::Utf8,

	// Layout and restored view state.
	/// Refs tab sections folded by a click on their title, by kind key
	/// (`tags`, `remotes`, …).
	pub sidebar_folded:           Vec<String>,
	/// Refs tab collapsed folder and remote keys, persisted per repository
	/// (`host:path` → sorted keys like `b:feature`, `r:origin`).
	pub refs_collapsed_folders:   BTreeMap<String, Vec<String>>,
	/// Refs tab sections explicitly hidden via the section header menu
	/// (`remotes`, `tags`, …; `branches` is always shown).
	pub refs_hidden_sections:     Vec<String>,
	/// Refs tab optional sections explicitly shown even when empty
	/// (`tags`, `stashes`, `worktrees`, `submodules`).
	pub refs_shown_sections:      Vec<String>,
	/// Automatically hide empty optional sections in the Refs tab.
	pub refs_hide_empty_sections: bool = true,
	/// Left-to-right order of the seven graph columns.
	pub graph_columns_order:      Vec<GraphColumn> = DEFAULT_COLUMN_ORDER.to_vec(),
	/// Visible commit graph columns (`Author` and `Changes` default to hidden).
	pub graph_columns_visible:    Vec<GraphColumn> = default_visible_columns(),
	/// Graph branch/tag column width, px.
	pub ref_column_width:      f32 = 180.0,
	/// Graph lanes column width, px; `None` sizes it to the lane count.
	pub graph_column_width:    Option<f32>,
	/// Graph message column width, px; `None` auto-fits (flex-shrinks down to
	/// its minimum width).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub message_column_width:  Option<f32>,
	/// Graph author column width, px.
	pub author_column_width:   f32 = 150.0,
	/// Graph changes column width, px.
	pub changes_column_width:  f32 = 140.0,
	/// Graph date column width, px.
	pub date_column_width:     f32 = 96.0,
	/// Graph SHA column width, px.
	pub sha_column_width:      f32 = 78.0,
	/// Commit inspector width, px.
	pub inspector_width:      f32 = 360.0,
	/// Commit inspector height when docked at the bottom, px.
	pub inspector_height:     f32 = 340.0,
	/// Where the commit inspector docks (right or bottom).
	pub inspector_dock:       InspectorDock = InspectorDock::Right,
	/// Show text labels beside git toolbar action icons.
	pub show_toolbar_labels:  bool,
	/// Side-by-side diff (else unified).
	pub diff_split:             bool,
	/// Show all unchanged lines inline in unified diff (full-file inline diff,
	/// else hunk view with folded gaps).
	pub diff_full_context:      bool,
	/// Syntax highlighting in diff views.
	pub diff_syntax_highlight:  bool = true,
	/// Show the whole file instead of the diff hunks.
	pub diff_file_view:         bool,
	/// Wrap long diff lines instead of scrolling them sideways.
	pub diff_wrap:            bool,
	/// On a phone: wrap long diff lines (on by default: a phone's column
	/// is too narrow to scroll lines sideways).
	pub phone_diff_wrap:      bool = true,
	/// On a phone: side-by-side diffs (off by default: two columns crush
	/// the code in portrait).
	pub phone_diff_split:     bool,
	/// A picture changed on both sides shows its old and new side by side
	/// (else one over the other under a before/after slider).
	pub diff_image_split:     bool,
	/// A Markdown file's diff shows both sides rendered, the changed blocks
	/// and words marked (else the source lines).
	pub diff_markdown_rendered: bool,
	/// Show inline git blame annotations in the diff / file / history surface.
	pub diff_blame:           bool,
	/// How diffs treat whitespace (exact → ignore whitespace → ignore
	/// formatting).
	pub diff_whitespace:      Whitespace = Whitespace::Exact,
	/// File lists as a directory tree (else flat paths).
	pub path_tree:            bool,
	/// Per-repository commit-graph ref visibility and pinned-branch state,
	/// keyed by repository root.
	pub repo_visibility:      BTreeMap<String, RefVisibility>,
	/// In flat file-list mode, show the full relative path in one span.
	pub file_full_path:       bool,
	/// Sort flat file lists by file name (basename) instead of full path.
	pub file_sort_by_name:    bool,
	/// Working-tree sections folded by clicking their header (`unstaged`, `staged`).
	pub changes_folded:       Vec<String>,

	// AI.
	/// omp model selector the AI help runs on; empty uses
	/// [`DEFAULT_MODEL`]. Accepts `"model"` as a serde alias alongside
	/// `"ai_model"` for symmetry with `carly.model`.
	#[serde(alias = "model")]
	pub ai_model:          String,
	/// Custom AI system prompt template for commit messages (empty: built-in).
	pub ai_prompt_commit:  String,
	/// Custom AI system prompt template for commit explanations (empty: built-in).
	pub ai_prompt_explain: String,
	/// Custom AI system prompt template for stash messages (empty: built-in).
	pub ai_prompt_stash:   String,
}

impl GitSettings {
	/// The git call settings these preferences imply: the executable, the
	/// selected profile's identity, SSH, signing and blob encoding.
	pub fn git_config(&self) -> GitConfig {
		let program = self.git_executable.trim();
		let gpg_program = self.gpg_program.trim();
		GitConfig {
			program:      String::from(if self.use_git_executable && !program.is_empty() {
				program
			} else {
				"git"
			}),
			identity:     self.identity().cloned(),
			ssh:          Ssh {
				use_agent:   self.use_local_ssh_agent,
				private_key: self.ssh_private_key.trim().to_owned(),
			},
			sign_commits: self.sign_commits_by_default,
			sign_tags:    self.sign_tags_by_default,
			gpg_program:  String::from(if gpg_program.is_empty() {
				"gpg"
			} else {
				gpg_program
			}),
			gpg_key:      self.gpg_key_id.trim().to_owned(),
			encoding:     self.encoding,
			auto_stash:   self.auto_stash,
		}
	}

	/// The selected profile's identity, when one is selected, exists and is
	/// complete.
	pub fn identity(&self) -> Option<&Identity> {
		let name = self.profile.as_deref()?;
		self
			.profiles
			.iter()
			.find(|profile| profile.name == name)
			.map(|profile| &profile.identity)
			.filter(|identity| !identity.name.trim().is_empty() && !identity.email.trim().is_empty())
	}

	/// How the AI help asks omp: [`Self::ai_model`] (empty:
	/// [`crate::ai::DEFAULT_MODEL`]) plus any custom prompt templates.
	pub fn ai(&self) -> Ai {
		Ai::new(&self.ai_model).with_prompts(AiPrompts {
			commit:  self.ai_prompt_commit.clone(),
			explain: self.ai_prompt_explain.clone(),
			stash:   self.ai_prompt_stash.clone(),
		})
	}

	/// The active file-list display mode.
	#[must_use]
	pub const fn file_list_mode(&self) -> FileListMode {
		if self.path_tree {
			FileListMode::Tree
		} else if self.file_full_path {
			FileListMode::FullPath
		} else {
			FileListMode::Path
		}
	}

	/// Sets the file-list display mode, keeping `path_tree` and `file_full_path`
	/// in sync.
	pub const fn set_file_list_mode(&mut self, mode: FileListMode) {
		match mode {
			FileListMode::Path => {
				self.path_tree = false;
				self.file_full_path = false;
			},
			FileListMode::FullPath => {
				self.path_tree = false;
				self.file_full_path = true;
			},
			FileListMode::Tree => {
				self.path_tree = true;
				self.file_full_path = false;
			},
		}
	}

	/// Whether working-tree section `key` (`"unstaged"` / `"staged"`) is folded.
	#[must_use]
	pub fn is_changes_folded(&self, key: &str) -> bool {
		self.changes_folded.iter().any(|k| k == key)
	}

	/// Toggles the folded state of working-tree section `key`.
	pub fn toggle_changes_folded(&mut self, key: &str) -> bool {
		if let Some(pos) = self.changes_folded.iter().position(|k| k == key) {
			self.changes_folded.remove(pos);
			false
		} else {
			self.changes_folded.push(key.to_owned());
			true
		}
	}

	/// The history depth to load first (a hand-edited depth below
	/// [`MIN_INITIAL_COMMITS`] is raised to it).
	pub fn commit_limit(&self) -> usize {
		self.initial_commits.max(MIN_INITIAL_COMMITS)
	}

	/// Per-repository graph ref visibility and pinned-branch state for
	/// `repo_key`.
	pub fn visibility(&self, repo_key: &str) -> RefVisibility {
		self
			.repo_visibility
			.get(repo_key)
			.cloned()
			.unwrap_or_default()
	}

	/// Persists `visibility` for `repo_key`, pruning the entry when every
	/// field returns to default.
	pub fn set_visibility(&mut self, repo_key: &str, visibility: RefVisibility) {
		if visibility.is_default() {
			self.repo_visibility.remove(repo_key);
		} else {
			self.repo_visibility.insert(repo_key.to_owned(), visibility);
		}
	}

	/// Normalized left-to-right order containing every [`GraphColumn`] once.
	pub fn column_order(&self) -> Vec<GraphColumn> {
		normalize_column_order(&self.graph_columns_order)
	}

	/// Whether `col` is currently visible in the commit graph.
	pub fn column_visible(&self, col: GraphColumn) -> bool {
		if self.graph_columns_visible.is_empty() {
			return col == GraphColumn::Message;
		}
		self.graph_columns_visible.contains(&col)
	}

	/// Visible graph columns in configured display order (always non-empty;
	/// falls back to `[GraphColumn::Message]` if every column was hidden).
	pub fn visible_columns(&self) -> Vec<GraphColumn> {
		let visible: Vec<GraphColumn> = self
			.column_order()
			.into_iter()
			.filter(|&col| self.column_visible(col))
			.collect();
		if visible.is_empty() {
			vec![GraphColumn::Message]
		} else {
			visible
		}
	}

	/// Shows or hides `col` (refuses to hide the last remaining visible column).
	pub fn set_column_visible(&mut self, col: GraphColumn, show: bool) {
		let mut visible = self.visible_columns();
		if show {
			if !visible.contains(&col) {
				visible.push(col);
			}
		} else if visible.len() > 1 {
			visible.retain(|&c| c != col);
		}
		self.graph_columns_visible = visible;
	}

	/// Persisted width of `col` (`None` when `Graph` or `Message` auto-fits).
	pub const fn column_width(&self, col: GraphColumn) -> Option<f32> {
		match col {
			GraphColumn::Ref => Some(self.ref_column_width),
			GraphColumn::Graph => self.graph_column_width,
			GraphColumn::Message => self.message_column_width,
			GraphColumn::Author => Some(self.author_column_width),
			GraphColumn::Changes => Some(self.changes_column_width),
			GraphColumn::Datetime => Some(self.date_column_width),
			GraphColumn::Sha => Some(self.sha_column_width),
		}
	}

	/// Updates the persisted width of `col`.
	pub fn set_column_width(&mut self, col: GraphColumn, width: Option<f32>) {
		let default = col.meta().default_width;
		match col {
			GraphColumn::Ref => self.ref_column_width = width.unwrap_or(default),
			GraphColumn::Graph => self.graph_column_width = width,
			GraphColumn::Message => self.message_column_width = width,
			GraphColumn::Author => self.author_column_width = width.unwrap_or(default),
			GraphColumn::Changes => self.changes_column_width = width.unwrap_or(default),
			GraphColumn::Datetime => self.date_column_width = width.unwrap_or(default),
			GraphColumn::Sha => self.sha_column_width = width.unwrap_or(default),
		}
	}

	/// Resets every graph column width to its default.
	pub fn reset_column_widths(&mut self) {
		let d = Self::default();
		self.ref_column_width = d.ref_column_width;
		self.graph_column_width = d.graph_column_width;
		self.message_column_width = d.message_column_width;
		self.author_column_width = d.author_column_width;
		self.changes_column_width = d.changes_column_width;
		self.date_column_width = d.date_column_width;
		self.sha_column_width = d.sha_column_width;
	}

	/// Resets graph column order to its default without changing widths.
	pub fn reset_column_order(&mut self) {
		self.graph_columns_order = DEFAULT_COLUMN_ORDER.to_vec();
	}

	/// Resets graph column order and widths to their defaults.
	pub fn reset_column_order_and_widths(&mut self) {
		self.reset_column_order();
		self.reset_column_widths();
	}
}

/// Wire form of [`GitSettings`] used during deserialization so legacy
/// `show_commit_{author,date,sha}` settings migrate once into the single
/// canonical `graph_columns_visible` list on load.
#[derive(Deserialize)]
#[serde(default)]
struct GitSettingsRaw {
	auto_fetch_minutes:       u16,
	auto_prune:               bool,
	fast_forward_default:     bool,
	default_branch_name:      String,
	pull_mode:                PullMode,
	initial_commits:          usize,
	lazy_load_commits:        bool,
	auto_stash:               bool,
	auto_stash_on_rebase:     bool,
	profiles:                 Vec<Profile>,
	profile:                  Option<String>,
	use_local_ssh_agent:      bool,
	ssh_private_key:          String,
	ssh_public_key:           String,
	external_editor:          String,
	external_diff_tool:       String,
	external_merge_tool:      String,
	delete_orig_after_merge:  bool,
	gpg_program:              String,
	gpg_key_id:               String,
	sign_commits_by_default:  bool,
	sign_tags_by_default:     bool,
	notify_operation_success: bool,
	notify_operation_failure: bool,
	use_git_executable:       bool,
	git_executable:           String,
	graph_density:            GraphDensity,
	show_commit_author:       Option<bool>,
	author_avatar_only:       bool,
	show_commit_date:         Option<bool>,
	date_format:              DateFormat,
	date_format_custom:       String,
	show_commit_sha:          Option<bool>,
	encoding:                 Encoding,
	sidebar_folded:           Vec<String>,
	refs_collapsed_folders:   BTreeMap<String, Vec<String>>,
	refs_hidden_sections:     Vec<String>,
	refs_shown_sections:      Vec<String>,
	refs_hide_empty_sections: bool,
	graph_columns_order:      Vec<GraphColumn>,
	graph_columns_visible:    Option<Vec<GraphColumn>>,
	ref_column_width:         f32,
	graph_column_width:       Option<f32>,
	message_column_width:     Option<f32>,
	author_column_width:      f32,
	changes_column_width:     f32,
	date_column_width:        f32,
	sha_column_width:         f32,
	inspector_width:          f32,
	inspector_height:         f32,
	inspector_dock:           InspectorDock,
	show_toolbar_labels:      bool,
	diff_split:               bool,
	diff_full_context:        bool,
	diff_syntax_highlight:    bool,
	diff_file_view:           bool,
	diff_wrap:                bool,
	phone_diff_wrap:          bool,
	phone_diff_split:         bool,
	diff_image_split:         bool,
	diff_markdown_rendered:   bool,
	diff_blame:               bool,
	diff_whitespace:          Whitespace,
	path_tree:                bool,
	repo_visibility:          BTreeMap<String, RefVisibility>,
	file_full_path:           bool,
	file_sort_by_name:        bool,
	changes_folded:           Vec<String>,
	#[serde(alias = "model")]
	ai_model:                 String,
	ai_prompt_commit:         String,
	ai_prompt_explain:        String,
	ai_prompt_stash:          String,
}

impl Default for GitSettingsRaw {
	fn default() -> Self {
		let d = GitSettings::default();
		Self {
			auto_fetch_minutes:       d.auto_fetch_minutes,
			auto_prune:               d.auto_prune,
			fast_forward_default:     d.fast_forward_default,
			default_branch_name:      d.default_branch_name,
			pull_mode:                d.pull_mode,
			initial_commits:          d.initial_commits,
			lazy_load_commits:        d.lazy_load_commits,
			auto_stash:               d.auto_stash,
			auto_stash_on_rebase:     d.auto_stash_on_rebase,
			profiles:                 d.profiles,
			profile:                  d.profile,
			use_local_ssh_agent:      d.use_local_ssh_agent,
			ssh_private_key:          d.ssh_private_key,
			ssh_public_key:           d.ssh_public_key,
			external_editor:          d.external_editor,
			external_diff_tool:       d.external_diff_tool,
			external_merge_tool:      d.external_merge_tool,
			delete_orig_after_merge:  d.delete_orig_after_merge,
			gpg_program:              d.gpg_program,
			gpg_key_id:               d.gpg_key_id,
			sign_commits_by_default:  d.sign_commits_by_default,
			sign_tags_by_default:     d.sign_tags_by_default,
			notify_operation_success: d.notify_operation_success,
			notify_operation_failure: d.notify_operation_failure,
			use_git_executable:       d.use_git_executable,
			git_executable:           d.git_executable,
			graph_density:            d.graph_density,
			show_commit_author:       None,
			author_avatar_only:       d.author_avatar_only,
			show_commit_date:         None,
			date_format:              d.date_format,
			date_format_custom:       d.date_format_custom,
			show_commit_sha:          None,
			encoding:                 d.encoding,
			sidebar_folded:           d.sidebar_folded,
			refs_collapsed_folders:   d.refs_collapsed_folders,
			refs_hidden_sections:     d.refs_hidden_sections,
			refs_shown_sections:      d.refs_shown_sections,
			refs_hide_empty_sections: d.refs_hide_empty_sections,
			graph_columns_order:      d.graph_columns_order,
			graph_columns_visible:    None,
			ref_column_width:         d.ref_column_width,
			graph_column_width:       d.graph_column_width,
			message_column_width:     d.message_column_width,
			author_column_width:      d.author_column_width,
			changes_column_width:     d.changes_column_width,
			date_column_width:        d.date_column_width,
			sha_column_width:         d.sha_column_width,
			inspector_width:          d.inspector_width,
			inspector_height:         d.inspector_height,
			inspector_dock:           d.inspector_dock,
			show_toolbar_labels:      d.show_toolbar_labels,
			diff_split:               d.diff_split,
			diff_full_context:        d.diff_full_context,
			diff_syntax_highlight:    d.diff_syntax_highlight,
			diff_file_view:           d.diff_file_view,
			diff_wrap:                d.diff_wrap,
			phone_diff_wrap:          d.phone_diff_wrap,
			phone_diff_split:         d.phone_diff_split,
			diff_image_split:         d.diff_image_split,
			diff_markdown_rendered:   d.diff_markdown_rendered,
			diff_blame:               d.diff_blame,
			diff_whitespace:          d.diff_whitespace,
			path_tree:                d.path_tree,
			repo_visibility:          d.repo_visibility,
			file_full_path:           d.file_full_path,
			file_sort_by_name:        d.file_sort_by_name,
			changes_folded:           d.changes_folded,
			ai_model:                 d.ai_model,
			ai_prompt_commit:         d.ai_prompt_commit,
			ai_prompt_explain:        d.ai_prompt_explain,
			ai_prompt_stash:          d.ai_prompt_stash,
		}
	}
}

impl<'de> Deserialize<'de> for GitSettings {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let raw = GitSettingsRaw::deserialize(deserializer)?;
		let graph_columns_visible = if let Some(cols) = raw.graph_columns_visible {
			normalize_visible_columns(cols)
		} else {
			let mut cols = vec![GraphColumn::Ref, GraphColumn::Graph, GraphColumn::Message];
			if raw.show_commit_author.unwrap_or(false) {
				cols.push(GraphColumn::Author);
			}
			if raw.show_commit_date.unwrap_or(true) {
				cols.push(GraphColumn::Datetime);
			}
			if raw.show_commit_sha.unwrap_or(true) {
				cols.push(GraphColumn::Sha);
			}
			cols
		};
		Ok(Self {
			auto_fetch_minutes: raw.auto_fetch_minutes,
			auto_prune: raw.auto_prune,
			fast_forward_default: raw.fast_forward_default,
			default_branch_name: raw.default_branch_name,
			pull_mode: raw.pull_mode,
			initial_commits: raw.initial_commits,
			lazy_load_commits: raw.lazy_load_commits,
			auto_stash: raw.auto_stash,
			auto_stash_on_rebase: raw.auto_stash_on_rebase,
			profiles: raw.profiles,
			profile: raw.profile,
			use_local_ssh_agent: raw.use_local_ssh_agent,
			ssh_private_key: raw.ssh_private_key,
			ssh_public_key: raw.ssh_public_key,
			external_editor: raw.external_editor,
			external_diff_tool: raw.external_diff_tool,
			external_merge_tool: raw.external_merge_tool,
			delete_orig_after_merge: raw.delete_orig_after_merge,
			gpg_program: raw.gpg_program,
			gpg_key_id: raw.gpg_key_id,
			sign_commits_by_default: raw.sign_commits_by_default,
			sign_tags_by_default: raw.sign_tags_by_default,
			notify_operation_success: raw.notify_operation_success,
			notify_operation_failure: raw.notify_operation_failure,
			use_git_executable: raw.use_git_executable,
			git_executable: raw.git_executable,
			graph_density: raw.graph_density,
			author_avatar_only: raw.author_avatar_only,
			date_format: raw.date_format,
			date_format_custom: raw.date_format_custom,
			encoding: raw.encoding,
			sidebar_folded: raw.sidebar_folded,
			refs_collapsed_folders: raw.refs_collapsed_folders,
			refs_hidden_sections: raw.refs_hidden_sections,
			refs_shown_sections: raw.refs_shown_sections,
			refs_hide_empty_sections: raw.refs_hide_empty_sections,
			graph_columns_order: raw.graph_columns_order,
			graph_columns_visible,
			ref_column_width: raw.ref_column_width,
			graph_column_width: raw.graph_column_width,
			message_column_width: raw.message_column_width,
			author_column_width: raw.author_column_width,
			changes_column_width: raw.changes_column_width,
			date_column_width: raw.date_column_width,
			sha_column_width: raw.sha_column_width,
			inspector_width: raw.inspector_width,
			inspector_height: raw.inspector_height,
			inspector_dock: raw.inspector_dock,
			show_toolbar_labels: raw.show_toolbar_labels,
			diff_split: raw.diff_split,
			diff_full_context: raw.diff_full_context,
			diff_syntax_highlight: raw.diff_syntax_highlight,
			diff_file_view: raw.diff_file_view,
			diff_wrap: raw.diff_wrap,
			phone_diff_wrap: raw.phone_diff_wrap,
			phone_diff_split: raw.phone_diff_split,
			diff_image_split: raw.diff_image_split,
			diff_markdown_rendered: raw.diff_markdown_rendered,
			diff_blame: raw.diff_blame,
			diff_whitespace: raw.diff_whitespace,
			path_tree: raw.path_tree,
			repo_visibility: raw.repo_visibility,
			file_full_path: raw.file_full_path,
			file_sort_by_name: raw.file_sort_by_name,
			changes_folded: raw.changes_folded,
			ai_model: raw.ai_model,
			ai_prompt_commit: raw.ai_prompt_commit,
			ai_prompt_explain: raw.ai_prompt_explain,
			ai_prompt_stash: raw.ai_prompt_stash,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Settings with every section changed from the defaults.
	fn configured() -> GitSettings {
		GitSettings {
			auto_fetch_minutes: 17,
			fast_forward_default: true,
			auto_prune: false,
			pull_mode: PullMode::Rebase,
			initial_commits: 1000,
			profiles: vec![Profile {
				name:     String::from("work"),
				identity: Identity {
					name:  String::from("Ada"),
					email: String::from("ada@example.com"),
				},
			}],
			profile: Some(String::from("work")),
			use_local_ssh_agent: false,
			ssh_private_key: String::from("/keys/id_ed25519"),
			sign_commits_by_default: true,
			encoding: Encoding::Latin1,
			graph_density: GraphDensity::Compact,
			author_avatar_only: true,
			graph_column_width: Some(96.0),
			author_column_width: 34.0,
			diff_split: true,
			diff_wrap: true,
			diff_whitespace: Whitespace::IgnoreFormatting,
			date_format: DateFormat::Custom,
			date_format_custom: String::from("MMM D, YYYY HH:mm"),
			ai_model: String::from("local-model"),
			..GitSettings::default()
		}
	}

	#[test]
	fn round_trips_and_missing_fields_default() {
		let settings = configured();
		let text = serde_json::to_string(&settings).unwrap();
		assert_eq!(serde_json::from_str::<GitSettings>(&text).unwrap(), settings);
		let partial: GitSettings =
			serde_json::from_str(r#"{"auto_fetch_minutes": 9, "unknown": 1}"#).unwrap();
		assert_eq!(partial, GitSettings { auto_fetch_minutes: 9, ..GitSettings::default() });
	}

	#[test]
	fn commit_limit_clamps_to_the_minimum() {
		let settings = GitSettings { initial_commits: 10, ..GitSettings::default() };
		assert_eq!(settings.commit_limit(), MIN_INITIAL_COMMITS);
	}

	#[test]
	fn git_config_maps_preferences() {
		let defaults = GitSettings::default();
		assert!(defaults.auto_stash);
		assert!(defaults.auto_stash_on_rebase);
		assert_eq!(defaults.git_config(), GitConfig { auto_stash: true, ..GitConfig::default() });

		let mut settings = configured();
		settings.gpg_key_id = String::from(" ABC123 ");
		settings.git_executable = String::from("/opt/git/bin/git");
		let config = settings.git_config();
		assert_eq!(config.program, "git", "custom executable needs use_git_executable");
		assert_eq!(
			config.identity,
			Some(Identity { name: String::from("Ada"), email: String::from("ada@example.com") })
		);
		assert_eq!(config.ssh, Ssh {
			use_agent:   false,
			private_key: String::from("/keys/id_ed25519"),
		});
		assert!(config.sign_commits);
		assert!(!config.sign_tags);
		assert_eq!(config.gpg_key, "ABC123");
		assert_eq!(config.encoding, Encoding::Latin1);

		settings.use_git_executable = true;
		assert_eq!(settings.git_config().program, "/opt/git/bin/git");
		settings.git_executable = String::from("  ");
		assert_eq!(settings.git_config().program, "git");
	}

	#[test]
	fn identity_requires_an_existing_complete_profile() {
		let mut settings = configured();
		settings.profile = Some(String::from("home"));
		assert_eq!(settings.git_config().identity, None);
		settings.profile = None;
		assert_eq!(settings.identity(), None);
		settings.profile = Some(String::from("work"));
		settings.profiles[0].identity.email.clear();
		assert_eq!(settings.identity(), None);
	}

	#[test]
	fn repo_visibility_round_trips_and_prunes_defaults() {
		let mut settings = GitSettings::default();
		let vis = RefVisibility {
			exclude_tags: true,
			solo_refs: vec![String::from("refs/heads/main")],
			pinned_branch: Some(String::from("refs/heads/main")),
			..RefVisibility::default()
		};
		settings.set_visibility("/work/repo", vis.clone());
		assert_eq!(settings.visibility("/work/repo"), vis);
		assert_eq!(settings.visibility("/work/other"), RefVisibility::default());

		let json = serde_json::to_string(&settings).unwrap();
		assert_eq!(serde_json::from_str::<GitSettings>(&json).unwrap(), settings);

		settings.set_visibility("/work/repo", RefVisibility::default());
		assert!(settings.repo_visibility.is_empty());
	}

	#[test]
	fn reset_column_order_preserves_custom_column_widths() {
		let mut settings = GitSettings::default();
		settings.graph_columns_order.reverse();
		settings.ref_column_width = 240.0;
		settings.sha_column_width = 110.0;
		settings.reset_column_order();
		assert_eq!(settings.graph_columns_order, DEFAULT_COLUMN_ORDER);
		assert_eq!(settings.ref_column_width, 240.0);
		assert_eq!(settings.sha_column_width, 110.0);
	}

	#[test]
	fn message_column_width_serde_backward_compatible() {
		let defaults = GitSettings::default();
		assert_eq!(defaults.message_column_width, None);
		assert_eq!(defaults.column_width(GraphColumn::Message), None);
		let serialized_default = serde_json::to_string(&defaults).unwrap();
		assert!(!serialized_default.contains("message_column_width"));

		let from_numeric: GitSettings =
			serde_json::from_str(r#"{"message_column_width": 540}"#).unwrap();
		assert_eq!(from_numeric.message_column_width, Some(540.0));

		let from_null: GitSettings =
			serde_json::from_str(r#"{"message_column_width": null}"#).unwrap();
		assert_eq!(from_null.message_column_width, None);

		let from_missing: GitSettings = serde_json::from_str("{}").unwrap();
		assert_eq!(from_missing.message_column_width, None);

		let mut settings = defaults;
		settings.set_column_width(GraphColumn::Message, Some(260.0));
		assert_eq!(settings.column_width(GraphColumn::Message), Some(260.0));
		let json = serde_json::to_string(&settings).unwrap();
		assert_eq!(serde_json::from_str::<GitSettings>(&json).unwrap(), settings);
		settings.set_column_width(GraphColumn::Message, None);
		assert_eq!(settings.message_column_width, None);
	}

	#[test]
	fn legacy_visibility_flags_normalize_on_load_to_single_canonical_field() {
		let migrated: GitSettings =
			serde_json::from_str(r#"{"show_commit_author": true, "show_commit_date": false}"#)
				.unwrap();
		assert!(migrated.column_visible(GraphColumn::Author));
		assert!(!migrated.column_visible(GraphColumn::Datetime));
		assert!(migrated.column_visible(GraphColumn::Sha));
		assert!(!migrated.column_visible(GraphColumn::Changes));

		let written = serde_json::to_string(&migrated).unwrap();
		assert!(written.contains("graph_columns_visible"));
		assert!(!written.contains("show_commit_author"));
		assert!(!written.contains("show_commit_date"));
		assert!(!written.contains("show_commit_sha"));

		// Explicit `graph_columns_visible` takes precedence over leftover legacy
		// keys and deduplicates entries.
		let canonical: GitSettings = serde_json::from_str(
			r#"{"show_commit_author": true, "graph_columns_visible": ["message", "changes", "message"]}"#,
		)
		.unwrap();
		assert_eq!(
			canonical.graph_columns_visible,
			vec![GraphColumn::Message, GraphColumn::Changes,]
		);
		assert!(!canonical.column_visible(GraphColumn::Author));
		assert!(canonical.column_visible(GraphColumn::Changes));
	}
}

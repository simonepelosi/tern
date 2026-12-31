//! Explorer (Files) blocks in the session: Finder/Explorer-style file
//! browsers that live as panes among terminals, sharing Tern's file engine
//! (`stencil-files`) and full file preview stack (`stencil-editor`).
//!
//! Each [`ExplorerBlock`] keeps its current directory, navigation history
//! (`back`/`forward`), view mode (`Grid`, `List`, `Columns`, `Gallery`),
//! sort/group settings, inspector width, grid tile size and Gallery strip
//! rows so tabs survive restarts and sync across windows. Browsing never
//! moves the pane's working directory: it stays where the block opened, the
//! folder its Home button returns to.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{Body, Pane, Session, file::Where, hosts};

/// Fallback title when a path has no leaf component.
pub const TITLE: &str = "Files";
/// Default right preview/inspector width in CSS px.
pub const DEFAULT_PREVIEW_WIDTH: u16 = 340;
/// Default grid tile size in CSS px.
pub const DEFAULT_GRID_SIZE: u16 = 108;
/// Minimum grid tile size in CSS px.
pub const MIN_GRID_SIZE: u16 = 76;
/// Maximum grid tile size in CSS px.
pub const MAX_GRID_SIZE: u16 = 184;
/// Most rows the Gallery strip grows to.
pub const MAX_STRIP_ROWS: u8 = 8;
/// Maximum navigation history depth kept per direction.
const MAX_HISTORY: usize = 64;

/// How an Explorer block arranges directory entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
	/// Thumbnail / icon grid with adjustable tile size.
	#[default]
	Grid,
	/// Sortable multi-column details table (Name, Modified, Size, Kind, Git).
	List,
	/// Finder-style Miller columns (folder hierarchy + rightmost preview).
	Columns,
	/// Full preview stage above a horizontal filmstrip of entries.
	Gallery,
}

impl ViewMode {
	/// Every view mode in toolbar order.
	pub const ALL: [Self; 4] = [Self::Grid, Self::List, Self::Columns, Self::Gallery];

	/// Short label for tooltips, menus and accessibility.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Grid => "Grid",
			Self::List => "List",
			Self::Columns => "Columns",
			Self::Gallery => "Gallery",
		}
	}

	/// Slug for DOM classes/attributes and world commands.
	pub const fn code(self) -> &'static str {
		match self {
			Self::Grid => "grid",
			Self::List => "list",
			Self::Columns => "columns",
			Self::Gallery => "gallery",
		}
	}
}

/// Which column/property orders entries inside a folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
	/// Natural case-folded name order.
	#[default]
	Name,
	/// Modification timestamp.
	Modified,
	/// File byte size.
	Size,
	/// Human-readable file kind / extension family.
	Kind,
	/// Git working-tree status.
	Status,
}

impl SortKey {
	/// Every sort key in menu order.
	pub const ALL: [Self; 5] = [Self::Name, Self::Modified, Self::Size, Self::Kind, Self::Status];

	/// Display label, in the active language.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		use stencil_i18n::tr;
		match self {
			Self::Name => tr!("files_carly.files_menu.sort_name"),
			Self::Modified => tr!("files_carly.files_menu.sort_modified"),
			Self::Size => tr!("files_carly.explorer.size"),
			Self::Kind => tr!("files_carly.explorer.kind"),
			Self::Status => tr!("files_carly.explorer.git_status"),
		}
	}

	/// Whether a fresh click on this column sorts descending first (newest /
	/// largest first, like Finder and Explorer).
	pub const fn default_descending(self) -> bool {
		matches!(self, Self::Modified | Self::Size)
	}
}

/// Optional section grouping inside List and Grid views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
	/// Flat list/grid with no group headers.
	#[default]
	None,
	/// Group by file kind (Folders, Source Code, Images, Documents, …).
	Kind,
	/// Group by relative modification period (Today, Yesterday, This Week, …).
	Date,
	/// Group by git status (Modified, Staged, Untracked, Clean).
	Status,
}

impl GroupBy {
	/// Every grouping option in menu order.
	pub const ALL: [Self; 4] = [Self::None, Self::Kind, Self::Date, Self::Status];

	/// Display label, in the active language.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		use stencil_i18n::tr;
		match self {
			Self::None => tr!("files_carly.explorer.none"),
			Self::Kind => tr!("files_carly.explorer.kind"),
			Self::Date => tr!("files_carly.files_menu.sort_modified"),
			Self::Status => tr!("files_carly.explorer.git_status"),
		}
	}
}

fn default_true() -> bool {
	true
}

fn default_preview_width() -> u16 {
	DEFAULT_PREVIEW_WIDTH
}

fn default_grid_size() -> u16 {
	DEFAULT_GRID_SIZE
}

fn default_strip_rows() -> u8 {
	1
}

/// Persistent state of a Files (Explorer) block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerBlock {
	/// Current directory shown in the block (absolute on its host).
	pub dir:           PathBuf,
	/// Back history stack, most recent last.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub back:          Vec<PathBuf>,
	/// Forward history stack, most recent last.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub forward:       Vec<PathBuf>,
	/// Active view layout.
	#[serde(default)]
	pub mode:          ViewMode,
	/// Active sort column.
	#[serde(default)]
	pub sort:          SortKey,
	/// Reverse sort direction.
	#[serde(default)]
	pub descending:    bool,
	/// Optional grouping mode.
	#[serde(default)]
	pub group:         GroupBy,
	/// Keep folders above files in sorted views.
	#[serde(default = "default_true")]
	pub folders_first: bool,
	/// Show dotfiles (`.*`).
	#[serde(default)]
	pub show_hidden:   bool,
	/// Show git-ignored entries (dimmed when shown).
	#[serde(default = "default_true")]
	pub show_ignored:  bool,
	/// Whether the right Preview / Inspector pane is open (List & Grid modes).
	#[serde(default)]
	pub preview_open:  bool,
	/// Preview / Inspector width in CSS px.
	#[serde(default = "default_preview_width")]
	pub preview_width: u16,
	/// Grid view tile width in CSS px.
	#[serde(default = "default_grid_size")]
	pub grid_size:     u16,
	/// Rows of the Gallery strip under the preview (1 to [`MAX_STRIP_ROWS`]):
	/// one is a filmstrip, more wrap the entries into rows.
	#[serde(default = "default_strip_rows")]
	pub strip_rows:    u8,
}

impl ExplorerBlock {
	fn new(dir: PathBuf, mode: ViewMode) -> Self {
		Self {
			dir,
			back: Vec::new(),
			forward: Vec::new(),
			mode,
			sort: SortKey::Name,
			descending: false,
			group: GroupBy::None,
			folders_first: true,
			show_hidden: false,
			show_ignored: true,
			preview_open: false,
			preview_width: DEFAULT_PREVIEW_WIDTH,
			grid_size: DEFAULT_GRID_SIZE,
			strip_rows: default_strip_rows(),
		}
	}

	/// Display name of the current folder (used in tab titles and headers).
	pub fn name(&self) -> &str {
		self
			.dir
			.file_name()
			.and_then(|n| n.to_str())
			.filter(|n| !n.is_empty())
			.unwrap_or_else(|| {
				let s = self.dir.to_str().unwrap_or(TITLE);
				if s.is_empty() { TITLE } else { s }
			})
	}

	/// Navigates to `next`, pushing the current directory onto `back`.
	pub fn navigate(&mut self, next: PathBuf) -> bool {
		if next == self.dir {
			return false;
		}
		self.back.push(std::mem::replace(&mut self.dir, next));
		if self.back.len() > MAX_HISTORY {
			let drop = self.back.len() - MAX_HISTORY;
			self.back.drain(..drop);
		}
		self.forward.clear();
		true
	}

	/// Steps back in navigation history.
	pub fn go_back(&mut self) -> bool {
		let Some(prev) = self.back.pop() else {
			return false;
		};
		self.forward.push(std::mem::replace(&mut self.dir, prev));
		true
	}

	/// Steps forward in navigation history.
	pub fn go_forward(&mut self) -> bool {
		let Some(next) = self.forward.pop() else {
			return false;
		};
		self.back.push(std::mem::replace(&mut self.dir, next));
		true
	}

	/// Moves to the parent directory if one exists.
	pub fn go_up(&mut self) -> bool {
		let Some(parent) = self.dir.parent().map(PathBuf::from) else {
			return false;
		};
		if parent == self.dir {
			return false;
		}
		self.navigate(parent)
	}

	/// Whether Back is available.
	pub fn can_back(&self) -> bool {
		!self.back.is_empty()
	}

	/// Whether Forward is available.
	pub fn can_forward(&self) -> bool {
		!self.forward.is_empty()
	}

	/// Whether Up is available.
	pub fn can_up(&self) -> bool {
		self.dir.parent().is_some_and(|p| p != self.dir)
	}

	/// Selects `key` as the sort column (flips direction if already active).
	pub fn toggle_sort(&mut self, key: SortKey) {
		if self.sort == key {
			self.descending = !self.descending;
		} else {
			self.sort = key;
			self.descending = key.default_descending();
		}
	}
}

impl Pane {
	/// A Files (Explorer) block browsing `block.dir`, working in `cwd`: the
	/// folder it opened in, which browsing leaves alone.
	pub(super) fn explorer_block(id: u64, cwd: PathBuf, block: ExplorerBlock) -> Self {
		Self { body: Body::Explorer(Box::new(block)), ..Self::new(id, cwd, None) }
	}

	/// An Explorer block's state.
	pub fn explorer(&self) -> Option<&ExplorerBlock> {
		match &self.body {
			Body::Explorer(block) => Some(block),
			_ => None,
		}
	}

	/// An Explorer block's state, mutably.
	pub fn explorer_mut(&mut self) -> Option<&mut ExplorerBlock> {
		match &mut self.body {
			Body::Explorer(block) => Some(block),
			_ => None,
		}
	}

	/// Whether this pane is a Files (Explorer) block.
	pub const fn is_explorer(&self) -> bool {
		matches!(self.body, Body::Explorer(_))
	}
}

impl Session {
	/// Opens a Files (Explorer) block at `dir` on `host` using `how` placement.
	pub fn new_explorer(&mut self, host: hosts::HostId, dir: PathBuf, how: Where) -> u64 {
		let dir = crate::pathlink::tree_dir(host, dir);
		if self.current_host() != host {
			self.switch_host(host);
		}
		if let Where::Replace(id) = how
			&& hosts::host_of(id) == host
			&& self.pane(id).is_some_and(Pane::is_explorer)
		{
			self.navigate_explorer(id, dir);
			self.focus(id);
			return id;
		}
		let focus = self.focus_id();
		let id = self.id_on(host);
		tracing::debug!(id, host, path = %dir.display(), "explorer block opened");
		let block = ExplorerBlock::new(dir.clone(), self.settings.files.default_block_view);
		self.push_pane(Pane::explorer_block(id, dir, block));
		self.put(focus, id, how);
		id
	}

	/// Opens a Files block in the focused pane's directory (or home) on the
	/// current host.
	pub fn open_explorer(&mut self, dir: Option<PathBuf>, how: Where) -> u64 {
		let host = self.current_host();
		let dir = dir
			.or_else(|| self.focused().map(|p| p.dir.path.clone()))
			.unwrap_or_else(super::home_dir);
		self.new_explorer(host, dir, how)
	}

	/// Navigates Explorer block `id` to `dir`; the pane's working directory
	/// stays where the block opened.
	pub fn navigate_explorer(&mut self, id: u64, dir: PathBuf) -> bool {
		let Some(block) = self.pane_mut(id).and_then(Pane::explorer_mut) else {
			return false;
		};
		if !block.navigate(dir) {
			return false;
		}
		self.touch();
		true
	}

	/// Mutates Explorer block `id` via `f` and marks the session changed.
	pub fn update_explorer<R>(
		&mut self,
		id: u64,
		f: impl FnOnce(&mut ExplorerBlock) -> R,
	) -> Option<R> {
		let out = f(self.pane_mut(id)?.explorer_mut()?);
		self.touch();
		Some(out)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn history_and_up_navigation_invariants() {
		let mut b = ExplorerBlock::new(PathBuf::from("/a/b/c"), ViewMode::Grid);
		assert!(!b.can_back());
		assert!(!b.can_forward());
		assert!(b.can_up());
		assert_eq!(b.name(), "c");

		assert!(b.navigate(PathBuf::from("/a/b/d")));
		assert!(!b.navigate(PathBuf::from("/a/b/d")));
		assert!(b.can_back());
		assert!(!b.can_forward());

		assert!(b.go_back());
		assert_eq!(b.dir, PathBuf::from("/a/b/c"));
		assert!(b.can_forward());

		assert!(b.go_forward());
		assert_eq!(b.dir, PathBuf::from("/a/b/d"));

		assert!(b.go_up());
		assert_eq!(b.dir, PathBuf::from("/a/b"));
		assert!(!b.can_forward());
	}

	#[test]
	fn sort_toggle_defaults_and_flips() {
		let mut b = ExplorerBlock::new(PathBuf::from("/tmp"), ViewMode::Grid);
		assert_eq!(b.sort, SortKey::Name);
		assert!(!b.descending);
		b.toggle_sort(SortKey::Name);
		assert!(b.descending);
		b.toggle_sort(SortKey::Modified);
		assert_eq!(b.sort, SortKey::Modified);
		assert!(b.descending);
		b.toggle_sort(SortKey::Modified);
		assert!(!b.descending);
	}
}

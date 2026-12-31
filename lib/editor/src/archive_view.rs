//! [`ArchiveView`]: the file view's Archive mode (`Mode::Archive`).
//!
//! Opens an archive container on a background worker
//! (`stencil_archive::Archive` under [`stencil_archive::Limits::DEFAULT`]),
//! builds a collapsible folder tree ([`ArchiveTree`]) with per-entry and total
//! sizes/savings ratios, and extracts any clicked file entry on a worker to
//! open it directly as a file block via [`EditorAction::OpenAttachment`].
//! Encrypted archives and entries surface an inline password prompt that
//! re-opens or re-extracts using the entered password.

use std::sync::Arc;

use stencil_archive::{Archive, Entry, EntryKind, Error, Format, Limits, normalize_path};
use stencil_code::work;
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_icons::{Entry as IconEntry, Icon};
use stencil_thread::Wake;
use stencil_ui::{Document, Event, EventKind, Key, Modifiers, NodeId, ScrollBlock, ui};

use crate::{EditorAction, host::with_state, human_size};

/// Indentation per nesting level in the archive tree (CSS px).
const INDENT_PX: usize = 16;
/// Keep indents from pushing entry names out of a narrow block.
const MAX_INDENT: usize = 12;
/// Base left padding for depth-0 rows in the archive tree (CSS px).
const BASE_PAD_PX: usize = 14;
/// Bound both recursive tree walks and retained path prefixes. Any deeper
/// path is displayed as a single suffix at the last level.
const MAX_TREE_DEPTH: usize = 128;

/// One node (directory, file, or symlink) in an [`ArchiveTree`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveNode {
	/// Displayed path segment (the remaining suffix at the depth limit).
	pub name:        String,
	/// Full normalized archive-internal path (e.g. `"src/main.rs"` or `"src"`).
	pub path:        String,
	/// Entry kind (`Directory`, `File`, or `Symlink`).
	pub kind:        EntryKind,
	/// Uncompressed size in bytes (for directories, recursive sum of files).
	pub size:        u64,
	/// Compressed size in bytes when tracked per entry (recursive sum for
	/// directories).
	pub compressed:  Option<u64>,
	/// Number of non-directory entries represented (1 for a file/symlink,
	/// recursive count for a directory).
	pub file_count:  usize,
	/// Compression method display label for files (`None` for directories).
	pub method:      Option<String>,
	/// Whether the entry (or any descendant of a directory) is encrypted.
	pub encrypted:   bool,
	/// Symlink target path when [`EntryKind::Symlink`] and known.
	pub link_target: Option<String>,
	/// Child nodes (non-empty only for directories), sorted directories-first
	/// and ASCII case-insensitively by name.
	pub children:    Vec<Self>,
}

/// One flattened visible row produced by [`ArchiveTree::visible_rows`].
#[derive(Clone, Copy, Debug)]
pub struct VisibleRow<'a> {
	/// The tree node at this row.
	pub node:     &'a ArchiveNode,
	/// Nesting depth (`0` for top-level entries).
	pub depth:    usize,
	/// Whether a directory node is currently expanded.
	pub expanded: bool,
}

/// Hierarchical folder tree and summary statistics for an opened archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveTree {
	/// Short display label for the archive format (`"ZIP"`, `"gzip"`, …).
	pub format_label:     String,
	/// Top-level nodes in the archive.
	pub roots:            Vec<ArchiveNode>,
	/// Total number of non-directory entries (files and symlinks).
	pub file_count:       usize,
	/// Total number of directory nodes in the tree.
	pub dir_count:        usize,
	/// Total uncompressed size across all file entries (bytes).
	pub total_size:       u64,
	/// Total compressed size across all file entries when tracked per entry.
	pub total_compressed: Option<u64>,
	/// Raw byte length of the archive file itself.
	pub archive_bytes:    u64,
}

impl ArchiveTree {
	/// Builds a hierarchical [`ArchiveTree`] from `entries` of an archive
	/// labeled `format_label` whose raw container size is `archive_bytes`.
	///
	/// When a single-stream archive (such as gzip without an embedded `FNAME`)
	/// has an empty normalized entry path, `fallback_name` supplies the entry's
	/// displayed file name. Paths beyond the maximum display depth keep
	/// their complete remaining suffix in the last row.
	pub fn build(
		format_label: impl Into<String>,
		entries: &[Entry],
		archive_bytes: u64,
		fallback_name: Option<&str>,
	) -> Self {
		let mut roots: Vec<ArchiveNode> = Vec::new();
		let single_stream = entries.len() == 1;
		for entry in entries {
			let mut norm = normalize_path(&entry.path);
			if norm.is_empty() {
				if single_stream && entry.kind != EntryKind::Directory {
					fallback_name
						.filter(|n| !n.is_empty())
						.unwrap_or("content")
						.clone_into(&mut norm);
				} else {
					continue;
				}
			}
			insert_entry(&mut roots, &norm, entry);
		}
		sort_and_rollup(&mut roots, 0);
		let mut file_count = 0usize;
		let mut dir_count = 0usize;
		let mut total_size = 0u64;
		let mut compressed_sum = 0u64;
		let mut any_compressed = false;
		for node in &roots {
			collect_totals(
				node,
				&mut file_count,
				&mut dir_count,
				&mut total_size,
				&mut compressed_sum,
				&mut any_compressed,
			);
		}
		Self {
			format_label: format_label.into(),
			roots,
			file_count,
			dir_count,
			total_size,
			total_compressed: any_compressed.then_some(compressed_sum),
			archive_bytes,
		}
	}

	/// Effective compressed byte count used for summary display and savings
	/// ratio: the sum of per-entry compressed sizes when available, otherwise
	/// the container's raw size.
	#[must_use]
	pub fn effective_compressed(&self) -> u64 {
		self.total_compressed.unwrap_or(self.archive_bytes)
	}

	/// Overall space-savings percentage (`0..=100`), or `None` when the archive
	/// has zero uncompressed bytes.
	#[must_use]
	pub fn savings_percent(&self) -> Option<u32> {
		savings_percent(self.total_size, self.effective_compressed())
	}

	/// Initial set of expanded folder paths: auto-expands a lone top-level
	/// directory (common in source tarballs and bundled ZIPs).
	#[must_use]
	pub fn default_expanded(&self) -> HashSet<String> {
		let mut expanded = HashSet::default();
		if self.roots.len() == 1 && self.roots[0].kind == EntryKind::Directory {
			expanded.insert(self.roots[0].path.clone());
		}
		expanded
	}

	/// Produces the visible flattened rows of the tree given the set of
	/// `expanded` directory paths and an optional case-insensitive substring
	/// `filter`.
	///
	/// When `filter` is non-empty, only entries whose path matches (and their
	/// ancestor directories, automatically expanded) are returned.
	#[must_use]
	pub fn visible_rows<'a>(
		&'a self,
		expanded: &HashSet<String>,
		filter: &str,
	) -> Vec<VisibleRow<'a>> {
		let needle = filter.trim().to_ascii_lowercase();
		let mut rows = Vec::new();
		if needle.is_empty() {
			flatten_unfiltered(&self.roots, 0, expanded, &mut rows);
		} else {
			flatten_filtered(&self.roots, 0, &needle, &mut rows);
		}
		rows
	}
}

/// Inserts `entry` at its normalized path, synthesizing intermediate
/// directories as needed. A bounded split leaves an intact suffix for the
/// final row, and byte offsets identify prefixes without joining segments.
fn insert_entry(mut siblings: &mut Vec<ArchiveNode>, full_path: &str, entry: &Entry) {
	let mut suffix = full_path;
	let mut prefix_end = 0;
	for _ in 1..MAX_TREE_DEPTH {
		let Some((seg, rest)) = suffix.split_once('/') else {
			break;
		};
		suffix = rest;
		prefix_end += seg.len();
		let idx = if let Some(idx) = siblings
			.iter()
			.position(|n| n.kind == EntryKind::Directory && n.name == seg)
		{
			idx
		} else {
			siblings.push(ArchiveNode {
				name:        seg.to_owned(),
				path:        full_path[..prefix_end].to_owned(),
				kind:        EntryKind::Directory,
				size:        0,
				compressed:  None,
				file_count:  0,
				method:      None,
				encrypted:   false,
				link_target: None,
				children:    Vec::new(),
			});
			siblings.len() - 1
		};
		siblings = &mut siblings[idx].children;
		prefix_end += 1;
	}
	let seg = suffix;
	if entry.kind == EntryKind::Directory {
		if let Some(existing) = siblings
			.iter_mut()
			.find(|n| n.kind == EntryKind::Directory && n.name == seg)
		{
			existing.encrypted |= entry.encrypted;
		} else {
			siblings.push(ArchiveNode {
				name:        seg.to_owned(),
				path:        full_path.to_owned(),
				kind:        EntryKind::Directory,
				size:        0,
				compressed:  None,
				file_count:  0,
				method:      None,
				encrypted:   entry.encrypted,
				link_target: None,
				children:    Vec::new(),
			});
		}
		return;
	}
	let node = ArchiveNode {
		name:        seg.to_owned(),
		path:        full_path.to_owned(),
		kind:        entry.kind,
		size:        entry.size,
		compressed:  entry.compressed,
		file_count:  1,
		method:      Some(entry.method.label().into_owned()),
		encrypted:   entry.encrypted,
		link_target: entry.link_target.clone(),
		children:    Vec::new(),
	};
	if let Some(existing) = siblings
		.iter_mut()
		.find(|n| n.kind != EntryKind::Directory && n.name == seg)
	{
		*existing = node;
	} else {
		siblings.push(node);
	}
}

/// At the display boundary, a directory's children are separate path rows.
/// Omit explicit directory entries that those rows already represent, while
/// preserving genuinely empty directories. A sorted index locates descendants
/// by prefix without scanning the other rows for each directory.
fn prune_flattened_dirs(nodes: &mut Vec<ArchiveNode>) {
	if !nodes.iter().any(|node| node.kind == EntryKind::Directory) {
		return;
	}
	let mut names: Vec<&str> = nodes.iter().map(|node| node.name.as_str()).collect();
	names.sort_unstable();
	let keep: Vec<bool> = nodes
		.iter()
		.map(|node| {
			if node.kind != EntryKind::Directory {
				return true;
			}
			let prefix = format!("{}/", node.name);
			let at = names.partition_point(|name| *name < prefix.as_str());
			!names.get(at).is_some_and(|name| name.starts_with(&prefix))
		})
		.collect();
	let mut keep = keep.into_iter();
	nodes.retain(|_| keep.next().expect("one decision per row"));
}

/// Recursively sorts children (directories before files, ASCII
/// case-insensitive) and aggregates directory sizes, counts, and encryption.
fn sort_and_rollup(nodes: &mut Vec<ArchiveNode>, depth: usize) {
	if depth + 1 == MAX_TREE_DEPTH {
		prune_flattened_dirs(nodes);
	}
	for node in nodes.iter_mut() {
		if node.kind == EntryKind::Directory {
			sort_and_rollup(&mut node.children, depth + 1);
			let mut size = 0u64;
			let mut compressed = 0u64;
			let mut any_compressed = false;
			let mut files = 0usize;
			let mut encrypted = node.encrypted;
			for child in &node.children {
				size = size.saturating_add(child.size);
				if let Some(c) = child.compressed {
					compressed = compressed.saturating_add(c);
					any_compressed = true;
				}
				files = files.saturating_add(child.file_count);
				encrypted |= child.encrypted;
			}
			node.size = size;
			node.compressed = any_compressed.then_some(compressed);
			node.file_count = files;
			node.encrypted = encrypted;
		}
	}
	nodes.sort_by(|a, b| {
		let a_dir = a.kind != EntryKind::Directory;
		let b_dir = b.kind != EntryKind::Directory;
		a_dir
			.cmp(&b_dir)
			.then_with(|| {
				a.name
					.to_ascii_lowercase()
					.cmp(&b.name.to_ascii_lowercase())
			})
			.then_with(|| a.name.cmp(&b.name))
	});
}

/// Accumulates top-level totals across the built tree.
fn collect_totals(
	node: &ArchiveNode,
	file_count: &mut usize,
	dir_count: &mut usize,
	total_size: &mut u64,
	compressed_sum: &mut u64,
	any_compressed: &mut bool,
) {
	if node.kind == EntryKind::Directory {
		*dir_count += 1;
		for child in &node.children {
			collect_totals(child, file_count, dir_count, total_size, compressed_sum, any_compressed);
		}
	} else {
		*file_count += 1;
		*total_size = total_size.saturating_add(node.size);
		if let Some(c) = node.compressed {
			*compressed_sum = compressed_sum.saturating_add(c);
			*any_compressed = true;
		}
	}
}

/// Appends visible rows when no filter is active.
fn flatten_unfiltered<'a>(
	nodes: &'a [ArchiveNode],
	depth: usize,
	expanded: &HashSet<String>,
	out: &mut Vec<VisibleRow<'a>>,
) {
	for node in nodes {
		let is_dir = node.kind == EntryKind::Directory;
		let open = is_dir && expanded.contains(&node.path);
		out.push(VisibleRow { node, depth, expanded: open });
		if open {
			flatten_unfiltered(&node.children, depth + 1, expanded, out);
		}
	}
}

/// Appends visible rows matching `needle` (already lowercased), auto-expanding
/// ancestor directories of matching entries. Returns whether any node in
/// `nodes` matched.
fn flatten_filtered<'a>(
	nodes: &'a [ArchiveNode],
	depth: usize,
	needle: &str,
	out: &mut Vec<VisibleRow<'a>>,
) -> bool {
	let mut matched_any = false;
	for node in nodes {
		let self_match = node.path.to_ascii_lowercase().contains(needle);
		if node.kind == EntryKind::Directory {
			let start = out.len();
			out.push(VisibleRow { node, depth, expanded: true });
			let child_match = flatten_filtered(&node.children, depth + 1, needle, out);
			if self_match || child_match {
				matched_any = true;
			} else {
				out.truncate(start);
			}
		} else if self_match {
			out.push(VisibleRow { node, depth, expanded: false });
			matched_any = true;
		}
	}
	matched_any
}

/// Computes integer space-savings percentage (`0..=100`), or `None` when
/// `uncompressed == 0`.
#[must_use]
pub fn savings_percent(uncompressed: u64, compressed: u64) -> Option<u32> {
	if uncompressed == 0 {
		return None;
	}
	if compressed >= uncompressed {
		return Some(0);
	}
	let saved = uncompressed - compressed;
	let pct = (u128::from(saved) * 100 + u128::from(uncompressed) / 2) / u128::from(uncompressed);
	Some(u32::try_from(pct.min(100)).unwrap_or(100))
}

/// Formats a single file entry's ratio and compression method (e.g.
/// `"64% · Deflate"` or `"Stored"`).
#[must_use]
pub fn format_entry_method(
	uncompressed: u64,
	compressed: Option<u64>,
	method: Option<&str>,
) -> String {
	let ratio = compressed.and_then(|c| savings_percent(uncompressed, c));
	match (ratio, method) {
		(Some(pct), Some(m)) if pct > 0 => format!("{pct}% · {m}"),
		(_, Some(m)) => m.to_owned(),
		(Some(pct), None) if pct > 0 => format!("{pct}%"),
		_ => String::new(),
	}
}

/// Derives a fallback inner filename for single-file compressed streams
/// (e.g. `"notes.txt.gz"` -> `"notes.txt"`).
fn fallback_stream_name(archive_name: &str) -> Option<String> {
	let file = archive_name
		.rsplit(['/', '\\'])
		.next()
		.unwrap_or(archive_name);
	let (stem, ext) = file.rsplit_once('.')?;
	if stem.is_empty() {
		return None;
	}
	let lower = ext.to_ascii_lowercase();
	matches!(lower.as_str(), "gz" | "gzip" | "bz2" | "xz" | "zst" | "z" | "lzma")
		.then(|| stem.to_owned())
}

/// Formats a localized file count string (`"1 file"` / `"{count} files"`).
fn format_file_count(count: usize) -> String {
	if count == 1 {
		tr!("data_archive.file_one").into_owned()
	} else {
		tr!("data_archive.files_count", count = count)
	}
}

/// Why opening an archive or extracting an entry failed.
#[derive(Clone, Debug)]
enum ArchiveFailure {
	/// Archive or entry requires a password (with an optional error detail when
	/// a password was already attempted).
	PasswordRequired(Option<String>),
	/// Any other open/extraction failure.
	Error(String),
}

/// What the password prompt is currently unlocking.
#[derive(Clone, Debug)]
enum PasswordTarget {
	/// Unlocking the entire archive container (e.g. encrypted central
	/// directory / headers).
	Archive,
	/// Unlocking a specific entry the user clicked to open.
	Entry { path: String, display_name: String },
}

/// State of the inline password prompt bar/card.
#[derive(Clone, Debug)]
struct PasswordPrompt {
	/// What submitting the password will retry.
	target: PasswordTarget,
	/// Error detail from a previous failed unlock attempt, if any.
	error:  Option<String>,
}

/// Result returned by [`ExtractTask`].
struct ExtractResult {
	/// Archive-internal path requested.
	path:         String,
	/// File name passed to [`EditorAction::OpenAttachment`].
	display_name: String,
	/// Extracted bytes or failure reason.
	outcome:      Result<Arc<[u8]>, ArchiveFailure>,
}

/// A mounted [`ArchiveView`] stored on its `.ed-arch` root node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArchiveHandle {
	root: NodeId,
}

impl ArchiveHandle {
	/// Wraps an already-mounted `.ed-arch` root node.
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// `.ed-arch`.
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Returns a read borrow of the archive view, when mounted.
	#[must_use]
	pub fn get(self, doc: &Document) -> Option<&ArchiveView> {
		doc.state::<ArchiveView>(self.root)
	}

	/// Calls `f` with the UI document and archive view.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut ArchiveView) -> R,
	) -> Option<R> {
		with_state(doc, self.root, f)
	}
}

/// Interactive archive explorer shown in [`stencil_code::Mode::Archive`].
pub struct ArchiveView {
	/// `div.ed-arch`: focusable root.
	root:         NodeId,
	/// `.ed-arch-head`: summary bar (format badge, stats, filter input).
	head:         NodeId,
	/// `.ed-arch-fmt`: format badge node.
	fmt_el:       NodeId,
	/// `.ed-arch-stats`: summary stats container.
	stats_el:     NodeId,
	/// `input.ed-arch-filter`: substring filter input.
	filter_in:    NodeId,
	/// Container for the password prompt bar/card.
	pw_host:      NodeId,
	/// Container for extraction error banners.
	banner_host:  NodeId,
	/// Column header row (`.ed-arch-cols`).
	cols:         NodeId,
	/// Scrollable entry tree container (`.ed-arch-tree`).
	tree_el:      NodeId,
	/// Waker handed to background workers.
	waker:        Wake,
	/// Archive bytes currently loaded.
	bytes:        Option<Arc<[u8]>>,
	/// Archive file path/name used for format detection.
	name:         String,
	/// Last password entered by the user for this archive.
	password:     Option<String>,
	/// Active password prompt, when an encrypted archive/entry needs one.
	pw_prompt:    Option<PasswordPrompt>,
	/// Password `<input>` node while [`Self::pw_prompt`] is shown.
	pw_input:     Option<NodeId>,
	/// Parsed archive tree once loaded.
	tree:         Option<ArchiveTree>,
	/// Expanded directory paths.
	expanded:     HashSet<String>,
	/// Active filter substring.
	filter:       String,
	/// Last focused or opened row; keyed reconciliation keeps it across
	/// repaints.
	cursor:       Option<NodeId>,
	/// Open/list worker in flight.
	reading:      Option<work::Handle<Result<ArchiveTree, ArchiveFailure>>>,
	/// Entry extraction worker in flight (`(entry_path, handle)`).
	extracting:   Option<(String, work::Handle<ExtractResult>)>,
	/// Non-password extraction error shown in [`Self::banner_host`].
	banner_error: Option<String>,
}

impl ArchiveView {
	/// Mounts an empty archive view into `parent`.
	pub fn mount(ui: &mut Document, parent: NodeId, waker: Wake) -> ArchiveHandle {
		let (
			mut head,
			mut fmt_el,
			mut stats_el,
			mut filter_in,
			mut pw_host,
			mut banner_host,
			mut cols,
			mut tree_el,
		) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let root = ui!(retain ui, parent =>
			<div class="ed-arch" tabindex="-1" role="region" aria-label={tr!("data_archive.region")}>
				<div ref={&mut head} class="ed-arch-head ed-off">
					<span ref={&mut fmt_el} class="ed-arch-fmt"/>
					<div ref={&mut stats_el} class="ed-arch-stats"/>
					<input ref={&mut filter_in} class="ed-arch-filter" type="search" autocomplete="off"
						spellcheck="false"
						placeholder={tr!("data_archive.filter_placeholder")}
						aria-label={tr!("data_archive.filter_label")}/>
				</div>
				<div ref={&mut pw_host} class="ed-off"/>
				<div ref={&mut banner_host} class="ed-off"/>
				<div ref={&mut cols} class="ed-arch-cols ed-off" aria-hidden="true">
					<span class="ed-arch-col-name">{tr!("data_archive.col_name")}</span>
					<span class="ed-arch-col-size">{tr!("data_archive.col_size")}</span>
					<span class="ed-arch-col-packed">{tr!("data_archive.col_packed")}</span>
					<span class="ed-arch-col-method">{tr!("data_archive.col_method")}</span>
				</div>
				<div ref={&mut tree_el} class="ed-arch-tree" role="tree" aria-label={tr!("data_archive.region")}/>
			</div>
		);
		ui.on_event(filter_in, EventKind::Input, move |ui, _| {
			let query = ui.input_value(filter_in).to_owned();
			with_state::<ArchiveView, _>(ui, root, |ui, archive| archive.set_filter(ui, query));
		});
		ui.on(root, EventKind::KeyDown, move |ui, ev| {
			with_state::<ArchiveView, _>(ui, root, |ui, archive| archive.navigate(ui, ev));
		});
		ui.on(tree_el, EventKind::FocusIn, move |ui, ev| {
			with_state::<ArchiveView, _>(ui, root, |ui, archive| {
				if archive.is_row(ui, ev.target) {
					archive.remember_row(ui, ev.target);
				}
			});
		});
		let view = Self {
			root,
			head,
			fmt_el,
			stats_el,
			filter_in,
			pw_host,
			banner_host,
			cols,
			tree_el,
			waker,
			bytes: None,
			name: String::new(),
			password: None,
			pw_prompt: None,
			pw_input: None,
			tree: None,
			expanded: HashSet::default(),
			filter: String::new(),
			cursor: None,
			reading: None,
			extracting: None,
			banner_error: None,
		};
		ui.set_state(root, view);
		ArchiveHandle { root }
	}

	/// `.ed-arch`.
	#[must_use]
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// Returns keyboard focus to the last row, or to the archive itself.
	pub fn focus(&self, ui: &mut Document) {
		let row = self.cursor.filter(|&row| self.is_row(ui, row));
		ui.focus(row.unwrap_or(self.root));
		if let Some(row) = row {
			ui.scroll_into_view_within(row, self.tree_el, ScrollBlock::Nearest);
		}
	}

	fn is_row(&self, ui: &Document, row: NodeId) -> bool {
		ui.contains(row) && ui.parent(row) == Some(self.tree_el) && ui.has_class(row, "ed-arch-row")
	}

	fn tab_stop(&self, ui: &Document) -> Option<NodeId> {
		self.cursor.filter(|&row| self.is_row(ui, row)).or_else(|| {
			ui.children(self.tree_el)
				.first()
				.copied()
				.filter(|&row| self.is_row(ui, row))
		})
	}

	fn remember_row(&mut self, ui: &mut Document, row: NodeId) {
		if self.cursor == Some(row) {
			return;
		}
		if let Some(old) = self.tab_stop(ui) {
			ui.set_attr(old, "tabindex", "-1");
		}
		self.cursor = Some(row);
		ui.set_attr(row, "tabindex", "0");
	}

	fn navigate(&mut self, ui: &mut Document, ev: &mut Event) {
		if ev.mods != Modifiers::default() {
			return;
		}
		let on_root = ev.target == self.root;
		if !on_root && !self.is_row(ui, ev.target) {
			return;
		}
		let rows = ui.children(self.tree_el);
		let at = || rows.iter().position(|&row| row == ev.target);
		let next = match ev.key {
			Some(Key::Home) => rows.first(),
			Some(Key::End) => rows.last(),
			Some(Key::Down) if on_root => rows.first(),
			Some(Key::Up) if on_root => rows.last(),
			Some(Key::Down) => at().and_then(|i| rows.get(i + 1)),
			Some(Key::Up) => at()
				.and_then(|i| i.checked_sub(1))
				.and_then(|i| rows.get(i)),
			_ => return,
		};
		ev.prevent();
		ev.stop();
		if let Some(&next) = next
			&& self.is_row(ui, next)
		{
			self.remember_row(ui, next);
			ui.focus(next);
			ui.scroll_into_view_within(next, self.tree_el, ScrollBlock::Nearest);
		}
	}

	/// Whether no listing or extraction worker is currently running.
	#[must_use]
	pub const fn settled(&self) -> bool {
		self.reading.is_none() && self.extracting.is_none()
	}

	/// Parsed archive tree once loaded.
	#[must_use]
	pub const fn tree(&self) -> Option<&ArchiveTree> {
		self.tree.as_ref()
	}

	/// Whether a password unlock prompt is currently shown.
	#[must_use]
	pub const fn password_prompt_visible(&self) -> bool {
		self.pw_prompt.is_some()
	}

	/// One-line summary for the file toolbar's facts slot.
	#[must_use]
	pub fn summary(&self) -> String {
		let Some(tree) = &self.tree else {
			return String::new();
		};
		let count = format_file_count(tree.file_count);
		let size = human_size(tree.total_size);
		format!("{} · {count} · {size}", tree.format_label)
	}

	/// Loads archive `bytes` named `name` on a background worker. No-op when
	/// the same bytes and name are already shown.
	pub fn show(&mut self, ui: &mut Document, bytes: &Arc<[u8]>, name: &str) {
		if self.bytes.as_ref().is_some_and(|b| Arc::ptr_eq(b, bytes)) && self.name == name {
			return;
		}
		self.clear(ui);
		self.bytes = Some(Arc::clone(bytes));
		name.clone_into(&mut self.name);
		self.spawn_open(ui);
	}

	/// Per frame: polls listing and extraction workers and updates the DOM when
	/// results land. Returns whether more frames are needed.
	pub fn tick(&mut self, ui: &mut Document) -> bool {
		let mut busy = false;
		if let Some(reading) = &self.reading {
			let mut out = None;
			let done = reading.drain(|res| out = Some(res));
			match out {
				Some(Ok(tree)) => {
					self.reading = None;
					ui.remove_class(self.root, "loading");
					self.pw_prompt = None;
					self.pw_input = None;
					self.expanded = tree.default_expanded();
					self.tree = Some(tree);
					self.render_all(ui);
				},
				Some(Err(ArchiveFailure::PasswordRequired(detail))) => {
					self.reading = None;
					ui.remove_class(self.root, "loading");
					self.pw_prompt =
						Some(PasswordPrompt { target: PasswordTarget::Archive, error: detail });
					self.render_all(ui);
				},
				Some(Err(ArchiveFailure::Error(message))) => {
					self.reading = None;
					self.fail(ui, &message);
				},
				None if done => {
					self.reading = None;
					self.fail(ui, &tr!("data_archive.read_stopped"));
				},
				None => busy = true,
			}
		}
		if let Some((_, extracting)) = &self.extracting {
			let mut out = None;
			let done = extracting.drain(|res| out = Some(res));
			match out {
				Some(result) => {
					self.extracting = None;
					match result.outcome {
						Ok(bytes) => {
							self.banner_error = None;
							if matches!(
								self.pw_prompt.as_ref().map(|p| &p.target),
								Some(PasswordTarget::Entry { path, .. }) if *path == result.path
							) {
								self.pw_prompt = None;
								self.pw_input = None;
							}
							self.render_pw_prompt(ui);
							self.render_banner(ui);
							self.render_rows(ui);
							let root = self.root;
							let name = result.display_name;
							ui.after_for(root, 0.0, move |ui| {
								ui.emit(root, EditorAction::OpenAttachment { name, bytes });
							});
						},
						Err(ArchiveFailure::PasswordRequired(detail)) => {
							self.banner_error = None;
							self.pw_prompt = Some(PasswordPrompt {
								target: PasswordTarget::Entry {
									path:         result.path,
									display_name: result.display_name,
								},
								error:  detail,
							});
							self.render_pw_prompt(ui);
							self.render_banner(ui);
							self.render_rows(ui);
						},
						Err(ArchiveFailure::Error(detail)) => {
							let title =
								tr!("data_archive.extract_failed", name = result.display_name.as_str());
							self.banner_error = Some(format!("{title}: {detail}"));
							self.render_banner(ui);
							self.render_rows(ui);
						},
					}
				},
				None if done => {
					self.extracting = None;
					self.render_rows(ui);
				},
				None => busy = true,
			}
		}
		busy
	}

	/// Toggles expansion of the directory at `path` and re-renders the visible
	/// tree rows.
	pub fn toggle_dir(&mut self, ui: &mut Document, path: &str) {
		if !self.expanded.remove(path) {
			self.expanded.insert(path.to_owned());
		}
		self.render_rows(ui);
	}

	/// Updates the substring filter and re-renders the visible tree rows.
	pub fn set_filter(&mut self, ui: &mut Document, query: String) {
		if self.filter == query {
			return;
		}
		self.filter = query;
		self.render_rows(ui);
	}

	/// Starts extracting the file entry at `path` (display name `display_name`)
	/// on a background worker so [`Self::tick`] can emit
	/// [`EditorAction::OpenAttachment`].
	pub fn open_entry(&mut self, ui: &mut Document, path: &str, display_name: &str) {
		if self.extracting.is_some() {
			return;
		}
		let Some(bytes) = self.bytes.clone() else {
			return;
		};
		self.banner_error = None;
		self.render_banner(ui);
		let handle = work::spawn(
			ExtractTask {
				bytes,
				archive_name: self.name.clone(),
				entry_path: path.to_owned(),
				display_name: display_name.to_owned(),
				password: self.password.clone(),
				locale: stencil_i18n::active_locale(),
				done: false,
			},
			self.waker.clone(),
		);
		self.extracting = Some((path.to_owned(), handle));
		self.render_rows(ui);
	}

	/// Stores `password` and retries unlocking the archive or pending entry.
	pub fn submit_password(&mut self, ui: &mut Document, password: String) {
		if password.is_empty() {
			return;
		}
		self.password = Some(password);
		let target = self
			.pw_prompt
			.as_ref()
			.map_or(PasswordTarget::Archive, |p| p.target.clone());
		match target {
			PasswordTarget::Archive => self.spawn_open(ui),
			PasswordTarget::Entry { path, display_name } => {
				self.open_entry(ui, &path, &display_name);
			},
		}
	}

	/// Dismisses any visible extraction error banner.
	fn dismiss_banner(&mut self, ui: &mut Document) {
		self.banner_error = None;
		self.render_banner(ui);
	}

	/// Spawns the archive listing worker with the current bytes and password.
	fn spawn_open(&mut self, ui: &mut Document) {
		let Some(bytes) = self.bytes.clone() else {
			return;
		};
		self.reading = Some(work::spawn(
			OpenTask {
				bytes,
				name: self.name.clone(),
				password: self.password.clone(),
				locale: stencil_i18n::active_locale(),
				done: false,
			},
			self.waker.clone(),
		));
		ui.add_class(self.root, "loading");
		ui.remove_class(self.root, "failed");
	}

	/// Resets view state before showing a different archive.
	fn clear(&mut self, ui: &mut Document) {
		self.reading = None;
		self.extracting = None;
		self.tree = None;
		self.password = None;
		self.pw_prompt = None;
		self.pw_input = None;
		self.banner_error = None;
		self.expanded.clear();
		self.filter.clear();
		self.cursor = None;
		ui.set_input_value(self.filter_in, "");
		self.render_all(ui);
		ui.remove_class(self.root, "loading");
		ui.remove_class(self.root, "failed");
	}

	/// Re-renders header, password prompt, banner, columns, and tree rows.
	fn render_all(&mut self, ui: &mut Document) {
		let has_tree = self.tree.is_some();
		ui.toggle_class(self.head, "ed-off", !has_tree);
		ui.toggle_class(self.cols, "ed-off", !has_tree);
		ui.toggle_class(self.tree_el, "ed-off", !has_tree);
		self.render_header(ui);
		self.render_pw_prompt(ui);
		self.render_banner(ui);
		self.render_rows(ui);
	}

	/// Populates the summary header bar from [`Self::tree`].
	fn render_header(&self, ui: &mut Document) {
		ui!(patch ui, self.fmt_el =>
			<span class="ed-arch-fmt">
				if let Some(tree) = &self.tree {
					<i:box/>{&tree.format_label}
				}
			</span>
		);
		ui!(patch ui, self.stats_el =>
			<div class="ed-arch-stats">
				if let Some(tree) = &self.tree {
					<span class="ed-arch-stat">{format_file_count(tree.file_count)}</span>
					<span class="ed-arch-stat">
						{format!("{} → {}", human_size(tree.total_size), human_size(tree.effective_compressed()))}
					</span>
					if let Some(pct) = tree.savings_percent() {
						<span class="ed-arch-stat ratio">{tr!("data_archive.saved_ratio", pct = pct)}</span>
					}
				}
			</div>
		);
	}

	/// Populates the password prompt card (whole archive) or bar (single entry).
	fn render_pw_prompt(&mut self, ui: &mut Document) {
		let root = self.root;
		let mut input: Option<NodeId> = None;
		ui!(patch ui, self.pw_host =>
			<div class:ed-off={self.pw_prompt.is_none()}>
				if let Some(prompt) = &self.pw_prompt {
					<div class="ed-arch-pw" class:card={self.tree.is_none()} role="dialog" aria-label={tr!("data_archive.password_title")}>
						<span class="ed-arch-pw-ic"><i:lock/></span>
						<div class="ed-arch-pw-copy">
							<div class="ed-arch-pw-t">{tr!("data_archive.password_title")}</div>
							<div class="ed-arch-pw-s">
								{match &prompt.target {
									PasswordTarget::Archive => tr!("data_archive.password_prompt").into_owned(),
									PasswordTarget::Entry { display_name, .. } =>
										tr!("data_archive.password_entry_prompt", name = display_name.as_str()),
								}}
							</div>
							if let Some(error) = &prompt.error {
								<div class="ed-arch-pw-s err" role="alert">{error}</div>
							}
						</div>
						<div class="ed-arch-pw-form">
							<input ref={&mut input} class="ed-arch-pw-in" type="password" autocomplete="off"
								placeholder={tr!("data_archive.password_placeholder")}
								aria-label={tr!("data_archive.password_placeholder")}
								on:keydown={move |ui, ev| {
									if ev.key == Some(Key::Enter) {
										ev.prevent();
										ev.stop();
										submit_password_input(ui, root);
									}
								}}/>
							<button class="btn sm" type="button" on:click={move |ui, _| submit_password_input(ui, root)}>
								{tr!("data_archive.unlock")}
							</button>
						</div>
					</div>
				}
			</div>
		);
		self.pw_input = input;
		if let Some(pw) = input {
			ui.set_input_value(pw, "");
			ui.focus(pw);
		}
	}

	/// Populates the inline extraction-error banner when present.
	fn render_banner(&self, ui: &mut Document) {
		let root = self.root;
		ui!(patch ui, self.banner_host =>
			<div class:ed-off={self.banner_error.is_none()}>
				if let Some(message) = &self.banner_error {
					<div class="ed-arch-banner" role="alert">
						<i:warn/>
						<span class="ed-arch-banner-t">{message}</span>
						<button class="icon-btn" type="button" aria-label={tr!("file_actions.close")}
							on:click={move |ui, _| {
								with_state::<ArchiveView, _>(ui, root, |ui, archive| archive.dismiss_banner(ui));
							}}>
							<i:x/>
						</button>
					</div>
				}
			</div>
		);
	}

	/// Patches the visible rows inside [`Self::tree_el`].
	fn render_rows(&self, ui: &mut Document) {
		self.patch_tree(ui, None);
	}

	fn patch_tree(&self, ui: &mut Document, failure: Option<&str>) {
		let rows = self
			.tree
			.as_ref()
			.map_or_else(Vec::new, |tree| tree.visible_rows(&self.expanded, &self.filter));
		let root = self.root;
		let busy_path = self.extracting.as_ref().map(|(p, _)| p.as_str());
		let entries = rows.iter().map(|row| {
			let node = row.node;
			let is_dir = node.kind == EntryKind::Directory;
			let kind = if is_dir {
				IconEntry::Folder { open: row.expanded }
			} else {
				IconEntry::File { exec: false }
			};
			let basename = node.name.rsplit('/').next().unwrap_or(&node.name);
			(
				row,
				node,
				is_dir,
				Icon::for_entry(basename, kind),
				node.path.clone(),
				basename.to_owned(),
			)
		});
		ui!(patch ui, self.tree_el =>
			<div class="ed-arch-tree">
				if let Some(why) = failure {
					<div class="ed-err" role="status">
						<span class="ed-err-ic"><i:box/></span>
						<div class="ed-err-t">{tr!("data_archive.read_failed")}</div>
						<div class="ed-err-s">{why}</div>
					</div>
				} else if self.tree.is_some() && rows.is_empty() {
					<div class="ed-arch-empty">
						{if self.filter.trim().is_empty() {
							tr!("data_archive.empty")
						} else {
							tr!("data_archive.no_matches")
						}}
					</div>
				}
				for (row, node, is_dir, icon, path, display_name) in entries, key = (node.path.clone(), is_dir) {
					<button class="ed-arch-row" class:dir={is_dir} class:file={!is_dir}
						class:encrypted={node.encrypted} class:busy={busy_path == Some(node.path.as_str())}
						type="button" role="treeitem" tabindex="-1"
						aria-expanded={is_dir.then_some(if row.expanded { "true" } else { "false" })}
						style:padding-left={BASE_PAD_PX + row.depth.min(MAX_INDENT) * INDENT_PX}
						on:click={move |ui, ev| {
							with_state::<ArchiveView, _>(ui, root, |ui, archive| {
								archive.remember_row(ui, ev.current);
								if is_dir {
									archive.toggle_dir(ui, &path);
								} else {
									archive.open_entry(ui, &path, &display_name);
								}
							});
						}}>
						<span class="ed-arch-lead">
							<span class="ed-arch-chev" aria-hidden="true">
								if is_dir {
									<i:{if row.expanded { Icon::Chev } else { Icon::ChevR }}/>
								}
							</span>
							<span class="ed-arch-ic" aria-hidden="true"><i:{icon}/></span>
							if let Some((parent, basename)) = node.name.rsplit_once('/') {
								<span class="ed-arch-name">{basename}</span>
								<span class="ed-arch-parent" title={&node.path}>{parent}</span>
							} else {
								<span class="ed-arch-name">{&node.name}</span>
							}
							if let Some(target) = &node.link_target {
								<span class="ed-arch-link">{format!("→ {target}")}</span>
							}
							if node.encrypted {
								<span class="ed-arch-lock" title={tr!("data_archive.encrypted")} aria-label={tr!("data_archive.encrypted")}>
									<i:lock/>
								</span>
							}
						</span>
						<span class="ed-arch-size">{human_size(node.size)}</span>
						<span class="ed-arch-packed">{node.compressed.map_or_else(String::new, human_size)}</span>
						<span class="ed-arch-method">
							{if is_dir {
								format_file_count(node.file_count)
							} else {
								format_entry_method(node.size, node.compressed, node.method.as_deref())
							}}
						</span>
					</button>
				}
			</div>
		);
		if let Some(row) = self.tab_stop(ui) {
			ui.set_attr(row, "tabindex", "0");
		}
	}

	/// Shows why the archive could not be opened.
	fn fail(&mut self, ui: &mut Document, why: &str) {
		tracing::warn!(error = why, "cannot open archive");
		ui.remove_class(self.root, "loading");
		ui.add_class(self.root, "failed");
		self.pw_prompt = None;
		self.render_pw_prompt(ui);
		ui.remove_class(self.tree_el, "ed-off");
		self.patch_tree(ui, Some(why));
	}
}

/// Reads the password input of archive view `root` and submits it.
fn submit_password_input(ui: &mut Document, root: NodeId) {
	with_state::<ArchiveView, _>(ui, root, |ui, archive| {
		let Some(input) = archive.pw_input else {
			return;
		};
		let password = ui.input_value(input).to_owned();
		archive.submit_password(ui, password);
	});
}

/// Resolves the [`Format`] of `bytes` named `name`.
fn resolve_format(name: &str, bytes: &[u8]) -> Option<Format> {
	Format::detect(name, bytes)
}

/// Opens an archive from `bytes` (with an optional `password` when supported).
fn open_archive<'a>(
	bytes: &'a [u8],
	format: Format,
	limits: Limits,
	password: Option<&str>,
) -> Result<Archive<'a>, Error> {
	Archive::open_with_password(bytes, format, limits, password)
}

/// Reads `entry` from `archive` under `limits` (with an optional `password`
/// when supported).
fn read_archive_entry<'a>(
	archive: &Archive<'a>,
	entry: &Entry,
	limits: Limits,
	password: Option<&str>,
) -> Result<std::borrow::Cow<'a, [u8]>, Error> {
	archive.read_entry_with_password(entry, limits, password)
}

/// Classifies a `stencil_archive::Error` into password-required vs general
/// failure.
fn classify_error(err: Error, had_password: bool) -> ArchiveFailure {
	match err {
		Error::Encrypted(_) | Error::PasswordRequired => {
			ArchiveFailure::PasswordRequired(had_password.then(|| err.to_string()))
		},
		Error::WrongPassword => ArchiveFailure::PasswordRequired(Some(err.to_string())),
		other => ArchiveFailure::Error(other.to_string()),
	}
}

/// Background task that opens an archive and builds its [`ArchiveTree`].
struct OpenTask {
	/// Raw archive bytes.
	bytes:    Arc<[u8]>,
	/// Archive file name/path for format detection.
	name:     String,
	/// Optional password supplied by the user.
	password: Option<String>,
	/// Active locale of the view that spawned this task.
	locale:   stencil_i18n::Locale,
	/// Published flag.
	done:     bool,
}

impl work::Task for OpenTask {
	type Out = Result<ArchiveTree, ArchiveFailure>;

	fn run(&mut self, _budget: &work::Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let res = stencil_i18n::with_locale(self.locale.clone(), || {
				let Some(format) = resolve_format(&self.name, &self.bytes) else {
					return Err(ArchiveFailure::Error(
						tr!("data_archive.unsupported_format").into_owned(),
					));
				};
				let had_pw = self.password.is_some();
				let archive =
					open_archive(&self.bytes, format, Limits::DEFAULT, self.password.as_deref())
						.map_err(|err| classify_error(err, had_pw))?;
				let fallback = fallback_stream_name(&self.name);
				Ok(ArchiveTree::build(
					archive.format().label(),
					archive.entries(),
					self.bytes.len() as u64,
					fallback.as_deref(),
				))
			});
			out.push(res);
		}
		true
	}
}

/// Background task that extracts a single entry from an archive.
struct ExtractTask {
	/// Raw archive bytes.
	bytes:        Arc<[u8]>,
	/// Archive file name/path for format detection.
	archive_name: String,
	/// Normalized entry path inside the archive.
	entry_path:   String,
	/// File name passed to [`EditorAction::OpenAttachment`].
	display_name: String,
	/// Optional password supplied by the user.
	password:     Option<String>,
	/// Active locale of the view that spawned this task.
	locale:       stencil_i18n::Locale,
	/// Published flag.
	done:         bool,
}

impl work::Task for ExtractTask {
	type Out = ExtractResult;

	fn run(&mut self, _budget: &work::Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let outcome = stencil_i18n::with_locale(self.locale.clone(), || {
				let Some(format) = resolve_format(&self.archive_name, &self.bytes) else {
					return Err(ArchiveFailure::Error(
						tr!("data_archive.unsupported_format").into_owned(),
					));
				};
				let had_pw = self.password.is_some();
				let archive =
					open_archive(&self.bytes, format, Limits::DEFAULT, self.password.as_deref())
						.map_err(|err| classify_error(err, had_pw))?;
				let entry = archive
					.find(&self.entry_path)
					.or_else(|| {
						(archive.entries().len() == 1)
							.then(|| archive.first())
							.flatten()
					})
					.ok_or_else(|| {
						ArchiveFailure::Error(Error::NotFound(self.entry_path.clone()).to_string())
					})?;
				let raw =
					read_archive_entry(&archive, entry, Limits::DEFAULT, self.password.as_deref())
						.map_err(|err| classify_error(err, had_pw))?;
				Ok(Arc::from(raw.as_ref()))
			});
			out.push(ExtractResult {
				path: self.entry_path.clone(),
				display_name: self.display_name.clone(),
				outcome,
			});
		}
		true
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc, time::Duration};

	use stencil_archive::{Method, zip::Builder};
	use stencil_code::{Kind, Mode};
	use stencil_ui::{
		InputEvent,
		css::{Keyword as K, Property as P},
	};

	use super::*;
	use crate::{EditorAction, FileHandle, FileView, Status};

	struct TestApp {
		doc:         Document,
		file:        FileHandle,
		attachments: Rc<RefCell<Vec<(String, Arc<[u8]>)>>>,
	}

	fn sample_zip() -> Vec<u8> {
		let repeated = b"hello archive world! ".repeat(64);
		Builder::new()
			.stored("z_readme.md", b"# Hello\n")
			.deflated("src/main.rs", &repeated)
			.stored("src/nested/util.rs", b"pub fn answer() -> u32 { 42 }\n")
			.stored("assets/logo.txt", b"LOGO")
			.stored("a_top.txt", b"top")
			.finish(b"")
	}

	fn mount_archive(name: &str, bytes: Vec<u8>) -> TestApp {
		let mut doc = Document::new();
		stencil_kit::add_sheets(&mut doc, crate::SHEETS);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		doc.style(body)
			.set(P::Display, K::Flex)
			.set(P::Height, 600.0);
		let source = Rc::new(RefCell::new(None));
		let file = FileView::mount(&mut doc, body, Kind::Archive, Mode::Archive, false, source);
		let attachments = Rc::new(RefCell::new(Vec::new()));
		let att = Rc::clone(&attachments);
		doc.on_action::<EditorAction>(file.root(), move |_, action| {
			if let EditorAction::OpenAttachment { name, bytes } = action {
				att.borrow_mut().push((name.clone(), Arc::clone(bytes)));
				true
			} else {
				false
			}
		});
		let status = Status { path: name.to_owned(), ..Status::default() };
		let bytes = Arc::<[u8]>::from(bytes);
		file.with_view(&mut doc, |ui, v| {
			v.status(ui, &status, 0.0);
			v.show_bytes(ui, &bytes);
		});
		let mut app = TestApp { doc, file, attachments };
		settle(&mut app);
		app
	}

	fn settle(app: &mut TestApp) {
		let base = app.doc.now;
		for step in 0..400 {
			let now = base + f64::from(step) * 16.0;
			app.doc.update(now);
			let busy = app.file.tick(&mut app.doc, now, true);
			app.file
				.with_view(&mut app.doc, |ui, file| file.fit(ui, None));
			app.doc.run_callbacks();
			app.doc.update(now);
			let settled = app
				.file
				.view(&app.doc)
				.is_none_or(|v| v.media_settled(&app.doc));
			if settled && !busy && !app.doc.frame_callbacks_pending() {
				return;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		panic!("ArchiveView did not settle within timeout");
	}

	#[test]
	fn tree_builder_nests_sorts_dirs_first_computes_totals_and_filters() {
		let bytes = sample_zip();
		let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
		let tree =
			ArchiveTree::build(archive.format().label(), archive.entries(), bytes.len() as u64, None);

		assert_eq!(tree.format_label, "ZIP");
		assert_eq!(tree.file_count, 5);
		assert_eq!(tree.dir_count, 3); // assets, src, src/nested

		// Directories are sorted before files, then case-insensitively by name.
		let root_names: Vec<&str> = tree.roots.iter().map(|n| n.name.as_str()).collect();
		assert_eq!(root_names, vec!["assets", "src", "a_top.txt", "z_readme.md"]);
		assert_eq!(tree.roots[0].kind, EntryKind::Directory);
		assert_eq!(tree.roots[1].kind, EntryKind::Directory);
		assert_eq!(tree.roots[2].kind, EntryKind::File);

		// Nested folder inside `src` sorts before `main.rs`.
		let src = &tree.roots[1];
		let src_names: Vec<&str> = src.children.iter().map(|n| n.name.as_str()).collect();
		assert_eq!(src_names, vec!["nested", "main.rs"]);
		assert_eq!(src.file_count, 2);
		assert_eq!(src.children[0].children[0].path, "src/nested/util.rs");

		// Totals and compression savings ratio.
		let expected_uncompressed = 8 + (21 * 64) + 30 + 4 + 3;
		assert_eq!(tree.total_size, expected_uncompressed as u64);
		let compressed = tree.total_compressed.expect("zip tracks compressed size");
		assert!(compressed < tree.total_size);
		let pct = tree.savings_percent().expect("non-zero uncompressed");
		assert!(pct > 50 && pct <= 100, "unexpected savings: {pct}%");

		// Expanding folders reveals children; collapsed folders hide them.
		let mut expanded = HashSet::default();
		let collapsed_rows: Vec<&str> = tree
			.visible_rows(&expanded, "")
			.into_iter()
			.map(|r| r.node.path.as_str())
			.collect();
		assert_eq!(collapsed_rows, vec!["assets", "src", "a_top.txt", "z_readme.md"]);

		expanded.insert(String::from("src"));
		let open_src: Vec<(&str, usize)> = tree
			.visible_rows(&expanded, "")
			.into_iter()
			.map(|r| (r.node.path.as_str(), r.depth))
			.collect();
		assert_eq!(open_src, vec![
			("assets", 0),
			("src", 0),
			("src/nested", 1),
			("src/main.rs", 1),
			("a_top.txt", 0),
			("z_readme.md", 0),
		]);

		// Filtering auto-expands ancestor folders and matches case-insensitively.
		let filtered: Vec<&str> = tree
			.visible_rows(&HashSet::default(), "UTIL")
			.into_iter()
			.map(|r| r.node.path.as_str())
			.collect();
		assert_eq!(filtered, vec!["src", "src/nested", "src/nested/util.rs"]);
	}

	#[test]
	fn explicit_directories_at_the_cap_are_only_shown_when_empty() {
		let prefix = "folder/".repeat(MAX_TREE_DEPTH - 1);
		let path = format!("{prefix}pkg/main.rs");
		let empty = format!("{prefix}pkg-other/");
		let bytes = Builder::new()
			.stored(&format!("{prefix}pkg/"), b"")
			.stored(&empty, b"")
			.stored(&path, b"fn main() {}")
			.finish(b"");
		let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
		let tree = ArchiveTree::build("ZIP", archive.entries(), bytes.len() as u64, None);
		assert_eq!(tree.file_count, 1);
		assert_eq!(tree.dir_count, MAX_TREE_DEPTH);
		assert_eq!(tree.total_size, 12);
		let rows = tree.visible_rows(&HashSet::default(), "pkg");
		let leaves: Vec<_> = rows
			.iter()
			.filter(|row| row.depth == MAX_TREE_DEPTH - 1)
			.map(|row| (row.node.name.as_str(), row.node.kind))
			.collect();
		assert_eq!(leaves, [("pkg-other", EntryKind::Directory), ("pkg/main.rs", EntryKind::File)]);
	}

	#[test]
	fn deep_archive_paths_stay_filterable_and_open_under_their_basename() {
		let prefix = "é/".repeat(MAX_TREE_DEPTH + 4);
		let path = format!("{prefix}retained.txt");
		let sibling = format!("{prefix}sibling.txt");
		let bytes = Builder::new()
			.stored(&path, b"keep this")
			.stored(&sibling, b"and this")
			.finish(b"");
		let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
		let tree = ArchiveTree::build("ZIP", archive.entries(), bytes.len() as u64, None);
		assert_eq!(tree.file_count, 2);
		assert_eq!(tree.dir_count, MAX_TREE_DEPTH - 1);
		assert_eq!(tree.total_size, 17);
		let rows = tree.visible_rows(&HashSet::default(), "RETAINED.TXT");
		assert_eq!(rows.len(), MAX_TREE_DEPTH);
		assert_eq!(rows[1].node.path, "é/é");
		let leaf = rows.last().unwrap();
		assert_eq!(leaf.depth, MAX_TREE_DEPTH - 1);
		assert_eq!(leaf.node.path, path);
		assert_eq!(leaf.node.name, path["é/".len() * (MAX_TREE_DEPTH - 1)..]);
		let mut app = mount_archive("deep.zip", bytes);
		let handle = app.file.view(&app.doc).unwrap().archive().unwrap();
		handle.with(&mut app.doc, |ui, view| view.set_filter(ui, "retained.txt".into()));
		let tree_el = handle.get(&app.doc).unwrap().tree_el;
		let row = *app
			.doc
			.children(tree_el)
			.last()
			.expect("matching archive entry");
		app.doc.click(row);
		settle(&mut app);
		let attachments = app.attachments.borrow();
		let [(name, contents)] = attachments.as_slice() else {
			panic!("expected one opened archive entry");
		};
		assert_eq!(name, "retained.txt");
		assert_eq!(contents.as_ref(), b"keep this");
	}

	#[test]
	fn savings_and_entry_method_formatting() {
		assert_eq!(savings_percent(0, 0), None);
		assert_eq!(savings_percent(100, 100), Some(0));
		assert_eq!(savings_percent(100, 120), Some(0));
		assert_eq!(savings_percent(1000, 250), Some(75));
		assert_eq!(format_entry_method(1000, Some(250), Some("Deflate")), "75% · Deflate");
		assert_eq!(format_entry_method(100, Some(100), Some("Stored")), "Stored");
		assert_eq!(format_entry_method(0, Some(0), Some("Stored")), "Stored");
	}

	fn press(doc: &mut Document, key: Key) {
		doc.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
	}

	#[test]
	fn keyboard_opens_the_focused_entry_and_remembers_it() {
		let mut app = mount_archive("bundle.zip", sample_zip());
		let archive_handle = {
			let file = app.file.view(&app.doc).expect("file");
			assert!(file.media_settled(&app.doc));
			let summary = file.summary(&app.doc);
			assert!(summary.contains("ZIP"));
			assert!(summary.contains("5 files"));
			file.archive().expect("archive handle")
		};
		archive_handle.with(&mut app.doc, |ui, archive| archive.focus(ui));
		for key in [Key::Home, Key::Down, Key::Enter, Key::Down, Key::Enter, Key::Down] {
			press(&mut app.doc, key);
		}
		let selected = app.doc.focused().unwrap();
		press(&mut app.doc, Key::Enter);
		settle(&mut app);

		app.doc.blur();
		archive_handle.with(&mut app.doc, |ui, archive| archive.focus(ui));
		assert_eq!(app.doc.focused(), Some(selected));
		let attachments = app.attachments.borrow();
		assert_eq!(attachments.len(), 1);
		let (name, payload) = &attachments[0];
		assert_eq!(name, "util.rs");
		assert_eq!(payload.as_ref(), b"pub fn answer() -> u32 { 42 }\n");
	}

	#[test]
	fn archive_navigation_reveals_rows_and_leaves_the_filter_in_control() {
		let mut zip = Builder::new();
		for i in 0..48 {
			zip = zip.stored(&format!("file-{i:02}.txt"), b"content");
		}
		let mut app = mount_archive("many.zip", zip.finish(b""));
		let ui = &mut app.doc;
		let root = ui.query_all_in(ui.body(), ".ed-arch").unwrap()[0];
		let tree = ui.query_all_in(root, ".ed-arch-tree").unwrap()[0];
		let filter = ui.query_all_in(root, ".ed-arch-filter").unwrap()[0];
		let first = ui.children(tree)[0];
		let last = *ui.children(tree).last().unwrap();
		ui.focus(root);
		press(ui, Key::Down);
		press(ui, Key::Up);
		assert_eq!(ui.focused(), Some(first), "Up does not wrap at the start");
		assert!(ui.rect(last).raw().bottom() > ui.rect(tree).raw().bottom());
		press(ui, Key::End);
		press(ui, Key::Down);
		assert_eq!(ui.focused(), Some(last), "Down does not wrap at the end");
		assert!(ui.rect(last).raw().bottom() <= ui.rect(tree).raw().bottom());

		ui.focus(filter);
		ui.handle_input(InputEvent::Text("file-21".into()));
		press(ui, Key::Down);
		assert_eq!(ui.focused(), Some(filter));
		press(ui, Key::Tab);
		let row = ui.focused().unwrap();
		assert_eq!(ui.children(tree), &[row]);
		assert!(ui.text_content(row).contains("file-21.txt"));

		ui.focus(filter);
		ui.select_input(filter);
		ui.handle_input(InputEvent::Text("no match".into()));
		ui.focus(root);
		press(ui, Key::Down);
		assert_eq!(ui.focused(), Some(root));
		assert!(app.attachments.borrow().is_empty());
	}

	#[test]
	fn encrypted_entry_surfaces_password_prompt() {
		let encrypted_zip = Builder::new()
			.entry(b"secret.txt", b"classified", Method::Stored, 1)
			.finish(b"");
		let mut app = mount_archive("locked.zip", encrypted_zip);
		let archive_handle = app
			.file
			.view(&app.doc)
			.expect("file")
			.archive()
			.expect("archive handle");
		archive_handle.with(&mut app.doc, |ui, archive| {
			assert!(!archive.password_prompt_visible());
			archive.open_entry(ui, "secret.txt", "secret.txt");
		});
		settle(&mut app);

		let archive_handle = app
			.file
			.view(&app.doc)
			.expect("file")
			.archive()
			.expect("archive handle");
		let archive = archive_handle.get(&app.doc).expect("archive view");
		assert!(archive.password_prompt_visible());
		assert!(app.attachments.borrow().is_empty());
	}
}

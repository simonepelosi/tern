//! Desktop 3-way merge conflict resolver (`A (Current) | B (Incoming)` over
//! `Output` + collapsible `AI Merge Summary`).
//!
//! Mounted inside a git block's `.gb-surface` alongside `.kd` and shown on
//! desktop whenever `RepoSession::merge` is open. All pure conflict state
//! transitions live in `stencil_git::merge`.

use std::{ops::Range, sync::Arc};

use stencil_git::{
	merge::{
		BOTTOM_OUTPUT_INITIAL_SIZE_PERCENT, BinarySelection, BinarySide, ConflictChunk, ConflictKind,
		ConflictSide, Diff3Side, MergeDoc, MergeHunk, ModifyDeleteChoice, PickedLine, SaveChoice,
		SaveError, SavePrompt, VERTICAL_SPLIT_MIN_SIZE, binary_has_unresolved, both_deleted_choices,
		map_scroll_position, modify_delete_choices, save_prompt, select_binary_side, split_lines,
		validate_save, wrap_conflict_index,
	},
	notes::Level,
	ops::Op,
	repo::{MergeAiState, MergeSession},
};
use stencil_i18n::tr;
use stencil_image::{Format, Limits, PremulBitmap};
use stencil_kit::{SubmitPolicy, TextArea, TextAreaAction};
use stencil_ui::{
	Document, EventKind, ImageKey, NodeId, PaintCx, Painted, PointerButton, ScrollBehavior,
	css::{Length, Property as P},
	gfx::{self, ImageData, ImageFormat},
	ui,
};
use tern_icons::Icon;

use crate::view::{
	Tern, diff,
	git::{self, Origin, avatar::AuthorAvatar, fmt},
};

/// Estimated line height (px) for conflict navigation and scroll mapping.
const ROW_H: f32 = 22.0;
/// Extra logical rows mounted above and below each pane's visible viewport.
const OVERSCAN: usize = 24;
/// Minimum remaining overscan rows before shifting a pane's mounted window
/// during continuous scrolling (hysteresis avoids re-patching every tick).
const REWINDOW_MARGIN: usize = 8;
/// Fallback viewport height (px) before the first layout completes.
const DEFAULT_VIEW_H: f32 = 900.0;
/// Maximum pixels decoded for an inline image conflict thumbnail.
const MAX_IMG_PIXELS: u64 = 16_000_000;
/// Bytes of one line the code panes draw: a minified file's line is
/// megabytes, which would stall every frame it is laid out in.
const MAX_ROW_BYTES: usize = 8 << 10;
/// Bytes of one conflict's Output the inline editor takes on; a larger one
/// stays a list of picked lines.
const MAX_EDIT_BYTES: usize = 256 << 10;
/// Rows an inline Output editor's heading and padding take.
const EDITOR_CHROME_ROWS: usize = 2;

/// A question asked in the resolver's banner before something is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
	/// Closing drops the unsaved picks and edits.
	Discard,
	/// Resetting drops them.
	Reset,
	/// The working-tree file was edited elsewhere during the conflict, and
	/// saving the Output (`None`) or taking a side replaces that.
	Overwrite(Option<ConflictSide>),
}

/// Actions emitted by controls inside the 3-way merge resolver.
#[derive(Clone)]
enum MergeAction {
	ToggleWrap,
	AutoResolveAi,
	OpenExternalTool,
	RequestSave,
	ConfirmSave(SaveChoice),
	DismissPrompt,
	Confirm(Ask),
	DismissAsk,
	Close,
	ToggleWholeSide(Diff3Side),
	ToggleChunk(usize, Diff3Side),
	ToggleLine(usize, Diff3Side, usize),
	UnpickOutput(usize, usize),
	EditChunk(usize, String),
	ToggleEditOutput,
	RequestReset,
	ResetConflict(usize),
	StepConflict(isize),
	JumpConflict(usize),
	ToggleAiSummary,
	ToggleCommitCard(Diff3Side),
	CloseCommitCard,
	ModifyDelete(ModifyDeleteChoice),
	TakeSide(ConflictSide),
}

/// Which split handle is currently being dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragAxis {
	/// Vertical split between top (`A | B`) and bottom (`Output`).
	Vertical,
	/// Horizontal split between Left (`A`) and Right (`B`).
	TopHorizontal,
	/// Horizontal split between `Output` and `AI Merge Summary`.
	BottomHorizontal,
}

/// Active pointer drag state for a split divider.
#[derive(Clone, Copy, Debug)]
struct SplitDrag {
	axis:   DragAxis,
	start:  f32,
	origin: f32,
	span:   f32,
}

/// Uploaded preview images for an Image conflict (owned by `.km` root).
#[derive(Clone, Debug, Default)]
struct ImagePreviews {
	loaded:   Option<(String, u64)>,
	left:     Option<(ImageKey, u32, u32)>,
	right:    Option<(ImageKey, u32, u32)>,
	ancestor: Option<(ImageKey, u32, u32)>,
}

/// Cached render key for [`MergeView::last_rev`].
struct RenderRev {
	path:        String,
	stamp:       u64,
	wrap:        bool,
	edit_output: bool,
	prompt:      Option<SavePrompt>,
	ask:         Option<Ask>,
	commit_card: Option<Diff3Side>,
	is_here:     bool,
	gone:        bool,
	i18n:        u64,
}

/// Mounted state of a git block's 3-way merge conflict resolver.
#[derive(Default)]
pub struct MergeView {
	/// `.km` root element inside `.gb-surface`.
	root:            NodeId,
	/// Left (A), Right (B), and Output scrollable code containers.
	scroll_left:     NodeId,
	scroll_right:    NodeId,
	scroll_output:   NodeId,
	/// Left (A), Right (B), and Output `.km-code` slots for virtualized
	/// viewport-windowed patching on scroll.
	code_slots:      [NodeId; 3],
	/// Output header `N / M` conflict counter node updated directly on scroll.
	nav_info:        NodeId,
	/// Total conflict chunks in the loaded document.
	total_conflicts: usize,
	/// Mounted logical row window `[start..end)` for `(Left, Right, Output)`.
	pane_windows:    [Range<usize>; 3],
	/// Total logical rows for `(Left, Right, Output)`, synced alongside
	/// `hunk_lengths`.
	pane_totals:     [usize; 3],
	/// Cached single-hunk split lines for `ConflictKind::AutoResolvableText`.
	auto_hunks:      Vec<MergeHunk>,
	/// Whether `.km` was open on the previous sync.
	open:            bool,
	/// Last loaded `(path, doc_gen)` so per-file UI state resets whenever the
	/// file or loaded document generation changes.
	last_doc:        Option<(String, u64)>,
	/// Last rendered revision key.
	last_rev:        Option<RenderRev>,
	/// Vertical split share for the top `A | B` section (%).
	top_pct:         f32,
	/// Horizontal split share for Left `A` inside top (%).
	left_pct:        f32,
	/// Horizontal split share for `Output` when AI summary is visible (%).
	output_pct:      f32,
	/// Active splitter drag.
	drag:            Option<SplitDrag>,
	/// Per-pane pending programmatic scroll echo counts `(left, right, output)`
	/// so async `EventKind::Scroll` echoes do not loop back.
	scroll_echo:     [u32; 3],
	/// Direct Output editing toggle (shows editable `TextArea`s for conflict
	/// hunks).
	edit_output:     bool,
	/// Pending Save confirmation prompt (`SavePrompt::TextUnresolvedPrompt` /
	/// `ImageAncestorPrompt`).
	save_prompt:     Option<SavePrompt>,
	/// Pending question before unsaved or outside work is lost.
	ask:             Option<Ask>,
	/// Which side's commit hover card popover is currently shown.
	commit_card:     Option<Diff3Side>,
	/// Uploaded image previews for `ConflictKind::Image`.
	previews:        ImagePreviews,
	/// Whether we have already jumped to the first conflict for the loaded
	/// document.
	jumped_first:    bool,
	/// Cached hunk line counts for `(Left, Right, Output)` synced whenever
	/// `(doc_gen, stamp, edit_output)` changes, so `on_pane_scroll` never
	/// touches or clones `MergeDoc`.
	hunk_lengths:    [Vec<usize>; 3],
	/// Cached hunk-index to nearest conflict-index lookup synced alongside
	/// `hunk_lengths`.
	hunk_conflict:   Vec<usize>,
	/// Cache key `(doc_gen, stamp, edit_output)` for `hunk_lengths` and
	/// `hunk_conflict`.
	hunk_cache_key:  Option<(u64, u64, bool)>,
}

impl MergeView {
	/// Initializes default split ratios matching the spec (`50%` top/bottom,
	/// `50%` A/B, `60%` Output).
	pub fn new() -> Self {
		Self {
			top_pct: 50.0,
			left_pct: 50.0,
			output_pct: BOTTOM_OUTPUT_INITIAL_SIZE_PERCENT,
			..Self::default()
		}
	}
}

/// Mounts block `id`'s merge resolver container into its `.gb-surface`.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(surface) = git::view(app, id).map(|v| v.regions.surface) else {
		return;
	};
	let ui = &mut app.ui;
	let root = ui!(retain ui, surface => <div class="km" tabindex="-1"/>);
	ui.on_action::<MergeAction>(root, move |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_action(app, id, act));
		true
	});
	if let Some(view) = git::view_mut(app, id) {
		if view.merge.top_pct <= 0.0 {
			view.merge = MergeView::new();
		}
		view.merge.root = root;
	}
}

/// Syncs block `id`'s merge resolver with its repository's
/// `RepoSession::merge`.
pub fn sync(app: &mut Tern, id: u64) {
	let phone = crate::view::phone::on(app);
	let Some(surface) = git::view(app, id).map(|v| v.regions.surface) else {
		return;
	};
	let active = !phone && git::repo(app, id).is_some_and(|r| r.merge.is_some());
	app.ui.toggle_class(surface, "km-open", active);

	let Some((root, edit_output, prompt, ask, card, top_pct, left_pct, output_pct)) =
		git::view(app, id).map(|v| {
			(
				v.merge.root,
				v.merge.edit_output,
				v.merge.save_prompt,
				v.merge.ask,
				v.merge.commit_card,
				v.merge.top_pct,
				v.merge.left_pct,
				v.merge.output_pct,
			)
		})
	else {
		return;
	};

	if !active {
		// A phone has no resolver: unsaved picks wait for the wide layout (a
		// tablet turned back).
		if phone
			&& git::repo(app, id)
				.and_then(|r| r.merge.as_ref())
				.is_some_and(|m| !m.is_dirty())
			&& let Some(root) = git::root(app, id)
		{
			app.session
				.repos
				.with(&root, |repo, _| repo.close_conflict());
		}
		teardown(app, id);
		return;
	}

	let wrap = diff::wraps(app);
	let is_here = cfg!(desktop) && Origin::block(app, id).is_some_and(|o| git::menus::here(&o));

	// Borrow `r.merge` to check file/doc_gen changes and `unchanged` BEFORE
	// cloning `MergeDoc`.
	let Some((doc_changed, path_for_doc, doc_gen, stamp)) =
		git::repo(app, id).and_then(|r| r.merge.as_ref()).map(|m| {
			let changed = git::view(app, id).is_none_or(|v| {
				v.merge
					.last_doc
					.as_ref()
					.is_none_or(|(p, g)| p != &m.path || *g != m.doc_gen)
			});
			(changed, changed.then(|| m.path.clone()), m.doc_gen, m.stamp)
		})
	else {
		return;
	};

	let (edit_output, prompt, ask, card) = if doc_changed {
		if let Some(v) = git::view_mut(app, id) {
			v.merge.last_doc = path_for_doc.map(|p| (p, doc_gen));
			v.merge.save_prompt = None;
			v.merge.ask = None;
			v.merge.commit_card = None;
			v.merge.edit_output = false;
			v.merge.scroll_echo = [0; 3];
			v.merge.jumped_first = false;
			v.merge.pane_windows = [0..0, 0..0, 0..0];
		}
		(false, None, None, None)
	} else {
		(edit_output, prompt, ask, card)
	};
	let i18n = stencil_i18n::revision();

	let unchanged = !doc_changed
		&& git::repo(app, id)
			.and_then(|r| r.merge.as_ref())
			.zip(git::view(app, id))
			.is_some_and(|(m, v)| {
				v.merge.open
					&& v.merge.last_rev.as_ref().is_some_and(|rev| {
						rev.path == m.path
							&& rev.stamp == stamp
							&& rev.wrap == wrap
							&& rev.edit_output == edit_output
							&& rev.prompt == prompt
							&& rev.ask == ask
							&& rev.commit_card == card
							&& rev.is_here == is_here
							&& rev.gone == m.gone
							&& rev.i18n == i18n
					})
			});

	// Always apply live split ratios as CSS custom properties.
	let mut style = app.ui.style(root);
	style.var("--km-top", Length::Percent(top_pct));
	style.var("--km-left", Length::Percent(left_pct));
	style.var("--km-out", Length::Percent(output_pct));

	if unchanged {
		return;
	}

	let should_jump = {
		let Tern { ui, stage, session, git: git_state, .. } = app;
		let Some(view) = stage.registered_mut::<git::GitView>(id) else {
			return;
		};
		let Some(merge_session) = session.repos.get(&view.root).and_then(|r| r.merge.as_ref()) else {
			return;
		};
		let rev = RenderRev {
			path: merge_session.path.clone(),
			stamp: merge_session.stamp,
			wrap,
			edit_output,
			prompt,
			ask,
			commit_card: card,
			is_here,
			gone: merge_session.gone,
			i18n,
		};

		// Ensure image conflict previews are decoded when needed (and freed when
		// replaced or no longer displaying an image conflict).
		sync_image_previews(ui, &mut view.merge, root, id, merge_session);

		let images = git_state.avatars.images();
		if let Some(doc) = &merge_session.doc {
			if !doc.left.email.is_empty() {
				git_state.avatars.request(&session.repos, &doc.left.email);
			}
			if !doc.right.email.is_empty() {
				git_state.avatars.request(&session.repos, &doc.right.email);
			}
		}

		// Refresh cached hunk lengths + hunk-to-conflict index map whenever the
		// document/stamp/edit mode changes so `on_pane_scroll()` never touches
		// `MergeDoc`.
		let cache_key = (merge_session.doc_gen, merge_session.stamp, edit_output);
		if view.merge.hunk_cache_key != Some(cache_key) {
			update_hunk_cache(&mut view.merge, merge_session.doc.as_ref(), edit_output);
			view.merge.hunk_cache_key = Some(cache_key);
		}
		if doc_changed {
			for node in [view.merge.scroll_left, view.merge.scroll_right, view.merge.scroll_output] {
				if ui.contains(node) {
					ui.scroll_to(node, 0.0, 0.0, ScrollBehavior::Instant);
				}
			}
		}

		let resolved = patch_resolver(
			ui,
			root,
			id,
			merge_session,
			ResolverFlags { wrap, edit_output, is_here },
			prompt,
			ask,
			card,
			&view.merge.previews,
			images,
			&view.merge.auto_hunks,
			view.merge.pane_totals,
		);

		let should_jump = merge_session
			.doc
			.as_ref()
			.is_some_and(|d| matches!(d.kind, ConflictKind::Text { .. }))
			&& !view.merge.jumped_first;

		view.merge.open = true;
		view.merge.last_rev = Some(rev);
		view.merge.scroll_left = resolved.scroll_left;
		view.merge.scroll_right = resolved.scroll_right;
		view.merge.scroll_output = resolved.scroll_output;
		view.merge.code_slots = resolved.code_slots;
		view.merge.nav_info = resolved.nav_info;
		view.merge.pane_windows = resolved.pane_windows;
		if should_jump {
			view.merge.jumped_first = true;
		}
		should_jump
	};

	if should_jump {
		scroll_to_conflict(app, id, 0);
	}
}

/// Tears down block `id`'s merge resolver DOM (`.km` and `.km-open`), GPU
/// image previews, and transient view state. Idempotent when already closed.
pub(in crate::view::git) fn teardown(app: &mut Tern, id: u64) {
	on_hide(app, id);
	let Some((surface, root, was)) =
		git::view(app, id).map(|v| (v.regions.surface, v.merge.root, v.merge.open))
	else {
		return;
	};
	if app.ui.contains(surface) {
		app.ui.toggle_class(surface, "km-open", false);
	}
	if was {
		if let Some(v) = git::view_mut(app, id) {
			v.merge.open = false;
			v.merge.last_doc = None;
			v.merge.last_rev = None;
			v.merge.edit_output = false;
			v.merge.save_prompt = None;
			v.merge.ask = None;
			v.merge.commit_card = None;
			v.merge.scroll_echo = [0; 3];
			v.merge.jumped_first = false;
			v.merge.hunk_lengths = [Vec::new(), Vec::new(), Vec::new()];
			v.merge.hunk_conflict.clear();
			v.merge.hunk_cache_key = None;
			v.merge.code_slots = [NodeId::default(); 3];
			v.merge.nav_info = NodeId::default();
			v.merge.total_conflicts = 0;
			v.merge.pane_windows = [0..0, 0..0, 0..0];
			v.merge.pane_totals = [0; 3];
			v.merge.auto_hunks.clear();
		}
		if app.ui.contains(root) {
			app.ui.remove_class(root, "wrap");
			while let Some(&child) = app.ui.children(root).first() {
				app.ui.remove(child);
			}
		}
	}
}

/// Releases GPU image previews and transient drag state when block `id` is
/// hidden or detached.
pub fn on_hide(app: &mut Tern, id: u64) {
	let had_previews = git::view(app, id).is_some_and(|v| v.merge.previews.loaded.is_some());
	if had_previews {
		clear_image_previews(app, id);
	}
	if let Some(v) = git::view_mut(app, id) {
		v.merge.drag = None;
		if had_previews {
			v.merge.last_rev = None;
		}
	}
}

/// Visible logical row range `[first..last)` for a pane at `scroll_y` with
/// viewport height `view_h` and `total` logical rows.
fn visible_range(scroll_y: f32, view_h: f32, total: usize) -> Range<usize> {
	if total == 0 {
		return 0..0;
	}
	let h = if view_h > 0.0 { view_h } else { DEFAULT_VIEW_H };
	let first = ((scroll_y / ROW_H).floor().max(0.0) as usize).min(total);
	let rows = (h / ROW_H).ceil().max(1.0) as usize + 1;
	let last = first.saturating_add(rows).min(total);
	first..last
}

/// Expands `vis` by [`OVERSCAN`] rows on each side, clamped to `0..total`.
fn padded_window(vis: &Range<usize>, total: usize) -> Range<usize> {
	if total == 0 {
		return 0..0;
	}
	let start = vis.start.saturating_sub(OVERSCAN);
	let end = vis.end.saturating_add(OVERSCAN).min(total);
	start..end
}

/// Whether `mounted` still covers `vis` with at least [`REWINDOW_MARGIN`] rows
/// of overscan remaining on either side (clamped to `0..total`).
fn window_covers(mounted: &Range<usize>, vis: &Range<usize>, total: usize) -> bool {
	if total == 0 {
		return mounted.is_empty();
	}
	if mounted.is_empty() {
		return false;
	}
	let need_start = vis.start.saturating_sub(REWINDOW_MARGIN);
	let need_end = vis.end.saturating_add(REWINDOW_MARGIN).min(total);
	mounted.start <= need_start && mounted.end >= need_end
}

/// The Output lines `chunk` shows: its picks, or the ancestor's while it is
/// unresolved.
fn output_lines(chunk: &ConflictChunk) -> impl ExactSizeIterator<Item = &str> + Clone {
	let (ancestor, picked): (&[String], &[PickedLine]) = if chunk.has_unresolved_conflict() {
		(&chunk.ancestor_lines, &[])
	} else {
		(&[], &chunk.output)
	};
	(0..ancestor.len() + picked.len()).map(move |i| match ancestor.get(i) {
		Some(line) => line.as_str(),
		None => picked[i].content.as_str(),
	})
}

/// Whether Output editing puts `chunk` in a text area.
fn editable(chunk: &ConflictChunk) -> bool {
	output_lines(chunk)
		.map(|line| line.len() + 1)
		.sum::<usize>()
		<= MAX_EDIT_BYTES
}

/// Logical rows `chunk` takes in the Output pane: an inline editor is as tall
/// as its text area, which scrolls, not as its text.
fn output_rows(chunk: &ConflictChunk, edit_output: bool) -> usize {
	if edit_output && editable(chunk) {
		output_lines(chunk).len().clamp(2, 24) + EDITOR_CHROME_ROWS
	} else {
		chunk.visual_len(Diff3Side::Output)
	}
}

/// `line` as a code pane draws it: without the `\r` a file of mixed line
/// endings keeps in it, and cut when it is very long.
fn row_text(line: &str) -> String {
	let line = line.strip_suffix('\r').unwrap_or(line);
	if line.len() <= MAX_ROW_BYTES {
		return line.to_owned();
	}
	let mut text = line[..line.floor_char_boundary(MAX_ROW_BYTES)].to_owned();
	text.push('…');
	text
}

/// Splits an inline editor's `text` into lines, giving back the `\r` that
/// `chunk`'s Output lines end in and text fields drop: unchanged lines keep
/// theirs, a new one ends like the line above it.
fn edited_lines(chunk: &ConflictChunk, text: &str) -> Vec<String> {
	if text.is_empty() {
		return Vec::new();
	}
	let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
	let old: Vec<&str> = output_lines(chunk).collect();
	if !old.iter().any(|line| line.ends_with('\r')) {
		return lines;
	}
	let same = |new: &String, old: &&str| new == old.strip_suffix('\r').unwrap_or(old);
	let head = lines
		.iter()
		.zip(&old)
		.take_while(|&(new, old)| same(new, old))
		.count();
	let tail = lines[head..]
		.iter()
		.rev()
		.zip(old[head..].iter().rev())
		.take_while(|&(new, old)| same(new, old))
		.count();
	let changed = head..lines.len() - tail;
	for i in 0..lines.len() {
		let cr = if i < changed.start {
			old[i].ends_with('\r')
		} else if i >= changed.end {
			old[old.len() - (lines.len() - i)].ends_with('\r')
		} else if i > 0 {
			lines[i - 1].ends_with('\r')
		} else {
			old[0].ends_with('\r')
		};
		if cr {
			lines[i].push('\r');
		}
	}
	lines
}

/// Recomputes cached `(Left, Right, Output)` hunk line counts, total row
/// counts, and the hunk-index-to-conflict-index lookup from `doc`.
fn update_hunk_cache(merge: &mut MergeView, doc: Option<&MergeDoc>, edit_output: bool) {
	merge.hunk_lengths[0].clear();
	merge.hunk_lengths[1].clear();
	merge.hunk_lengths[2].clear();
	merge.hunk_conflict.clear();
	merge.pane_totals = [0; 3];
	merge.auto_hunks.clear();
	merge.total_conflicts = 0;
	let Some(doc) = doc else {
		return;
	};
	match &doc.kind {
		ConflictKind::Text { hunks } => {
			merge.hunk_lengths[0].reserve(hunks.len());
			merge.hunk_lengths[1].reserve(hunks.len());
			merge.hunk_lengths[2].reserve(hunks.len());
			merge.hunk_conflict.reserve(hunks.len());
			let mut last_conflict = 0usize;
			let mut seen = 0usize;
			for hunk in hunks {
				match hunk {
					MergeHunk::Common(lines) => {
						let n = lines.len();
						merge.hunk_lengths[0].push(n);
						merge.hunk_lengths[1].push(n);
						merge.hunk_lengths[2].push(n);
						merge.pane_totals[0] += n;
						merge.pane_totals[1] += n;
						merge.pane_totals[2] += n;
					},
					MergeHunk::Conflict(chunk) => {
						let l = chunk.visual_len(Diff3Side::Left);
						let r = chunk.visual_len(Diff3Side::Right);
						let o = output_rows(chunk, edit_output);
						merge.hunk_lengths[0].push(l);
						merge.hunk_lengths[1].push(r);
						merge.hunk_lengths[2].push(o);
						merge.pane_totals[0] += l;
						merge.pane_totals[1] += r;
						merge.pane_totals[2] += o;
						last_conflict = seen;
						seen += 1;
					},
				}
				merge.hunk_conflict.push(last_conflict);
			}
			merge.total_conflicts = seen;
		},
		ConflictKind::AutoResolvableText { resolved } => {
			let lines = split_lines(resolved);
			let n = lines.len();
			merge.hunk_lengths[0].push(n);
			merge.hunk_lengths[1].push(n);
			merge.hunk_lengths[2].push(n);
			merge.hunk_conflict.push(0);
			merge.pane_totals = [n, n, n];
			merge.auto_hunks.push(MergeHunk::Common(lines));
		},
		_ => {},
	}
}

/// Triggers Save & Resolve (`Cmd+S` / Save button) on block `id`.
pub fn save(app: &mut Tern, id: u64) {
	handle_action(app, id, MergeAction::RequestSave);
}

/// Toggles word wrap in the merge conflict resolver on block `id`.
pub fn toggle_wrap(app: &mut Tern, id: u64) {
	handle_action(app, id, MergeAction::ToggleWrap);
}

/// Steps to the previous (`-1`) or next (`+1`) conflict with modulo
/// wrap-around.
pub fn step_conflict(app: &mut Tern, id: u64, delta: isize) {
	handle_action(app, id, MergeAction::StepConflict(delta));
}

/// Gives keyboard focus to the open merge resolver.
pub fn focus(app: &mut Tern, id: u64) {
	if let Some(root) = git::view(app, id).map(|v| v.merge.root)
		&& app.ui.contains(root)
	{
		stencil_kit::focus::focus(&mut app.ui, root);
	}
}

/// Closes block `id`'s merge resolver, showing the discard confirmation banner
/// instead when unsaved edits or picks are present.
pub(in crate::view::git) fn request_close(app: &mut Tern, id: u64) {
	let dirty = git::repo(app, id)
		.and_then(|r| r.merge.as_ref())
		.is_some_and(MergeSession::is_dirty);
	if let Some(v) = git::view_mut(app, id) {
		v.merge.save_prompt = None;
		v.merge.ask = dirty.then_some(Ask::Discard);
	}
	if dirty {
		return;
	}
	if let Some(origin) = Origin::block(app, id) {
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.close_conflict());
	}
}

/// Handles `Escape` inside block `id`'s merge resolver in layer order.
///
/// Dismisses `commit_card`, then `save_prompt`, then `ask`, then
/// exits `edit_output`, and finally prompts to discard when dirty (or closes
/// cleanly when untouched).
pub fn escape(app: &mut Tern, id: u64) -> bool {
	if let Some(v) = git::view_mut(app, id) {
		if v.merge.commit_card.take().is_some() {
			return true;
		}
		if v.merge.save_prompt.take().is_some() {
			return true;
		}
		if v.merge.ask.take().is_some() {
			return true;
		}
		if v.merge.edit_output {
			v.merge.edit_output = false;
			return true;
		}
	}
	request_close(app, id);
	true
}

/// Block `id`'s open conflict on `origin`.
fn open_merge<'a>(app: &'a Tern, origin: &Origin) -> Option<&'a MergeSession> {
	app.session.repos.get(&origin.root)?.merge.as_ref()
}

/// Saves the open conflict, first asking about what is still unresolved and,
/// unless `replace`, about edits made to the file elsewhere.
fn request_save(app: &mut Tern, id: u64, origin: &Origin, replace: bool) {
	let Some((is_media, has_sel, has_anc, unresolved, is_mixed, edited)) =
		open_merge(app, origin).filter(|m| !m.gone).and_then(|m| {
			let doc = m.doc.as_ref()?;
			Some((
				doc.is_image_or_binary(),
				!binary_has_unresolved(m.binary_selection),
				doc.has_ancestor(),
				doc.unresolved_count(m.binary_selection) > 0,
				matches!(doc.kind, ConflictKind::MixedBinaryText),
				doc.edited,
			))
		})
	else {
		return;
	};
	if is_mixed {
		app.session.repos.notes.push(
			Level::Error,
			tr!("git.merge.cannot_merge_in_app"),
			tr!("git.merge.mixed_binary_text_hint"),
		);
		return;
	}
	if validate_save(is_media, has_sel, has_anc) == Err(SaveError::CannotSaveWithConflicts) {
		app.session.repos.notes.push(
			Level::Error,
			tr!("git.merge.cannot_save_title"),
			tr!("git.merge.select_side_before_saving"),
		);
		return;
	}
	let ask = (edited && !replace).then_some(Ask::Overwrite(None));
	let prompt = match ask {
		Some(_) => SavePrompt::None,
		None => save_prompt(unresolved, is_media, has_sel, has_anc),
	};
	if let Some(v) = git::view_mut(app, id) {
		v.merge.save_prompt = (prompt != SavePrompt::None).then_some(prompt);
		v.merge.ask = ask;
	}
	if ask.is_none() && prompt == SavePrompt::None {
		write_output(app, origin, SaveChoice::SaveOutput);
	}
}

/// Writes the Output of `origin`'s open conflict as `choice` says.
fn write_output(app: &mut Tern, origin: &Origin, choice: SaveChoice) {
	app.session.repos.with(&origin.root, |repo, notes| {
		if repo.merge.as_ref().is_some_and(|m| !m.gone) {
			repo.save_merge(choice, notes);
		}
	});
}

/// Resolves the open conflict with one whole `side`, asking first, unless
/// `replace`, when that overwrites edits made to the file elsewhere.
fn take_side(app: &mut Tern, id: u64, origin: &Origin, side: ConflictSide, replace: bool) {
	let Some((path, edited)) =
		open_merge(app, origin).map(|m| (m.path.clone(), m.doc.as_ref().is_some_and(|d| d.edited)))
	else {
		return;
	};
	if edited && !replace {
		if let Some(v) = git::view_mut(app, id) {
			v.merge.save_prompt = None;
			v.merge.ask = Some(Ask::Overwrite(Some(side)));
		}
		return;
	}
	git::run(app, origin, Op::TakeConflictSide { path, side });
}

fn handle_action(app: &mut Tern, id: u64, action: MergeAction) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	match action {
		MergeAction::ToggleWrap => {
			diff::toggle_wrap(app);
		},
		MergeAction::AutoResolveAi => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.ask_ai_resolve_conflict();
			});
		},
		MergeAction::OpenExternalTool => {
			if !git::menus::here(&origin) {
				return;
			}
			let Some(path) = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| r.merge.as_ref())
				.map(|m| m.path.clone())
			else {
				return;
			};
			git::menus::open_external_merge_tool(app, &origin, &path);
		},
		MergeAction::RequestSave => request_save(app, id, &origin, false),
		MergeAction::ConfirmSave(choice) => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.save_prompt = None;
			}
			write_output(app, &origin, choice);
		},
		MergeAction::DismissPrompt => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.save_prompt = None;
			}
		},
		MergeAction::Confirm(ask) => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.ask = None;
			}
			match ask {
				Ask::Discard => {
					app.session
						.repos
						.with(&origin.root, |repo, _| repo.discard_conflict());
				},
				Ask::Reset => {
					app.session
						.repos
						.with(&origin.root, |repo, _| repo.reset_merge());
				},
				Ask::Overwrite(None) => request_save(app, id, &origin, true),
				Ask::Overwrite(Some(side)) => take_side(app, id, &origin, side, true),
			}
		},
		MergeAction::DismissAsk => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.ask = None;
			}
		},
		MergeAction::Close => {
			request_close(app, id);
		},
		MergeAction::ToggleWholeSide(side) => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| {
					if let Some(doc) = &mut m.doc {
						if doc.is_image_or_binary() {
							let checked = !matches!(
								(m.binary_selection, side),
								(BinarySelection::Left, Diff3Side::Left)
									| (BinarySelection::Right, Diff3Side::Right)
							);
							m.binary_selection = select_binary_side(m.binary_selection, side, checked);
						} else {
							doc.toggle_whole_side(side);
						}
					}
				});
			});
		},
		MergeAction::ToggleChunk(conflict_idx, side) => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| {
					if let Some(doc) = &mut m.doc
						&& let Some(chunk) = doc.conflict_mut(conflict_idx)
					{
						if chunk.chunk_checkbox(side) {
							chunk.untake_chunk(side);
						} else {
							chunk.take_chunk(side);
						}
					}
				});
			});
		},
		MergeAction::ToggleLine(conflict_idx, side, line_idx) => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| {
					if let Some(doc) = &mut m.doc
						&& let Some(chunk) = doc.conflict_mut(conflict_idx)
					{
						chunk.toggle_line(side, line_idx);
					}
				});
			});
		},
		MergeAction::UnpickOutput(conflict_idx, out_idx) => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| {
					if let Some(doc) = &mut m.doc
						&& let Some(chunk) = doc.conflict_mut(conflict_idx)
					{
						chunk.unpick_output_index(out_idx);
					}
				});
			});
		},
		MergeAction::EditChunk(conflict_idx, text) => {
			let mut changed = false;
			app.session.repos.with(&origin.root, |repo, _| {
				if let Some(m) = &mut repo.merge
					&& let Some(doc) = &mut m.doc
					&& let Some(chunk) = doc.conflict_mut(conflict_idx)
				{
					let lines = edited_lines(chunk, &text);
					let same_text = chunk.has_been_edited
						&& chunk.empty_selected.is_none()
						&& chunk.output.len() == lines.len()
						&& chunk
							.output
							.iter()
							.zip(&lines)
							.all(|(p, l)| p.content == *l);
					if !same_text {
						chunk.edit_output(lines);
						m.stamp += 1;
						changed = true;
					}
				}
			});
			if !changed {
				return;
			}
		},
		MergeAction::ToggleEditOutput => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.edit_output = !v.merge.edit_output;
			}
		},
		MergeAction::RequestReset => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.save_prompt = None;
				v.merge.ask = Some(Ask::Reset);
			}
		},
		MergeAction::ResetConflict(conflict_idx) => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.reset_merge_conflict(conflict_idx));
		},
		MergeAction::StepConflict(delta) => {
			let next = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| r.merge.as_ref())
				.and_then(|m| {
					let total = m.doc.as_ref()?.conflict_count();
					wrap_conflict_index(m.current_conflict, delta, total)
				});
			if let Some(idx) = next {
				app.session.repos.with(&origin.root, |repo, _| {
					repo.update_merge(|m| m.current_conflict = idx);
				});
				app.render();
				scroll_to_conflict(app, id, idx);
				return;
			}
		},
		MergeAction::JumpConflict(idx) => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| m.current_conflict = idx);
			});
			app.render();
			scroll_to_conflict(app, id, idx);
			return;
		},
		MergeAction::ToggleAiSummary => {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.update_merge(|m| m.ai_summary_collapsed = !m.ai_summary_collapsed);
			});
		},
		MergeAction::ToggleCommitCard(side) => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.commit_card = if v.merge.commit_card == Some(side) {
					None
				} else {
					Some(side)
				};
			}
		},
		MergeAction::CloseCommitCard => {
			if let Some(v) = git::view_mut(app, id) {
				v.merge.commit_card = None;
			}
		},
		MergeAction::ModifyDelete(choice) => {
			let Some((path, modified_side, both_deleted, edited)) =
				open_merge(app, &origin).and_then(|m| {
					let doc = m.doc.as_ref()?;
					match doc.kind {
						ConflictKind::ModifyDelete { modified_side, both_deleted, .. } => {
							Some((m.path.clone(), modified_side, both_deleted, doc.edited))
						},
						_ => None,
					}
				})
			else {
				return;
			};
			match choice {
				ModifyDeleteChoice::Cancel => {
					app.session
						.repos
						.with(&origin.root, |repo, _| repo.close_conflict());
				},
				ModifyDeleteChoice::DeleteTheFile => {
					take_side(app, id, &origin, ConflictSide::Delete, false);
				},
				ModifyDeleteChoice::KeepBaseVersion => {
					take_side(app, id, &origin, ConflictSide::Base, false);
				},
				ModifyDeleteChoice::KeepModifiedVersion | ModifyDeleteChoice::KeepNewVersion => {
					if both_deleted {
						return;
					}
					if edited {
						// The kept file is the one on disk, with what was done to it.
						git::run(app, &origin, Op::Stage(vec![path]));
					} else {
						let side = match modified_side {
							Diff3Side::Left | Diff3Side::Output => ConflictSide::Ours,
							Diff3Side::Right => ConflictSide::Theirs,
						};
						take_side(app, id, &origin, side, false);
					}
				},
			}
		},
		MergeAction::TakeSide(side) => take_side(app, id, &origin, side, false),
	}
	app.render();
}

const fn side_slot(side: Diff3Side) -> usize {
	match side {
		Diff3Side::Left => 0,
		Diff3Side::Right => 1,
		Diff3Side::Output => 2,
	}
}

/// Programmatically scrolls `node` to `(x, y)` and increments the pane's echo
/// counter when its scroll offset actually changes so the resulting async
/// `EventKind::Scroll` is recognized and ignored in [`on_pane_scroll`].
fn scroll_pane_to(app: &mut Tern, id: u64, node: NodeId, side: Diff3Side, x: f32, y: f32) {
	if !app.ui.contains(node) {
		return;
	}
	let slot = side_slot(side);
	let before = app.ui.node(node).scroll;
	app.ui.scroll_to(node, x, y, ScrollBehavior::Instant);
	let after = app.ui.node(node).scroll;
	if after != before
		&& let Some(v) = git::view_mut(app, id)
	{
		v.merge.scroll_echo[slot] = v.merge.scroll_echo[slot].saturating_add(1);
	}
}

/// Centers all three panes on conflict chunk `conflict_idx`, flushing layout
/// first so initial scroll positions align across A, B, and Output.
fn scroll_to_conflict(app: &mut Tern, id: u64, conflict_idx: usize) {
	let Some(hunk_idx) = git::repo(app, id)
		.and_then(|r| r.merge.as_ref()?.doc.as_ref())
		.and_then(|doc| match &doc.kind {
			ConflictKind::Text { hunks } => hunks
				.iter()
				.enumerate()
				.filter(|(_, hunk)| matches!(hunk, MergeHunk::Conflict(_)))
				.nth(conflict_idx)
				.map(|(i, _)| i),
			_ => None,
		})
	else {
		return;
	};
	let Some((sc_l, sc_r, sc_o, lines)) = git::view(app, id).map(|v| {
		let m = &v.merge;
		let lines = m
			.hunk_lengths
			.each_ref()
			.map(|rows| rows.iter().take(hunk_idx).sum::<usize>());
		(m.scroll_left, m.scroll_right, m.scroll_output, lines)
	}) else {
		return;
	};
	for ((node, side), line) in
		[(sc_l, Diff3Side::Left), (sc_r, Diff3Side::Right), (sc_o, Diff3Side::Output)]
			.into_iter()
			.zip(lines)
	{
		if app.ui.contains(node) {
			let line = line as f32;
			let h = app.ui.rect(node).raw().h;
			let top = (line * ROW_H - h * 0.35).max(0.0);
			let left = app.ui.node(node).scroll.x;
			scroll_pane_to(app, id, node, side, left, top);
		}
	}
	sync_visible_windows(app, id);
}

/// Re-patches any text pane whose scroll viewport has moved outside its
/// currently mounted row window (with hysteresis margin).
fn sync_visible_windows(app: &mut Tern, id: u64) {
	let Tern { ui, stage, session, .. } = app;
	let Some(view) = stage.registered_mut::<git::GitView>(id) else {
		return;
	};
	let Some(merge_session) = session.repos.get(&view.root).and_then(|r| r.merge.as_ref()) else {
		return;
	};
	let MergeView {
		scroll_left,
		scroll_right,
		scroll_output,
		code_slots,
		pane_totals,
		pane_windows,
		auto_hunks,
		edit_output,
		..
	} = &mut view.merge;
	let hunks: &[MergeHunk] = match merge_session.doc.as_ref().map(|d| &d.kind) {
		Some(ConflictKind::Text { hunks }) => hunks.as_slice(),
		Some(ConflictKind::AutoResolvableText { .. }) => auto_hunks.as_slice(),
		_ => return,
	};
	let scrolls = [*scroll_left, *scroll_right, *scroll_output];
	let slots = *code_slots;
	let totals = *pane_totals;
	let edit_output = *edit_output;
	for (slot, side) in [Diff3Side::Left, Diff3Side::Right, Diff3Side::Output]
		.into_iter()
		.enumerate()
	{
		let sc = scrolls[slot];
		let code_slot = slots[slot];
		let total = totals[slot];
		if !ui.contains(sc) || !ui.contains(code_slot) {
			continue;
		}
		let scroll_y = ui.node(sc).scroll.y;
		let view_h = ui.rect_now(sc).raw().h;
		let vis = visible_range(scroll_y, view_h, total);
		if window_covers(&pane_windows[slot], &vis, total) {
			continue;
		}
		let window = padded_window(&vis, total);
		pane_windows[slot] = match side {
			Diff3Side::Left | Diff3Side::Right => {
				patch_side_text(ui, code_slot, hunks, side, merge_session.current_conflict, &window)
			},
			Diff3Side::Output => {
				patch_output_text(ui, code_slot, merge_session, hunks, edit_output, &window)
			},
		};
	}
}

/// Proportional hunk-aligned vertical + raw horizontal scroll synchronization.
fn on_pane_scroll(app: &mut Tern, id: u64, source: Diff3Side) {
	let Some((sc_l, sc_r, sc_o, nav_info, total_conflicts)) = git::view(app, id).map(|v| {
		(
			v.merge.scroll_left,
			v.merge.scroll_right,
			v.merge.scroll_output,
			v.merge.nav_info,
			v.merge.total_conflicts,
		)
	}) else {
		return;
	};
	let source_node = match source {
		Diff3Side::Left => sc_l,
		Diff3Side::Right => sc_r,
		Diff3Side::Output => sc_o,
	};
	if !app.ui.contains(source_node) {
		return;
	}
	let scroll_vec = app.ui.node(source_node).scroll;
	let slot = side_slot(source);
	if let Some(v) = git::view_mut(app, id)
		&& v.merge.scroll_echo[slot] > 0
	{
		v.merge.scroll_echo[slot] -= 1;
		return;
	}
	let (targets, count, active_conflict) = {
		let Tern { ui, stage, .. } = app;
		let Some(view) = stage.registered::<git::GitView>(id) else {
			return;
		};
		let m = &view.merge;
		let source_hunks = &m.hunk_lengths[slot];
		let source_total = m.pane_totals[slot];
		if source_total == 0 {
			return;
		}
		let view_h = ui.rect_now(source_node).raw().h;
		let content_h = (source_total as f32 * ROW_H).max(view_h.max(1.0));
		let norm = ((scroll_vec.y + view_h * 0.5) / content_h).clamp(0.0, 1.0);
		let (hunk_idx, frac) = map_scroll_position(source_hunks, source_hunks, norm);
		let mut targets = [(NodeId::default(), Diff3Side::Left, 0.0f32); 2];
		let mut count = 0usize;
		for (node, target) in
			[(sc_l, Diff3Side::Left), (sc_r, Diff3Side::Right), (sc_o, Diff3Side::Output)]
		{
			if target == source || !ui.contains(node) {
				continue;
			}
			let target_hunks = &m.hunk_lengths[side_slot(target)];
			if target_hunks.is_empty() {
				continue;
			}
			let idx = hunk_idx.min(target_hunks.len() - 1);
			let preceding: usize = target_hunks[..idx].iter().sum();
			let cur_len = target_hunks[idx] as f32;
			let target_line = preceding as f32 + cur_len * frac;
			let target_h = ui.rect_now(node).raw().h;
			let target_top = (target_line * ROW_H - target_h * 0.5).max(0.0);
			targets[count] = (node, target, target_top);
			count += 1;
		}
		let active_conflict = m
			.hunk_conflict
			.get(hunk_idx)
			.copied()
			.unwrap_or_else(|| m.hunk_conflict.last().copied().unwrap_or(0));
		(targets, count, active_conflict)
	};
	for &(node, target, target_top) in &targets[..count] {
		scroll_pane_to(app, id, node, target, scroll_vec.x, target_top);
	}
	if let Some(origin) = Origin::block(app, id)
		&& app
			.session
			.repos
			.get(&origin.root)
			.and_then(|r| r.merge.as_ref())
			.is_some_and(|m| m.current_conflict != active_conflict)
	{
		app.session.repos.with(&origin.root, |repo, _| {
			if let Some(m) = &mut repo.merge {
				m.current_conflict = active_conflict;
			}
		});
		if total_conflicts > 0 && app.ui.contains(nav_info) {
			let cur_display = (active_conflict + 1).min(total_conflicts);
			let label = tr!("git.merge.conflict_x_of_y", cur = cur_display, total = total_conflicts);
			app.ui.set_frame_text(nav_info, &label);
		}
	}
	sync_visible_windows(app, id);
}

/// Starts dragging a split handle.
fn split_start(app: &mut Tern, id: u64, axis: DragAxis, pos: f32, container: NodeId) {
	let rect = app.ui.rect_now(container).raw();
	let span = match axis {
		DragAxis::Vertical => rect.h.max(1.0),
		DragAxis::TopHorizontal | DragAxis::BottomHorizontal => rect.w.max(1.0),
	};
	if let Some(v) = git::view_mut(app, id) {
		let origin = match axis {
			DragAxis::Vertical => v.merge.top_pct,
			DragAxis::TopHorizontal => v.merge.left_pct,
			DragAxis::BottomHorizontal => v.merge.output_pct,
		};
		v.merge.drag = Some(SplitDrag { axis, start: pos, origin, span });
	}
}

/// Updates split share during drag, clamping to minimum pane sizes.
fn split_move(app: &mut Tern, id: u64, pos: f32) {
	if app.ui.input().pressed() != Some(PointerButton::Primary) {
		if let Some(v) = git::view_mut(app, id) {
			v.merge.drag = None;
		}
		return;
	}
	let Some((root, drag)) = git::view(app, id).and_then(|v| Some((v.merge.root, v.merge.drag?)))
	else {
		return;
	};
	let delta_pct = (pos - drag.start) / drag.span * 100.0;
	let min_pct = match drag.axis {
		DragAxis::Vertical => (VERTICAL_SPLIT_MIN_SIZE / drag.span * 100.0).clamp(20.0, 45.0),
		DragAxis::TopHorizontal | DragAxis::BottomHorizontal => 20.0,
	};
	let next = (drag.origin + delta_pct).clamp(min_pct, 100.0 - min_pct);
	if let Some(v) = git::view_mut(app, id) {
		match drag.axis {
			DragAxis::Vertical => v.merge.top_pct = next,
			DragAxis::TopHorizontal => v.merge.left_pct = next,
			DragAxis::BottomHorizontal => v.merge.output_pct = next,
		}
	}
	let mut style = app.ui.style(root);
	match drag.axis {
		DragAxis::Vertical => {
			style.var("--km-top", Length::Percent(next));
		},
		DragAxis::TopHorizontal => {
			style.var("--km-left", Length::Percent(next));
		},
		DragAxis::BottomHorizontal => {
			style.var("--km-out", Length::Percent(next));
		},
	}
}

/// Ends split handle drag.
fn split_end(app: &mut Tern, id: u64, handle: NodeId) {
	if let Some(v) = git::view_mut(app, id) {
		v.merge.drag = None;
	}
	if app.ui.contains(handle) {
		app.ui.remove_class(handle, "dragging");
	}
	sync_visible_windows(app, id);
}

/// Frees any uploaded GPU image conflict textures stored in `merge`.
fn clear_image_previews_in(ui: &mut Document, merge: &mut MergeView) {
	let old = std::mem::take(&mut merge.previews);
	for (key, ..) in [old.left, old.right, old.ancestor].into_iter().flatten() {
		ui.remove_image(key);
	}
}

/// Frees any uploaded GPU image conflict textures for block `id`.
fn clear_image_previews(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	if let Some(view) = stage.registered_mut::<git::GitView>(id) {
		clear_image_previews_in(ui, &mut view.merge);
	}
}

/// Decodes raster image conflict sides on a pool thread once per document load
/// (`(path, doc_gen)`), freeing previous textures first; [`show_previews`]
/// uploads them.
fn sync_image_previews(
	ui: &mut Document,
	merge: &mut MergeView,
	owner: NodeId,
	id: u64,
	session: &MergeSession,
) {
	let Some(MergeDoc { kind: ConflictKind::Image { ancestor, left, right }, .. }) = &session.doc
	else {
		if merge.previews.loaded.is_some() {
			clear_image_previews_in(ui, merge);
		}
		return;
	};
	if merge
		.previews
		.loaded
		.as_ref()
		.is_some_and(|(p, g)| p == &session.path && *g == session.doc_gen)
	{
		return;
	}
	clear_image_previews_in(ui, merge);
	let key = (session.path.clone(), session.doc_gen);
	merge.previews.loaded = Some(key.clone());
	let sides = [left, right, ancestor].map(|side| side.as_ref().map(|s| Arc::clone(&s.bytes)));
	let decode = move || sides.map(|bytes| bytes.and_then(|bytes| decode_preview(&bytes)));
	#[cfg(native)]
	{
		let (tx, rx) = flume::bounded(1);
		let wake = ui.receive(owner, rx, move |doc, bitmaps| {
			let key = key.clone();
			crate::view::defer(doc, move |app| show_previews(app, id, &key, bitmaps));
		});
		stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
			let _ = tx.send(decode());
			drop(tx);
			wake.wake();
		});
	}
	#[cfg(not(native))]
	{
		let _ = owner;
		let bitmaps = decode();
		crate::view::defer(ui, move |app| show_previews(app, id, &key, bitmaps));
	}
}

fn decode_preview(bytes: &[u8]) -> Option<PremulBitmap> {
	let limits = Limits { pixels: MAX_IMG_PIXELS, ..Limits::NONE };
	let bitmap = stencil_image::decode(Format::sniff(bytes)?, bytes, limits).ok()?;
	Some(bitmap.premultiply())
}

/// Uploads the decoded `[left, right, ancestor]` of the document `key` names,
/// unless block `id` shows another one by now.
fn show_previews(app: &mut Tern, id: u64, key: &(String, u64), bitmaps: [Option<PremulBitmap>; 3]) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<git::GitView>(id) else {
		return;
	};
	let merge = &mut view.merge;
	if merge.previews.loaded.as_ref() != Some(key) || !ui.contains(merge.root) {
		return;
	}
	let owner = merge.root;
	let [left, right, ancestor] = bitmaps.map(|bitmap| {
		let bitmap = bitmap?;
		let (width, height) = (bitmap.width, bitmap.height);
		let image = ui.add_image_for(owner, ImageData {
			width,
			height,
			format: ImageFormat::Rgba8Premul,
			bytes: bitmap.into_bytes(),
		});
		Some((image, width, height))
	});
	merge.previews.left = left;
	merge.previews.right = right;
	merge.previews.ancestor = ancestor;
	merge.last_rev = None;
	app.render();
}

/// Painted preview canvas for an image conflict side.
struct ImageCanvas {
	key: ImageKey,
	w:   u32,
	h:   u32,
}

impl Painted for ImageCanvas {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(image) = cx.image(self.key) else {
			return;
		};
		let box_rect = cx.content.raw();
		if box_rect.w <= 0.0 || box_rect.h <= 0.0 || self.w == 0 || self.h == 0 {
			return;
		}
		let scale = (box_rect.w / self.w as f32)
			.min(box_rect.h / self.h as f32)
			.min(1.0);
		let draw_w = self.w as f32 * scale;
		let draw_h = self.h as f32 * scale;
		let x = box_rect.x + (box_rect.w - draw_w) * 0.5;
		let y = box_rect.y + (box_rect.h - draw_h) * 0.5;
		let rect = gfx::Rect::new(x, y, draw_w, draw_h);
		cx.scene
			.image(rect, gfx::Radii::all(4.0), image, 1.0, gfx::Sampling::Linear);
	}
}

struct ScrollLeftSite;
struct ScrollRightSite;
struct ScrollOutputSite;

/// Mounted DOM handles and initial viewport windows returned by
/// [`patch_resolver`].
struct ResolvedNodes {
	scroll_left:   NodeId,
	scroll_right:  NodeId,
	scroll_output: NodeId,
	code_slots:    [NodeId; 3],
	nav_info:      NodeId,
	pane_windows:  [Range<usize>; 3],
}

/// Boolean view flags passed to [`patch_resolver`].
#[derive(Clone, Copy)]
struct ResolverFlags {
	wrap:        bool,
	edit_output: bool,
	is_here:     bool,
}

/// Patches the complete 3-pane merge conflict resolver DOM.
#[expect(clippy::too_many_arguments, reason = "projects the full merge resolver frame in one pass")]
fn patch_resolver(
	ui: &mut Document,
	root: NodeId,
	id: u64,
	session: &MergeSession,
	flags: ResolverFlags,
	prompt: Option<SavePrompt>,
	ask: Option<Ask>,
	commit_card: Option<Diff3Side>,
	previews: &ImagePreviews,
	avatar_images: git::avatar::Images,
	auto_hunks: &[MergeHunk],
	pane_totals: [usize; 3],
) -> ResolvedNodes {
	let ResolverFlags { wrap, edit_output, is_here } = flags;
	let (dir, name) = fmt::split_path(&session.path);
	let doc = session.doc.as_ref();
	let total_conflicts = doc.map_or(0, MergeDoc::conflict_count);
	let unresolved = doc.map_or(0, |d| d.unresolved_count(session.binary_selection));
	let count_text = if unresolved == 0 {
		tr!("git.merge.all_resolved").into_owned()
	} else if total_conflicts > 0 && unresolved < total_conflicts {
		tr!("git.merge.n_of_total_unresolved", count = unresolved, total = total_conflicts)
	} else if unresolved == 1 {
		tr!("git.merge.one_conflict").into_owned()
	} else {
		tr!("git.merge.n_conflicts", count = unresolved)
	};
	let is_text = doc.is_some_and(|d| {
		matches!(d.kind, ConflictKind::Text { .. } | ConflictKind::AutoResolvableText { .. })
	});
	let has_text_conflicts = doc.is_some_and(|d| matches!(d.kind, ConflictKind::Text { .. }));
	let is_modify_delete = doc.is_some_and(|d| matches!(d.kind, ConflictKind::ModifyDelete { .. }));
	let is_mixed = doc.is_some_and(|d| matches!(d.kind, ConflictKind::MixedBinaryText));
	let ai_loading = matches!(session.ai_state, Some(MergeAiState::Loading));
	let ai_error = match &session.ai_state {
		Some(MergeAiState::Failed(msg)) => Some(msg.as_str()),
		_ => None,
	};
	let show_ai_pane = session.has_ai_summary() && !session.ai_summary_collapsed;
	let show_ai_expand = session.has_ai_summary() && session.ai_summary_collapsed;
	let can_save = doc.is_some() && !is_modify_delete && !is_mixed && !session.gone;
	let edited = doc.is_some_and(|d| d.edited);
	let show_reset = session.is_dirty();

	let left_checked = doc.is_some_and(|d| {
		if d.is_image_or_binary() {
			session.binary_selection == BinarySelection::Left
		} else {
			d.is_whole_side_in_output(Diff3Side::Left)
		}
	});
	let right_checked = doc.is_some_and(|d| {
		if d.is_image_or_binary() {
			session.binary_selection == BinarySelection::Right
		} else {
			d.is_whole_side_in_output(Diff3Side::Right)
		}
	});

	let mut scroll_left = NodeId::default();
	let mut scroll_right = NodeId::default();
	let mut scroll_output = NodeId::default();
	let mut nav_info = NodeId::default();
	let mut code_left_slot = None;
	let mut code_right_slot = None;
	let mut code_output_slot = None;
	let mut img_left_slot = None;
	let mut img_right_slot = None;
	let mut img_out_slot = None;
	let ai_cards: Vec<(usize, u8, String)> = session
		.ai_summaries
		.iter()
		.map(|item| (item.conflict_index, item.confidence, item.explanation.clone()))
		.collect();

	let cur_display = if total_conflicts > 0 {
		(session.current_conflict + 1).min(total_conflicts)
	} else {
		0
	};

	ui!(patch ui, root =>
		<div class="km" tabindex="-1" class:wrap={wrap}>
			// Top panel header (38px)
			<header class="km-head">
				<div class="km-title">
					<span class="km-warn-ic"><i:warn/></span>
					<span class="km-path">
						<span class="dir">{dir}</span><span class="nm">{name}</span>
					</span>
					if doc.is_some() {
						<span class="km-count" class:resolved={unresolved == 0}>
							{format!("({count_text})")}
						</span>
					}
					if edited {
						<span class="km-note">{tr!("git.merge.edited_elsewhere")}</span>
					}
				</div>
				<div class="km-acts">
					if is_text {
						<button class="icon-btn" class:on={wrap}
							title={tr!("git.merge.toggle_word_wrap")}
							aria-label={tr!("git.merge.toggle_word_wrap")}
							on:click={MergeAction::ToggleWrap}>
							<i:wrap/>
						</button>
						if has_text_conflicts {
							<button class="btn sm km-ai-btn" disabled={ai_loading}
								on:click={MergeAction::AutoResolveAi}>
								if ai_loading {
									{tr!("git.merge.resolving_with_ai")}
								} else {
									{tr!("git.merge.auto_resolve_ai")}
								}
							</button>
						}
					}
					if is_here {
						<button class="btn sm" on:click={MergeAction::OpenExternalTool}>
							<i:open/>{tr!("git.merge.external_merge_tool")}
						</button>
					}
					<button class="btn sm km-save" disabled={!can_save}
						on:click={MergeAction::RequestSave}>
						<i:save/>{tr!("git.merge.save_and_resolve")}
					</button>
					<button class="icon-btn" title={tr!("git.diff_head.close_esc")}
						aria-label={tr!("git.diff_head.close")}
						on:click={MergeAction::Close}>
						<i:x/>
					</button>
				</div>
			</header>

			// The conflict ended outside Tern while picks were unsaved
			if session.gone {
				<div class="km-banner">
					<span class="km-banner-ic"><i:warn/></span>
					<span class="km-banner-msg">{tr!("git.merge.conflict_gone")}</span>
				</div>
			}

			// Inline Save / Unresolved confirmation banner
			if let Some(prompt) = prompt {
				<div class="km-banner">
					<span class="km-banner-ic"><i:warn/></span>
					if prompt == SavePrompt::TextUnresolvedPrompt {
						<span class="km-banner-msg">{tr!("git.merge.unresolved_base_prompt")}</span>
						<div class="km-banner-acts">
							<button class="btn sm km-save" on:click={MergeAction::ConfirmSave(SaveChoice::SaveOutput)}>
								{tr!("git.merge.save_output")}
							</button>
							<button class="btn sm km-danger" on:click={MergeAction::ConfirmSave(SaveChoice::CreateConflictChunks)}>
								{tr!("git.merge.create_conflict_chunks")}
							</button>
							<button class="btn sm" on:click={MergeAction::DismissPrompt}>
								{tr!("git.merge.cancel")}
							</button>
						</div>
					} else if prompt == SavePrompt::ImageAncestorPrompt {
						<span class="km-banner-msg">{tr!("git.merge.ancestor_save_prompt")}</span>
						<div class="km-banner-acts">
							<button class="btn sm km-danger" on:click={MergeAction::ConfirmSave(SaveChoice::SaveOutput)}>
								{tr!("git.merge.save_ancestor")}
							</button>
							<button class="btn sm" on:click={MergeAction::DismissPrompt}>
								{tr!("git.merge.cancel")}
							</button>
						</div>
					}
				</div>
			}

			// Inline question before unsaved or outside work is lost
			if let Some(ask) = ask {
				<div class="km-banner">
					<span class="km-banner-ic"><i:warn/></span>
					<span class="km-banner-msg">
						{match ask {
							Ask::Discard => tr!("git.merge.discard_changes_prompt"),
							Ask::Reset => tr!("git.merge.reset_prompt"),
							Ask::Overwrite(_) => tr!("git.merge.overwrite_prompt"),
						}}
					</span>
					<div class="km-banner-acts">
						<button class="btn sm km-danger" on:click={MergeAction::Confirm(ask)}>
							{match ask {
								Ask::Discard => tr!("git.merge.discard_and_close"),
								Ask::Reset => tr!("git.merge.reset"),
								Ask::Overwrite(_) => tr!("git.merge.replace_file"),
							}}
						</button>
						<button class="btn sm" on:click={MergeAction::DismissAsk}>
							{tr!("git.merge.cancel")}
						</button>
					</div>
				</div>
			}

			// AI failure banner
			if let Some(err) = ai_error {
				<div class="km-banner err">
					<span class="km-banner-ic"><i:warn/></span>
					<span class="km-banner-msg">{err}</span>
				</div>
			}

			// Main body: loading, error, special conflict card, or 3-pane split view
			if let Some(error) = &session.error {
				<div class="km-center-card">
					<div class="km-card">
						<div class="km-card-t"><i:warn/>{tr!("git.merge.load_failed")}</div>
						<div class="km-card-s">{error}</div>
						<div class="km-card-acts">
							<button class="btn sm" on:click={MergeAction::Close}>{tr!("git.diff_head.close")}</button>
						</div>
					</div>
				</div>
			} else if let Some(doc) = doc {
				if let ConflictKind::ModifyDelete { has_ancestor, modified_side, both_deleted, .. } = doc.kind {
					<div class="km-center-card">
						<div class="km-card">
							<div class="km-card-t"><i:warn/>{tr!("git.merge.modify_delete_title")}</div>
							<div class="km-card-s">
								if both_deleted {
									{tr!("git.merge.both_deleted_desc", file = name)}
								} else if has_ancestor {
									{tr!(
										"git.merge.modify_delete_with_base",
										file = name,
										modified = if modified_side == Diff3Side::Left { &doc.left.label } else { &doc.right.label },
										deleted = if modified_side == Diff3Side::Left { &doc.right.label } else { &doc.left.label }
									)}
								} else {
									{tr!("git.merge.modify_delete_no_base", file = name)}
								}
							</div>
							<div class="km-card-acts">
								for &choice in if both_deleted { both_deleted_choices() } else { modify_delete_choices(has_ancestor) }, key = format!("{choice:?}") {
									<button class="btn sm"
										class:km-danger={choice == ModifyDeleteChoice::DeleteTheFile}
										class:km-save={matches!(choice, ModifyDeleteChoice::KeepModifiedVersion | ModifyDeleteChoice::KeepNewVersion)}
										on:click={MergeAction::ModifyDelete(choice)}>
										{modify_delete_label(choice)}
									</button>
								}
							</div>
						</div>
					</div>
				} else if is_mixed {
					<div class="km-center-card">
						<div class="km-card">
							<div class="km-card-t"><i:warn/>{tr!("git.merge.mixed_binary_text_title")}</div>
							<div class="km-card-s">{tr!("git.merge.mixed_binary_text_hint")}</div>
							<div class="km-card-acts">
								// Named: a rebase's "current" is the branch rebased onto.
								<button class="btn sm" on:click={MergeAction::TakeSide(ConflictSide::Ours)}>
									{tr!("git.merge.take_current_ref", name = &doc.left.label)}
								</button>
								<button class="btn sm" on:click={MergeAction::TakeSide(ConflictSide::Theirs)}>
									{tr!("git.merge.take_incoming_ref", name = &doc.right.label)}
								</button>
								if is_here {
									<button class="btn sm" on:click={MergeAction::OpenExternalTool}>
										<i:open/>{tr!("git.merge.external_merge_tool")}
									</button>
								}
								<button class="btn sm" on:click={MergeAction::Close}>
									{tr!("git.merge.cancel")}
								</button>
							</div>
						</div>
					</div>
				} else {
					<div class="km-split-v">
						// Top horizontal split: A (Current) | B (Incoming)
						<div class="km-top">
							// Pane A (Left)
							<section class="km-pane km-left">
								<div class="km-phead">
									<div class="km-phead-l">
										<button class="km-cb" class:on={left_checked} role="checkbox"
											aria-checked={if left_checked { "true" } else { "false" }}
											title={if left_checked { tr!("git.merge.untake_all") } else { tr!("git.merge.take_all") }}
											aria-label={if left_checked { tr!("git.merge.untake_all") } else { tr!("git.merge.take_all") }}
											on:click={MergeAction::ToggleWholeSide(Diff3Side::Left)}>
											if left_checked { <i:check/> }
										</button>
										<span class="km-badge left">{Diff3Side::Left.badge().unwrap_or("A")}</span>
										<button class="km-side-meta"
											on:click={MergeAction::ToggleCommitCard(Diff3Side::Left)}>
											<span class="km-side-label left">{&doc.left.label}</span>
										</button>
									</div>
									if commit_card == Some(Diff3Side::Left) && doc.left.oid.is_some() {
										<div class="km-commit-pop">
											<div class="km-pop-top">
												<AuthorAvatar name={doc.left.author.clone()} email={doc.left.email.clone()}
													class="lg" images={avatar_images.clone()}/>
												<div class="km-pop-info">
													<div class="km-pop-author">{&doc.left.author}</div>
													if !doc.left.email.is_empty() {
														<div class="km-pop-email">{&doc.left.email}</div>
													}
													if doc.left.time > 0 {
														<div class="km-pop-time">{fmt::date(doc.left.time)}</div>
													}
												</div>
												<button class="icon-btn" aria-label={tr!("git.diff_head.close")}
													on:click={MergeAction::CloseCommitCard}><i:x/></button>
											</div>
											if !doc.left.subject.is_empty() {
												<div class="km-pop-subj">{&doc.left.subject}</div>
											}
											if let Some(oid) = &doc.left.oid {
												<div class="km-pop-sha">{oid}</div>
											}
										</div>
									}
								</div>
								<div ref={&mut scroll_left} class="km-scroll" tabindex="0">
									if matches!(doc.kind, ConflictKind::Text { .. } | ConflictKind::AutoResolvableText { .. }) {
										<div ref={&mut code_left_slot} class="km-code"/>
									} else if let ConflictKind::Image { left, .. } = &doc.kind {
										<div class="km-media">
											if let Some(side) = left {
												<div ref={&mut img_left_slot} class="km-img-canvas"/>
												<div class="km-media-meta">
													{format_media_meta(side)}
												</div>
											} else {
												<div class="km-media-empty">{tr!("git.merge.no_image")}</div>
											}
										</div>
									} else if let ConflictKind::Binary { left, .. } = &doc.kind {
										<div class="km-media">
											<span class="km-bin-ic left"><i:binary/></span>
											<div class="km-media-title">{tr!("git.merge.binary_file")}</div>
											if let Some(side) = left {
												<div class="km-media-meta">{format_bytes(side.size)}</div>
											}
										</div>
									}
								</div>
							</section>

							// Vertical splitter between A and B
							<div class="km-grip-h"
								on:pointerdown={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									if ev.button != PointerButton::Primary {
										return;
									}
									let x = ev.x;
									let Some(parent) = doc.parent(ev.current) else { return };
									ev.prevent();
									ev.stop();
									doc.set_pointer_capture(ev.current);
									doc.add_class(ev.current, "dragging");
									crate::view::defer(doc, move |app| split_start(app, id, DragAxis::TopHorizontal, x, parent));
								}}
								on:pointermove={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									if doc.input().pressed() != Some(PointerButton::Primary) {
										return;
									}
									let x = ev.x;
									crate::view::defer_tracked(doc, move |app| split_move(app, id, x));
								}}
								on:pointerup={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									let target = ev.current;
									crate::view::defer(doc, move |app| split_end(app, id, target));
								}}
								on:pointercancel={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									let target = ev.current;
									crate::view::defer(doc, move |app| split_end(app, id, target));
								}}
								on:lostpointercapture={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									let target = ev.current;
									crate::view::defer(doc, move |app| split_end(app, id, target));
								}}/>

							// Pane B (Right)
							<section class="km-pane km-right">
								<div class="km-phead">
									<div class="km-phead-l">
										<button class="km-cb" class:on={right_checked} role="checkbox"
											aria-checked={if right_checked { "true" } else { "false" }}
											title={if right_checked { tr!("git.merge.untake_all") } else { tr!("git.merge.take_all") }}
											aria-label={if right_checked { tr!("git.merge.untake_all") } else { tr!("git.merge.take_all") }}
											on:click={MergeAction::ToggleWholeSide(Diff3Side::Right)}>
											if right_checked { <i:check/> }
										</button>
										<span class="km-badge right">{Diff3Side::Right.badge().unwrap_or("B")}</span>
										<button class="km-side-meta"
											on:click={MergeAction::ToggleCommitCard(Diff3Side::Right)}>
											<span class="km-side-label right">{&doc.right.label}</span>
										</button>
									</div>
									if commit_card == Some(Diff3Side::Right) && doc.right.oid.is_some() {
										<div class="km-commit-pop">
											<div class="km-pop-top">
												<AuthorAvatar name={doc.right.author.clone()} email={doc.right.email.clone()}
													class="lg" images={avatar_images.clone()}/>
												<div class="km-pop-info">
													<div class="km-pop-author">{&doc.right.author}</div>
													if !doc.right.email.is_empty() {
														<div class="km-pop-email">{&doc.right.email}</div>
													}
													if doc.right.time > 0 {
														<div class="km-pop-time">{fmt::date(doc.right.time)}</div>
													}
												</div>
												<button class="icon-btn" aria-label={tr!("git.diff_head.close")}
													on:click={MergeAction::CloseCommitCard}><i:x/></button>
											</div>
											if !doc.right.subject.is_empty() {
												<div class="km-pop-subj">{&doc.right.subject}</div>
											}
											if let Some(oid) = &doc.right.oid {
												<div class="km-pop-sha">{oid}</div>
											}
										</div>
									}
								</div>
								<div ref={&mut scroll_right} class="km-scroll" tabindex="0">
									if matches!(doc.kind, ConflictKind::Text { .. } | ConflictKind::AutoResolvableText { .. }) {
										<div ref={&mut code_right_slot} class="km-code"/>
									} else if let ConflictKind::Image { right, .. } = &doc.kind {
										<div class="km-media">
											if let Some(side) = right {
												<div ref={&mut img_right_slot} class="km-img-canvas"/>
												<div class="km-media-meta">
													{format_media_meta(side)}
												</div>
											} else {
												<div class="km-media-empty">{tr!("git.merge.no_image")}</div>
											}
										</div>
									} else if let ConflictKind::Binary { right, .. } = &doc.kind {
										<div class="km-media">
											<span class="km-bin-ic right"><i:binary/></span>
											<div class="km-media-title">{tr!("git.merge.binary_file")}</div>
											if let Some(side) = right {
												<div class="km-media-meta">{format_bytes(side.size)}</div>
											}
										</div>
									}
								</div>
							</section>
						</div>

						// Horizontal splitter between top (A | B) and bottom (Output | AI Summary)
						<div class="km-grip-v"
							on:pointerdown={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								if ev.button != PointerButton::Primary {
									return;
								}
								let y = ev.y;
								let Some(parent) = doc.parent(ev.current) else { return };
								ev.prevent();
								ev.stop();
								doc.set_pointer_capture(ev.current);
								doc.add_class(ev.current, "dragging");
								crate::view::defer(doc, move |app| split_start(app, id, DragAxis::Vertical, y, parent));
							}}
							on:pointermove={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								if doc.input().pressed() != Some(PointerButton::Primary) {
									return;
								}
								let y = ev.y;
								crate::view::defer_tracked(doc, move |app| split_move(app, id, y));
							}}
							on:pointerup={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								let target = ev.current;
								crate::view::defer(doc, move |app| split_end(app, id, target));
							}}
							on:pointercancel={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								let target = ev.current;
								crate::view::defer(doc, move |app| split_end(app, id, target));
							}}
							on:lostpointercapture={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								let target = ev.current;
								crate::view::defer(doc, move |app| split_end(app, id, target));
							}}/>

						// Bottom split: Output | Collapsible AI Merge Summary
						<div class="km-bottom" class:has-ai={show_ai_pane}>
							<section class="km-pane km-output">
								<div class="km-phead">
									<div class="km-phead-l">
										<span class="km-out-title">{tr!("git.merge.output")}</span>
										if edit_output {
											<span class="km-edit-tag">{tr!("git.merge.editing")}</span>
										}
									</div>
									if is_text && total_conflicts > 0 {
										<div class="km-nav">
											<span ref={&mut nav_info} class="km-nav-info" class:resolved={unresolved == 0}>
												{tr!("git.merge.conflict_x_of_y", cur = cur_display, total = total_conflicts)}
											</span>
											<button class="icon-btn" title={tr!("git.merge.previous_conflict")}
												aria-label={tr!("git.merge.previous_conflict")}
												on:click={MergeAction::StepConflict(-1)}>
												<i:chev-up/>
											</button>
											<button class="icon-btn" title={tr!("git.merge.next_conflict")}
												aria-label={tr!("git.merge.next_conflict")}
												on:click={MergeAction::StepConflict(1)}>
												<i:chev/>
											</button>
										</div>
									}
									<div class="km-phead-r">
										if is_text {
											<button class="btn sm" class:on={edit_output}
												on:click={MergeAction::ToggleEditOutput}>
												<i:pen/>
												if edit_output {
													{tr!("git.merge.done_editing")}
												} else {
													{tr!("git.merge.edit_output")}
												}
											</button>
										}
										if show_reset {
											<button class="btn sm" on:click={MergeAction::RequestReset}>
												<i:undo/>{tr!("git.merge.reset")}
											</button>
										}
										if show_ai_expand {
											<button class="icon-btn" title={tr!("git.merge.show_ai_summary")}
												aria-label={tr!("git.merge.show_ai_summary")}
												on:click={MergeAction::ToggleAiSummary}>
												<i:back/>
											</button>
										}
									</div>
								</div>
								<div ref={&mut scroll_output} class="km-scroll" tabindex="0">
									if matches!(doc.kind, ConflictKind::Text { .. } | ConflictKind::AutoResolvableText { .. }) {
										<div ref={&mut code_output_slot} class="km-code"/>
									} else if let ConflictKind::Image { ancestor, left, right } = &doc.kind {
										<div class="km-media">
											if let Some(side) = selected_binary_side(session.binary_selection, ancestor.as_ref(), left.as_ref(), right.as_ref()) {
												<div ref={&mut img_out_slot} class="km-img-canvas"/>
												<div class="km-media-meta">
													{format_media_meta(side)}
												</div>
											} else {
												<div class="km-media-empty">{tr!("git.merge.no_image")}</div>
											}
										</div>
									} else if let ConflictKind::Binary { ancestor, left, right } = &doc.kind {
										<div class="km-media">
											if let Some(side) = selected_binary_side(session.binary_selection, ancestor.as_ref(), left.as_ref(), right.as_ref()) {
												<span class="km-bin-ic"
													class:left={session.binary_selection == BinarySelection::Left}
													class:right={session.binary_selection == BinarySelection::Right}
													class:ancestor={session.binary_selection == BinarySelection::None}>
													<i:binary/>
												</span>
												<div class="km-media-title">{tr!("git.merge.binary_file")}</div>
												<div class="km-media-meta">{format_bytes(side.size)}</div>
											} else {
												<span class="km-bin-ic none"><i:slash-circle/></span>
												<div class="km-media-title">{tr!("git.merge.no_ancestor_file")}</div>
											}
										</div>
									}
								</div>
							</section>

							if show_ai_pane {
								<div class="km-grip-h"
									on:pointerdown={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
										if ev.button != PointerButton::Primary {
											return;
										}
										let x = ev.x;
										let Some(parent) = doc.parent(ev.current) else { return };
										ev.prevent();
										ev.stop();
										doc.set_pointer_capture(ev.current);
										doc.add_class(ev.current, "dragging");
										crate::view::defer(doc, move |app| split_start(app, id, DragAxis::BottomHorizontal, x, parent));
									}}
									on:pointermove={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
										if doc.input().pressed() != Some(PointerButton::Primary) {
											return;
										}
										let x = ev.x;
										crate::view::defer_tracked(doc, move |app| split_move(app, id, x));
									}}
									on:pointerup={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
										let target = ev.current;
										crate::view::defer(doc, move |app| split_end(app, id, target));
									}}
									on:pointercancel={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
										let target = ev.current;
										crate::view::defer(doc, move |app| split_end(app, id, target));
									}}
									on:lostpointercapture={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
										let target = ev.current;
										crate::view::defer(doc, move |app| split_end(app, id, target));
									}}/>
								<aside class="km-ai-pane">
									<div class="km-phead">
										<div class="km-phead-l">
											<span class="km-ai-ic"><i:sparkle/></span>
											<span class="km-out-title">{tr!("git.merge.ai_merge_summary")}</span>
										</div>
										<button class="icon-btn" title={tr!("git.merge.collapse_ai_summary")}
											aria-label={tr!("git.merge.collapse_ai_summary")}
											on:click={MergeAction::ToggleAiSummary}>
											<i:chev-r/>
										</button>
									</div>
									<div class="km-ai-list">
										for (conflict_idx, confidence, explanation) in ai_cards, key = conflict_idx {
											<div class="km-ai-card"
												class:active={conflict_idx == session.current_conflict}
												on:click={MergeAction::JumpConflict(conflict_idx)}>
												<div class="km-ai-card-h">
													<span class="km-ai-card-t">
														{tr!("git.merge.conflict_n", n = conflict_idx + 1)}
													</span>
													<span class="km-ai-conf">
														{tr!("git.merge.confidence_pct", pct = confidence)}
													</span>
													<button class="btn sm km-ai-reset"
														on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
															ev.stop();
															doc.emit(ev.current, MergeAction::ResetConflict(conflict_idx));
														}}>
														{tr!("git.merge.reset")}
													</button>
												</div>
												if !explanation.is_empty() {
													<div class="km-ai-card-b">{explanation}</div>
												}
											</div>
										}
									</div>
								</aside>
							}
						</div>
					</div>
				}
			} else {
				<div class="km-center-card">
					<div class="km-loading">{tr!("git.merge.loading_conflict")}</div>
				</div>
			}
		</div>
	);

	// Patch text code panes into their slots (virtualized to viewport +
	// overscan).
	let text_hunks: Option<&[MergeHunk]> = match doc.map(|d| &d.kind) {
		Some(ConflictKind::Text { hunks }) => Some(hunks.as_slice()),
		Some(ConflictKind::AutoResolvableText { .. }) => Some(auto_hunks),
		_ => None,
	};
	let mut pane_windows = [0..0, 0..0, 0..0];
	if let Some(hunks) = text_hunks {
		if let Some(slot) = code_left_slot {
			let scroll_y = if ui.contains(scroll_left) {
				ui.node(scroll_left).scroll.y
			} else {
				0.0
			};
			let view_h = if ui.contains(scroll_left) {
				ui.rect_now(scroll_left).raw().h
			} else {
				0.0
			};
			let window =
				padded_window(&visible_range(scroll_y, view_h, pane_totals[0]), pane_totals[0]);
			pane_windows[0] =
				patch_side_text(ui, slot, hunks, Diff3Side::Left, session.current_conflict, &window);
		}
		if let Some(slot) = code_right_slot {
			let scroll_y = if ui.contains(scroll_right) {
				ui.node(scroll_right).scroll.y
			} else {
				0.0
			};
			let view_h = if ui.contains(scroll_right) {
				ui.rect_now(scroll_right).raw().h
			} else {
				0.0
			};
			let window =
				padded_window(&visible_range(scroll_y, view_h, pane_totals[1]), pane_totals[1]);
			pane_windows[1] =
				patch_side_text(ui, slot, hunks, Diff3Side::Right, session.current_conflict, &window);
		}
		if let Some(slot) = code_output_slot {
			let scroll_y = if ui.contains(scroll_output) {
				ui.node(scroll_output).scroll.y
			} else {
				0.0
			};
			let view_h = if ui.contains(scroll_output) {
				ui.rect_now(scroll_output).raw().h
			} else {
				0.0
			};
			let window =
				padded_window(&visible_range(scroll_y, view_h, pane_totals[2]), pane_totals[2]);
			pane_windows[2] = patch_output_text(ui, slot, session, hunks, edit_output, &window);
		}
	}

	// Attach painted image previews when present.
	if let (Some(slot), Some((key, w, h))) = (img_left_slot, previews.left) {
		ui.set_painted(slot, ImageCanvas { key, w, h });
	}
	if let (Some(slot), Some((key, w, h))) = (img_right_slot, previews.right) {
		ui.set_painted(slot, ImageCanvas { key, w, h });
	}
	let out_preview = match session.binary_selection {
		BinarySelection::Left => previews.left,
		BinarySelection::Right => previews.right,
		BinarySelection::None => previews.ancestor,
	};
	if let (Some(slot), Some((key, w, h))) = (img_out_slot, out_preview) {
		ui.set_painted(slot, ImageCanvas { key, w, h });
	}

	// Wire proportional hunk-aligned scroll sync listeners (idempotent via site
	// types).
	if ui.contains(scroll_left) {
		ui.bind_event::<ScrollLeftSite, _>(scroll_left, EventKind::Scroll, move |doc, _| {
			crate::view::defer_tracked(doc, move |app| on_pane_scroll(app, id, Diff3Side::Left));
		});
	}
	if ui.contains(scroll_right) {
		ui.bind_event::<ScrollRightSite, _>(scroll_right, EventKind::Scroll, move |doc, _| {
			crate::view::defer_tracked(doc, move |app| on_pane_scroll(app, id, Diff3Side::Right));
		});
	}
	if ui.contains(scroll_output) {
		ui.bind_event::<ScrollOutputSite, _>(scroll_output, EventKind::Scroll, move |doc, _| {
			crate::view::defer_tracked(doc, move |app| on_pane_scroll(app, id, Diff3Side::Output));
		});
	}

	ResolvedNodes {
		scroll_left,
		scroll_right,
		scroll_output,
		code_slots: [
			code_left_slot.unwrap_or_default(),
			code_right_slot.unwrap_or_default(),
			code_output_slot.unwrap_or_default(),
		],
		nav_info,
		pane_windows,
	}
}

/// Patches Left (A) or Right (B) text pane lines within `window`, using top
/// and bottom spacers so large files only mount visible rows + overscan.
fn patch_side_text(
	ui: &mut Document,
	slot: NodeId,
	hunks: &[MergeHunk],
	side: Diff3Side,
	current_conflict: usize,
	window: &Range<usize>,
) -> Range<usize> {
	let is_left = side == Diff3Side::Left;
	let mut line_no = 1usize;
	let mut conflict_idx = 0usize;
	let mut row_cursor = 0usize;
	let mut mounted_start: Option<usize> = None;
	let mut mounted_end = 0usize;
	let mut rows = Vec::with_capacity(window.len());
	for (hunk_idx, hunk) in hunks.iter().enumerate() {
		match hunk {
			MergeHunk::Common(lines) => {
				let len = lines.len();
				let hunk_end = row_cursor + len;
				if hunk_end > window.start && row_cursor < window.end {
					let first = window.start.saturating_sub(row_cursor);
					let last = (window.end - row_cursor).min(len);
					mounted_start.get_or_insert(row_cursor + first);
					mounted_end = row_cursor + last;
					for (offset, text) in lines[first..last].iter().enumerate() {
						let li = first + offset;
						rows.push(((hunk_idx, li), SideRow::common(line_no + li, row_text(text))));
					}
				}
				line_no += len;
				row_cursor = hunk_end;
			},
			MergeHunk::Conflict(chunk) => {
				let c_idx = conflict_idx;
				conflict_idx += 1;
				let lines = if is_left {
					&chunk.left_lines
				} else {
					&chunk.right_lines
				};
				let visual = lines.len().max(1);
				let hunk_end = row_cursor + visual;
				if hunk_end > window.start && row_cursor < window.end {
					let active = c_idx == current_conflict;
					if lines.is_empty() {
						let taken = chunk.is_empty_side_taken(side);
						mounted_start.get_or_insert(row_cursor);
						mounted_end = hunk_end;
						rows.push(((hunk_idx, 0), SideRow {
							conflict: true,
							c_idx,
							line_idx: 0,
							num: None,
							text: String::new(),
							is_first: true,
							chunk_checked: taken,
							line_taken: taken,
							active,
							empty_sentinel: true,
						}));
					} else {
						let first = window.start.saturating_sub(row_cursor);
						let last = (window.end - row_cursor).min(lines.len());
						mounted_start.get_or_insert(row_cursor + first);
						mounted_end = row_cursor + last;
						let mut taken_mask = vec![false; lines.len()];
						let mut taken_count = 0usize;
						for p in &chunk.output {
							if p.side == side
								&& !p.modified
								&& p.line_index < taken_mask.len()
								&& !taken_mask[p.line_index]
							{
								taken_mask[p.line_index] = true;
								taken_count += 1;
							}
						}
						let chunk_checked = taken_count == lines.len();
						for (offset, text) in lines[first..last].iter().enumerate() {
							let li = first + offset;
							let taken = taken_mask[li];
							rows.push(((hunk_idx, li), SideRow {
								conflict: true,
								c_idx,
								line_idx: li,
								num: Some(line_no + li),
								text: row_text(text),
								is_first: li == 0,
								chunk_checked,
								line_taken: taken,
								active,
								empty_sentinel: false,
							}));
						}
					}
				}
				line_no += lines.len();
				row_cursor = hunk_end;
			},
		}
	}

	let total_rows = row_cursor;
	let (mounted, top_rows, bottom_rows) = match mounted_start {
		Some(start) => (start..mounted_end, start, total_rows.saturating_sub(mounted_end)),
		None => (0..0, 0, total_rows),
	};
	let top_px = top_rows as f32 * ROW_H;
	let bottom_px = bottom_rows as f32 * ROW_H;
	let mut top_spacer = NodeId::default();
	let mut bottom_spacer = NodeId::default();

	ui!(patch ui, slot =>
		<div class="km-code">
			<div ref={&mut top_spacer} class="km-spacer" aria-hidden="true"/>
			for (key, row) in rows, key = key {
				<div class="km-line"
					class:common={!row.conflict}
					class:conflict={row.conflict}
					class:left={row.conflict && is_left}
					class:right={row.conflict && !is_left}
					class:active={row.conflict && row.active}
					class:taken={row.conflict && row.line_taken}
					class:empty-sentinel={row.conflict && row.empty_sentinel}
					on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						if row.conflict {
							doc.emit(ev.current, MergeAction::ToggleLine(row.c_idx, side, row.line_idx));
						}
					}}>
					<span class="km-g-cb">
						if row.conflict && row.is_first {
							<button class="km-cb sm" class:on={row.chunk_checked} role="checkbox"
								aria-checked={if row.chunk_checked { "true" } else { "false" }}
								title={if row.chunk_checked { tr!("git.merge.untake_chunk") } else { tr!("git.merge.take_chunk") }}
								aria-label={if row.chunk_checked { tr!("git.merge.untake_chunk") } else { tr!("git.merge.take_chunk") }}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									doc.emit(ev.current, MergeAction::ToggleChunk(row.c_idx, side));
								}}>
								if row.chunk_checked { <i:check/> }
							</button>
						}
					</span>
					<span class="km-g-act">
						if row.conflict {
							<span class="km-line-ic" class:taken={row.line_taken}>
								if row.line_taken {
									<span class="ic-ok"><i:check/></span>
									<span class="ic-rm"><i:minus/></span>
								} else {
									<span class="ic-add"><i:plus/></span>
								}
							</span>
						}
					</span>
					<span class="km-ln">{row.num.map_or_else(String::new, |n| n.to_string())}</span>
					<span class="km-txt">
						if row.conflict && row.empty_sentinel {
							<span class="km-empty-hint">{tr!("git.merge.empty_side")}</span>
						} else {
							{row.text}
						}
					</span>
				</div>
			}
			<div ref={&mut bottom_spacer} class="km-spacer" aria-hidden="true"/>
		</div>
	);
	if ui.contains(top_spacer) {
		ui.style(top_spacer)
			.set(P::Height, Length::Px(top_px))
			.set(P::FlexShrink, 0.0);
	}
	if ui.contains(bottom_spacer) {
		ui.style(bottom_spacer)
			.set(P::Height, Length::Px(bottom_px))
			.set(P::FlexShrink, 0.0);
	}
	mounted
}

struct SideRow {
	conflict:       bool,
	c_idx:          usize,
	line_idx:       usize,
	num:            Option<usize>,
	text:           String,
	is_first:       bool,
	chunk_checked:  bool,
	line_taken:     bool,
	active:         bool,
	empty_sentinel: bool,
}

impl SideRow {
	const fn common(num: usize, text: String) -> Self {
		Self {
			conflict: false,
			c_idx: 0,
			line_idx: 0,
			num: Some(num),
			text,
			is_first: false,
			chunk_checked: false,
			line_taken: false,
			active: false,
			empty_sentinel: false,
		}
	}
}

/// Patches the bottom Output pane within `window`: ancestor fallback (purple),
/// picked lines in exact pick order with `'A'`/`'B'` midpoint badges &
/// gutter-only un-pick, or direct `TextArea` edit, with top and bottom spacers.
fn patch_output_text(
	ui: &mut Document,
	slot: NodeId,
	session: &MergeSession,
	hunks: &[MergeHunk],
	edit_output: bool,
	window: &Range<usize>,
) -> Range<usize> {
	let path = session.path.as_str();
	let current_conflict = session.current_conflict;
	let reset_epoch = session.reset_epoch;
	let mut line_no = 1usize;
	let mut conflict_idx = 0usize;
	let mut row_cursor = 0usize;
	let mut mounted_start: Option<usize> = None;
	let mut mounted_end = 0usize;
	let mut items = Vec::with_capacity(window.len());
	for (hunk_idx, hunk) in hunks.iter().enumerate() {
		match hunk {
			MergeHunk::Common(lines) => {
				let len = lines.len();
				let hunk_end = row_cursor + len;
				if hunk_end > window.start && row_cursor < window.end {
					let first = window.start.saturating_sub(row_cursor);
					let last = (window.end - row_cursor).min(len);
					mounted_start.get_or_insert(row_cursor + first);
					mounted_end = row_cursor + last;
					for (offset, text) in lines[first..last].iter().enumerate() {
						let li = first + offset;
						items.push(((hunk_idx, li), OutputItem::common(line_no + li, row_text(text))));
					}
				}
				line_no += len;
				row_cursor = hunk_end;
			},
			MergeHunk::Conflict(chunk) => {
				let c_idx = conflict_idx;
				conflict_idx += 1;
				let hunk_end = row_cursor + output_rows(chunk, edit_output);
				let in_window = hunk_end > window.start && row_cursor < window.end;
				if edit_output && editable(chunk) {
					let lines = output_lines(chunk);
					if in_window {
						let active = c_idx == current_conflict;
						let rows = lines.len().clamp(2, 20);
						let mut text = String::new();
						for (i, line) in lines.clone().enumerate() {
							if i > 0 {
								text.push('\n');
							}
							text.push_str(line.strip_suffix('\r').unwrap_or(line));
						}
						let draft_key = format!("{path}:{c_idx}:{reset_epoch}");
						mounted_start.get_or_insert(row_cursor);
						mounted_end = hunk_end;
						items.push((
							(hunk_idx, 0),
							OutputItem::editor(c_idx, text, rows, active, draft_key),
						));
					}
					line_no += lines.len();
				} else if chunk.has_unresolved_conflict() {
					let anc = &chunk.ancestor_lines;
					if in_window {
						let active = c_idx == current_conflict;
						if anc.is_empty() {
							mounted_start.get_or_insert(row_cursor);
							mounted_end = hunk_end;
							items.push(((hunk_idx, 0), OutputItem::ancestor(None, String::new(), active)));
						} else {
							let first = window.start.saturating_sub(row_cursor);
							let last = (window.end - row_cursor).min(anc.len());
							mounted_start.get_or_insert(row_cursor + first);
							mounted_end = row_cursor + last;
							for (offset, text) in anc[first..last].iter().enumerate() {
								let li = first + offset;
								items.push((
									(hunk_idx, li),
									OutputItem::ancestor(Some(line_no + li), row_text(text), active),
								));
							}
						}
					}
					line_no += anc.len();
				} else if chunk.output.is_empty() {
					if in_window {
						let active = c_idx == current_conflict;
						mounted_start.get_or_insert(row_cursor);
						mounted_end = hunk_end;
						items.push(((hunk_idx, 0), OutputItem::resolved_empty(active)));
					}
				} else {
					if in_window {
						let active = c_idx == current_conflict;
						let first = window.start.saturating_sub(row_cursor);
						let last = (window.end - row_cursor).min(chunk.output.len());
						mounted_start.get_or_insert(row_cursor + first);
						mounted_end = row_cursor + last;
						let midpoints = chunk.midpoint_side_runs();
						let mut mid_cursor = 0usize;
						while mid_cursor < midpoints.len() && midpoints[mid_cursor].0 < first {
							mid_cursor += 1;
						}
						for (offset, picked) in chunk.output[first..last].iter().enumerate() {
							let oi = first + offset;
							while mid_cursor < midpoints.len() && midpoints[mid_cursor].0 < oi {
								mid_cursor += 1;
							}
							let badge = midpoints
								.get(mid_cursor)
								.filter(|&&(idx, _)| idx == oi)
								.and_then(|&(_, side)| {
									mid_cursor += 1;
									side.badge()
								});
							items.push((
								(hunk_idx, oi),
								OutputItem::picked(
									c_idx,
									oi,
									line_no + oi,
									picked.side,
									picked.modified,
									badge,
									row_text(&picked.content),
									active,
								),
							));
						}
					}
					line_no += chunk.output.len();
				}
				row_cursor = hunk_end;
			},
		}
	}

	let total_rows = row_cursor;
	let (mounted, top_rows, bottom_rows) = match mounted_start {
		Some(start) => (start..mounted_end, start, total_rows.saturating_sub(mounted_end)),
		None => (0..0, 0, total_rows),
	};
	let top_px = top_rows as f32 * ROW_H;
	let bottom_px = bottom_rows as f32 * ROW_H;
	let mut top_spacer = NodeId::default();
	let mut bottom_spacer = NodeId::default();

	ui!(patch ui, slot =>
		<div class="km-code">
			<div ref={&mut top_spacer} class="km-spacer" aria-hidden="true"/>
			for (key, item) in items, key = key {
				<div class="km-item">
					if item.kind == OutputKind::Common {
						<div class="km-line common">
							<span class="km-g-cb"/>
							<span class="km-g-act"/>
							<span class="km-ln">{item.num.map_or_else(String::new, |n| n.to_string())}</span>
							<span class="km-txt">{item.text}</span>
						</div>
					} else if item.kind == OutputKind::Ancestor {
						<div class="km-line conflict ancestor" class:active={item.active}>
							<span class="km-g-cb"/>
							<span class="km-g-act"/>
							<span class="km-ln">{item.num.map_or_else(String::new, |n| n.to_string())}</span>
							<span class="km-txt">
								if item.text.is_empty() && item.num.is_none() {
									<span class="km-empty-hint">{tr!("git.merge.unresolved_empty_base")}</span>
								} else {
									{item.text}
								}
							</span>
						</div>
					} else if item.kind == OutputKind::ResolvedEmpty {
						<div class="km-line conflict modified" class:active={item.active}>
							<span class="km-g-cb"/>
							<span class="km-g-act"/>
							<span class="km-ln"/>
							<span class="km-txt">
								<span class="km-empty-hint">{tr!("git.merge.resolved_empty")}</span>
							</span>
						</div>
					} else if item.kind == OutputKind::Picked {
						<div class="km-line conflict out-line"
							class:left={!item.modified && item.side == Diff3Side::Left}
							class:right={!item.modified && item.side == Diff3Side::Right}
							class:modified={item.modified}
							class:active={item.active}>
							<span class="km-g-cb">
								if let Some(letter) = item.badge {
									<span class="km-mid-glyph"
										class:left={item.side == Diff3Side::Left}
										class:right={item.side == Diff3Side::Right}>{letter}</span>
								}
							</span>
							<span class="km-g-act">
								if !item.modified {
									<button class="km-unpick" title={tr!("git.merge.dont_take_line")}
										aria-label={tr!("git.merge.dont_take_line")}
										on:click={MergeAction::UnpickOutput(item.c_idx, item.out_idx)}>
										<i:minus/>
									</button>
								}
							</span>
							<span class="km-ln">{item.num.map_or_else(String::new, |n| n.to_string())}</span>
							<span class="km-txt">{item.text}</span>
						</div>
					} else {
						<div class="km-out-edit" class:active={item.active}>
							<div class="km-out-edit-h">
								<span>{tr!("git.merge.conflict_n", n = item.c_idx + 1)}</span>
							</div>
							<TextArea class="km-out-ta"
								on:action={move |doc, node, act: &TextAreaAction| {
									let TextAreaAction::Input(val) = act;
									doc.emit(node, MergeAction::EditChunk(item.c_idx, val.clone()))
								}}
								props={TextArea::default()
									.value(item.text.as_str())
									.key(item.draft_key.as_str())
									.label(tr!("git.merge.edit_conflict_output"))
									.spellcheck(false)
									.min_rows(item.rows)
									.max_rows(24)
									.submit_policy(SubmitPolicy::Never)}/>
						</div>
					}
				</div>
			}
			<div ref={&mut bottom_spacer} class="km-spacer" aria-hidden="true"/>
		</div>
	);
	if ui.contains(top_spacer) {
		ui.style(top_spacer)
			.set(P::Height, Length::Px(top_px))
			.set(P::FlexShrink, 0.0);
	}
	if ui.contains(bottom_spacer) {
		ui.style(bottom_spacer)
			.set(P::Height, Length::Px(bottom_px))
			.set(P::FlexShrink, 0.0);
	}
	mounted
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputKind {
	Common,
	Ancestor,
	ResolvedEmpty,
	Picked,
	Editor,
}

struct OutputItem {
	kind:      OutputKind,
	c_idx:     usize,
	out_idx:   usize,
	num:       Option<usize>,
	side:      Diff3Side,
	modified:  bool,
	badge:     Option<&'static str>,
	text:      String,
	rows:      usize,
	active:    bool,
	draft_key: String,
}

impl OutputItem {
	const fn common(num: usize, text: String) -> Self {
		Self {
			kind: OutputKind::Common,
			c_idx: 0,
			out_idx: 0,
			num: Some(num),
			side: Diff3Side::Output,
			modified: false,
			badge: None,
			text,
			rows: 0,
			active: false,
			draft_key: String::new(),
		}
	}

	fn ancestor(num: Option<usize>, text: String, active: bool) -> Self {
		Self { kind: OutputKind::Ancestor, num, text, active, ..Self::common(0, String::new()) }
	}

	fn resolved_empty(active: bool) -> Self {
		Self { kind: OutputKind::ResolvedEmpty, num: None, active, ..Self::common(0, String::new()) }
	}

	#[expect(clippy::too_many_arguments, reason = "data record constructor for Output row")]
	const fn picked(
		c_idx: usize,
		out_idx: usize,
		num: usize,
		side: Diff3Side,
		modified: bool,
		badge: Option<&'static str>,
		text: String,
		active: bool,
	) -> Self {
		Self {
			kind: OutputKind::Picked,
			c_idx,
			out_idx,
			num: Some(num),
			side,
			modified,
			badge,
			text,
			rows: 0,
			active,
			draft_key: String::new(),
		}
	}

	fn editor(c_idx: usize, text: String, rows: usize, active: bool, draft_key: String) -> Self {
		Self {
			kind: OutputKind::Editor,
			c_idx,
			text,
			rows,
			active,
			draft_key,
			num: None,
			..Self::common(0, String::new())
		}
	}
}

const fn selected_binary_side<'a>(
	sel: BinarySelection,
	ancestor: Option<&'a BinarySide>,
	left: Option<&'a BinarySide>,
	right: Option<&'a BinarySide>,
) -> Option<&'a BinarySide> {
	match sel {
		BinarySelection::Left => left,
		BinarySelection::Right => right,
		BinarySelection::None => ancestor,
	}
}

fn modify_delete_label(choice: ModifyDeleteChoice) -> std::borrow::Cow<'static, str> {
	match choice {
		ModifyDeleteChoice::KeepModifiedVersion => tr!("git.merge.keep_modified_version"),
		ModifyDeleteChoice::DeleteTheFile => tr!("git.merge.delete_file"),
		ModifyDeleteChoice::KeepBaseVersion => tr!("git.merge.keep_base_version"),
		ModifyDeleteChoice::KeepNewVersion => tr!("git.merge.keep_new_version"),
		ModifyDeleteChoice::Cancel => tr!("git.merge.cancel"),
	}
}

fn format_media_meta(side: &BinarySide) -> String {
	match &side.mime {
		Some(mime) => format!("{mime} · {}", format_bytes(side.size)),
		None => format_bytes(side.size),
	}
}

fn format_bytes(bytes: u64) -> String {
	let s = bytes.to_string();
	let mut count = String::with_capacity(s.len() + s.len() / 3);
	for (i, ch) in s.chars().enumerate() {
		if i > 0 && (s.len() - i) % 3 == 0 {
			count.push(',');
		}
		count.push(ch);
	}
	tr!("git.merge.n_bytes", count = count)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Text fields drop `\r`: editing one line of a file with mixed line
	/// endings must not rewrite the endings of the others.
	#[test]
	fn editing_output_keeps_the_line_endings_of_other_lines() {
		let chunk = ConflictChunk {
			ancestor_lines: ["one\r", "two", "three\r", "four"].map(String::from).into(),
			..ConflictChunk::default()
		};
		assert_eq!(edited_lines(&chunk, "one\ntwo\nthree\nfour"), [
			"one\r", "two", "three\r", "four"
		]);
		assert_eq!(edited_lines(&chunk, "one\nTWO\nthree\nfour"), [
			"one\r", "TWO\r", "three\r", "four"
		]);
		assert_eq!(edited_lines(&chunk, "one\nfour"), ["one\r", "four"]);
		assert_eq!(edited_lines(&chunk, "one\ntwo\nnew\nthree\nfour"), [
			"one\r", "two", "new", "three\r", "four"
		]);
	}
}

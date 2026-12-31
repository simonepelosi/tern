//! One file's diff as visual rows, for every host that shows diffs: the git
//! block's surface ([`crate::view::git::diff`]) and a pull request's Files
//! changed tab ([`crate::view::github`]).
//!
//! [`Rows`] holds what the rows are made of (the diff, its layout, the
//! unchanged lines revealed around its hunks, its highlighting) and paints
//! one row at a time ([`Rows::paint`]). It knows neither where the diff came
//! from nor what scrolls it: the host owns the virtual container, places
//! [`Vis::Note`] rows and answers each [`Action`] its rows emit.
//!
//! Lines are split into spans at token, intraline-mark and find-hit
//! boundaries; tokens come from a background highlight [`Job`], so rows
//! first show plain and paint again as their spans land ([`Rows::lit`]).

use std::sync::Arc;

use stencil_diff::layout::{self, Expand, Layout, Region, Reveal, STEP, Side, Vis};
use stencil_git::{
	blame::{BlameFile, age_heat},
	diff::FindMatcher,
	model::{DiffDoc, Line, RowKind, Scope},
	repo::{Lines, RowAction},
};
use stencil_highlight::{Grammar, Job, Spans};
use stencil_i18n::tr;
use stencil_kit::IconButton;
use stencil_math::Vec2;
use stencil_thread::Wake;
use stencil_ui::{
	Document, Event, NodeId,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::model;
use crate::view::git::patch_view;

/// What a press on a row's own controls asks of the host.
#[derive(Clone, Debug)]
pub enum Action {
	/// Reveal `how` of the folded run of new lines `run`.
	ExpandGap {
		/// The [`Rows::revision`] pressed.
		revision: u64,
		/// The folded new lines.
		run:      std::ops::Range<u32>,
		/// Which of them.
		how:      Expand,
	},
	/// Stage, unstage or discard the changed rows of hunk `header`.
	ApplyHunk {
		/// The [`Rows::revision`] pressed.
		revision: u64,
		/// The hunk's header row.
		header:   usize,
		/// What to do with it.
		action:   RowAction,
	},
	/// Stage or unstage one changed row in 1 click (hover button).
	ApplyLine {
		/// The [`Rows::revision`] pressed.
		revision: u64,
		/// The diff row index in `DiffDoc::rows`.
		row:      usize,
		/// Stage or Unstage.
		action:   RowAction,
	},
	/// Compose a comment on a line.
	Comment {
		/// The [`Rows::shape`] pressed.
		shape: u64,
		/// The visual row.
		idx:   usize,
		/// A split row's old half.
		old:   bool,
	},
	/// Jump to the commit clicked in the inline blame gutter.
	OpenBlameCommit(String),
}

/// Blame metadata painted beside diff rows when inline blame is enabled.
#[derive(Clone, Copy, Debug)]
pub struct BlameLook<'a> {
	/// Parsed per-line blame for the file's new side.
	pub file:     &'a BlameFile,
	/// Oldest committed timestamp in `file` (for age heat).
	pub min_time: i64,
	/// Newest committed timestamp in `file` (for age heat).
	pub max_time: i64,
	/// Current Unix timestamp (seconds, for relative ages).
	pub now:      i64,
}

/// Find-in-diff matching options for highlighting hits inside rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
	/// Match Case.
	pub case:  bool,
	/// Whole Word.
	pub word:  bool,
	/// Regular Expression.
	pub regex: bool,
}

/// How a host wants a row painted, beyond what the diff says.
#[derive(Clone, Copy, Debug, Default)]
pub struct Look<'a> {
	/// Precompiled find-in-diff matcher to light hits (`None` when not
	/// searching).
	pub matcher:    Option<&'a FindMatcher>,
	/// Lines offer a comment button ([`Action::Comment`]).
	pub comments:   bool,
	/// Hunk headers offer staging ([`Action::ApplyHunk`]).
	pub stage:      bool,
	/// Changed lines offer a 1-click hover stage/unstage button
	/// ([`Action::ApplyLine`]); desktop only.
	pub line_stage: bool,
	/// How far the code is scrolled sideways (px).
	pub kx:         f32,
	/// Per-line blame gutter data (`None` when blame is hidden or unavailable).
	pub blame:      Option<BlameLook<'a>>,
}

/// One file's diff as visual rows.
#[derive(Default)]
pub struct Rows {
	/// The diff shown; `None` for nothing, or the provisional `stream`.
	pub doc:      Option<Arc<DiffDoc>>,
	/// The new side of a diff still streaming in ([`Vis::File`] rows).
	pub stream:   Option<Lines>,
	/// The diff's whole sides (old, new) once they agree with it: the text
	/// of revealed context.
	pub sides:    Option<[Lines; 2]>,
	/// The diff's unchanged regions; without `sides` they only fold.
	pub regions:  Vec<Region>,
	/// The unchanged lines revealed around the hunks.
	pub reveal:   Reveal,
	/// Changes when a different source is installed. Hunk actions refer
	/// to this revision's diff rows, never a visual position.
	pub revision: u64,
	/// Changes with every [`Self::shape`]: it may re-segment lines or move
	/// notes without replacing the underlying file.
	pub shape:    u64,
	/// Visual rows.
	pub layout:   Layout,
	/// Side by side, else unified.
	pub split:    bool,
	/// Inline blame gutter is shown alongside rows.
	pub blame:    bool,
	/// Long lines wrap inside their row, which the host measures (else they
	/// scroll sideways, or are cut into rows by [`Self::shape`]).
	pub soft:     bool,
	/// Background highlighting of what is shown.
	pub hl:       Option<Hl>,
	/// Row height (px).
	pub rh:       f32,
	/// Glyph advance (px).
	pub cw:       f32,
	/// The text size over the default (`--tn-zoom`, which the rows' paddings,
	/// markers and hunk buttons multiply in the sheet): the constants
	/// mirroring them scale by it.
	pub pad:      f32,
	/// Longest line (bytes).
	pub wide:     usize,
	/// Word wrap: characters per visual row (0: no wrap).
	pub cols:     usize,
	/// Word wrap: each visual row's segment of its line.
	pub seg:      Vec<u32>,
}

impl Rows {
	/// The diff shown.
	pub fn doc(&self) -> Option<&DiffDoc> {
		self.doc.as_deref()
	}

	/// Sizes the rows for code `font` px tall.
	pub fn set_font(&mut self, font: f32) {
		self.rh = (font * 5.0 / 3.0).round();
		self.cw = font * ADVANCE;
		self.pad = font / f32::from(crate::settings::DEFAULT_FONT);
	}

	/// The width of one line-number gutter (px, `--kd-gw`).
	pub fn gutter(&self) -> f32 {
		(self.digits() as f32)
			.mul_add(self.cw, 14.0 * self.pad)
			.round()
	}

	/// Lays the diff out again: unified or [`Self::split`], what is revealed
	/// of its unchanged lines, and lines cut to rows `wrap` px wide (`None`:
	/// left whole). Notes placed before are gone.
	pub fn shape(&mut self, wrap: Option<u32>) {
		self.shape += 1;
		self.seg.clear();
		self.cols = 0;
		if let Some(doc) = self.doc.clone() {
			shape(self, &doc, wrap);
		}
	}

	/// Paints visual row `idx` into `node`, the keyed row of item `slot`
	/// (which keeps its [`Runs`]). A [`Vis::Note`] is the host's to paint.
	pub fn paint(&self, ui: &mut Document, slot: NodeId, node: NodeId, idx: usize, look: Look<'_>) {
		let Look { matcher, comments, stage, line_stage, kx, blame } = look;
		let mut row =
			Row { idx, node, runs: Runs::default(), kx, comments, line_stage, matcher, blame };
		match self.layout.vis[idx] {
			Vis::Hunk { row, hunk } => hunk_row(ui, self, node, row, hunk, stage),
			Vis::Line { row: r, side } => unified_row(ui, self, &mut row, r, side),
			Vis::Pair { row: r } => split_row(ui, self, &mut row, r),
			Vis::File { line } => file_row(ui, self, &mut row, line),
			gap @ Vis::Gap { .. } => gap_row(ui, self.revision, node, gap),
			Vis::Ctx { old, new } => ctx_row(ui, self, &mut row, old, new),
			Vis::Note { .. } => {},
		}
		ui.set_state(slot, row.runs);
	}

	/// What copying visual row `vis` gives while it is not mounted: its code,
	/// a split row's halves one line each; `None` for rows without code.
	pub fn copied(&self, vis: Vis) -> Option<String> {
		let both = |old: Option<&str>, new: Option<&str>| match (old, new) {
			(Some(old), Some(new)) => Some(format!("{old}\n{new}")),
			(one, None) | (None, one) => one.map(str::to_owned),
		};
		match vis {
			Vis::Line { row, side } => {
				let r = &self.doc()?.rows[row];
				let line = if side == Side::Old { &r.old } else { &r.new };
				line.as_ref().map(|l| l.text.clone())
			},
			Vis::Pair { row } => {
				let r = &self.doc()?.rows[row];
				both(r.old.as_ref().map(|l| l.text.as_str()), r.new.as_ref().map(|l| l.text.as_str()))
			},
			Vis::Ctx { .. } => {
				let [old, new] = self.ctx_text(vis)?;
				both(self.split.then_some(old), Some(new))
			},
			Vis::File { line } => self.stream.as_ref()?.get(line).map(str::to_owned),
			Vis::Hunk { .. } | Vis::Gap { .. } | Vis::Note { .. } => None,
		}
	}

	/// Which sides have their syntax spans (or need none). The two streams
	/// can land in different batches, including on a split row.
	pub fn lit(&self, vis: Vis) -> (bool, bool) {
		let Some(hl) = &self.hl else {
			return (true, true);
		};
		let side = |row: usize, new: bool| {
			self.doc().is_none_or(|doc| {
				let r = &doc.rows[row];
				let line = if new { r.new.as_ref() } else { r.old.as_ref() };
				line.is_none_or(|l| hl.row_spans(row, l, new).is_some())
			})
		};
		let ctx = |no: u32, new: bool| hl.line_spans(no as usize - 1, new).is_some();
		match vis {
			Vis::Line { row, side: Side::Old } => (side(row, false), true),
			Vis::Line { row, .. } => (true, side(row, true)),
			Vis::Pair { row } => (side(row, false), side(row, true)),
			Vis::File { line } => (true, hl.line_spans(line, true).is_some()),
			Vis::Ctx { old, new } if hl.whole() => (!self.split || ctx(old, false), ctx(new, true)),
			Vis::Hunk { .. } | Vis::Gap { .. } | Vis::Note { .. } | Vis::Ctx { .. } => (true, true),
		}
	}

	/// The byte range of `text` visual row `idx` shows (all of it without
	/// wrap); the hanging indent of a wrapped row, or of a line that wraps in
	/// its row ([`Self::soft`]), goes on `cell` (`--kd-hang`, cells).
	fn span(
		&self,
		ui: &mut Document,
		cell: NodeId,
		text: &str,
		idx: usize,
	) -> std::ops::Range<usize> {
		match self.seg.get(idx) {
			Some(&seg) if self.cols > 0 => {
				let (range, indent) = model::segment(text, self.cols, seg as usize);
				if indent > 0 {
					ui.style(cell).var("--kd-hang", indent);
				} else {
					ui.style(cell).clear_var("--kd-hang");
				}
				range
			},
			_ => {
				let indent = text.len() - text.trim_start_matches(' ').len();
				if self.soft && indent > 0 {
					ui.style(cell).var("--kd-hang", indent as u32);
				} else {
					ui.style(cell).clear_var("--kd-hang");
				}
				0..text.len()
			},
		}
	}

	/// Whether every unchanged line around the hunks shows; `None` for a diff
	/// that has none to reveal.
	pub fn unfolded(&self) -> Option<bool> {
		(!self.regions.is_empty()).then(|| !self.reveal.hides(&self.regions))
	}

	/// Digits of the largest line number shown (at least 3; the sides'
	/// lengths while unchanged lines can be revealed).
	pub fn digits(&self) -> usize {
		let most = match self.doc() {
			Some(doc) => doc
				.rows
				.iter()
				.rev()
				.find_map(|r| {
					let o = r.old.as_ref().map_or_default(|l| l.no);
					let n = r.new.as_ref().map_or_default(|l| l.no);
					(o > 0 || n > 0).then_some(o.max(n) as usize)
				})
				.unwrap_or(0)
				.max(
					self
						.sides
						.as_ref()
						.filter(|_| !self.regions.is_empty())
						.map_or_default(|[old, new]| old.len().max(new.len())),
				),
			None => self.stream.as_ref().map_or_default(Lines::len),
		};
		most.to_string().len().max(3)
	}

	/// The old and new text of revealed context row `v` (`None` for other
	/// rows).
	pub fn ctx_text(&self, v: Vis) -> Option<[&str; 2]> {
		let Vis::Ctx { old, new } = v else {
			return None;
		};
		let [o, n] = self.sides.as_ref()?;
		fn line(side: &Lines, no: u32) -> &str {
			side.get((no as usize).saturating_sub(1)).unwrap_or("")
		}
		Some([line(o, old), line(n, new)])
	}
}

/// Glyph advance of the mono font per px of font size.
pub const ADVANCE: f32 = 0.6;

/// A text run per rendered side. These are the selection and horizontal
/// pan targets of the mounted slot, not a second list of mounted rows.
#[derive(Clone, Copy, Default)]
pub struct Runs {
	/// The old side's run.
	pub old: Option<NodeId>,
	/// The new side's run.
	pub new: Option<NodeId>,
}

/// Mounted geometry/scroll snapshot held on the element that hears
/// the wheel, so synchronous wheel and pointer handlers know wrap/pick state
/// without `&mut Tern`.
#[derive(Clone, Copy, Default)]
pub struct ScrollData {
	/// Presses on the gutters pick lines.
	pub pick:    bool,
	/// Lines wrap: nothing scrolls sideways.
	pub wrapped: bool,
	/// [`Rows::wide`].
	pub wide:    usize,
	/// [`Rows::cw`].
	pub cw:      f32,
	/// [`Rows::pad`].
	pub pad:     f32,
	/// How far the code is scrolled sideways (px).
	pub kx:      f32,
}

/// What a highlight job was fed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlSource {
	/// Both whole sides of the diff streamed under this ticket and run
	/// (stream 0 old, 1 new, by line number).
	Sides((u64, u32)),
	/// A source revision's hunks, each side restarting at every hunk.
	Hunks(u64),
}

/// The background highlighting of what the body shows.
pub struct Hl {
	/// The job.
	pub job:    Job,
	/// What it was fed.
	pub source: HlSource,
	/// `Sides`: the lines fed so far, old and new.
	sides:      [Lines; 2],
	/// `Hunks`: each diff row's line index on the old and new stream
	/// (`u32::MAX` without a line).
	rows:       Vec<[u32; 2]>,
}

impl Hl {
	/// Starts a job for `path`, waking `wake` as spans land.
	pub fn start(path: &str, source: HlSource, wake: Wake) -> Self {
		Self {
			job: Job::start(Grammar::Path(path.to_owned()), wake),
			source,
			sides: [Lines::default(), Lines::default()],
			rows: Vec::new(),
		}
	}

	/// Feeds the chunks of `old` and `new` not fed yet (a `Sides` job).
	pub fn feed_sides(&mut self, old: &Lines, new: &Lines) {
		for (stream, (fed, now)) in self.sides.iter_mut().zip([old, new]).enumerate() {
			if fed.len() == now.len() {
				continue;
			}
			for chunk in &now.chunks()[fed.chunks().len()..] {
				self.job.push(stream, Arc::clone(chunk));
			}
			fed.clone_from(now);
		}
	}

	/// Feeds `doc`'s hunks (a `Hunks` job) and indexes its rows.
	pub fn feed_hunks(&mut self, doc: &DiffDoc) {
		let mut next = [0u32; 2];
		let mut lines: [Vec<String>; 2] = [Vec::new(), Vec::new()];
		self.rows = Vec::with_capacity(doc.rows.len());
		for row in &doc.rows {
			if row.kind == RowKind::Hunk {
				for (stream, lines) in lines.iter_mut().enumerate() {
					self.job.push(stream, Arc::from(std::mem::take(lines)));
					self.job.reset(stream);
				}
			}
			let mut index = [u32::MAX; 2];
			for (stream, line) in [&row.old, &row.new].into_iter().enumerate() {
				if let Some(line) = line {
					index[stream] = next[stream];
					next[stream] += 1;
					lines[stream].push(line.text.clone());
				}
			}
			self.rows.push(index);
		}
		for (stream, lines) in lines.into_iter().enumerate() {
			self.job.push(stream, Arc::from(lines));
		}
	}

	/// The spans of `line` at diff row `row` on the old (`new == false`)
	/// or new side, once highlighted.
	pub fn row_spans(&self, row: usize, line: &Line, new: bool) -> Option<&Spans> {
		let stream = usize::from(new);
		match self.source {
			HlSource::Sides(_) => {
				let at = (line.no as usize).checked_sub(1)?;
				// A side that differs from the diff's text (a clean filter,
				// an LFS pointer) is left plain.
				(self.sides[stream].get(at) == Some(line.text.as_str()))
					.then(|| self.job.spans(stream, at))
					.flatten()
			},
			HlSource::Hunks(_) => {
				let at = *self.rows.get(row)?.get(stream)?;
				self.job.spans(stream, at as usize)
			},
		}
	}

	/// Whether it highlights the whole sides (lines outside the hunks get
	/// spans too).
	pub const fn whole(&self) -> bool {
		matches!(self.source, HlSource::Sides(_))
	}

	/// The spans of line `line` (0-based) of the whole old (`new == false`)
	/// or new side, once highlighted.
	pub fn line_spans(&self, line: usize, new: bool) -> Option<&Spans> {
		match self.source {
			HlSource::Sides(_) => self.job.spans(usize::from(new), line),
			HlSource::Hunks(_) => None,
		}
	}
}

/// Apply folds and wrapping to the full layout, measuring the longest line
/// across both the diff and revealed context.
fn shape(b: &mut Rows, doc: &DiffDoc, wrap: Option<u32>) {
	let split = b.split;
	let base = if split {
		model::split(doc)
	} else {
		model::unified(doc)
	};
	let base = if b.regions.is_empty() {
		base
	} else {
		model::unfold(doc, &base, &b.regions, &b.reveal)
	};
	b.wide = doc
		.rows
		.iter()
		.flat_map(|r| [&r.old, &r.new])
		.flatten()
		.map(|l| l.text.len())
		.chain(
			base
				.vis
				.iter()
				.filter_map(|&v| b.ctx_text(v).map(|[o, n]| o.len().max(n.len()))),
		)
		.max()
		.unwrap_or_default();
	let Some(width) = wrap else {
		b.layout = base;
		return;
	};
	#[expect(clippy::cast_precision_loss, reason = "line-number digits and px widths are small")]
	let (gw, width) = ((b.digits() as f32).mul_add(b.cw, 14.0 * b.pad), width as f32);
	let blame_w = if b.blame {
		(if split { 108.0 } else { 184.0 }) * b.pad
	} else {
		0.0
	};
	let (text, gutters) = if split {
		(width / 2.0, 18.0f32.mul_add(b.pad, gw) + blame_w)
	} else {
		(width, gw.mul_add(2.0, 18.0 * b.pad) + blame_w)
	};
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to at least 8"
	)]
	let cols = (24.0f32.mul_add(-b.pad, text - gutters) / b.cw.max(1.0))
		.floor()
		.max(8.0) as usize;
	let (layout, seg) = layout::wrap(&base, |v| match b.ctx_text(v) {
		Some([old, new]) if split => model::wrap_rows(old, cols).max(model::wrap_rows(new, cols)),
		Some([_, new]) => model::wrap_rows(new, cols),
		None => model::vis_rows(doc, v, cols),
	});
	b.layout = layout;
	b.seg = seg;
	b.cols = cols;
}

/// Temporary projection of one demanded row; only its text runs need to
/// survive the call (selection and synchronous horizontal scrolling).
struct Row<'a> {
	idx:        usize,
	node:       NodeId,
	runs:       Runs,
	kx:         f32,
	comments:   bool,
	line_stage: bool,
	matcher:    Option<&'a FindMatcher>,
	blame:      Option<BlameLook<'a>>,
}

/// Static CSS classes for the 5 blame age heat buckets.
const HEAT_CLASSES: [&str; 5] = ["kd-bl h0", "kd-bl h1", "kd-bl h2", "kd-bl h3", "kd-bl h4"];

/// Prepared blame gutter cell for one visual row.
enum BlameCell {
	/// No blame entry (deleted-only line or blame not available for this line).
	Empty,
	/// Uncommitted working-tree / staged line.
	Local { cont: bool, title: Option<String> },
	/// Committed line with heat bucket class, short SHA, author, age and
	/// tooltip.
	Commit {
		sha:       String,
		short_sha: String,
		author:    String,
		age:       String,
		class:     &'static str,
		title:     Option<String>,
		cont:      bool,
	},
}

/// New-side 1-based line number of the visual row immediately above `idx`, if
/// it represents a file line.
fn prev_new_line(b: &Rows, idx: usize) -> Option<u32> {
	let prev = idx.checked_sub(1)?;
	match *b.layout.vis.get(prev)? {
		Vis::Line { row, side } if side != Side::Old => {
			b.doc()?.rows.get(row)?.new.as_ref().map(|l| l.no)
		},
		Vis::Pair { row } => b.doc()?.rows.get(row)?.new.as_ref().map(|l| l.no),
		Vis::Ctx { new, .. } => Some(new),
		_ => None,
	}
}

/// Builds the [`BlameCell`] for 1-based `line_no` on visual row `idx`.
fn blame_cell_data(b: &Rows, idx: usize, blame: BlameLook<'_>, line_no: Option<u32>) -> BlameCell {
	let Some(line_no) = line_no else {
		return BlameCell::Empty;
	};
	let Some((entry_line, entry)) = blame.file.line_commit_1based(line_no) else {
		return BlameCell::Empty;
	};
	let wrapped_cont = b.seg.get(idx).copied().unwrap_or(0) > 0;
	let prev = (!wrapped_cont)
		.then(|| {
			prev_new_line(b, idx)
				.filter(|&p| p + 1 == line_no)
				.and_then(|p| blame.file.line_1based(p))
		})
		.flatten();
	let cont = wrapped_cont || prev.is_some_and(|p| p.commit_idx == entry_line.commit_idx);
	if entry.uncommitted {
		return BlameCell::Local {
			cont,
			title: (!cont)
				.then(|| format!("{} · {}", tr!("git.diff.you"), tr!("git.diff.uncommitted"))),
		};
	}
	let heat = age_heat(entry.author_time, blame.min_time, blame.max_time);
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "heat in 0.0..=1.0")]
	let bucket = (heat * 4.0).round().clamp(0.0, 4.0) as usize;
	let class = HEAT_CLASSES[bucket];
	if cont {
		return BlameCell::Commit {
			sha: entry.sha.clone(),
			short_sha: String::new(),
			author: String::new(),
			age: String::new(),
			class,
			title: None,
			cont: true,
		};
	}
	let full = entry.author.as_str();
	let author = full.split_whitespace().next().unwrap_or(full).to_owned();
	let short_sha = entry.short_sha().to_owned();
	let ago = |format| stencil_time::ago(blame.now, entry.author_time, format);
	let age = ago(stencil_time::Format::COMPACT);
	let rel = ago(stencil_time::Format::PROSE);
	let summary = entry.summary.trim();
	let title = if summary.is_empty() {
		format!("{short_sha} · {full} · {rel}")
	} else {
		format!("{short_sha} · {full} · {rel}\n{summary}")
	};
	BlameCell::Commit {
		sha: entry.sha.clone(),
		short_sha,
		author,
		age,
		class,
		title: Some(title),
		cont: false,
	}
}

/// Renders a blame gutter cell into `parent`.
fn render_blame(ui: &mut Document, parent: NodeId, cell: BlameCell) -> NodeId {
	match cell {
		BlameCell::Empty => ui!(retain ui, parent => <span class="kd-bl empty"/>),
		BlameCell::Local { cont, title } => ui!(retain ui, parent =>
			<span class="kd-bl local" class:cont={cont} title={title}>
				if !cont {
					<span class="kd-bl-au">{tr!("git.diff.you")}</span>
					<span class="kd-bl-dt">{tr!("git.diff.uncommitted")}</span>
				}
			</span>
		),
		BlameCell::Commit { sha, short_sha, author, age, class, title, cont } => {
			ui!(retain ui, parent =>
				<button class={class} class:cont={cont} tabindex="-1" title={title}
					on:click={Action::OpenBlameCommit(sha)}>
					if !cont {
						<span class="kd-bl-sha">{short_sha}</span>
						<span class="kd-bl-au">{author}</span>
						<span class="kd-bl-dt">{age}</span>
					}
				</button>
			)
		},
	}
}

/// A line's comment button ([`Action::Comment`]).
fn comment_button(ui: &mut Document, parent: NodeId, b: &Rows, row: &Row<'_>, old: bool) -> NodeId {
	let title = tr!("git.diff_body.comment_on_this_line");
	ui!(retain ui, parent =>
		<button class="icon-btn kd-ca" tabindex="-1" aria-label={title.clone()} title={title}
			on:click={Action::Comment { shape: b.shape, idx: row.idx, old }}>
			<i:plus/>
		</button>
	)
}

/// A 1-click hover stage/unstage button on a patchable WIP diff line
/// ([`Action::ApplyLine`]).
fn line_stage_button(
	ui: &mut Document,
	parent: NodeId,
	revision: u64,
	row: usize,
	staged: bool,
) -> NodeId {
	let (title, action) = if staged {
		(tr!("git.diff_body.unstage_this_line"), RowAction::Unstage)
	} else {
		(tr!("git.diff_body.stage_this_line"), RowAction::Stage)
	};
	ui!(retain ui, parent =>
		<button class="icon-btn kd-la" class:un={staged} tabindex="-1"
			aria-label={title.clone()} title={title}
			on:click={Action::ApplyLine { revision, row, action }}>
			if staged {
				<i:minus/>
			} else {
				<i:plus/>
			}
		</button>
	)
}

/// A gap row ([`Vis::Gap`]): unchanged lines folded away, with
/// buttons that reveal [`STEP`] of them down from the lines above,
/// up from the lines below, or all (one button when that is few).
fn gap_row(ui: &mut Document, revision: u64, node: NodeId, gap: Vis) {
	let Vis::Gap { old, new, len, above, below } = gap else {
		return;
	};
	let lines = tr!("git.diff_body.count_plural_one_unchanged_line_other", count = len as usize);
	let last = len - 1;
	let span = if old == new {
		tr!("git.diff_body.lines_new_value", new = new, value = new + last)
	} else {
		tr!(
			"git.diff_body.old_lines_old_value_new_lines",
			old = old,
			value = old + last,
			new = new,
			value4 = new + last
		)
	};
	let (start, end) = (new, new + len);
	let mut buttons: Vec<(Expand, String)> = Vec::new();
	if len <= STEP {
		buttons.push((Expand::All, tr!("git.diff_body.expand_count", count = len as usize)));
	} else {
		if above {
			buttons.push((Expand::Down, tr!("git.diff_body.expand_down_step_lines", step = STEP)));
		}
		if below {
			buttons.push((Expand::Up, tr!("git.diff_body.expand_up_step_lines", step = STEP)));
		}
		buttons.push((Expand::All, tr!("git.diff_body.expand_all_len_lines", len = len)));
	}
	ui!(patch ui, node =>
		<div class="gp">
			<span class="kd-w">
				<span class="kd-gx">
					for (how, label) in buttons, key = how as u8 {
						<IconButton class="kd-xb" icon={match how {
							Expand::Up => Icon::ChevUp,
							Expand::Down => Icon::Chev,
							Expand::All => Icon::Unfold,
						}} label={label}
							on:click={Action::ExpandGap { revision, run: start..end, how }}/>
					}
				</span>
				<span class="kd-gl" title={span}>{lines}</span>
			</span>
		</div>
	);
}

/// A revealed unchanged line (old line `old`, new line `new`): unified,
/// one row with both numbers; split, both halves.
fn ctx_row(ui: &mut Document, b: &Rows, slot: &mut Row<'_>, old: u32, new: u32) {
	let Some([old_text, new_text]) = b.ctx_text(Vis::Ctx { old, new }) else {
		return;
	};
	let mut c_old = NodeId::default();
	let mut c_new = NodeId::default();
	let split = b.split;
	let blame = slot
		.blame
		.map(|bl| blame_cell_data(b, slot.idx, bl, Some(new)));
	ui!(patch ui, slot.node =>
		<div class="xc" class:sp={split} class:ctx={!split}>
			if split {
				<div class="kd-h o ctx">
					<span class="kd-w">
						<span class="kd-g">{old}</span>
						<span class="kd-pm"/>
						<span ref={&mut c_old} class="kd-c"/>
					</span>
					if slot.comments {
						{|ui, parent| comment_button(ui, parent, b, slot, true)}
					}
				</div>
				<div class="kd-h n ctx">
					<span class="kd-w">
						if let Some(cell) = blame {
							{|ui, parent| render_blame(ui, parent, cell)}
						}
						<span class="kd-g">{new}</span>
						<span class="kd-pm"/>
						<span ref={&mut c_new} class="kd-c"/>
					</span>
					if slot.comments {
						{|ui, parent| comment_button(ui, parent, b, slot, false)}
					}
				</div>
			} else {
				<span class="kd-w">
					if let Some(cell) = blame {
						{|ui, parent| render_blame(ui, parent, cell)}
					}
					<span class="kd-g o">{old}</span>
					<span class="kd-g n">{new}</span>
					<span class="kd-pm"/>
					<span ref={&mut c_new} class="kd-c"/>
				</span>
				if slot.comments {
					{|ui, parent| comment_button(ui, parent, b, slot, false)}
				}
			}
		</div>
	);
	if split {
		ctx_code(ui, b, slot, c_old, old, old_text, false);
	}
	ctx_code(ui, b, slot, c_new, new, new_text, true);
}

/// Fills `cell` of a revealed context row with line `no` of the old
/// (`new == false`) or new side, reading `text`.
fn ctx_code(
	ui: &mut Document,
	b: &Rows,
	slot: &mut Row<'_>,
	cell: NodeId,
	no: u32,
	text: &str,
	new: bool,
) {
	let tokens = b
		.hl
		.as_ref()
		.and_then(|h| h.line_spans(no as usize - 1, new));
	let span = b.span(ui, cell, text, slot.idx);
	let run = code(ui, cell, text, span, tokens, &[], None, slot.kx);
	if new {
		slot.runs.new = Some(run);
	} else {
		slot.runs.old = Some(run);
	}
}

/// A `@@` hunk header, whose action names the actual source row. It recedes
/// (`.joined`) once no line next to its hunk is folded away.
fn hunk_row(ui: &mut Document, b: &Rows, node: NodeId, row: usize, hunk: usize, pick: bool) {
	let Some(doc) = b.doc() else {
		return;
	};
	let Some(h) = doc.hunks.get(hunk) else {
		return;
	};
	let (range, context) = patch_view::hunk_header(&h.header);
	let revision = b.revision;
	let stage = pick && matches!(doc.request.scope, Scope::Staged | Scope::Unstaged);
	let staged = doc.request.scope == Scope::Staged;
	let (label, action) = if staged {
		(tr!("git.diff_body.unstage_hunk"), RowAction::Unstage)
	} else {
		(tr!("git.diff_body.stage_hunk"), RowAction::Stage)
	};
	let action_title = tr!(
		"git.diff_body.label_lines_value_value3",
		label = &label,
		value = h.new_start,
		value3 = h.new_start + h.new_lines.saturating_sub(1)
	);
	let joined = b.reveal.joins(&b.regions, hunk);
	ui!(patch ui, node =>
		<div class="hk" class:joined={joined}>
		<span class="kd-w">
			<span class="kd-hh">{range}</span>
			<span class="kd-hx">{context}</span>
			<span class="spacer"/>
			<span class="kd-hacts">
				if stage {
					if !staged {
						<button class="kd-hb bad" title={tr!("git.diff_body.discard_this_hunk_from_the_working")}
							on:click={Action::ApplyHunk { revision, header: row, action: RowAction::Discard }}>
							{tr!("git.diff_body.discard")}
						</button>
					}
					<button class="kd-hb" class:un={staged} title={action_title}
						on:click={Action::ApplyHunk { revision, header: row, action }}>
						{label}
					</button>
				}
			</span>
		</span>
		</div>
	);
}

/// A unified row: two gutters, the marker, the line.
fn unified_row(ui: &mut Document, b: &Rows, slot: &mut Row<'_>, row: usize, side: Side) {
	let Some(doc) = b.doc() else {
		return;
	};
	let r = &doc.rows[row];
	let (line, class, pm) = match side {
		Side::Old => (r.old.as_ref(), "del", "−"),
		Side::New => (r.new.as_ref(), "add", "+"),
		Side::Both => (r.new.as_ref(), "ctx", ""),
	};
	let Some(line) = line else {
		return;
	};
	let old_no = r.old.as_ref().filter(|_| side != Side::New).map(|l| l.no);
	let new_no = r.new.as_ref().filter(|_| side != Side::Old).map(|l| l.no);
	let blame = slot
		.blame
		.map(|bl| blame_cell_data(b, slot.idx, bl, new_no));
	let can_stage = slot.line_stage
		&& !slot.comments
		&& doc.patchable
		&& matches!(doc.request.scope, Scope::Staged | Scope::Unstaged)
		&& side != Side::Both;
	let staged = doc.request.scope == Scope::Staged;
	let revision = b.revision;
	let mut c = NodeId::default();
	ui!(patch ui, slot.node =>
		<div class={class}>
			<span class="kd-w">
				if let Some(cell) = blame {
					{|ui, parent| render_blame(ui, parent, cell)}
				}
				<span class="kd-g o">{old_no}</span>
				<span class="kd-g n">{new_no}</span>
				<span class="kd-pm">{pm}</span>
				<span ref={&mut c} class="kd-c"/>
			</span>
			if slot.comments {
				{|ui, parent| comment_button(ui, parent, b, slot, side == Side::Old)}
			}
			if can_stage {
				{|ui, parent| line_stage_button(ui, parent, revision, row, staged)}
			}
		</div>
	);
	let tokens = b
		.hl
		.as_ref()
		.and_then(|h| h.row_spans(row, line, side != Side::Old));
	let marks = if r.kind == RowKind::Changed {
		line.effective_marks()
	} else {
		&[]
	};
	let span = b.span(ui, c, &line.text, slot.idx);
	let t = code(ui, c, &line.text, span, tokens, marks, slot.matcher, slot.kx);
	if side == Side::Old {
		slot.runs.old = Some(t);
	} else {
		slot.runs.new = Some(t);
	}
}

/// A split row: old half and new half, the missing side hatched.
fn split_row(ui: &mut Document, b: &Rows, slot: &mut Row<'_>, row: usize) {
	let Some(doc) = b.doc() else {
		return;
	};
	let r = &doc.rows[row];
	let mut old_cell = None;
	let mut new_cell = None;
	let context = r.kind == RowKind::Context;
	let blame = slot
		.blame
		.map(|bl| blame_cell_data(b, slot.idx, bl, r.new.as_ref().map(|l| l.no)));
	let can_stage = slot.line_stage
		&& !slot.comments
		&& !context
		&& doc.patchable
		&& matches!(doc.request.scope, Scope::Staged | Scope::Unstaged);
	let staged = doc.request.scope == Scope::Staged;
	let revision = b.revision;
	ui!(patch ui, slot.node =>
		<div class="sp">
			<div class="kd-h o" class:ctx={context && r.old.is_some()}
				class:del={!context && r.old.is_some()} class:none={r.old.is_none()}>
				if let Some(line) = &r.old {
					<span class="kd-w">
						<span class="kd-g">{line.no}</span>
						<span class="kd-pm">{if context { "" } else { "−" }}</span>
						<span ref={&mut old_cell} class="kd-c"/>
					</span>
					if slot.comments {
						{|ui, parent| comment_button(ui, parent, b, slot, true)}
					}
					if can_stage && r.new.is_none() {
						{|ui, parent| line_stage_button(ui, parent, revision, row, staged)}
					}
				}
			</div>
			<div class="kd-h n" class:ctx={context && r.new.is_some()}
				class:add={!context && r.new.is_some()} class:none={r.new.is_none()}>
				if let Some(line) = &r.new {
					<span class="kd-w">
						if let Some(cell) = blame {
							{|ui, parent| render_blame(ui, parent, cell)}
						}
						<span class="kd-g">{line.no}</span>
						<span class="kd-pm">{if context { "" } else { "+" }}</span>
						<span ref={&mut new_cell} class="kd-c"/>
					</span>
					if slot.comments {
						{|ui, parent| comment_button(ui, parent, b, slot, false)}
					}
					if can_stage {
						{|ui, parent| line_stage_button(ui, parent, revision, row, staged)}
					}
				}
			</div>
		</div>
	);
	for (new, line, cell) in [(false, &r.old, old_cell), (true, &r.new, new_cell)] {
		if let (Some(line), Some(c)) = (line, cell) {
			let tokens = b.hl.as_ref().and_then(|h| h.row_spans(row, line, new));
			let marks = if r.kind == RowKind::Changed {
				line.effective_marks()
			} else {
				&[]
			};
			let span = b.span(ui, c, &line.text, slot.idx);
			let t = code(ui, c, &line.text, span, tokens, marks, slot.matcher, slot.kx);
			if new {
				slot.runs.new = Some(t);
			} else {
				slot.runs.old = Some(t);
			}
		}
	}
}

/// A streaming diff's new-side line (the provisional file view).
fn file_row(ui: &mut Document, b: &Rows, slot: &mut Row<'_>, line: usize) {
	let Some(text) = b.stream.as_ref().and_then(|lines| lines.get(line)) else {
		return;
	};
	let mut c = NodeId::default();
	ui!(patch ui, slot.node =>
		<div class="fl">
			<span class="kd-w">
				<span class="kd-g">{line + 1}</span>
				<span class="kd-fm"/>
				<span ref={&mut c} class="kd-c"/>
			</span>
		</div>
	);
	let tokens = b.hl.as_ref().and_then(|h| h.line_spans(line, true));
	slot.runs.new = Some(code(ui, c, text, 0..text.len(), tokens, &[], None, slot.kx));
}

/// Patch the run in its cell, retaining spans by their byte offset. Plain
/// lines need neither a cut list nor an extra span.
#[expect(clippy::too_many_arguments, reason = "one row's rendering inputs")]
fn code(
	ui: &mut Document,
	cell: NodeId,
	text: &str,
	span: std::ops::Range<usize>,
	tokens: Option<&Spans>,
	marks: &[(usize, usize)],
	matcher: Option<&FindMatcher>,
	kx: f32,
) -> NodeId {
	let tokens = tokens.map_or(&[][..], Vec::as_slice);
	let hits = matcher.map_or_else(Vec::new, |m| m.find_ranges(text));
	let plain = span.is_empty() || (tokens.is_empty() && hits.is_empty() && marks.is_empty());
	let mut cuts = Vec::new();
	if !plain {
		cuts.extend([span.start, span.end]);
		cuts.extend(tokens.iter().flat_map(|(_, r)| [r.start, r.end]));
		cuts.extend(marks.iter().flat_map(|&(a, z)| [a, z]));
		cuts.extend(hits.iter().flat_map(|&(a, z)| [a, z]));
		cuts.retain(|&c| (span.start..=span.end).contains(&c) && text.is_char_boundary(c));
		cuts.sort_unstable();
		cuts.dedup();
	}
	let mut tok = 0;
	let pieces = cuts.array_windows().map(|&[a, z]| {
		while tok < tokens.len() && tokens[tok].1.end <= a {
			tok += 1;
		}
		let class = tokens
			.get(tok)
			.filter(|(_, r)| r.start <= a)
			.map_or("", |(t, _)| t.class());
		let mark = marks
			.iter()
			.find(|&&(ma, mz)| a >= ma && z <= mz && ma < mz);
		let marked = mark.is_some();
		// The mark's tokens share one box: its ends alone are round.
		let first = mark.is_some_and(|&(ma, _)| a == ma);
		let last = mark.is_some_and(|&(_, mz)| z == mz);
		let hit = hits.iter().any(|&(ha, hz)| a >= ha && z <= hz);
		(a, &text[a..z], class, marked, first, last, hit)
	});
	let mut run = NodeId::default();
	ui!(patch ui, cell =>
		<span>
			<span ref={&mut run} class="kd-t">
				if plain {
					{&text[span]}
				} else {
					for (a, piece, class, marked, first, last, hit) in pieces, key = a {
						<span class={class} class:mk={marked} class:mk-first={first} class:mk-last={last} class:fh={hit}>{piece}</span>
					}
				}
			</span>
		</span>
	);
	if kx > 0.0 {
		ui.style(run).set(P::Transform, Transform::translate_x(-kx));
	} else {
		ui.style(run).clear(P::Transform);
	}
	run
}

/// Sideways wheel (or Shift+wheel) scrolls the long lines of `space`'s rows
/// (not while they wrap); its scroller, which hears it, holds the
/// [`ScrollData`]. A sideways scroll the lines cannot take (at either
/// end) is left alone, so it can become a back / forward swipe.
pub fn wheel(doc: &mut Document, space: NodeId, ev: &mut Event) {
	let scroll = ev.current;
	let Some(state) = doc.state::<ScrollData>(scroll).copied() else {
		return;
	};
	if state.wrapped {
		return;
	}
	let Vec2 { x: dx, y: dy } = ev.delta;
	let sideways = dx != 0.0;
	let dx = if ev.mods.shift && dx == 0.0 { dy } else { dx };
	if dx == 0.0 || (dx.abs() < dy.abs() && !ev.mods.shift) {
		return;
	}
	let Some(cell) = doc
		.children(space)
		.iter()
		.find_map(|&s| doc.state::<Runs>(s).and_then(|n| n.old.or(n.new)))
		.and_then(|t| doc.parent(t))
	else {
		return;
	};
	let zoom = doc.zoom_of(cell);
	let (width, dx) = (zoom.local(doc.rect_now(cell).raw().w), zoom.local(dx));
	let max = ((state.wide as f32).mul_add(state.cw, 24.0 * state.pad) - width).max(0.0);
	let kx = (state.kx + dx).clamp(0.0, max);
	if (kx - state.kx).abs() < 0.5 {
		if !sideways {
			ev.prevent();
		}
		return;
	}
	ev.prevent();
	if let Some(state_mut) = doc.state_mut::<ScrollData>(scroll) {
		state_mut.kx = kx;
	}
	for i in 0..doc.children(space).len() {
		let slot = doc.children(space)[i];
		let Some(runs) = doc.state::<Runs>(slot).copied() else {
			continue;
		};
		for t in runs.old.into_iter().chain(runs.new) {
			doc.style(t).set(P::Transform, Transform::translate_x(-kx));
		}
	}
}

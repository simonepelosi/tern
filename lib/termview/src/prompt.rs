//! Prompt bars ([`stencil_term::PromptBar`]): the information line of a
//! shell prompt, which the grid draws itself in a gap of one row's height
//! above the prompt's input line.
//!
//! The styled look (a prompt theme's own rendition) is laid out in cells
//! ([`styled_runs`]) and painted into the gap with the rows, so its colors,
//! bold text and powerline glyphs come out exactly as the same line printed
//! by the shell would; the prompt itself (the bar's prefix) and the frame's
//! end on the prompt's row below are overlaid on that row's cells
//! ([`with_prompt`]). The shaped look (colored blocks) is laid out the same
//! way ([`shaped_runs`]) but its blocks' backgrounds, caps and dividers are
//! vector shapes in the bar's [`Form`] ([`crate::shape`]), drawn
//! under the blocks' text in place of cell backgrounds. The native look is a
//! row of chips in the gap ([`Bars`]): one element per visible bar, kept while
//! its bar stays the same, which fits the row by shortening the directory and
//! dropping right-hand segments ([`plan`]); a past bar is drawn compact.
//!
//! A [`PromptSample`] draws a prompt the same way outside a terminal (a
//! prompt style picker's preview).

use std::{
	cell::RefCell,
	hash::{Hash, Hasher},
	rc::Rc,
	sync::Arc,
};

use stencil_icons::{AnyIcon, Icon, IconHandle};
use stencil_kit::Chip;
use stencil_term::{
	Attrs, Color, Pen, PromptBar, Run, Screen, Underline,
	prompt_bar::{
		BarLook, BarState, Block, Form, RowBar, Segment, ShapedBar, Span, StyledBar, StyledRun,
		StyledText, Tone,
	},
};
use stencil_ui::{
	Document, EventKind, InlineStyle, NodeId, PointerButton, Tag,
	css::{Length, Property as P},
	style::text_style,
	text::{self, InlineItem, ParagraphStyle, WhiteSpace},
};

use crate::{
	Metrics, TermAction, TermPolicy,
	paint::{Face, Frame, Row},
	shape::{self, Plates, Slab, Strip},
};

/// Cells kept between a native bar's left and right sides (its CSS rule
/// takes no more).
const SPACE_CELLS: f32 = 3.0;
/// The [`rank`] of right-hand segments a narrow row keeps, clipping its left
/// side instead: a failed status.
const KEEP: u8 = 3;

/// Columns `text` covers, cluster by cluster as the grid lays it out.
fn text_cols(text: &StyledText) -> usize {
	text.0.iter().map(|run| xutf::width_str(&run.text)).sum()
}

/// The cells of styled bar `bar` on a `cols` wide row, as runs: prefix and
/// left segments from the left edge, right segments and suffix against the
/// right edge less the bar's indent (where the shell ends its right prompt),
/// the gap repeated between them. Right segments that don't fit go whole,
/// from the first one; a left side still too wide ends in `…` where the
/// suffix starts, so a frame's corner stays (at the row's end when nothing
/// is on the right).
pub fn styled_runs(bar: &StyledBar, cols: u16) -> Vec<Run> {
	let end = usize::from(cols.saturating_sub(bar.indent));
	let left = text_cols(&bar.prefix) + bar.left.iter().map(text_cols).sum::<usize>();
	let suffix = text_cols(&bar.suffix);
	let width = |texts: &[StyledText]| texts.iter().map(text_cols).sum::<usize>() + suffix;
	let mut first = 0;
	let mut right = right_side(&bar.right, first);
	while first < bar.right.len() && left + width(&right) > end {
		first += 1;
		right = right_side(&bar.right, first);
	}
	let start = end.saturating_sub(width(&right));
	let stop = if width(&right) == 0 {
		usize::from(cols)
	} else {
		start
	};
	let mut row = Cells::new(stop, 0);
	row.put(&bar.prefix);
	for text in &bar.left {
		row.put(text);
	}
	if left > stop {
		row.ellipsis();
	}
	if let Some(gap) = &bar.gap {
		row.fill(gap, start);
	}
	row.limit = usize::from(cols);
	row.col = start;
	for text in &right {
		row.put(text);
	}
	row.put(&bar.suffix);
	row.runs
}

/// Columns a side of `blocks` takes in `form`: its caps ([`shape::caps`]),
/// the blocks' text and a divider before each block not joined to the one
/// before it; none without blocks.
fn side_cols(blocks: &[Block], form: Form) -> usize {
	let mut shown = blocks.iter().filter(|b| text_cols(&b.text) > 0);
	let Some(first) = shown.next() else {
		return 0;
	};
	let (start, end) = shape::caps(form);
	usize::from(start + end)
		+ text_cols(&first.text)
		+ shown
			.map(|b| text_cols(&b.text) + usize::from(!b.joined))
			.sum::<usize>()
}

/// Columns shaped bar `bar` needs to show whole in its form
/// ([`ShapedBar::form`]): its prefix, both sides and suffix, a column
/// between the sides and its indent.
pub fn shaped_cols(bar: &ShapedBar) -> usize {
	text_cols(&bar.prefix)
		+ side_cols(&bar.left, bar.form)
		+ 1
		+ side_cols(&bar.right, bar.form)
		+ text_cols(&bar.suffix)
		+ usize::from(bar.indent)
}

/// The cells of shaped bar `bar` on a `cols` wide row in its form
/// ([`ShapedBar::form`]), as runs, and its blocks' backgrounds: laid out as
/// [`styled_runs`] lays out a styled bar, each side a [`Strip`] (its caps
/// and a divider column between two blocks, which the shape draws), the
/// blocks' text in pens with their backgrounds. A side too wide ends in `…`
/// before its end cap. A `past` bar's text is dim and its plates fade
/// toward the grid's background.
pub fn shaped_runs(bar: &ShapedBar, cols: u16, past: bool) -> (Vec<Run>, Plates) {
	let form = bar.form;
	let caps = shape::caps(form);
	let end = usize::from(cols.saturating_sub(bar.indent));
	let left = text_cols(&bar.prefix) + side_cols(&bar.left, form);
	let suffix = text_cols(&bar.suffix);
	let width = |blocks: &[Block]| side_cols(blocks, form) + suffix;
	let mut first = 0;
	while first < bar.right.len() && left + width(&bar.right[first..]) > end {
		first += 1;
	}
	let right = &bar.right[first..];
	let start = end.saturating_sub(width(right));
	let stop = if width(right) == 0 {
		usize::from(cols)
	} else {
		start
	};
	let mut row = Cells::new(stop, 0);
	if past {
		row.attrs = Attrs::DIM;
	}
	let mut strips = Vec::new();
	row.put(&bar.prefix);
	strips.extend(row.side(&bar.left, false, caps));
	if let Some(gap) = &bar.gap {
		row.fill(gap, start);
	}
	row.limit = usize::from(cols);
	row.col = row.col.max(start);
	strips.extend(row.side(right, true, caps));
	// A frame's closing corner with nothing on the right and no rule to
	// reach it would float alone at the edge: it goes with the right side.
	if !right.is_empty() || bar.gap.is_some() {
		row.put(&bar.suffix);
	}
	(row.runs, Plates { strips, form, past })
}

/// A prompt's first row `runs` (of a `cols` wide row) with its bar's prompt
/// drawn on it: the prefix ([`PromptBar::prefix`]: a frame's corner, the
/// prompt character; a collapsed bar's [`PromptBar::transient`] instead,
/// when it has one) from the left edge, over the columns the shell left
/// blank for it, and, for a styled bar that isn't collapsed, its frame's end
/// ([`StyledBar::end`]) against the right edge less the bar's indent, where
/// zsh would draw it as the line's right prompt. Each is drawn only over
/// blank cells; the end, like zsh's right prompt, gives way to the line's
/// text: it needs the cells it covers, the two before (zsh keeps a column
/// between the cursor after the text and its right prompt) and those up to
/// the edge blank.
pub fn with_prompt(bar: &RowBar, mut runs: Vec<Run>, cols: u16) -> Vec<Run> {
	let prefix = &bar.bar.prefix;
	let width = text_cols(prefix);
	// A collapsed bar's row shows its transient prompt over the same
	// columns, left-aligned and clipped to them.
	let shown = match (&bar.bar.transient, bar.state) {
		(Some(transient), BarState::Collapsed) => transient,
		_ => prefix,
	};
	if width > 0 && width <= usize::from(cols) && blank(&runs, 0..width) {
		overlay(&mut runs, shown, 0, width);
	}
	let (end, indent) = match &bar.bar.look {
		BarLook::Styled(look) => (&look.end, look.indent),
		BarLook::Shaped(look) => (&look.end, look.indent),
		BarLook::Native { .. } => return runs,
	};
	if bar.state == BarState::Collapsed {
		return runs;
	}
	let width = text_cols(end);
	let stop = usize::from(cols.saturating_sub(indent));
	if let Some(start) = stop.checked_sub(width).filter(|&s| width > 0 && s >= 2)
		&& blank(&runs, start - 2..usize::from(cols))
	{
		overlay(&mut runs, end, start, stop);
	}
	runs
}

/// Whether `runs` show nothing in columns `range`: only spaces, one per
/// column, on no background.
fn blank(runs: &[Run], range: std::ops::Range<usize>) -> bool {
	runs.iter().all(|run| {
		let col = usize::from(run.col);
		if col + usize::from(run.cols) <= range.start || col >= range.end {
			return true;
		}
		run.multicell.is_none()
			&& run.clusters.is_empty()
			&& run.text.chars().count() == usize::from(run.cols)
			&& run.pen.bg == Color::Default
			&& !run.pen.attrs.contains(Attrs::INVERSE)
			&& run
				.text
				.chars()
				.enumerate()
				.all(|(i, c)| c == ' ' || !range.contains(&(col + i)))
	})
}

/// Draws `text` into columns `start..stop` of `runs`, which are [`blank`]
/// there, keeping the runs in column order.
fn overlay(runs: &mut Vec<Run>, text: &StyledText, start: usize, stop: usize) {
	let mut kept = Vec::with_capacity(runs.len() + 2);
	for run in runs.drain(..) {
		let col = usize::from(run.col);
		let end = col + usize::from(run.cols);
		if end <= start || col >= stop {
			kept.push(run);
			continue;
		}
		// A blank run across the range: keep its parts outside it.
		if col < start {
			let n = start - col;
			let text = run.text.chars().take(n).collect();
			kept.push(Run {
				text,
				clusters: Vec::new(),
				cols: u16::try_from(n).unwrap_or(u16::MAX),
				..run
			});
		}
		if end > stop {
			let n = end - stop;
			let text = run.text.chars().skip(stop - col).collect();
			let col = u16::try_from(stop).unwrap_or(u16::MAX);
			kept.push(Run {
				text,
				clusters: Vec::new(),
				col,
				cols: u16::try_from(n).unwrap_or(u16::MAX),
				..run
			});
		}
	}
	let mut row = Cells::new(stop, start);
	row.put(text);
	kept.extend(row.runs);
	kept.sort_by_key(|run| run.col);
	*runs = kept;
}

/// The right-hand entries from `first` on. The first entry's separator opens
/// the right side (a solid powerline arrow against the gap), so the entry
/// that takes its place trades its own separator (a thin arrow between
/// segments) for it, when both are powerline glyphs.
fn right_side(right: &[StyledText], first: usize) -> Vec<StyledText> {
	let mut shown = right.get(first..).unwrap_or_default().to_vec();
	if first > 0
		&& let Some(opening) = right.first().and_then(|t| lead(t).map(|at| split(t, at).0))
		&& let Some(entry) = shown.first_mut()
		&& let Some(at) = lead(entry)
	{
		let mut joined = opening;
		joined.0.extend(split(entry, at).1.0);
		*entry = joined;
	}
	shown
}

/// Where the separator leading `text` ends, as (run, byte): after its first
/// powerline glyph (U+E0A0–U+E0D7) when only blanks come before it.
fn lead(text: &StyledText) -> Option<(usize, usize)> {
	for (r, run) in text.0.iter().enumerate() {
		for (i, c) in run.text.char_indices() {
			if ('\u{e0a0}'..='\u{e0d7}').contains(&c) {
				return Some((r, i + c.len_utf8()));
			}
			if !c.is_whitespace() {
				return None;
			}
		}
	}
	None
}

/// `text` split at (run, byte) `at`.
fn split(text: &StyledText, (r, i): (usize, usize)) -> (StyledText, StyledText) {
	let mut head = text.0[..=r].to_vec();
	let mut tail = text.0[r..].to_vec();
	head[r].text.truncate(i);
	tail[0].text.drain(..i);
	tail.retain(|run| !run.text.is_empty());
	(StyledText(head), StyledText(tail))
}

/// A row of cells being filled from the left.
struct Cells {
	/// Columns in the row.
	limit: usize,
	/// The next column.
	col:   usize,
	/// The runs so far.
	runs:  Vec<Run>,
	/// The background text goes on, over its own (a shaped bar's block).
	bg:    Option<Color>,
	/// Attributes added to all text (a past bar's dim).
	attrs: Attrs,
}

impl Cells {
	/// An empty row of `limit` columns, filled from column `col`.
	const fn new(limit: usize, col: usize) -> Self {
		Self { limit, col, runs: Vec::new(), bg: None, attrs: Attrs::EMPTY }
	}

	/// Appends `text` up to the row's end; false when it didn't all fit.
	fn put(&mut self, text: &StyledText) -> bool {
		for run in &text.0 {
			for cluster in xutf::graphemes_str(&run.text) {
				if !self.push(cluster, run) {
					return false;
				}
			}
		}
		true
	}

	/// Appends a side of shaped `blocks` (the right side when `mirrored`)
	/// up to the row's end: its start cap's columns, each block's text on
	/// its background after a divider column unless joined, its end cap's
	/// (`caps`, [`shape::caps`]); the right side's start is at its right. A
	/// block that doesn't fit is cut with `…` and ends the side. `None`
	/// (nothing placed) without blocks or room for a column of text.
	fn side(&mut self, blocks: &[Block], mirrored: bool, caps: (u16, u16)) -> Option<Strip> {
		let blocks: Vec<&Block> = blocks.iter().filter(|b| text_cols(&b.text) > 0).collect();
		let (start, end) = (usize::from(caps.0), usize::from(caps.1));
		let (before, after) = if mirrored { (end, start) } else { (start, end) };
		if blocks.is_empty() || self.col + before + 1 + after > self.limit {
			return None;
		}
		let begin = self.col;
		let limit = self.limit;
		// The cap after the blocks stays free.
		self.limit -= after;
		self.col += before;
		// Each block's (column, columns, background).
		let mut slabs: Vec<(usize, usize, Color)> = Vec::with_capacity(blocks.len());
		for (i, block) in blocks.iter().enumerate() {
			let divider = usize::from(i > 0 && !block.joined);
			self.col += divider;
			let at = self.col;
			self.bg = Some(block.bg);
			let whole = self.put(&block.text);
			if self.col == at {
				// None of it fits: the block before, if any, ends in `…`.
				self.col -= divider;
				if let Some(last) = slabs.last_mut() {
					self.ellipsis();
					last.1 = self.col - last.0;
				}
				break;
			}
			if !whole {
				self.ellipsis();
			}
			slabs.push((at, self.col - at, block.bg));
			if !whole {
				break;
			}
		}
		self.bg = None;
		self.limit = limit;
		if slabs.is_empty() {
			self.col = begin;
			return None;
		}
		self.col += after;
		let col = u16::try_from(begin).unwrap_or(u16::MAX);
		let cols = u16::try_from(self.col - begin).unwrap_or(u16::MAX);
		let slab = |&(at, n, bg): &(usize, usize, Color)| {
			let n = u16::try_from(n).unwrap_or(u16::MAX);
			let at = u16::try_from(at).unwrap_or(u16::MAX) - col;
			// Counted from the start: the right edge on the right side.
			let at = if mirrored { cols - at - n } else { at };
			Slab { at, cols: n, bg }
		};
		let blocks = if mirrored {
			slabs.iter().rev().map(slab).collect()
		} else {
			slabs.iter().map(slab).collect()
		};
		Some(Strip { col, cols, mirrored, blocks })
	}

	/// Marks a cut with `…` in the last character's colors: in the column
	/// a wide character left free, else in place of the last character (a
	/// wide one becomes `… `).
	fn ellipsis(&mut self) {
		let Some(last) = self.runs.last_mut() else {
			return;
		};
		if self.col < self.limit {
			let col = u16::try_from(self.col).unwrap_or(u16::MAX);
			let run =
				Run { text: "…".to_owned(), clusters: Vec::new(), col, cols: 1, ..last.clone() };
			self.runs.push(run);
			self.col += 1;
			return;
		}
		let mut w = 0;
		while w == 0 {
			let Some(cluster) = xutf::graphemes_str(&last.text).next_back() else {
				break;
			};
			w = xutf::width_str(cluster);
			last.text.truncate(last.text.len() - cluster.len());
		}
		let len = last.text.len();
		last.clusters.retain(|&start| (start as usize) < len);
		let w = u16::try_from(w).unwrap_or(0);
		match w {
			0 => {},
			1 => {
				if !last.clusters.is_empty() {
					last.clusters.push(len as u32);
				}
				last.text.push('…');
			},
			_ => {
				last.cols -= w;
				let run = Run {
					text: "… ".to_owned(),
					clusters: Vec::new(),
					col: last.col + last.cols,
					cols: 2,
					..last.clone()
				};
				if last.text.is_empty() {
					*last = run;
				} else {
					self.runs.push(run);
				}
			},
		}
	}

	/// Repeats `text` from the next column up to column `until`.
	fn fill(&mut self, text: &StyledText, until: usize) {
		let clusters: Vec<(&str, usize, &StyledRun)> = text
			.0
			.iter()
			.flat_map(|run| xutf::graphemes_str(&run.text).map(move |g| (g, xutf::width_str(g), run)))
			.filter(|&(_, w, _)| w > 0)
			.collect();
		for &(cluster, w, run) in clusters.iter().cycle() {
			if self.col + w > until || !self.push(cluster, run) {
				return;
			}
		}
	}

	/// Places grapheme cluster `cluster` in `style`; false when it doesn't
	/// fit. Each run holds cells of one width, which the painter pins to
	/// their columns; a cluster of several characters starts a run of its own.
	fn push(&mut self, cluster: &str, style: &StyledRun) -> bool {
		let w = xutf::width_str(cluster);
		if self.col + w > self.limit {
			return false;
		}
		let mut pen = pen(style);
		if let Some(bg) = self.bg {
			pen.bg = bg;
		}
		pen.attrs.insert(self.attrs);
		let col = u16::try_from(self.col).unwrap_or(u16::MAX);
		let single = cluster.chars().nth(1).is_none();
		match self.runs.last_mut() {
			// A lone combining mark joins the cell before it.
			Some(last) if w == 0 => {
				if last.clusters.is_empty() {
					last.clusters = last.text.char_indices().map(|(i, _)| i as u32).collect();
				}
				last.text.push_str(cluster);
			},
			Some(last)
				if single
					&& last.pen == pen
					&& last.col + last.cols == col
					&& last.clusters.is_empty()
					&& usize::from(last.cols) == last.text.chars().count() * w =>
			{
				last.text.push_str(cluster);
				last.cols += u16::try_from(w).unwrap_or(0);
			},
			_ if w == 0 => {},
			_ => self.runs.push(Run {
				text: cluster.to_owned(),
				clusters: if single { Vec::new() } else { vec![0] },
				pen,
				link: 0,
				mark: 0,
				selected: false,
				col,
				cols: u16::try_from(w).unwrap_or(1),
				multicell: None,
			}),
		}
		self.col += w;
		true
	}
}

/// The pen `style` draws with.
const fn pen(style: &StyledRun) -> Pen {
	let mut attrs = Attrs::EMPTY;
	if style.bold {
		attrs.insert(Attrs::BOLD);
	}
	if style.italic {
		attrs.insert(Attrs::ITALIC);
	}
	Pen {
		fg: style.fg,
		bg: style.bg,
		underline_color: Color::Default,
		attrs,
		underline: if style.underline {
			Underline::Straight
		} else {
			Underline::None
		},
	}
}

// ---------------------------------------------------------------- native

/// The glyphs of prompt segments stencil-icons has no mark for, the language
/// runtimes' logos.
///
/// An app supplies its own ([`TermPolicy::prompt_glyphs`]); by default each is
/// the code glyph other `*_version` and `*env` segments show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptGlyphs {
	/// Python environments (`virtualenv`, `anaconda`, `pyenv`).
	pub python: AnyIcon,
	/// Node.js versions (`node_version`, `nvm`, `nodenv`, `nodeenv`).
	pub node:   AnyIcon,
	/// Go versions (`go_version`, `goenv`).
	pub go:     AnyIcon,
}

impl Default for PromptGlyphs {
	fn default() -> Self {
		let code = Icon::Code.any();
		Self { python: code, node: code, go: code }
	}
}

/// The icon of a segment of kind `kind` (powerlevel10k's element name), the
/// language runtimes' from `glyphs`; `None` for kinds without one.
fn icon(segment: &Segment, glyphs: PromptGlyphs) -> Option<AnyIcon> {
	let icon = match segment.kind.as_str() {
		"dir" => Icon::Folder,
		"vcs" => Icon::Branch,
		"status" if failed(segment) => Icon::XCircle,
		"status" => Icon::Check,
		"command_execution_time" => Icon::Timer,
		"background_jobs" => Icon::Layers,
		"context" => Icon::User,
		"time" | "timewarrior" => Icon::Clock,
		"virtualenv" | "anaconda" | "pyenv" => return Some(glyphs.python),
		"node_version" | "nvm" | "nodenv" | "nodeenv" => return Some(glyphs.node),
		"go_version" | "goenv" => return Some(glyphs.go),
		"direnv" => Icon::Sliders,
		"load" => Icon::Gauge,
		"ram" | "swap" => Icon::Cpu,
		"disk_usage" => Icon::Database,
		"vi_mode" => Icon::Keyboard,
		"kubecontext" | "nix_shell" => Icon::Box,
		"aws" | "gcloud" | "azure" | "ip" | "public_ip" | "vpn_ip" | "proxy" => Icon::Globe,
		"battery" => Icon::Power,
		"wifi" => Icon::Broadcast,
		"todo" | "taskwarrior" => Icon::ListChecks,
		"toolbox" => Icon::Wrench,
		kind if kind.ends_with("_version") || kind.ends_with("env") => Icon::Code,
		_ => return None,
	};
	Some(icon.any())
}

/// Whether a `status` segment reports a failure.
fn failed(segment: &Segment) -> bool {
	segment.tone == Some(Tone::Error) || segment.spans.iter().any(|s| s.is("error"))
}

/// The glyph a git count token puts before its number: the pane header's
/// vocabulary (place.css), so a bar and the header read the same.
fn glyph(span: &Span) -> &'static str {
	[
		("ahead", "↑"),
		("behind", "↓"),
		("stash", "*"),
		("conflicted", "!"),
		("staged", "+"),
		// modified: a 5px dot drawn by the sheet (`.s-modified::before`), a
		// glyph's disc would outweigh the digit
		("untracked", "?"),
		("commit", "@"),
		("tag", "#"),
	]
	.into_iter()
	.find(|&(token, _)| span.is(token))
	.map_or_default(|(_, glyph)| glyph)
}

/// How much a right-hand segment is worth keeping when the row is
/// narrow: the clock goes first, a failure never ([`KEEP`]).
fn rank(segment: &Segment) -> u8 {
	match segment.kind.as_str() {
		"time" => 0,
		"status" if failed(segment) => KEEP,
		"command_execution_time" | "background_jobs" => 2,
		_ => 1,
	}
}

/// The components of the `path` spans of a directory, which shortening
/// replaces by an ellipsis from the root down (the first component, `~` or
/// `/`, stays): (span, byte range in the span's text).
fn components(spans: &[Span]) -> Vec<(usize, std::ops::Range<usize>)> {
	let mut out = Vec::new();
	let mut first = true;
	for (i, span) in spans.iter().enumerate() {
		let mut start = 0;
		let text = &span.text;
		while start < text.len() {
			let end = text[start..]
				.find('/')
				.map_or(text.len(), |at| start + at + 1);
			if span.is("path") && !first && &text[start..end] != "/" {
				out.push((i, start..end));
			}
			first = false;
			start = end;
		}
	}
	out
}

/// The texts of directory spans `spans` with the first `cut` shortenable
/// components ([`components`]) replaced: each run of them by one `…`.
fn shorten(spans: &[Span], cut: usize) -> Vec<String> {
	let gone = &components(spans)[..cut];
	let mut ellipsis = false;
	spans
		.iter()
		.enumerate()
		.map(|(i, span)| {
			let mut text = String::with_capacity(span.text.len());
			let mut start = 0;
			while start < span.text.len() {
				let end = span.text[start..]
					.find('/')
					.map_or(span.text.len(), |at| start + at + 1);
				let piece = &span.text[start..end];
				if gone.iter().any(|(s, r)| *s == i && r.start == start) {
					if !ellipsis {
						text.push('…');
						if piece.ends_with('/') {
							text.push('/');
						}
					}
					ellipsis = true;
				} else {
					text.push_str(piece);
					ellipsis = false;
				}
				start = end;
			}
			text
		})
		.collect()
}

/// How a native bar fits its row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
	/// Directory components shortened ([`shorten`]).
	pub cut:  usize,
	/// Which right-hand segments show.
	pub keep: Vec<bool>,
}

/// What a native bar measures.
#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
	/// The left side's width with 0, 1, … directory components shortened.
	pub left:  Vec<f32>,
	/// Each right-hand segment's width and [`rank`].
	pub right: Vec<(f32, u8)>,
	/// Space between two right-hand segments.
	pub gap:   f32,
	/// Space kept between the sides.
	pub space: f32,
}

/// How a bar measuring `m` fits `avail` px: the clock goes first, then the
/// directory shortens component by component, then the other right-hand
/// segments go, least useful first (the first of equals first), except the
/// status. What still doesn't fit is clipped at the end of the left side.
pub fn plan(m: &Measure, avail: f32) -> Plan {
	let mut keep = vec![true; m.right.len()];
	let mut cut = 0;
	let fits = |cut: usize, keep: &[bool]| {
		let (n, w) = m
			.right
			.iter()
			.zip(keep)
			.filter(|(_, k)| **k)
			.fold((0.0f32, 0.0), |(n, w), ((rw, _), _)| (n + 1.0, w + rw));
		let right = if n > 0.0 {
			w + m.gap * (n - 1.0) + m.space
		} else {
			0.0
		};
		m.left[cut] + right <= avail + 0.5
	};
	let shed = |keep: &mut Vec<bool>, below: u8, cut: usize| {
		for rank in 0..below {
			for i in 0..keep.len() {
				if fits(cut, keep) {
					return;
				}
				if m.right[i].1 == rank {
					keep[i] = false;
				}
			}
		}
	};
	shed(&mut keep, 1, cut);
	while !fits(cut, &keep) && cut + 1 < m.left.len() {
		cut += 1;
	}
	shed(&mut keep, KEEP, cut);
	Plan { cut, keep }
}

/// Routes clicks on a live directory through the owning grid. Other
/// buttons still reach the grid's menu and paste handlers.
pub fn wire_directory_copy(ui: &mut Document, host: NodeId, grid: NodeId) {
	const LIVE_DIR: &str = ".tv-pb:not(.past) button.k-dir";
	ui.on_event(host, EventKind::PointerDown, |doc, ev| {
		if ev.button == PointerButton::Primary
			&& !crate::pointer::secondary(ev)
			&& !doc.direct(ev.pointer)
			&& doc.closest(ev.target, LIVE_DIR).is_some()
		{
			ev.keep_focus();
			ev.stop();
		}
	});
	ui.on_event(host, EventKind::Click, move |doc, ev| {
		if !ev.pointer.activating
			&& !crate::pointer::secondary(ev)
			&& doc.closest(ev.target, LIVE_DIR).is_some()
		{
			ev.stop();
			doc.emit(grid, TermAction::CopyPromptDirectory);
		}
	});
}

/// The native bars shown in the grid's prompt gaps.
#[derive(Default)]
pub struct Bars {
	/// `.tv-pbars`.
	host:              NodeId,
	/// The app's glyphs for the chips.
	glyphs:            PromptGlyphs,
	/// Whether the live directory is interactive (not in previews).
	directory_buttons: bool,
	/// Bar elements, shown or kept for reuse.
	slots:             Vec<Rc<RefCell<Slot>>>,
	/// Last viewport height applied to the clipping host.
	height:            Option<f32>,
}

/// The immutable prompt that supplied a side's chips. A live prompt
/// becoming a past one changes the bar's styling, not its contents.
#[derive(PartialEq, Eq)]
struct BarKey(Arc<PromptBar>);

impl Hash for BarKey {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.0.json().hash(state);
	}
}

/// One bar element.
struct Slot {
	/// `.tv-pb`.
	el:    NodeId,
	/// The bar it shows.
	bar:   RowBar,
	/// Shown this draw.
	used:  bool,
	/// Its top as placed (px), `None` while hidden.
	top:   Option<f32>,
	/// The row width it was fitted to (px).
	width: f32,
	/// The cell width requested for the current measurement.
	cell:  Option<f32>,
	/// Its measurements.
	fit:   Option<Measure>,
	/// The directory's spans and their elements.
	dir:   Vec<(Span, NodeId)>,
	/// The right-hand chips.
	right: Vec<NodeId>,
	/// The plan applied.
	plan:  Option<Plan>,
}

impl Bars {
	/// Bars in `host` (`.tv-pbars`), their chips drawn with `glyphs`.
	pub const fn new(host: NodeId, glyphs: PromptGlyphs) -> Self {
		Self { host, glyphs, directory_buttons: false, slots: Vec::new(), height: None }
	}

	/// Makes the directory in the grid's live bar clickable.
	pub const fn with_directory_buttons(mut self) -> Self {
		self.directory_buttons = true;
		self
	}

	/// Update runtime icons in place, keeping each bar's size observer.
	pub fn set_glyphs(&mut self, doc: &mut Document, glyphs: PromptGlyphs) {
		if self.glyphs == glyphs {
			return;
		}
		for slot in &self.slots {
			slot.borrow_mut().update_icons(doc, self.glyphs, glyphs);
		}
		self.glyphs = glyphs;
	}

	/// Clips scrolling bars to the viewport above the dock.
	pub fn clip(&mut self, ui: &mut Document, height: f32) {
		if self.height == Some(height) {
			return;
		}
		self.height = Some(height);
		ui.style(self.host).set(P::Height, height);
	}

	/// Shows `shown` (each native bar's top in px and the bar) in gaps
	/// `width` px wide of `cell` px cells. A bar keeps its element (and
	/// needs no measuring) while it stays on screen.
	pub fn sync(&mut self, ui: &mut Document, shown: &[(f32, RowBar)], width: f32, cell: f32) {
		for slot in &self.slots {
			slot.borrow_mut().used = false;
		}
		let mut at: Vec<Option<usize>> = Vec::with_capacity(shown.len());
		for (_, bar) in shown {
			let found = self.slots.iter().position(|s| {
				let s = s.borrow();
				!s.used
					&& ((Arc::ptr_eq(&s.bar.bar, &bar.bar) && s.bar.state == bar.state) || s.bar == *bar)
			});
			if let Some(i) = found {
				self.slots[i].borrow_mut().used = true;
			}
			at.push(found);
		}
		for ((_, bar), found) in shown.iter().zip(&mut at) {
			if found.is_some() {
				continue;
			}
			let i = self
				.slots
				.iter()
				.position(|s| !s.borrow().used)
				.unwrap_or_else(|| {
					let el = ui.create(Tag::Div);
					ui.add_class(el, "tv-pb");
					ui.append(self.host, el);
					let slot = Rc::new(RefCell::new(Slot {
						el,
						bar: bar.clone(),
						used: false,
						top: None,
						width: 0.0,
						cell: None,
						fit: None,
						dir: Vec::new(),
						right: Vec::new(),
						plan: None,
					}));
					self.slots.push(Rc::clone(&slot));
					// A hidden tab waits for the box it gets when it becomes
					// visible. Reuse before then measures only the latest bar.
					ui.observe_size(el, move |ui, _, size| {
						let mut slot = slot.borrow_mut();
						if slot.used
							&& slot.fit.is_none()
							&& size.w > 0.0
							&& size.h > 0.0
							&& let Some(cell) = slot.cell
						{
							slot.measure(ui, cell);
							slot.apply_plan(ui);
						}
					});
					self.slots.len() - 1
				});
			let mut slot = self.slots[i].borrow_mut();
			slot.used = true;
			slot.show(ui, bar, self.glyphs, self.directory_buttons);
			*found = Some(i);
		}
		for ((top, _), found) in shown.iter().zip(&at) {
			let Some(i) = *found else { continue };
			let mut slot = self.slots[i].borrow_mut();
			if slot.cell.map(f32::to_bits) != Some(cell.to_bits()) {
				slot.cell = Some(cell);
				slot.fit = None;
				slot.unfit(ui);
				ui.renotify_size(slot.el);
			}
			slot.place(ui, *top, width);
		}
		for slot in &self.slots {
			let mut slot = slot.borrow_mut();
			if !slot.used && slot.top.take().is_some() {
				ui.add_class(slot.el, "gone");
			}
		}
	}

	/// Hides every bar (a reset grid).
	pub fn hide(&mut self, ui: &mut Document) {
		self.sync(ui, &[], 0.0, 0.0);
	}
}

impl Slot {
	/// Lays the element out whole for [`Slot::measure`]: every segment,
	/// the directory in full.
	fn unfit(&mut self, ui: &mut Document) {
		ui.add_class(self.el, "measure");
		ui.remove_class(self.el, "gone");
		self.top = None;
		if self.plan.take().is_some() {
			for (span, node) in &self.dir {
				if span.is("path") {
					ui.set_text(*node, &span.text);
				}
			}
			for &c in &self.right {
				ui.remove_class(c, "cut");
			}
		}
	}

	/// Runtime glyphs vary by context, but each segment keeps the same
	/// leading icon slot. Only a changed icon can affect its chip's width.
	fn update_icons(&mut self, ui: &mut Document, old: PromptGlyphs, glyphs: PromptGlyphs) {
		let BarLook::Native { left, right } = &self.bar.bar.look else {
			return;
		};
		let mut changed = false;
		for (side, segments) in [(0, left), (2, right)] {
			let group = ui.children(self.el)[side];
			for (i, segment) in segments.iter().enumerate() {
				if let Some(next) = icon(segment, glyphs)
					&& Some(next) != icon(segment, old)
				{
					let chip = ui.children(group)[i];
					let root = ui.children(chip)[0];
					IconHandle { root }.show(ui, next);
					changed = true;
				}
			}
		}
		if changed {
			self.fit = None;
			if let Some(top) = self.top {
				self.unfit(ui);
				self.place(ui, top, self.width);
				ui.renotify_size(self.el);
			} else {
				self.cell = None;
			}
		}
	}

	/// Show `bar`, reusing the chips while its prompt stays the same.
	fn show(
		&mut self,
		ui: &mut Document,
		bar: &RowBar,
		glyphs: PromptGlyphs,
		directory_buttons: bool,
	) {
		let el = self.el;
		let same = self.bar.bar == bar.bar && !ui.children(el).is_empty();
		self.bar = bar.clone();
		ui.toggle_class(el, "past", !bar.live());
		if directory_buttons {
			if bar.live() {
				ui.remove_attr(el, "aria-hidden");
			} else {
				ui.set_attr(el, "aria-hidden", "true");
			}
		}
		self.cell = None;
		self.fit = None;
		if same {
			return;
		}
		self.plan = None;
		self.width = 0.0;
		self.dir.clear();
		self.right.clear();
		let BarLook::Native { left, right } = &self.bar.bar.look else {
			ui.reconcile_children(
				el,
				std::iter::empty::<(NodeId, (Option<BarKey>, u8), &'static str)>(),
				|_, _, _, _| unreachable!(),
				|_, _, _, _| {},
			);
			return;
		};
		let key = || Some(BarKey(Arc::clone(&self.bar.bar)));
		let dir = &mut self.dir;
		let right_nodes = &mut self.right;
		ui.reconcile_children(
			el,
			[
				(el, (key(), 0u8), "tv-pb-l"),
				(el, (None, 1u8), "tv-pb-rule"),
				(el, (key(), 2u8), "tv-pb-r"),
			],
			|doc, parent, &(_, side), &class| {
				let node = doc.create(Tag::Div);
				doc.add_class(node, class);
				doc.append(parent, node);
				match side {
					0 => {
						for segment in left {
							chip(doc, node, segment, glyphs, dir, directory_buttons);
						}
					},
					2 => {
						for segment in right {
							let c = chip(doc, node, segment, glyphs, dir, directory_buttons);
							right_nodes.push(c);
						}
					},
					_ => {},
				}
				node
			},
			|_, _, _, _| {},
		);
	}

	/// Measures the built element (laid out in `.measure`) at `cell` px
	/// cells. The chips are set in the proportional UI face, so each
	/// shortened directory is laid out and measured, not counted in cells.
	fn measure(&mut self, ui: &mut Document, cell: f32) {
		self.plan = None;
		let (Some(&l), Some(&r)) = (ui.children(self.el).first(), ui.children(self.el).last()) else {
			return;
		};
		let BarLook::Native { right, .. } = &self.bar.bar.look else {
			ui.remove_class(self.el, "measure");
			return;
		};
		let widths: Vec<(f32, u8)> = self
			.right
			.iter()
			.zip(right)
			.map(|(&c, s)| (ui.box_size(c).w, rank(s)))
			.collect();
		let sum: f32 = widths.iter().map(|w| w.0).sum();
		#[expect(clippy::cast_precision_loss, reason = "a few segments")]
		let gap = if widths.len() > 1 {
			((ui.box_size(r).w - sum) / (widths.len() - 1) as f32).max(0.0)
		} else {
			0.0
		};
		let spans: Vec<Span> = self.dir.iter().map(|(s, _)| s.clone()).collect();
		let cuts = components(&spans).len();
		let mut left = Vec::with_capacity(cuts + 1);
		let whole = ui.box_size(l).w;
		left.push(whole);
		if cuts > 0 {
			// Keep the laid-out chip padding, icons and gaps. Shape only the
			// directory alternatives, without rewriting the live DOM per cut.
			let para = ParagraphStyle { white_space: WhiteSpace::Pre, ..Default::default() };
			let mut items = Vec::with_capacity(spans.len());
			let mut directory = |cut| {
				items.clear();
				for (span, ((_, node), text)) in (0..).zip(self.dir.iter().zip(shorten(&spans, cut))) {
					let style = text_style(&ui.node(*node).style().computed);
					items.push(InlineItem::Text { text, style, span });
				}
				text::layout(&mut ui.fonts, &items, None, &para).width
			};
			let fixed = whole - directory(0);
			left.extend((1..=cuts).map(|cut| fixed + directory(cut)));
		}
		ui.remove_class(self.el, "measure");
		self.fit = Some(Measure { left, right: widths, gap, space: SPACE_CELLS * cell });
	}

	/// Puts the element at `top` px, `width` px wide, and fits it.
	fn place(&mut self, ui: &mut Document, top: f32, width: f32) {
		let resized = self.width.to_bits() != width.to_bits();
		if resized || self.top.map(f32::to_bits) != Some(top.to_bits()) {
			if self.top.is_none() {
				ui.remove_class(self.el, "gone");
			}
			ui.set_style(self.el, InlineStyle::new().with(P::Top, top).with(P::Width, width));
			self.top = Some(top);
		}
		if !resized && self.plan.is_some() {
			return;
		}
		self.width = width;
		self.apply_plan(ui);
	}

	/// Apply the latest available width, including a resize before the
	/// first layout of a newly built bar.
	fn apply_plan(&mut self, ui: &mut Document) {
		let Some(fit) = &self.fit else { return };
		let plan = plan(fit, self.width);
		if self.plan.as_ref() == Some(&plan) {
			return;
		}
		let spans: Vec<Span> = self.dir.iter().map(|(s, _)| s.clone()).collect();
		for ((span, node), text) in self.dir.iter().zip(shorten(&spans, plan.cut)) {
			if span.is("path") && ui.text_content(*node) != text {
				ui.set_text(*node, &text);
			}
		}
		for (&c, &keep) in self.right.iter().zip(&plan.keep) {
			ui.toggle_class(c, "cut", !keep);
		}
		self.plan = Some(plan);
	}
}

// ---------------------------------------------------------------- samples

/// Rows high a [`PromptSample`] is: the bar and the input line.
const SAMPLE_ROWS: u16 = 2;

/// A [`PromptSample`]'s row height (whole px) at font size `font`, `line`
/// times as tall.
fn line_height(font: u16, line: f32) -> f32 {
	(f32::from(font) * line).round()
}

/// A prompt drawn outside a terminal, as a pane draws it (a picker's
/// preview).
///
/// A bar ([`stencil_term::PromptConfig::render`] over sample values) is
/// drawn at the element's width over a one-row screen holding the prompt's
/// blank columns: the bar in the gap above the prompt's row, the prompt
/// over that row's blank columns, the cursor.
pub struct PromptSample {
	/// The painted rows (its [`Frame`]).
	rows_el:      NodeId,
	/// The cursor after the input line.
	cursor:       NodeId,
	/// A native bar's chips.
	bars:         Bars,
	/// The bar drawn.
	bar:          Arc<PromptBar>,
	/// Font size (px).
	font:         u16,
	/// Row height as a multiple of the font size.
	line_height:  f32,
	/// The cell, once measured.
	metrics:      Option<Metrics>,
	/// The computed font and registry used for the last measurement.
	face:         Option<Face>,
	font_cascade: u64,
	/// The columns it was laid out at (0: not laid out since the bar
	/// changed).
	cols:         u16,
}

impl PromptSample {
	/// Mounts a sample of `bar` into `parent` at font size `font` px and
	/// rows `line` times as tall, its chips in the host's glyphs
	/// ([`TermPolicy::prompt_glyphs`]). It draws once [`PromptSample::fit`]
	/// measures it.
	pub fn mount(ui: &mut Document, parent: NodeId, bar: PromptBar, font: u16, line: f32) -> Self {
		let glyphs = ui
			.context::<TermPolicy>(parent)
			.map(|p| p.prompt_glyphs)
			.unwrap_or_default();
		let root = ui.create(Tag::Div);
		ui.add_class(root, "tv-mini");
		ui.add_class(root, "tv-sample");
		ui.set_attr(root, "aria-hidden", "true");
		let rows_el = ui.create(Tag::Div);
		ui.add_class(rows_el, "tv-mini-rows");
		let host = ui.create(Tag::Div);
		ui.add_class(host, "tv-pbars");
		let cursor = ui.create(Tag::Div);
		ui.add_class(cursor, "tv-cursor");
		for child in [rows_el, host, cursor] {
			ui.append(root, child);
		}
		ui.append(parent, root);
		ui.set_painted(rows_el, Frame::default());
		let h = line_height(font, line);
		ui.style(root)
			.var("--tv-fs", Length::Px(f32::from(font)))
			.var("--tv-lh", Length::Px(h))
			.set(P::Height, f32::from(SAMPLE_ROWS) * h);
		Self {
			rows_el,
			cursor,
			bars: Bars::new(host, glyphs),
			bar: Arc::new(bar),
			font,
			line_height: line,
			metrics: None,
			face: None,
			font_cascade: 0,
			cols: 0,
		}
	}

	/// Mounts or updates a self-fitting sample inside `parent` at `font` px
	/// (scaled down by `1 / zoom` on the sample root). When `full` is set, the
	/// sample root's `min-width` tracks the bar's natural width so the whole
	/// prompt stays visible.
	pub fn show(
		doc: &mut Document,
		parent: NodeId,
		bar: PromptBar,
		font: u16,
		line: f32,
		zoom: f32,
		full: bool,
	) {
		if let Some(sample) = doc.state::<Rc<RefCell<Self>>>(parent).cloned() {
			sample.borrow_mut().set_bar(doc, bar);
			return;
		}
		let sample = Self::mount(doc, parent, bar, font, line);
		let el = sample.el();
		let root = doc.parent(el).expect("sample rows have a renderer");
		doc.style(root).set(P::Zoom, 1.0 / zoom);
		let sample = Rc::new(RefCell::new(sample));
		doc.set_state(parent, Rc::clone(&sample));
		doc.observe_size(el, move |doc, _, _| {
			let mut sample = sample.borrow_mut();
			if sample.fit(doc)
				&& full
				&& let Some(need) = sample.natural_width(doc)
			{
				let width = doc.zoom_of(root).at_least(f32::EPSILON).local(need.ceil());
				doc.style(root).set(P::MinWidth, Length::Px(width));
			}
		});
	}

	/// The element it fits ([`PromptSample::fit`]): the one to observe the
	/// size of ([`Document::observe_size`]).
	pub const fn el(&self) -> NodeId {
		self.rows_el
	}

	/// Draws `bar` instead, at the next [`PromptSample::fit`]: the element's
	/// size observer is told again after the next layout
	/// ([`Document::renotify_size`]).
	pub fn set_bar(&mut self, ui: &mut Document, bar: PromptBar) {
		if *self.bar == bar {
			return;
		}
		self.bar = Arc::new(bar);
		self.cols = 0;
		ui.mark_paint(self.rows_el);
		ui.renotify_size(self.rows_el);
	}

	/// Columns the bar needs to show whole (a shaped bar: its prefix, both
	/// sides, a column between them, its suffix and indent, in the sample's
	/// shape); 0 for other looks, which fit any width.
	pub fn natural_cols(&self) -> u16 {
		match &self.bar.look {
			BarLook::Shaped(look) => u16::try_from(shaped_cols(look)).unwrap_or(u16::MAX),
			BarLook::Styled(_) | BarLook::Native { .. } => 0,
		}
	}

	/// [`PromptSample::natural_cols`] in px, once the cell is measured
	/// (after the element is laid out).
	pub fn natural_width(&mut self, ui: &mut Document) -> Option<f32> {
		let m = self.metrics(ui)?;
		Some(f32::from(self.natural_cols()) * m.w)
	}

	/// The horizontal advance of a shaped `0` in the painted rows' font.
	fn metrics(&mut self, ui: &mut Document) -> Option<Metrics> {
		let cascade = ui.fonts.cascade_generation();
		if self.metrics.is_some()
			&& self.font_cascade == cascade
			&& self
				.face
				.as_ref()
				.is_some_and(|face| face.is(&ui.node(self.rows_el).style().computed))
		{
			return self.metrics;
		}
		if !ui.node(self.rows_el).layout().has_box {
			return None;
		}
		let w = ui.terminal_cell_advance(self.rows_el, f32::from(self.font))?;
		if w <= 0.0 {
			return None;
		}
		self.face = Some(Face::of(&ui.node(self.rows_el).style().computed));
		self.font_cascade = cascade;
		let h = line_height(self.font, self.line_height);
		self.metrics = Some(Metrics { font: self.font, w, h, advance: w });
		self.cols = 0;
		self.metrics
	}

	/// Lays the prompt out for the element's width as last laid out
	/// (measuring the cell first); nothing to do while the width holds the
	/// same columns. False while the element has no size (not laid out yet).
	pub fn fit(&mut self, ui: &mut Document) -> bool {
		let _span = tracing::trace_span!("prompt_fit").entered();
		let glyphs = ui
			.context::<TermPolicy>(self.rows_el)
			.map(|p| p.prompt_glyphs)
			.unwrap_or_default();
		self.bars.set_glyphs(ui, glyphs);
		let Some(m) = self.metrics(ui) else {
			return false;
		};
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "clamped to u16 before the cast"
		)]
		let cols = (ui.box_size(self.rows_el).w / m.w)
			.floor()
			.clamp(0.0, f32::from(u16::MAX)) as u16;
		if cols == 0 {
			return false;
		}
		if cols == self.cols {
			return true;
		}
		self.cols = cols;
		// The prompt's row: the blank columns the shell prints for the
		// prefix, the cursor after them.
		let mut screen = Screen::new(cols, 1);
		screen.feed(" ".repeat(text_cols(&self.bar.prefix)).as_bytes());
		let bar = RowBar::new(Arc::clone(&self.bar), BarState::Live);
		let width = f32::from(cols) * m.w;
		let mut shown = Vec::new();
		ui.update_painted::<Frame, _>(self.rows_el, |frame| {
			frame.metrics = Some(m);
			frame.rows.resize_with(2, Row::default);
			frame.tops = vec![m.h, 0.0];
			frame.rows[0].set(with_prompt(&bar, screen.runs(0), cols));
			match &bar.bar.look {
				BarLook::Styled(styled) => {
					frame.rows[1].set(styled_runs(styled, cols));
				},
				BarLook::Shaped(shaped) => {
					let (runs, plates) = shaped_runs(shaped, cols, false);
					frame.rows[1].set_shaped(runs, plates);
				},
				BarLook::Native { .. } => {
					frame.rows[1].set(Vec::new());
					shown.push((0.0, bar));
				},
			}
		});
		ui.set_style(
			self.rows_el,
			InlineStyle::new()
				.with(P::Top, 0.0)
				.with(P::Height, f32::from(SAMPLE_ROWS) * m.h),
		);
		ui.mark_paint(self.rows_el);
		self.bars.sync(ui, &shown, width, m.w);
		match screen.cursor() {
			Some((r, c)) => {
				let (x, y) = (f32::from(c) * m.w, f32::from(r + 1) * m.h);
				ui.set_style(
					self.cursor,
					InlineStyle::new()
						.with(P::Left, x)
						.with(P::Top, y)
						.with(P::Width, m.w)
						.with(P::Height, m.h),
				);
				ui.remove_class(self.cursor, "gone");
			},
			None => ui.add_class(self.cursor, "gone"),
		}
		true
	}
}

/// Appends a chip for `segment` to `parent`, its icon from `glyphs` where
/// the app supplies it; a `dir` segment's spans and their elements go to
/// `dir`.
fn chip(
	ui: &mut Document,
	parent: NodeId,
	segment: &Segment,
	glyphs: PromptGlyphs,
	dir: &mut Vec<(Span, NodeId)>,
	directory_buttons: bool,
) -> NodeId {
	let (el, text) = if directory_buttons && segment.kind == "dir" {
		let button = ui.create(Tag::Button);
		ui.add_classes(button, "kit-chip tv-pb-chip");
		ui.set_attr(button, "type", "button");
		ui.set_attr(button, "tabindex", "-1");
		ui.set_attr(button, "aria-description", stencil_i18n::tr!("grid.copy_working_directory"));
		let text = ui.create(Tag::Span);
		ui.append(button, text);
		ui.append(parent, button);
		(button, text)
	} else {
		let chip = ui.mount_component::<Chip<()>>(
			parent,
			Chip::<()>::default().class("tv-pb-chip").label_slot(true),
		);
		(chip, ui.children(chip)[0])
	};
	ui.add_class(el, &format!("k-{}", segment.kind.replace('_', "-")));
	let tone = match segment.tone {
		Some(tone) => tone,
		None if segment.kind == "status" && failed(segment) => Tone::Error,
		None => Tone::Neutral,
	};
	ui.add_class(el, &format!("t-{}", tone.name()));
	if let Some(icon) = icon(segment, glyphs) {
		let svg = IconHandle::mount(icon, ui, el).root;
		ui.set_attr(svg, "aria-hidden", "true");
		ui.insert_before(el, svg, Some(text));
	}
	ui.add_class(text, "tv-pb-t");
	let vcs = segment.kind == "vcs";
	let mut first = true;
	for span in &segment.spans {
		if span.is("lock") {
			let svg = IconHandle::mount(Icon::Lock, ui, el).root;
			ui.set_attr(svg, "aria-hidden", "true");
			ui.add_class(svg, "lock");
			continue;
		}
		if span.text.is_empty() {
			continue;
		}
		let node = ui.create(Tag::Span);
		for token in span.style.split_ascii_whitespace() {
			ui.add_class(node, &format!("s-{token}"));
		}
		// git's parts read as words: `main ↑1 •2`.
		ui.toggle_class(node, "sp", vcs && !first);
		first = false;
		ui.append_text(node, &format!("{}{}", glyph(span), span.text));
		ui.append(text, node);
		if segment.kind == "dir" {
			dir.push((span.clone(), node));
		}
	}
	el
}

#[cfg(test)]
mod tests {
	use stencil_term::PromptShape;

	use super::*;

	/// A span of `text` with style tokens `style`.
	fn span(text: &str, style: &str) -> Span {
		Span { text: text.to_owned(), style: style.to_owned() }
	}

	/// A styled bar from its payload.
	fn styled(json: &str) -> StyledBar {
		match PromptBar::from_json(json).map(|b| b.look) {
			Some(BarLook::Styled(bar)) => bar,
			other => panic!("not a styled bar: {other:?}"),
		}
	}

	/// A shaped bar from its payload.
	fn shaped(json: &str) -> ShapedBar {
		match PromptBar::from_json(json).map(|b| b.look) {
			Some(BarLook::Shaped(bar)) => bar,
			other => panic!("not a shaped bar: {other:?}"),
		}
	}

	/// Two left blocks of one color and a third joined to the second, a
	/// clock on the right, in a frame.
	const SHAPED: &str = r#"{"shaped":{"prefix":"╭─","left":[{"bg":"236","text":" ~/w "},{"bg":"236","text":" main "},{"bg":"31","text":"!","joined":true}],"gap":"─","right":[{"bg":"238","text":" 12:00 "}],"suffix":"─╮"}}"#;

	#[test]
	fn shaped_sides_take_cap_and_divider_columns_and_keep_text_on_its_background() {
		let bar = shaped(SHAPED);
		let (runs, plates) = shaped_runs(&bar, 40, false);
		assert_eq!(text(&runs, 40), "╭─  ~/w   main ! ────────────  12:00  ─╮");
		let slab = |at, cols, bg| Slab { at, cols, bg: Color::Indexed(bg) };
		assert_eq!(plates, Plates {
			strips: vec![
				Strip {
					col:      2,
					cols:     15,
					mirrored: false,
					blocks:   vec![slab(1, 5, 236), slab(7, 6, 236), slab(13, 1, 31)],
				},
				// Counted from the row's right edge.
				Strip { col: 29, cols: 9, mirrored: true, blocks: vec![slab(1, 7, 238)] },
			],
			form:   Form::default(),
			past:   false,
		});
		let dir = runs.iter().find(|r| r.text.contains('~')).expect("the dir");
		assert_eq!((dir.pen.bg, dir.pen.attrs), (Color::Indexed(236), Attrs::EMPTY));
		let frame = runs
			.iter()
			.find(|r| r.text.contains('╭'))
			.expect("the frame");
		assert_eq!(frame.pen.bg, Color::Default);
		assert_eq!(shaped_cols(&bar), 2 + 15 + 1 + 9 + 2);
		// The fade's lead-in takes two more columns on each side, the right
		// side's at its right: its text keeps its distance from the edge
		// less the start cap's, so it moves two columns left.
		let fade = ShapedBar { form: PromptShape::Fade.form(), ..bar.clone() };
		let (runs, plates) = shaped_runs(&fade, 40, false);
		assert_eq!(shaped_cols(&fade), 2 + 17 + 1 + 11 + 2);
		assert_eq!(text(&runs, 40), "╭─    ~/w   main ! ────────  12:00    ─╮");
		assert_eq!(plates.form, PromptShape::Fade.form());
		assert_eq!((plates.strips[0].blocks[0].at, plates.strips[1].blocks[0].at), (3, 3));
		// Chips take no cap columns: the first chip at the frame's end, the
		// right side's last against the suffix.
		let chips = ShapedBar { form: Form::Chips, ..bar.clone() };
		let (runs, _) = shaped_runs(&chips, 40, false);
		assert_eq!(shaped_cols(&chips), 2 + 13 + 1 + 7 + 2);
		assert_eq!(text(&runs, 40), "╭─ ~/w   main !──────────────── 12:00 ─╮");
		// A past bar's text is dim.
		let (runs, plates) = shaped_runs(&bar, 40, true);
		assert!(plates.past);
		assert!(runs.iter().all(|r| r.pen.attrs.contains(Attrs::DIM)));
	}

	/// Only the shapes draw a bar's caps and dividers: no cell (no glyph, no
	/// cell background) is in their columns, and every cell with a block's
	/// background is in that block's text columns.
	#[test]
	fn caps_and_dividers_hold_no_cells() {
		let bar = shaped(SHAPED);
		let (runs, plates) = shaped_runs(&bar, 40, false);
		for strip in &plates.strips {
			let ends = strip.col..strip.col + strip.cols;
			for col in ends.filter(|&c| !strip.covers(c)) {
				assert!(
					!runs.iter().any(|r| (r.col..r.col + r.cols).contains(&col)),
					"a cell in edge column {col}: {runs:?}"
				);
			}
		}
		for run in runs.iter().filter(|r| r.pen.bg != Color::Default) {
			let shown = plates
				.strips
				.iter()
				.any(|s| (run.col..run.col + run.cols).all(|c| s.covers(c)));
			assert!(shown, "a block background off its text: {run:?}");
		}
	}

	#[test]
	fn a_narrow_row_drops_right_blocks_then_cuts_the_left_before_its_end_cap() {
		let bar = shaped(SHAPED);
		let (runs, plates) = shaped_runs(&bar, 16, false);
		assert_eq!(text(&runs, 16), "╭─  ~/w   ma… ─╮");
		assert_eq!(plates.strips.len(), 1, "the clock goes");
		let strip = &plates.strips[0];
		assert_eq!((strip.col, strip.cols), (2, 12));
		assert_eq!(strip.blocks.last().map(|s| (s.at, s.cols)), Some((7, 4)));
		// No room for a block's first column after a divider: the one
		// before ends in `…`.
		let (runs, plates) = shaped_runs(&bar, 12, false);
		assert_eq!(text(&runs, 12), "╭─  ~/w … ─╮");
		assert_eq!(plates.strips[0].blocks.len(), 1);
		// No room for a side at all: just the frame.
		let (runs, plates) = shaped_runs(&bar, 5, false);
		assert_eq!(text(&runs, 5), "╭───╮");
		assert!(plates.strips.is_empty());
	}

	/// The row's text with blanks for the cells no run covers.
	fn text(runs: &[Run], cols: usize) -> String {
		let mut row = vec![' '; cols];
		for run in runs {
			for (i, c) in run.text.chars().enumerate() {
				row[usize::from(run.col) + i] = c;
			}
		}
		row.into_iter().collect()
	}

	#[test]
	fn styled_fills_the_gap_between_the_sides_and_keeps_colors() {
		let bar = styled(
			r#"{"styled":{"prefix":"\u001b[38;5;240m╭─","left":["\u001b[48;5;236m ~/w \u001b[0m"],"gap":"\u001b[38;5;240m─","right":["\u001b[31m x"],"suffix":"─╮"}}"#,
		);
		let runs = styled_runs(&bar, 20);
		assert_eq!(text(&runs, 20), "╭─ ~/w ───────── x─╮");
		let dir = runs
			.iter()
			.find(|r| r.text.contains('~'))
			.expect("the left segment");
		assert_eq!(dir.pen.bg, Color::Indexed(236));
		let x = runs
			.iter()
			.find(|r| r.text.contains('x'))
			.expect("the right segment");
		assert_eq!((x.col, x.pen.fg), (16, Color::Indexed(1)));
	}

	#[test]
	fn styled_drops_whole_right_segments_from_the_first_then_cuts_the_left_before_the_suffix() {
		let bar = styled(
			r#"{"styled":{"left":["abcdef"],"gap":"-","right":["[one]","[two]"],"suffix":"|"}}"#,
		);
		assert_eq!(text(&styled_runs(&bar, 18), 18), "abcdef-[one][two]|");
		assert_eq!(text(&styled_runs(&bar, 16), 16), "abcdef----[two]|");
		assert_eq!(text(&styled_runs(&bar, 9), 9), "abcdef--|");
		assert_eq!(text(&styled_runs(&bar, 4), 4), "ab…|");
	}

	#[test]
	fn the_indent_ends_the_right_side_and_the_gap_short_of_the_edge() {
		let bar = styled(
			r#"{"styled":{"left":["abc"],"gap":"-","right":["[one]","[two]"],"suffix":"|","indent":2}}"#,
		);
		assert_eq!(text(&styled_runs(&bar, 18), 18), "abc--[one][two]|  ");
		// Room for the sides counts up to the indent: [one] goes a column
		// earlier than without one.
		assert_eq!(text(&styled_runs(&bar, 15), 15), "abc----[two]|  ");
		let wide = styled(r#"{"styled":{"left":["abcdefgh"],"suffix":"|","indent":2}}"#);
		assert_eq!(text(&styled_runs(&wide, 6), 6), "ab…|  ");
		// With nothing on the right, the left side goes to the edge.
		let lone = styled(r#"{"styled":{"left":["abcdefgh"],"indent":2}}"#);
		assert_eq!(text(&styled_runs(&lone, 6), 6), "abcde…");
		let han = styled(r#"{"styled":{"left":["a漢字"],"suffix":"|"}}"#);
		let cells = |runs: Vec<Run>| -> Vec<(String, u16, u16)> {
			runs.into_iter().map(|r| (r.text, r.col, r.cols)).collect()
		};
		let own = |t: &str, col, cols| (t.to_owned(), col, cols);
		// A wide character that doesn't fit leaves its first column to `…`.
		assert_eq!(cells(styled_runs(&han, 5)), [own("a", 0, 1), own("漢", 1, 2), own("…|", 3, 2)]);
		// One that fits up to the suffix becomes `… `.
		assert_eq!(cells(styled_runs(&han, 4)), [own("a", 0, 1), own("… |", 1, 3)]);
	}

	#[test]
	fn the_prompt_fills_the_blank_columns_and_the_frames_end_gives_way_to_text() {
		let json = r#"{"styled":{"prefix":"╭─","left":["x"],"suffix":"─╮","end":"\u001b[2m─╯","indent":1,"input":"\u001b[2m╰─\u001b[0m❯ "}}"#;
		// What a shell sends: the bar, then the prompt's marks around the
		// blank columns the prefix is drawn over.
		let bytes = format!("\x1b_npp;p;{json}\x1b\\\x1b]133;A\x07    \x1b]133;B\x07");
		let row = |cols: u16| {
			let mut screen = Screen::new(cols, 1);
			screen.feed(bytes.as_bytes());
			let bar = screen.prompt_bar(0).expect("a bar");
			let BarLook::Styled(look) = &bar.bar.look else {
				panic!("no styled bar: {bar:?}")
			};
			let cols = usize::from(cols);
			assert_eq!(text(&screen.runs(0), cols).trim(), "", "the grid holds no prompt");
			(
				text(&styled_runs(look, screen.cols()), cols),
				text(&with_prompt(&bar, screen.runs(0), screen.cols()), cols),
				screen.cursor(),
			)
		};
		let (bar, input, cursor) = row(12);
		assert_eq!(bar, "╭─x      ─╮ ");
		assert_eq!(input, "╰─❯      ─╯ ");
		assert_eq!(cursor, Some((0, 4)));
		// A column stays free between the cursor and the end.
		assert_eq!(row(7).1, "╰─❯    ");
		assert_eq!(row(8).1, "╰─❯  ─╯ ");
		// Typed text reaching it, or a wrapped line, hides it; a collapsed bar
		// keeps only its prefix.
		let typed = |input: &str, cols: u16, state: BarState| {
			let mut screen = Screen::new(cols, 1);
			screen.feed(input.as_bytes());
			let bar = Arc::new(PromptBar::from_json(json).expect("a bar"));
			let bar = RowBar::new(bar, state);
			text(&with_prompt(&bar, screen.runs(0), cols), usize::from(cols))
		};
		assert_eq!(typed("    ab      ", 12, BarState::Live), "╰─❯ ab   ─╯ ");
		assert_eq!(typed("    ab      ", 12, BarState::Collapsed), "╰─❯ ab      ");
		assert_eq!(typed("    abcd", 12, BarState::Past), "╰─❯ abcd    ");
		assert_eq!(typed("\x1b[44m    ab      ", 12, BarState::Live), "    ab      ");
		// Columns the shell wrote into are never drawn over.
		assert_eq!(typed("ab❯", 12, BarState::Live), "ab❯      ─╯ ");
	}

	#[test]
	fn a_collapsed_bar_shows_its_transient_prompt_in_the_prefix_columns() {
		let row = |transient: &str, state: BarState| {
			let json = format!(
				r#"{{"ephemeral":true,"styled":{{"left":["x"],"end":"─╯","indent":1,"input":"╰─❯ ","transient":"{transient}"}}}}"#
			);
			let bar = Arc::new(PromptBar::from_json(&json).expect("a bar"));
			let bar = RowBar::new(bar, state);
			let mut screen = Screen::new(12, 1);
			screen.feed(b"    ab");
			let runs = with_prompt(&bar, screen.runs(0), 12);
			(text(&runs, 12), runs)
		};
		// Left-aligned, the rest of the reserved columns blank; no frame end.
		let (shown, runs) = row("\\u001b[31m❯\\u001b[0m ", BarState::Collapsed);
		assert_eq!(shown, "❯   ab      ");
		let ch = runs
			.iter()
			.find(|r| r.text.starts_with('❯'))
			.expect("the prompt");
		assert_eq!(ch.pen.fg, Color::Indexed(1));
		// Never wider than the reserved columns.
		assert_eq!(row("❯❯❯❯❯❯", BarState::Collapsed).0, "❯❯❯❯ab      ");
		// Live and past rows keep the prefix.
		assert_eq!(row("❯ ", BarState::Past).0, "╰─❯ ab   ─╯ ");
		assert_eq!(row("❯ ", BarState::Live).0, "╰─❯ ab   ─╯ ");
	}

	#[test]
	fn the_first_shown_right_segment_opens_with_the_dropped_ones_separator() {
		let bar = styled(
			"{\"styled\":{\"left\":[\"ab\"],\"right\":[\" \\u001b[31m\\ue0b2\\u001b[41;37m one \
			 \",\"\\u001b[41;90m\\ue0b3\\u001b[37m two \"]}}",
		);
		let runs = styled_runs(&bar, 10);
		assert_eq!(text(&runs, 10), "ab  \u{e0b2} two ");
		let opening = runs
			.iter()
			.find(|r| r.text == "\u{e0b2}")
			.expect("the opening separator");
		assert_eq!((opening.pen.fg, opening.pen.bg), (Color::Indexed(1), Color::Default));
	}

	#[test]
	fn wide_characters_take_two_columns_in_runs_of_their_own() {
		let bar = styled(r#"{"styled":{"left":["a漢b"]}}"#);
		let runs = styled_runs(&bar, 10);
		let cells: Vec<(&str, u16, u16)> = runs
			.iter()
			.map(|r| (r.text.as_str(), r.col, r.cols))
			.collect();
		assert_eq!(cells, [("a", 0, 1), ("漢", 1, 2), ("b", 3, 1)]);
	}

	#[test]
	fn directories_shorten_from_the_root_down_to_the_anchor() {
		let spans = [span("~/work/stencil/crates/", "path"), span("term", "anchor strong")];
		assert_eq!(components(&spans).len(), 3);
		assert_eq!(shorten(&spans, 0).concat(), "~/work/stencil/crates/term");
		assert_eq!(shorten(&spans, 1).concat(), "~/…/stencil/crates/term");
		assert_eq!(shorten(&spans, 2).concat(), "~/…/crates/term");
		assert_eq!(shorten(&spans, 3).concat(), "~/…/term");
	}

	#[test]
	fn an_anchor_inside_the_path_stays_and_splits_the_ellipsis() {
		let spans = [
			span("/src/a/", "path"),
			span("repo", "anchor"),
			span("/b/c/", "path"),
			span("x", "anchor"),
		];
		assert_eq!(shorten(&spans, 4).concat(), "/…/repo/…/x");
	}

	/// A measure with left widths `left`, right segments `right` (width,
	/// rank), 2 px gaps and 10 px between the sides.
	fn measure(left: &[f32], right: &[(f32, u8)]) -> Measure {
		Measure { left: left.to_vec(), right: right.to_vec(), gap: 2.0, space: 10.0 }
	}

	#[test]
	fn a_narrow_row_drops_the_clock_then_shortens_the_directory_then_drops_by_rank() {
		// status (rank 3), took (2), time (0).
		let m = measure(&[100.0, 80.0, 60.0], &[(20.0, 3), (30.0, 2), (40.0, 0)]);
		let keep = |p: Plan| (p.cut, p.keep);
		assert_eq!(keep(plan(&m, 204.0)), (0, vec![true, true, true]));
		assert_eq!(keep(plan(&m, 203.0)), (0, vec![true, true, false]));
		assert_eq!(keep(plan(&m, 150.0)), (1, vec![true, true, false]));
		assert_eq!(keep(plan(&m, 122.0)), (2, vec![true, true, false]));
		assert_eq!(keep(plan(&m, 121.0)), (2, vec![true, false, false]));
		assert_eq!(keep(plan(&m, 50.0)), (2, vec![true, false, false]));
	}
}

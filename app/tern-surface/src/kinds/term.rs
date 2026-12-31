//! Terminal output kinds (`docs/src/elements/text.md`): `ansi` and the
//! `rows` migration fallback, both drawn by a [`Mini`] terminal.
//!
//! - `ansi`: raw program output (SGR, OSC 8, `\r`, `\b`) parsed by a
//!   `stencil-term` screen that wraps at the block's width and reflows when it
//!   changes (the `cols` prop caps the width). Text that only grew (a `text
//!   append`) feeds just its tail; any other change starts over. Bare `\n`
//!   moves to the next line's start, as a pty's `onlcr` would. Tabs use the
//!   host's Tab width, including when it changes after the output arrived.
//!   `preview:{lines:N}` clamps the block to N lines under a fade: the first N
//!   with an "N more lines" button under them, or the last N when `follow` with
//!   an "N earlier lines" button above them. The button expands the block
//!   locally; inside a folded disclosure (card, section or tool) it reads
//!   "Expand" and opens that instead, and inside an open one the preview gives
//!   way. With its own max height (`max.h`) the block scrolls, and `follow`
//!   keeps the tail in view until the user scrolls away from it. ⌘-click on an
//!   OSC 8 link opens it; a command lens's Raw view also opens printed URLs and
//!   paths.
//! - `rows`: pre-rendered rows at exactly `cols` columns and eight-column tab
//!   stops, every line shown, with a dim `fallback` marker for debugging.
//!
//! Either way the block is as tall as its output, but only the lines inside
//! the host viewport (plus an overscan) are extracted and painted; [`fit`]
//! re-picks the window when the viewport, the width or the output moves.
//! The clip, its mini terminal and the note are a [`Panel`], which a code
//! block's run output ([`super::run`]) draws too.
//!
//! DOM: `div.sf-ansi|sf-rows > [span.sf-rows-mark (rows)] +
//! div.sf-term-clip(.clamped.fade-top|fade-bottom) > div.tv-mini (the mini
//! terminal) + button.sf-ansi-more (ansi)`; a tail preview's
//! `button.sf-ansi-more.tail` comes before the clip instead.

use std::borrow::Cow;

use stencil_i18n::tr;
use stencil_math::{Size, Vec3};
use stencil_term::{Kind, Node};
use stencil_termview::mini::Mini;
use stencil_ui::{
	Document, EventKind, NodeId, Tag,
	css::{Length, Property as P},
};
use tern_icons::Icon;

use crate::{
	kinds::{chips, layout::Note},
	props::Props,
	view::{self, Cx, FitWhen, Mounted, Output, Pass, State},
};

/// Lines painted above and below the visible part.
const OVERSCAN: usize = 24;
/// Pre-rendered `rows` preserve the producer's terminal geometry.
const ROW_TAB_WIDTH: u8 = 8;
/// How close (px) to the bottom a scrolled block still counts as following.
const PIN_SLACK: f32 = 2.0;

/// A mini terminal in a clip, clamped to a preview of its lines with an
/// "N more lines" note (a tail preview's "N earlier lines"): an `ansi`
/// block's output, and a code block's run output ([`super::run`]).
///
/// DOM, appended to its parent: `div.sf-term-clip(.clamped.fade-top|
/// fade-bottom) > div.tv-mini`, then `button.sf-ansi-more` when it offers
/// one; a following panel's note (`.tail`) moves before the clip while it
/// shows. Its owner hooks the note's clicks ([`Panel::more`]) and has it fit
/// ([`Panel::fit`]) and paint ([`Panel::settle`]) after layout.
pub(crate) struct Panel {
	/// The mini terminal.
	pub mini:     Mini,
	/// `.sf-term-clip`: clamps the mini terminal to the preview.
	pub clip:     NodeId,
	/// "N more lines", when offered.
	pub more:     Option<NodeId>,
	/// Lines a clamped preview shows; `None`: every line.
	pub preview:  Option<usize>,
	/// The preview shows the last lines (the output's tail), else the first.
	pub follow:   bool,
	/// The most columns it wraps at; `None`: the clip's width.
	pub cap:      Option<u16>,
	/// Wraps at the clip's width (else its columns are set exactly, `rows`).
	pub wraps:    bool,
	/// The user expanded a clamped preview.
	pub expanded: bool,
	/// The note opens a folded disclosure around the block (its owner sets
	/// it before each fit): the preview holds and the note reads "Expand".
	pub opens:    bool,
	/// The user scrolled a following block that scrolls away from its tail.
	pub unpinned: bool,
	/// The note drawn and whether it sat over earlier lines.
	more_at:      Option<(Note, bool)>,
	/// Clip height, full height and tail offset last written by the fit.
	geometry:     Option<Vec3>,
}

impl Panel {
	/// Mounts an empty panel into `parent`, with an "N more lines" note
	/// when `more`; its output selects like the grid ([`Mini`]).
	pub fn mount(ui: &mut Document, parent: NodeId, more: bool, tab_width: u8) -> Self {
		let clip = ui.create(Tag::Div);
		ui.add_class(clip, "sf-term-clip");
		ui.append(parent, clip);
		let mini = Mini::mount(ui, clip, tab_width);
		let more = more.then(|| {
			let more = ui.create(Tag::Button);
			ui.add_class(more, "sf-ansi-more");
			ui.add_class(more, "sf-hidden");
			ui.append(parent, more);
			more
		});
		Self {
			mini,
			clip,
			more,
			preview: None,
			follow: false,
			cap: None,
			wraps: true,
			expanded: false,
			opens: false,
			unpinned: false,
			more_at: None,
			geometry: None,
		}
	}

	/// Draws the output in the terminal's `font`, `cell` and face `advance`
	/// (px, [`crate::Env::advance`]), undoing the region's `zoom`: the grid
	/// is the terminal's, in window px.
	pub fn look(&mut self, ui: &mut Document, (font, cell, advance): (f32, Size, f32), zoom: f32) {
		self.mini.set_cell(ui, font_px(font), cell, advance);
		ui.style(self.mini.root()).set(P::Zoom, zoom.recip());
	}

	/// Parses more output; `onlcr` turns bare `\n` into `\r\n`.
	pub fn feed(&mut self, bytes: &[u8], onlcr: bool) {
		if onlcr {
			self.mini.feed(&crlf(bytes));
		} else {
			self.mini.feed(bytes);
		}
	}

	/// Fits the columns to the clip's width and the clamp to the preview
	/// (`zoom`: the region's, [`State::css`]). Inside a disclosure the user
	/// `opened` the preview gives way: a preview applies while folded.
	/// Returns whether its geometry moved.
	pub fn fit(
		&mut self,
		ui: &mut Document,
		opened: bool,
		zoom: f32,
		tab_width: u8,
		source: &[u8],
	) -> bool {
		if self.wraps {
			let cols = self
				.mini
				.cols_for(ui.box_size(self.clip).w)
				.map_or_else(|| self.mini.cols(), |fits| self.cap.map_or(fits, |cap| fits.min(cap)));
			self
				.mini
				.fit(cols, tab_width, |mini| mini.feed(&crlf(source)));
		}
		let (lines, h) = (self.mini.lines(), self.mini.line_height());
		if h <= 0.0 {
			return false;
		}
		// The preview: which lines show and whether the note offers more.
		let clamp = self.preview.filter(|&n| lines > n && !opened);
		let (offset, shown) = match clamp {
			Some(n) if !self.expanded || self.opens => (if self.follow { lines - n } else { 0 }, n),
			_ => (0, lines),
		};
		let clamped = shown < lines;
		let (root, clip) = (self.mini.root(), self.clip);
		let was_clamped = ui.has_class(clip, "clamped");
		ui.toggle_class(clip, "clamped", clamped);
		ui.toggle_class(clip, "fade-top", clamped && self.follow);
		ui.toggle_class(clip, "fade-bottom", clamped && !self.follow);
		#[expect(clippy::cast_precision_loss, reason = "line counts far below 2^24")]
		let (total_h, shown_h, offset_h) = (lines as f32 * h, shown as f32 * h, offset as f32 * h);
		let geometry = Vec3::new(shown_h / zoom, total_h, 0.0 - offset_h);
		// Scrolling still repicks the painted window, but does not rewrite
		// the same geometry (or parse three inline declarations) on every fit.
		let moved = self.geometry != Some(geometry);
		if moved {
			// Glide only between two measured states, never from row zero
			// through the whole log on the first placement of a tail preview.
			ui.toggle_class(clip, "glide", self.geometry.is_some() && was_clamped != clamped);
			ui.style(clip).var("--sf-clip", Length::Px(geometry[0]));
			ui.style(root)
				.set(P::Height, geometry[1])
				.set(P::MarginTop, geometry[2]);
			self.geometry = Some(geometry);
		}
		if let Some(more) = self.more {
			let note = clamp.map(|n| {
				let offer = if self.opens {
					Note::Open
				} else if self.expanded {
					Note::Less
				} else {
					Note::More(lines - n)
				};
				(offer, self.follow)
			});
			if note != self.more_at {
				self.more_at = note;
				more_note(ui, more, note);
			}
			// A tail preview's note sits over the lines it leaves out.
			place_note(ui, clip, more, note.is_some_and(|(_, tail)| tail));
		}
		moved
	}

	/// Paints the lines of block `el` (which holds the panel) inside
	/// `visible` (px from `el`'s top; `None`: all of it), once the fits'
	/// geometry is laid out. A block that `scrolls` and follows its output
	/// stays at its tail unless the user scrolled away from it.
	pub fn settle(
		&mut self,
		ui: &mut Document,
		el: NodeId,
		visible: Option<(f32, f32)>,
		scrolls: bool,
	) {
		let (lines, h) = (self.mini.lines(), self.mini.line_height());
		if h <= 0.0 {
			return;
		}
		let (root, clip) = (self.mini.root(), self.clip);
		if scrolls && self.follow && !self.unpinned {
			let (client, total) = (ui.client_size(el).h, ui.scroll_size(el).h);
			ui.set_scroll(el, 0.0, (total - client).max(0.0));
		}
		// Intersect in the block's untransformed border-box space: ancestor
		// scale must not change which terminal rows are mounted.
		let root_y = ui.scrolled_offset_in(root, el)[1];
		let clip_y = ui.scrolled_offset_in(clip, el)[1];
		let mut lo = root_y.max(clip_y).max(0.0);
		let mut hi = (root_y + ui.box_size(root).h)
			.min(clip_y + ui.box_size(clip).h)
			.min(ui.box_size(el).h);
		if let Some((top, bottom)) = visible {
			lo = lo.max(top);
			hi = hi.min(bottom);
		}
		let (first, count) = window(lo - root_y, hi - root_y, h, lines, OVERSCAN);
		self.mini.show(ui, first, count, lines);
	}
}

/// A drawn `ansi` or `rows` block.
#[derive(Default)]
struct Term {
	/// The output.
	panel:  Option<Panel>,
	/// The folded disclosure the preview's button opens (last fit).
	fold:   Option<String>,
	/// The `fallback` marker (rows).
	mark:   Option<NodeId>,
	/// The text fed so far (ansi text, or rows lines joined).
	fed:    String,
	/// The line count the `rows` marker names.
	marked: usize,
}

/// Builds or patches an `ansi` or `rows` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let rows = node.kind() == Kind::Rows;
	if pass.first {
		build(cx, node.id(), m, rows);
	}
	let p = Props(node.props());
	let el = m.el;
	let t = m.state::<Term>();
	let Some(panel) = t.panel.as_mut() else {
		return;
	};
	panel.look(cx.ui, (cx.env.font, cx.env.cell, cx.env.advance), cx.st.zoom);
	if rows {
		let lines: Vec<&str> = p.arr("lines").iter().filter_map(|v| v.as_str()).collect();
		let cols = p
			.count("cols")
			.map_or(80, |c| u16::try_from(c.max(1)).unwrap_or(u16::MAX));
		panel
			.mini
			.fit(cols, ROW_TAB_WIDTH, |mini| mini.feed(t.fed.as_bytes()));
		refeed(panel, &mut t.fed, &lines.join("\r\n"), false);
		if let Some(mark) = t.mark
			&& t.marked != lines.len()
		{
			t.marked = lines.len();
			cx.ui
				.set_attr(mark, "title", tr!("term.fallback_rows", count = lines.len()));
			cx.ui
				.set_attr(mark, "aria-label", tr!("term.fallback_rows", count = lines.len()));
		}
	} else {
		refeed(panel, &mut t.fed, node.text(), true);
		panel.cap = p
			.count("cols")
			.map(|c| u16::try_from(c.max(1)).unwrap_or(u16::MAX));
		panel.follow = p.flag("follow");
		let preview = p
			.obj("preview")
			.and_then(|v| v.count("lines"))
			.filter(|&n| n > 0);
		if preview != panel.preview {
			panel.preview = preview;
			panel.expanded = false;
		}
		let scrolls = p.obj("max").is_some_and(|max| max.get("h").is_some());
		cx.ui.toggle_class(el, "scroll", scrolls);
	}
}

/// Mounts the clip, the mini terminal and the affordances, and hooks the
/// pointer.
fn build(cx: &mut Cx<'_>, id: &str, m: &mut Mounted, rows: bool) {
	let el = m.el;
	let ui = &mut *cx.ui;
	let mut t = Term::default();
	if rows {
		let mark = ui.create(Tag::Span);
		ui.add_class(mark, "sf-rows-mark");
		ui.append_text(mark, &tr!("term.fallback"));
		ui.append(el, mark);
		t.mark = Some(mark);
	}
	let mut panel = Panel::mount(
		ui,
		el,
		!rows,
		if rows {
			ROW_TAB_WIDTH
		} else {
			cx.env.tab_width
		},
	);
	panel.wraps = !rows;
	if let Some(more) = panel.more {
		let key = id.to_owned();
		cx.on(more, EventKind::Click, move |st: &mut State, ui, ev| {
			ev.stop();
			let Some(m) = st.nodes.get_mut(&key) else {
				return;
			};
			let t = m.state::<Term>();
			if let Some(fold) = t.fold.clone() {
				st.toggle(ui, &fold);
				return;
			}
			let Some(panel) = t.panel.as_mut() else {
				return;
			};
			panel.expanded = !panel.expanded;
			let open = panel.expanded;
			st.refit.push(key.clone());
			st.dirty = true;
			st.folded(ui, &key, open);
		});
		// The user scrolling a following block away from its tail stops
		// following; scrolling back to the bottom resumes. Any scroll
		// re-picks the painted window.
		let key = id.to_owned();
		cx.on(el, EventKind::Scroll, move |st: &mut State, ui, ev| {
			// Anchoring keeps content in place; it is not the user's scroll.
			if ev.anchored {
				return;
			}
			let Some(m) = st.nodes.get_mut(&key) else {
				return;
			};
			let Some(panel) = m.state::<Term>().panel.as_mut() else {
				return;
			};
			let (top, client, total) =
				(ui.node(el).scroll[1], ui.client_size(el).h, ui.scroll_size(el).h);
			panel.unpinned = top + client < total - PIN_SLACK;
			st.refit.push(key.clone());
			st.dirty = true;
		});
	}
	let key = id.to_owned();
	cx.on(el, EventKind::Click, move |st: &mut State, ui, ev| {
		if !st.link_mods(ev.mods) || view::click_selected(ui) {
			return;
		}
		let Some(panel) = st
			.nodes
			.get_mut(&key)
			.and_then(|m| m.state::<Term>().panel.as_ref())
		else {
			return;
		};
		let owner = panel.mini.root();
		if ui.closest(ev.target, ".tv-mini") != Some(owner) {
			return;
		}
		let Some(at) = ui.to_local(owner, ev.x, ev.y) else {
			return;
		};
		let raw = ui
			.parent(el)
			.filter(|&body| ui.has_class(body, "sf-block-body"))
			.and_then(|body| ui.parent(body))
			.filter(|&block| {
				ui.attr(block, "data-view")
					.and_then(|v| v.text())
					.as_deref()
					== Some("raw")
			});
		let (x, y) = (at[0], at[1]);
		let output = if let Some(url) = panel
			.mini
			.url_at(x, y)
			.filter(|url| url.hyperlink || raw.is_some())
		{
			Output::Open { target: url.url, mods: ev.mods }
		} else if let Some(block) = raw
			&& ev.clicks == 1
			&& let Some(paths) = panel.mini.paths_at(x, y, !ev.mods.primary)
		{
			let cwd = ui
				.attr(block, "data-cwd")
				.and_then(|v| v.text())
				.map(Cow::into_owned);
			Output::OpenOutputPath { cwd, paths, mods: ev.mods, owner }
		} else {
			return;
		};
		ev.stop();
		st.out.push(output);
	});
	t.panel = Some(panel);
	m.state = Some(Box::new(t));
	m.fit = Some(FitWhen { resize: true, scroll: true, ..FitWhen::default() });
}

/// Brings `panel` from the text in `fed` to `text`: only the tail when the
/// text grew, else from scratch. `onlcr` turns bare `\n` into `\r\n`.
fn refeed(panel: &mut Panel, fed: &mut String, text: &str, onlcr: bool) {
	if let Some(tail) = text.strip_prefix(fed.as_str()) {
		if !tail.is_empty() {
			panel.feed(tail.as_bytes(), onlcr);
			fed.push_str(tail);
		}
		return;
	}
	panel.mini.clear();
	panel.feed(text.as_bytes(), onlcr);
	text.clone_into(fed);
}

/// `bytes` with every `\n` preceded by `\r` (a pty's `onlcr`), borrowed when
/// they have none. A `\r\n` becomes `\r\r\n`, which draws the same.
pub fn crlf(bytes: &[u8]) -> Cow<'_, [u8]> {
	if !bytes.contains(&b'\n') {
		return Cow::Borrowed(bytes);
	}
	let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 16);
	for &b in bytes {
		if b == b'\n' {
			out.push(b'\r');
		}
		out.push(b);
	}
	Cow::Owned(out)
}

/// The terminal's font size as the whole pixels the grid painter takes.
const fn font_px(font: f32) -> u16 {
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 1..=512"
	)]
	let px = font.round().clamp(1.0, 512.0) as u16;
	px
}

/// Fits columns and preview height; [`settle`] paints the resulting viewport.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let opened = cx.opened(node);
	let fold = cx.folded(node);
	let zoom = cx.st.zoom;
	let t = m.state::<Term>();
	if let Some(panel) = t.panel.as_mut() {
		panel.opens = fold.is_some();
		panel.fit(cx.ui, opened, zoom, cx.env.tab_width, t.fed.as_bytes());
	}
	t.fold = fold;
}

/// Paints the output window after all sibling blocks applied their geometry.
pub fn settle(cx: &mut Cx<'_>, m: &mut Mounted) {
	let el = m.el;
	let visible = m.sight.map(|[top, bottom]| (top, bottom));
	let scrolls = cx.ui.has_class(el, "scroll");
	if let Some(panel) = m.state::<Term>().panel.as_mut() {
		panel.settle(cx.ui, el, visible, scrolls);
	}
}

/// Moves `more` right before `clip` (`above`) or right after it, when it is
/// not there already.
fn place_note(ui: &mut Document, clip: NodeId, more: NodeId, above: bool) {
	let Some(parent) = ui.parent(clip) else {
		return;
	};
	let kids = ui.children(parent);
	let Some(at) = kids.iter().position(|&k| k == clip) else {
		return;
	};
	if above {
		if at.checked_sub(1).and_then(|i| kids.get(i)) != Some(&more) {
			ui.insert_before(parent, more, Some(clip));
		}
	} else {
		let next = kids.get(at + 1).copied();
		if next != Some(more) {
			ui.insert_before(parent, more, next);
		}
	}
}

/// Draws the preview's button (`(note, tail)`; a tail preview's "N more
/// lines" reads "N earlier lines"), `None` hides it.
fn more_note(ui: &mut Document, more: NodeId, note: Option<(Note, bool)>) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum Part {
		Label,
		Chev,
	}
	let Some((note, tail)) = note else {
		ui.reconcile_children(
			more,
			std::iter::empty::<(NodeId, Part, ())>(),
			|_, _, _, ()| unreachable!(),
			|_, _, _, ()| {},
		);
		ui.add_class(more, "sf-hidden");
		return;
	};
	ui.remove_class(more, "sf-hidden");
	let label = match (note, tail) {
		(Note::Less, _) => tr!("term.show_less").into_owned(),
		(Note::Open, _) => tr!("term.expand").into_owned(),
		(Note::More(n), true) => tr!("term.earlier_lines", count = n),
		(Note::More(n), false) => tr!("term.more_lines", count = n),
	};
	let open = note == Note::Less;
	ui.reconcile_children(
		more,
		[(more, Part::Label, ()), (more, Part::Chev, ())],
		|doc, p, part, ()| match part {
			Part::Label => {
				let t = doc.create_text(&label);
				doc.append(p, t);
				t
			},
			Part::Chev => {
				let chev = chips::append_icon(doc, p, Icon::Chev);
				doc.add_class(chev, "chev");
				chev
			},
		},
		|doc, node, part, ()| {
			if matches!(part, Part::Label) {
				doc.set_text(node, &label);
			}
		},
	);
	ui.toggle_class(more, "open", open);
	ui.toggle_class(more, "tail", tail);
	ui.set_attr(
		more,
		"title",
		if open {
			tr!("term.collapse_the_output")
		} else {
			tr!("term.show_all_output")
		},
	);
	ui.set_attr(more, "aria-expanded", if open { "true" } else { "false" });
}

/// The `(first, count)` lines to paint for visible px `lo..hi`.
///
/// The output has `lines` lines of `line` px; the window is widened by
/// `overscan` lines each way and clamped to the output (nothing when it is not
/// visible at all).
pub fn window(lo: f32, hi: f32, line: f32, lines: usize, overscan: usize) -> (usize, usize) {
	if line <= 0.0 || hi <= lo || hi <= 0.0 {
		return (0, 0);
	}
	// `as` saturates: huge offsets land on `usize::MAX`, then clamp.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "non-negative, saturating"
	)]
	let at = |lines: f32| lines.max(0.0) as usize;
	let first = at((lo / line).floor()).saturating_sub(overscan).min(lines);
	let end = at((hi / line).ceil()).saturating_add(overscan).min(lines);
	(first, end.saturating_sub(first))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn crlf_adds_a_carriage_return_before_every_line_feed() {
		assert_eq!(&*crlf(b"a\nb\r\nc"), b"a\r\nb\r\r\nc");
		assert!(matches!(crlf(b"no newline"), Cow::Borrowed(_)));
	}

	#[test]
	fn window_covers_the_visible_lines_plus_overscan() {
		// Lines 10..20 visible (px 170..340 at 17px), 2 lines each way.
		assert_eq!(window(170.0, 340.0, 17.0, 100, 2), (8, 14));
		// A partly visible line counts.
		assert_eq!(window(175.0, 341.0, 17.0, 100, 0), (10, 11));
	}

	#[test]
	fn window_clamps_to_the_output_and_is_empty_when_hidden() {
		assert_eq!(window(-50.0, 1000.0, 10.0, 30, 5), (0, 30));
		assert_eq!(window(250.0, 400.0, 10.0, 30, 5), (20, 10));
		assert_eq!(window(100.0, 100.0, 10.0, 30, 5), (0, 0));
		assert_eq!(window(-80.0, -10.0, 10.0, 30, 5), (0, 0));
	}
}

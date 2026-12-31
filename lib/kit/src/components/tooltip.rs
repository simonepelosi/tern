//! Tooltips (`.tooltip`): the document's
//! [`InputState::tooltip`](stencil_ui::input::InputState::tooltip) drawn as a
//! small glass overlay under `<body>`, with the house `"Label  ⌘B"` shortcut
//! suffix as keycaps.
//!
//! Every app gets them without code: [`Chrome`](crate::chrome::Chrome), the
//! `stencil-window` extension every app registers, keeps one
//! [`TooltipLayer`] per document and calls [`TooltipLayer::sync`] after each
//! update. Apps only write `title` (or `aria-label` on icon-only controls).
//!
//! A `title` with line breaks becomes rows: the first line is the heading,
//! the rest dimmer detail (`"Context 11% used\n105K of 1M tokens"`). Each
//! line keeps its own shortcut suffix.
//!
//! A tooltip opens below its anchor, or above when that overflows. The
//! attribute `data-tip-side="above"|"below"` on the anchor or an ancestor
//! makes it prefer that side (it still flips when the side overflows and the
//! other does not): controls over a native web view keep their tooltips off
//! the page. A control inside a floating container (a `data-tip-clear`
//! ancestor such as a floating tool bar or a composer, or a `.pop`)
//! keeps the container clear as a whole: its tooltip sits above the
//! container's top edge when there is room, else below its bottom one,
//! aligned to the control and clamped to the window.
//!
//! A native web view draws above everything the document draws, so the
//! tooltip cuts through any page it lands on (a native-view hole,
//! `Document::set_native_hole`).

#[cfg(test)]
use stencil_math::Vec2;
use stencil_ui::{
	Document, ExitTransition, NodeId, RetainedComponent, Sheet, Tag,
	css::Property,
	gfx,
	input::Tooltip,
	sheet,
	top_layer::{Anchor, AnchorPlacement, AnchorSizing},
};

use super::popover::show_overlay;

/// The `data-component` identity of a mounted tooltip.
pub const TOOLTIP_HOST: &str = "kit-tooltip";

/// The [`TooltipNote`] component sheet (`:host`/`::part`).
pub const TOOLTIP_SHEET: Sheet = sheet!("../../styles/tooltip.css");

/// A tooltip's retained host: [`TOOLTIP_SHEET`] styles it
/// through its `data-component` identity.
struct TooltipNote;

impl RetainedComponent for TooltipNote {
	type Action = std::convert::Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((TOOLTIP_HOST, &TOOLTIP_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, (): ()) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.set_attr(root, "role", "tooltip");
		doc.append(parent, root);
		(root, ())
	}

	fn patch(_: &mut Document, _: NodeId, _: &mut (), (): ()) {}
}

/// Mounts a live tooltip whose placement and lifetime are owned by the caller.
pub fn mount_tooltip(doc: &mut Document, parent: NodeId, text: &str) -> NodeId {
	let node = tooltip_node(doc, parent);
	doc.set_attr(node, "aria-live", "polite");
	doc.append_text(node, text);
	node
}

/// Creates the shared accessible tooltip container.
fn tooltip_node(doc: &mut Document, parent: NodeId) -> NodeId {
	let node = doc.mount_component::<TooltipNote>(parent, ());
	show_overlay(
		doc,
		node,
		None,
		stencil_ui::top_layer::LayerTier::Tooltip,
		stencil_ui::top_layer::InputTrap::None,
	);
	node
}

/// Gap between the anchor (or the pointer) and the tooltip, CSS px.
const GAP: f32 = 6.0;
/// Closest the tooltip comes to a window edge, CSS px.
const EDGE: f32 = 8.0;
/// Height of the arrow cursor below its hot spot, CSS px (the tooltip stays
/// clear of it).
const CURSOR: f32 = 18.0;
/// Anchors taller than this place the tooltip by the pointer instead.
const TALL: f32 = 48.0;
/// Anchors wider than this center the tooltip on the pointer instead.
const WIDE: f32 = 160.0;
/// Tallest a tooltip gets, CSS px: 24 rows of one line.
const MAX_H: f32 = 442.0;
/// A tooltip up to this tall is never cut for room, CSS px (8 rows of one
/// line): beside a popover as tall as the window it covers some of it.
const MIN_H: f32 = 154.0;
/// Longest key of a shortcut after the two-space separator (longer = plain
/// text); a `+`-joined chord (`Ctrl+Shift+Enter`) counts each key.
const KEYS_MAX: usize = 12;

/// One run of a tooltip's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TooltipPart<'a> {
	/// Plain text.
	Text(&'a str),
	/// A shortcut, one entry per keycap.
	Keys(Vec<&'a str>),
}

/// The keycaps of a shortcut: leading modifier glyphs one each, then the
/// key (`⇧⌘Z` → `⇧ ⌘ Z`, `esc` → `esc`); `Ctrl+Shift+A` splits at `+`.
pub fn shortcut_keys(keys: &str) -> Vec<&str> {
	super::written_caps(keys)
}

/// Splits a tooltip into text and shortcuts by the house convention.
///
/// Each ` · `-separated clause may end in two spaces and a shortcut
/// (`"Commit  ⌘⏎ · Commit and push  ⇧⌘⏎"`). Clauses without one stay text
/// (joined with their separator); a "shortcut" with spaces, or with a key
/// longer than 12 characters, is text too.
pub fn tooltip_parts(text: &str) -> Vec<TooltipPart<'_>> {
	let mut parts = Vec::new();
	// Byte range of the text run being gathered.
	let mut run: Option<(usize, usize)> = None;
	let mut start = 0;
	for clause in text.split(" · ") {
		let end = start + clause.len();
		// Clauses after the first keep their `·` in the text run.
		let from = if start == 0 { 0 } else { start - "· ".len() };
		let keys = clause.rfind("  ").and_then(|at| {
			let keys = clause[at..].trim();
			let valid = !keys.is_empty()
				&& !keys.contains(char::is_whitespace)
				&& keys.split('+').all(|key| key.chars().count() <= KEYS_MAX);
			valid.then(|| (start + clause[..at].trim_end().len(), keys))
		});
		match keys {
			Some((label_end, keys)) => {
				let run_start = run.map_or(from, |(s, _)| s);
				if label_end > run_start {
					parts.push(TooltipPart::Text(text[run_start..label_end].trim_start()));
				}
				parts.push(TooltipPart::Keys(shortcut_keys(keys)));
				run = None;
			},
			None => run = Some((run.map_or(from, |(s, _)| s), end)),
		}
		start = end + " · ".len();
	}
	if let Some((s, e)) = run {
		let run = text[s..e].trim();
		if !run.is_empty() {
			parts.push(TooltipPart::Text(run));
		}
	}
	parts
}

/// The side a tooltip prefers (`data-tip-side`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
	/// Over the anchor.
	Above,
	/// Under the anchor and the cursor (the default).
	Below,
}

impl Side {
	/// The side `anchor` or its nearest ancestor with `data-tip-side` asks
	/// for; without one, above a floating container the anchor sits in
	/// (`in_bar`: the tip goes outside it, over its top edge, when there is
	/// room) and below otherwise.
	fn of(doc: &Document, anchor: NodeId, in_bar: bool) -> Self {
		let asked = doc
			.inclusive_ancestors(anchor)
			.find_map(|node| doc.attr(node, "data-tip-side"))
			.and_then(stencil_ui::AttrValue::text);
		match asked.as_deref() {
			Some("above") => Self::Above,
			Some("below") => Self::Below,
			_ if in_bar => Self::Above,
			_ => Self::Below,
		}
	}
}

/// What marks a floating container whose controls' tooltips open outside
/// it: an explicit `data-tip-clear` (a floating tool bar, a composer) or a
/// kit popover. A toolbar pinned to an edge is not one: its tips stay by
/// the button.
const FLOATING: &str = "[data-tip-clear], .pop";

/// `anchor` stretched over `bar`'s height, so a tooltip placed beside it
/// clears the bar.
fn band(anchor: gfx::Rect, bar: gfx::Rect) -> gfx::Rect {
	let top = anchor.y.min(bar.y);
	let bottom = (anchor.y + anchor.h).max(bar.y + bar.h);
	gfx::Rect { y: top, h: bottom - top, ..anchor }
}

/// Where a `size` tooltip for `tip` goes in a `viewport`: on its preferred
/// `side` of the anchor (below also clears the cursor), or on the other
/// when that side overflows and the other fits; centered on a small anchor or
/// else on the pointer; clamped inside the window. Returns the top-left
/// corner and whether it sits above.
///
/// `banded`: the rect is a floating container's band ([`band`]); the tip
/// clears all of it, so neither the tall-anchor rule (at the pointer) nor
/// the cursor's room applies.
fn attachment(tip: &Tooltip, side: Side, banded: bool) -> AnchorPlacement {
	let gfx::Rect { x, w, .. } = tip.rect;
	let cx = if w > WIDE { tip.pointer.x } else { x + w / 2.0 };
	let (top, bottom) = clear_of(tip, banded);
	let anchor = Anchor::Rect(stencil_ui::PxRect::new(gfx::Rect::new(cx, top, 0.0, bottom - top)));
	let prefer = match side {
		Side::Above => stencil_ui::placement::Side::Above,
		Side::Below => stencil_ui::placement::Side::Below,
	};
	AnchorPlacement { anchor, prefer, gap: GAP, margin: EDGE }
}

/// The top and bottom of what `tip` stays clear of ([`attachment`]).
fn clear_of(tip: &Tooltip, banded: bool) -> (f32, f32) {
	let (gfx::Rect { y, h, .. }, at) = (tip.rect, tip.pointer.y);
	if banded {
		(y, y + h)
	} else if h > TALL {
		(at, at + CURSOR)
	} else {
		(y.min(at), (y + h).max(at + CURSOR))
	}
}

/// The most height `tip` has on either side of its anchor in a window
/// `height` px tall, [`MIN_H`] at the tooltip's `zoom` at least where the
/// window has that.
fn room(tip: &Tooltip, banded: bool, height: f32, zoom: f32) -> f32 {
	let (top, bottom) = clear_of(tip, banded);
	let whole = 2.0f32.mul_add(-EDGE, height);
	(top.max(height - bottom) - GAP - EDGE).max((MIN_H * zoom).min(whole))
}

fn position(doc: &mut Document, node: NodeId, tip: &Tooltip, side: Side, banded: bool) {
	doc.observe_layer_anchor(node, |doc, node, p| {
		doc.toggle_class(node, "above", p.side == stencil_ui::placement::Side::Above)
	});
	doc.set_layer_anchor_sizing(
		node,
		Some(attachment(tip, side, banded)),
		AnchorSizing::Centered(stencil_ui::placement::Overflow::Prefer),
	);
}

#[cfg(test)]
fn place(tip: &Tooltip, side: Side, size: Vec2, viewport: Vec2, banded: bool) -> (Vec2, bool) {
	let mut doc = Document::new();
	doc.set_viewport(viewport.x, viewport.y, 1.0);
	let body = doc.body();
	let node = tooltip_node(&mut doc, body);
	doc.set_style(node, format!("position:fixed;width:{}px;height:{}px", size.x, size.y).as_str());
	position(&mut doc, node, tip, side, banded);
	doc.update(0.0);
	(doc.rect_now(node).raw().origin(), doc.has_class(node, "above"))
}

/// The overlay drawing a document's tooltip; one per document, owned by the
/// driver.
///
/// DOM: `<div class="tooltip [above]" role="tooltip" aria-hidden="true">
/// <span class="tt-lbl">New branch</span><span class="kbds"><span
/// class="kbd">⌘B</span></span></div>`, a
/// native-view hole (`Document::set_native_hole`); a
/// multi-line title adds `rows` and wraps each line's parts in a
/// `<div class="tt-row">`. It sits last under
/// `<body>`, `position:fixed` at the placed corner (`left`/`top`, written
/// over the overlay's `zoom` when an app's sheet gives it one). It arrives
/// with `popIn` and, while warm, moves to the next
/// anchor in place; one shown again after a gap, still warm, is `.warm` and
/// has no entrance, as it has no delay. Hidden, it leaves with the exit its
/// stylesheet gives `.closing` ([`Document::exit_then`]), then goes; one
/// shown again while it
/// leaves turns back at once. It is `aria-hidden` because the
/// anchor already carries the text as its accessible description.
#[derive(Debug, Default)]
pub struct TooltipLayer {
	/// The overlay element, while shown.
	node:  Option<NodeId>,
	/// The tooltip it draws.
	shown: Option<Tooltip>,
	/// The document's own answer
	/// ([`InputState::tooltip_warm`](stencil_ui::input::InputState::tooltip_warm))
	/// when it last showed nothing: whether the next tooltip comes at once.
	warm:  bool,
}

impl TooltipLayer {
	/// Brings the overlay in line with the document's tooltip: adds, refills
	/// and places, or removes it. Returns whether the document changed (the
	/// driver draws another frame).
	pub fn sync(&mut self, doc: &mut Document) -> bool {
		let tip = doc.input().tooltip();
		if tip.is_none() {
			self.warm = doc.input().tooltip_warm(doc.now);
		}
		if tip == self.shown.as_ref()
			&& self
				.node
				.is_none_or(|n| doc.contains(n) && doc.is_attached(n))
		{
			return false;
		}
		let tip = tip.cloned();
		self.show(doc, tip)
	}

	/// Draws `tip` (removes the overlay for `None`); returns true.
	fn show(&mut self, doc: &mut Document, tip: Option<Tooltip>) -> bool {
		let Some(tip) = tip else {
			self.shown = None;
			let Some(node) = self.node.filter(|&n| doc.contains(n)) else {
				self.node = None;
				return true;
			};
			// The inert exit must not keep a hole in the native page.
			doc.set_native_hole(node, false);
			doc.exit_node(node, ExitTransition::class("closing"));
			return true;
		};
		if let Some(node) = self.node.filter(|&n| doc.contains(n)) {
			doc.cancel_exit(node);
		}
		let live = self.node.filter(|&n| doc.contains(n) && doc.is_attached(n));
		let node = if let Some(node) = live {
			for child in doc.children(node).to_vec() {
				doc.remove(child);
			}
			node
		} else {
			let body = doc.body();
			let node = tooltip_node(doc, body);
			doc.add_class(node, "tooltip");
			doc.toggle_class(node, "warm", self.warm);
			doc.set_attr(node, "aria-hidden", "true");
			node
		};
		// Also restore the cutout when reversing a pending exit in place.
		doc.set_native_hole(node, true);
		fill(doc, node, &tip.text);
		// A control inside a floating container: the tip clears the whole
		// container (above it when there is room, else below), aligned to
		// the control and clamped to the window by `place`.
		let bar = doc
			.closest(tip.anchor, FLOATING)
			.filter(|&bar| bar != tip.anchor);
		let side = Side::of(doc, tip.anchor, bar.is_some());
		let mut at = tip.clone();
		if let Some(bar) = bar {
			at.rect = band(tip.rect, doc.rect_now(bar).raw());
		}
		let zoom = doc.current_zoom(node);
		let room = room(&at, bar.is_some(), doc.viewport.h, zoom);
		bound(doc, node, room.min(MAX_H * zoom));
		position(doc, node, &at, side, bar.is_some());
		self.node = Some(node);
		self.shown = Some(tip);
		true
	}
}

/// Fills the overlay with `text`'s labels and keycaps. Several non-blank
/// lines, or clauses that each carry a shortcut ([`rows`]), stack as
/// `.tt-row`s.
fn fill(doc: &mut Document, node: NodeId, text: &str) {
	let rows: Vec<_> = text
		.lines()
		.map(str::trim)
		.filter(|l| !l.is_empty())
		.flat_map(rows)
		.collect();
	let stacked = rows.len() > 1;
	doc.toggle_class(node, "rows", stacked);
	for parts in rows {
		let into = if stacked {
			let row = doc.create(Tag::Div);
			doc.add_class(row, "tt-row");
			doc.set_attr(row, "part", "row");
			doc.append(node, row);
			row
		} else {
			node
		};
		fill_parts(doc, into, parts);
	}
}

/// Cuts the filled overlay, as laid out, to at most `limit` px, whole lines,
/// one at least: the last one kept ends in "…". A tooltip that fits stays as
/// it is.
fn bound(doc: &mut Document, node: NodeId, limit: f32) {
	let layout = doc.node(node).layout();
	if layout.height <= limit {
		return;
	}
	let (top, bottom) = (layout.padding.top, limit - layout.padding.bottom);
	if !doc.has_class(node, "rows") {
		clamp(doc, node, bottom - top);
		return;
	}
	let rows = doc.children(node).to_vec();
	let over = rows
		.iter()
		.position(|&row| {
			let row = doc.node(row).layout();
			row.y + row.height > bottom
		})
		.unwrap_or(rows.len() - 1);
	// The row the limit falls in keeps the lines above it; with none there,
	// the row before is the last.
	let line = line_height(doc, rows[over]);
	let left = bottom - doc.node(rows[over]).layout().y;
	let (last, room) = if over > 0 && left < line {
		(over - 1, doc.box_size(rows[over - 1]).h)
	} else {
		(over, left.max(line))
	};
	// A last row shown whole says itself that more follows.
	if last + 1 < rows.len()
		&& doc.box_size(rows[last]).h <= room
		&& let Some(label) = labels(doc, rows[last]).last()
	{
		let text = doc.text_content(label);
		doc.set_text(label, &format!("{text}…"));
	}
	clamp(doc, rows[last], room);
	for &row in &rows[last + 1..] {
		doc.remove(row);
	}
}

/// The labels of `row`.
fn labels(doc: &Document, row: NodeId) -> impl Iterator<Item = NodeId> {
	doc.children(row)
		.iter()
		.copied()
		.filter(|&part| doc.has_class(part, "tt-lbl"))
}

/// The height of a line of `row`'s text, as laid out.
fn line_height(doc: &Document, row: NodeId) -> f32 {
	labels(doc, row)
		.find_map(|label| {
			let inline = doc.node(label).layout().inline.as_deref()?;
			Some(inline.paragraph.lines.first()?.height)
		})
		.unwrap_or_default()
}

/// Cuts `row`'s labels to the lines `height` px has room for, one at least.
fn clamp(doc: &mut Document, row: NodeId, height: f32) {
	let line = line_height(doc, row);
	if line <= 0.0 {
		return;
	}
	#[expect(clippy::cast_possible_truncation, reason = "a few lines")]
	let lines = ((height / line + 0.01) as i32).max(1);
	for part in doc.children(row).to_vec() {
		if doc.has_class(part, "tt-lbl") {
			doc.style(part).set(Property::LineClamp, lines);
		}
	}
}

/// `line`'s parts as rows: one row, or one per clause when two or more
/// clauses carry their own shortcut (`Commit  ⌘⏎ · Commit and push  ⇧⌘⏎`),
/// each clause's text losing its `·`.
fn rows(line: &str) -> Vec<Vec<TooltipPart<'_>>> {
	let parts = tooltip_parts(line);
	let shortcuts = parts.iter().filter(|p| matches!(p, TooltipPart::Keys(_)));
	if shortcuts.count() < 2 {
		return vec![parts];
	}
	let mut rows = Vec::new();
	let mut row = Vec::new();
	for part in parts {
		match part {
			TooltipPart::Text(text) => {
				row.push(TooltipPart::Text(text.trim_start_matches('·').trim_start()));
			},
			keys @ TooltipPart::Keys(_) => {
				row.push(keys);
				rows.push(std::mem::take(&mut row));
			},
		}
	}
	if !row.is_empty() {
		rows.push(row);
	}
	rows
}

/// Appends one row's labels and keycaps to `node`.
fn fill_parts(doc: &mut Document, node: NodeId, parts: Vec<TooltipPart<'_>>) {
	for part in parts {
		let span = doc.create(Tag::Span);
		match part {
			TooltipPart::Text(text) => {
				doc.add_class(span, "tt-lbl");
				doc.set_attr(span, "part", "label");
				doc.append_text(span, text);
			},
			TooltipPart::Keys(keys) => {
				doc.add_class(span, "kbds");
				super::kbd::fill(doc, span, &keys, false, false);
			},
		}
		doc.append(node, span);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parts(text: &str) -> Vec<TooltipPart<'_>> {
		tooltip_parts(text)
	}

	#[test]
	fn shortcut_suffix_becomes_keycaps() {
		use TooltipPart::{Keys, Text};
		assert_eq!(parts("New branch  ⌘B"), [Text("New branch"), Keys(vec!["⌘", "B"])]);
		assert_eq!(parts("Redo  ⇧⌘Z"), [Text("Redo"), Keys(vec!["⇧", "⌘", "Z"])]);
		assert_eq!(parts("Close  esc"), [Text("Close"), Keys(vec!["esc"])]);
		assert_eq!(parts("Preferences  ⌘,"), [Text("Preferences"), Keys(vec!["⌘", ","])]);
		assert_eq!(parts("Toggle sidebar  ["), [Text("Toggle sidebar"), Keys(vec!["["])]);
		assert_eq!(parts("Open  Ctrl+Shift+O"), [Text("Open"), Keys(vec!["Ctrl", "Shift", "O"])]);
		assert_eq!(parts("Commit and push  Ctrl+Shift+Enter"), [
			Text("Commit and push"),
			Keys(vec!["Ctrl", "Shift", "Enter"])
		]);
		assert_eq!(parts("Open  Ctrl+Thisisnotakey1"), [Text("Open  Ctrl+Thisisnotakey1")]);
		assert_eq!(parts("Zoom in  ⌘+"), [Text("Zoom in"), Keys(vec!["⌘", "+"])]);
		assert_eq!(parts("Zoom in  Ctrl++"), [Text("Zoom in"), Keys(vec!["Ctrl", "+"])]);
		assert_eq!(parts("Plain title"), [Text("Plain title")]);
		assert_eq!(parts("Two  spaced words"), [Text("Two  spaced words")], "not a key token");
	}

	#[test]
	fn each_clause_keeps_its_own_shortcut() {
		use TooltipPart::{Keys, Text};
		assert_eq!(parts("Commit  ⌘⏎ · Commit and push  ⇧⌘⏎"), [
			Text("Commit"),
			Keys(vec!["⌘", "⏎"]),
			Text("· Commit and push"),
			Keys(vec!["⇧", "⌘", "⏎"]),
		]);
		assert_eq!(parts("Branches · 12  1"), [Text("Branches · 12"), Keys(vec!["1"])]);
		assert_eq!(parts("Remotes · none"), [Text("Remotes · none")]);
	}

	#[test]
	fn clauses_with_their_own_shortcuts_stack_as_rows() {
		use TooltipPart::{Keys, Text};
		assert_eq!(rows("Commit  Ctrl+Enter · Commit and push  Ctrl+Shift+Enter"), [
			vec![Text("Commit"), Keys(vec!["Ctrl", "Enter"])],
			vec![Text("Commit and push"), Keys(vec!["Ctrl", "Shift", "Enter"])],
		]);
		assert_eq!(rows("Branches · 12  1"), [vec![Text("Branches · 12"), Keys(vec!["1"])]]);
		assert_eq!(rows("Remotes · none"), [vec![Text("Remotes · none")]]);
	}

	fn tip(rect: gfx::Rect, pointer: Vec2) -> Tooltip {
		Tooltip { text: String::new(), anchor: NodeId::default(), rect, pointer }
	}

	#[test]
	fn placement_flips_at_the_bottom_and_clamps_to_the_window() {
		let viewport = Vec2::new(800.0, 600.0);
		let button = gfx::Rect { x: 100.0, y: 14.0, w: 28.0, h: 28.0 };
		let (Vec2 { x, y }, above) = place(
			&tip(button, Vec2::new(114.0, 28.0)),
			Side::Below,
			Vec2::new(80.0, 24.0),
			viewport,
			false,
		);
		assert!(!above);
		assert_eq!(x, 74.0, "centered on the anchor");
		assert!(y >= 28.0 + CURSOR, "clear of the cursor");

		let low = gfx::Rect { x: 760.0, y: 570.0, w: 28.0, h: 24.0 };
		let (Vec2 { x, y }, above) = place(
			&tip(low, Vec2::new(774.0, 582.0)),
			Side::Below,
			Vec2::new(120.0, 24.0),
			viewport,
			false,
		);
		assert!(above, "no room below");
		assert_eq!(y, 570.0 - GAP - 24.0);
		assert_eq!(x, 800.0 - EDGE - 120.0, "clamped to the right edge");
	}

	#[test]
	fn tall_wide_anchors_place_by_the_pointer() {
		let row = gfx::Rect { x: 0.0, y: 100.0, w: 600.0, h: 300.0 };
		let (Vec2 { x, y }, above) = place(
			&tip(row, Vec2::new(300.0, 200.0)),
			Side::Below,
			Vec2::new(100.0, 24.0),
			Vec2::new(800.0, 600.0),
			false,
		);
		assert!(!above);
		assert_eq!(x, 250.0);
		assert_eq!(y, 200.0 + CURSOR + GAP);
	}

	#[test]
	fn a_banded_tip_clears_its_whole_container() {
		// A chip in an 88px composer, pointer in its middle: the tip sits
		// over the composer's top edge, not at the pointer inside it.
		let viewport = Vec2::new(800.0, 800.0);
		let chip = gfx::Rect { x: 300.0, y: 700.0, w: 60.0, h: 24.0 };
		let bar = gfx::Rect { x: 100.0, y: 656.0, w: 600.0, h: 88.0 };
		let at = tip(band(chip, bar), Vec2::new(330.0, 712.0));
		let (Vec2 { y, .. }, above) = place(&at, Side::Above, Vec2::new(80.0, 24.0), viewport, true);
		assert!(above);
		assert_eq!(y, 656.0 - GAP - 24.0);
	}

	/// A popover as tall as the window leaves no room beside it: an ordinary
	/// tooltip in it still shows whole, at the largest interface size too.
	#[test]
	fn a_short_tip_in_a_tall_container_is_not_cut() {
		for zoom in [1.0, 32.0 / 13.0] {
			let mut doc = Document::new();
			doc.set_viewport(400.0, 300.0, 1.0);
			let errors = doc.add_sheet("zoom", &format!("body > .tooltip {{ zoom: {zoom} }}"));
			assert!(errors.is_empty(), "{errors:?}");
			let (body, pop, button) = (doc.body(), doc.create(Tag::Div), doc.create(Tag::Button));
			doc.add_class(pop, "pop");
			doc.set_style(pop, "position:absolute;top:4px;width:300px;height:292px");
			doc.append(body, pop);
			doc.append(pop, button);
			doc.update(0.0);
			let at = doc.rect_now(button).raw();
			let mut layer = TooltipLayer::default();
			let text = String::from("Context 11% used\n105K of 1M tokens\nCache 80%");
			let tip = Tooltip { text, anchor: button, rect: at, pointer: at.center() };
			layer.show(&mut doc, Some(tip));
			let node = layer.node.expect("a tooltip");
			assert_eq!(doc.current_zoom(node), zoom);
			let shown = doc.text_content(node);
			assert_eq!(shown, "Context 11% used105K of 1M tokensCache 80%", "at zoom {zoom}");
		}
	}

	#[test]
	fn a_preferred_side_holds_until_it_overflows() {
		let viewport = Vec2::new(800.0, 600.0);
		let strip = gfx::Rect { x: 400.0, y: 300.0, w: 28.0, h: 28.0 };
		let (Vec2 { y, .. }, above) = place(
			&tip(strip, Vec2::new(414.0, 314.0)),
			Side::Above,
			Vec2::new(80.0, 24.0),
			viewport,
			false,
		);
		assert!(above, "room on both sides: the preferred one");
		assert_eq!(y, 300.0 - GAP - 24.0);

		let top = gfx::Rect { x: 400.0, y: 10.0, w: 28.0, h: 28.0 };
		let (Vec2 { y, .. }, above) = place(
			&tip(top, Vec2::new(414.0, 24.0)),
			Side::Above,
			Vec2::new(80.0, 24.0),
			viewport,
			false,
		);
		assert!(!above, "no room above: flips below");
		assert!(y >= 24.0 + CURSOR);
	}

	#[test]
	fn a_tooltip_over_a_bar_clears_the_whole_bar() {
		let viewport = Vec2::new(800.0, 600.0);
		let button = gfx::Rect { x: 400.0, y: 543.0, w: 34.0, h: 34.0 };
		let bar = gfx::Rect { x: 300.0, y: 536.0, w: 300.0, h: 48.0 };
		let (Vec2 { x, y }, above) = place(
			&tip(band(button, bar), Vec2::new(417.0, 560.0)),
			Side::Below,
			Vec2::new(80.0, 24.0),
			viewport,
			true,
		);
		assert!(above, "no room under the bar");
		assert_eq!(y, 536.0 - GAP - 24.0, "beyond the bar's rim");
		assert_eq!(x, 417.0 - 40.0, "still centered on the button");
	}

	#[test]
	fn the_side_comes_from_the_nearest_ancestor_asking() {
		let mut doc = Document::new();
		let strip = doc.create(Tag::Div);
		let button = doc.create(Tag::Button);
		doc.append(doc.body(), strip);
		doc.append(strip, button);
		assert_eq!(Side::of(&doc, button, false), Side::Below);
		doc.set_attr(strip, "data-tip-side", "above");
		assert_eq!(Side::of(&doc, button, false), Side::Above);
		doc.set_attr(button, "data-tip-side", "below");
		assert_eq!(Side::of(&doc, button, false), Side::Below, "the anchor's own wins");
	}

	#[test]
	fn a_tooltip_over_a_web_page_cuts_through_it() {
		use stencil_webview::WebDocument as _;
		let mut doc = Document::new();
		doc.set_viewport(400.0, 300.0, 1.0);
		let body = doc.body();
		doc.set_style(body, "margin:0");
		let page = doc.create(Tag::Div);
		doc.set_style(page, "width:400px;height:300px");
		doc.append(body, page);
		doc.embed_web(page, "https://example.com/");
		let button = gfx::Rect { x: 360.0, y: 8.0, w: 28.0, h: 28.0 };
		let tip = Tooltip {
			text:    String::from("Open in default browser"),
			anchor:  page,
			rect:    button,
			pointer: Vec2::new(374.0, 22.0),
		};
		let mut layer = TooltipLayer::default();
		assert!(layer.show(&mut doc, Some(tip.clone())));
		let (mut layers, mut holes): (_, Vec<stencil_ui::NativeHole>) = (Vec::new(), Vec::new());
		doc.web_layers(&mut layers, &mut holes);
		assert_eq!(layers[0].holes.len(), 1, "the page does not hide the tooltip");
		assert!(layer.show(&mut doc, None));
		doc.web_layers(&mut layers, &mut holes);
		assert!(layers[0].holes.is_empty(), "gone, it cuts nothing");
		assert!(layer.show(&mut doc, Some(tip)));
		doc.web_layers(&mut layers, &mut holes);
		assert_eq!(layers[0].holes.len(), 1, "reopening restores just one cutout");
	}
}

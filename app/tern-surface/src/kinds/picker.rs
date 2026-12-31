//! Pickers (`docs/src/elements/lists.md`): the data-first `picker` kind.
//!
//! The program sends the catalog (`items`), what to show in order
//! (`order`, with group headers), the selection, scopes, tabs, fact columns
//! and actions; this module draws the glass sheet the design calls for. The
//! node sits directly under `layer` and *is* the sheet (modal, over a dim
//! backdrop; `size:"screen"` fills the surface with no backdrop). Its
//! children are the preview, reconciled by the view into the preview slot.
//!
//! Keys stay the program's. The pointer sends:
//! - row click `select {item}`, a click on the selected (or just clicked) row
//!   `activate {item}`;
//! - scope/tab/strip chip `action {act:"scope"|"tab"|"strip", value}` (a scope
//!   bar's buttons too, and its pill's icon for the active scope), and the
//!   `level` slider's step `action {act:"level", value}`
//!   ([`super::picker_level`]);
//! - action bar button, head `esc` and confirm buttons `action {act:id}` (the
//!   backdrop and the head's esc send the action bound to `escape`, else
//!   `close`; `Keep` in a confirm strip sends `cancel`; the empty state's
//!   `Clear search` sends `clear`);
//! - in a narrow sheet the scopes fold into a head button whose menu answers
//!   `action {act:"scope", value}` (menu act `scope=<id>`);
//! - in a bar too narrow for its buttons the escape action folds into the
//!   head's esc, then secondary keycaps drop ([`Fold`]).
//!
//! Without a `title` the head is the icon and the search alone. An `md`
//! sheet with `anchor: "composer"` rises from the program's composer, drops
//! under it, or covers it when neither side has room; with `anchor: {caret}`
//! it sits by that editor's caret line (the fit places both, [`Rise`]);
//! `scopeStyle: "rail"` draws the scopes as an icon rail. `preview: "aside"`
//! takes the preview out of an anchored md sheet into a glass card of its
//! own beside it, on the side with more room, sharing its vertical edge; it
//! hides while that side is too narrow or there is nothing to show
//! ([`fit::Aside`]). `search: "bar"`
//! takes the search and the scopes out of an anchored sheet into a bar
//! between it and its anchor ([`bar`]). With `anchor: {caret, query}` the
//! bar is where the query is typed: `query` is the range of that editor's
//! text it stands for, which the editor then leaves, with its caret, out of
//! its drawing ([`view::elide`], `.sq-held`), and the pill draws the caret.
//! With `flow: "up"` (`.flow-up`) the list reads up from the bar and the
//! sheet rises unless a compact host seats the composer at the top. The
//! list reads mirrored: the first entry is the bottom row and each group's
//! header sits under its items, and rows coming into sight as typing
//! refines them fade up.
//!
//! `layout: "tiles"` draws the items left to right as tiles instead of the
//! list (`div.pk-tiles`), the lit one's (`selected`) or the hovered one's
//! short name and `detail` on a line under them (`div.pk-tdesc`); the fit
//! drops the labels for the short names (the first column's facts), then
//! those for the icons alone, while the tiles overflow ([`TileFace`]).
//!
//! Rows are virtualized: entries (items and group headers) have fixed
//! heights per layout and are the keyed items of an engine virtual container
//! (`div.pk-rows`; the fit mounts the rows it wants, in order),
//! one selection bar slides between rows, and the group of the first
//! visible row sticks to the top (in a list reading up, the group of the
//! last visible row to the bottom). Column heads ride on the first group
//! header and the sticky copy (their own `pk-colhead` row only when the list
//! opens without a group); the current item's check keeps a slot on every
//! row (`.has-cur`) so facts stay aligned.
//!
//! DOM: `div.sf-picker.sz-<size>.lay-<layout>[.pv-side|.pv-below|.pv-none|
//! .pv-aside][.aside-off][.narrow][.pv-hide][.has-cur][.no-title]
//! [.fold-esc][.fold-keys][.at-composer][.drop][.moored][.sc-rail][.sq-bar]
//! [.sq-held][.filtering][.flow-up] >
//! [div.pk-dim, div.pk-sheet(role=dialog) > [
//! div.pk-head > [span.pk-ic, div.pk-title, button.pk-scopebtn,
//! div.pk-search, span.pk-count, span.pk-hacts, button.pk-esc], div.pk-body >
//! [div.pk-scopes > div.kit-tabs(role=tablist), div.pk-center >
//! [div.pk-main > [div.pk-tabs > div.kit-tabs(role=tablist), div.pk-colhead,
//! div.pk-list > [div.pk-sticky,
//! div.pk-scroll > div.pk-rows(role=listbox) > [div.pk-selbar,
//! div.pk-confirm, div.pk-row…]], div.pk-tiles(role=listbox) >
//! div.pk-cell[.sel][.hot]…, div.pk-tdesc, div.pk-state], div.pk-pv >
//! [div.pk-pv-empty, div.pk-pv-slot]]], div.pk-strip, div.pk-level,
//! div.pk-bar]]`; with `search: "bar"` a `div.pk-sbar` follows the sheet
//! ([`bar`]); with `preview: "aside"` the `div.pk-pv[.aside-l]` does
//! (`.aside-l`: on the sheet's left).
//!
//! On a phone the sheet is a phone sheet ([`super::picker_phone`]: `.ph`,
//! a grabber first in `pk-sheet`, rows at touch heights, a tap applies),
//! but for the mention bar (`modal: false`, `search: "bar"`: omp's `@`, `^`
//! and `#`), which keeps the desktop's bar and list docked above the
//! composer at touch sizes (`.pk-tap`, [`Density::Tap`]). Either can set
//! `tap: "select"` to leave activation to an explicit action.

use std::{
	hash::{Hash, Hasher},
	ops::Range,
	time::Duration,
};

use serde_json::{Value, json};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_term::{Node, RevealAt};
use stencil_ui::{
	Document, Event, EventKind, NodeId, ScrollBehavior, Tag,
	css::{Length, Property as P, Transform},
	gfx,
	placement::{Side, place},
};
use tern_icons::Icon;

use crate::{
	Haptic,
	clock::{Format, Timer},
	icons,
	kinds::{chips, list, picker_level, picker_phone},
	props::Props,
	text::{self, Span},
	view::{self, Cx, FitWhen, MenuItem, Mounted, Output, Pass, State},
};

/// Group header height (px).
const GROUP_H: f32 = 32.0;
/// Group header height on a phone (px).
const GROUP_H_PHONE: f32 = 40.0;
/// A row's height in a phone's mention bar (px): a touch target.
const TAP_ROW_H: f32 = 44.0;
/// Group header height in a snug picker (px).
const GROUP_H_SNUG: f32 = 26.0;
/// How much a snug picker scales its sheet's contents (CSS `zoom` on the
/// sheet's parts): text and rows shrink together; the sheet keeps its box.
const SNUG_SCALE: f32 = 0.92;
/// Skeleton rows while loading.
const SKELETON_ROWS: usize = 8;
/// The longest list a `window` lays out (an entry per row): a longer
/// `size` from the program is cut there.
const WINDOW_MAX: usize = 1 << 20;
/// Maximum indent guides per tree row; each guide mounts a DOM node.
const TREE_DEPTH_MAX: usize = 32;
/// Rows that stagger in when the row set changes.
const STAGGER_MAX: usize = 8;
/// Sheet widths (px) below which the side preview moves below the list,
/// the preview hides, and the scopes fold into a head menu.
const PREVIEW_SIDE_MIN: f32 = 980.0;
const PREVIEW_MIN: f32 = 640.0;
/// Gap between a sheet rising from the composer and the composer (its inset
/// when it covers the composer), and the least room it keeps from the
/// layer's edges (px).
const RISE_GAP: f32 = 8.0;
/// How wide a sheet rising from the composer is, as a share of the
/// composer's width, and the least it takes (px).
const RISE_WIDTH: f32 = 2.0 / 3.0;
const RISE_MIN_W: f32 = 520.0;
/// The widest a sheet with a scope bar gets (px): it is as wide as the
/// composer up to here, so the bar's pill is a text field's length and both
/// line up with the field they complete.
const BAR_MAX_W: f32 = 820.0;
/// The tallest a sheet rising from the composer gets (px), as
/// `omp-pickers.css` caps it.
const RISE_MAX_H: f32 = 380.0;
/// The aside preview card (`preview: "aside"`, [`fit::Aside`]): its gap to
/// the sheet, the least and most width it takes of the room beside the
/// sheet (less room hides it), and the least height it keeps within the
/// room there (px).
const ASIDE_GAP: f32 = 10.0;
const ASIDE_MIN_W: f32 = 300.0;
const ASIDE_MAX_W: f32 = 480.0;
const ASIDE_MIN_H: f32 = 260.0;
/// How far under (or over) the caret's line a sheet anchored at the caret
/// sits, and how far left of the caret it starts, so its rows' text starts
/// near the token being typed (px).
const CARET_GAP: f32 = 4.0;
const CARET_INSET: f32 = 16.0;
/// The least height (px) a side of the composer must offer a sheet taller
/// than that before it covers the composer instead ([`Toward::Over`]): the
/// head, the footer and about five rows.
const RISE_MIN_H: f32 = 240.0;
const SCOPES_MIN: f32 = 760.0;
/// Room (px) the label keeps before fact columns start to hide.
const LABEL_MIN: f32 = 260.0;
/// Most room (px) the label keeps for a row whose label and tags need more
/// than [`LABEL_MIN`] ([`PickerState::lines`]): past it the columns stay
/// and tags that do not fit drop.
const LABEL_MAX: f32 = 400.0;
/// Width (px) a fact's 12px sans text takes per cell: a tabular figure's
/// advance, which bounds its letters too.
const FACT_CH: f32 = 7.3;
/// Widest (px) a `text` column grows to fit its values.
const TEXT_MAX: f32 = 320.0;
/// Gap (px) between fact columns (`.pk-facts`).
const FACT_GAP: f32 = 12.0;
/// Fact column slots in `omp-pickers.css`: cell class, hide class on the
/// picker, width on the sheet. Retained rows inherit each new fit.
const FACT_SLOTS: [(&str, &str, &str); 8] = [
	("c0", "h0", "--pk-w0"),
	("c1", "h1", "--pk-w1"),
	("c2", "h2", "--pk-w2"),
	("c3", "h3", "--pk-w3"),
	("c4", "h4", "--pk-w4"),
	("c5", "h5", "--pk-w5"),
	("c6", "h6", "--pk-w6"),
	("c7", "h7", "--pk-w7"),
];
const MAX_COLUMNS: usize = FACT_SLOTS.len();
/// omp's role of the preview section the program's keys walk while `focus`
/// is `preview` (its /copy block view, ↑/↓ after →), when the child says
/// nothing with `focused` ([`fit::focused_section`]).
const FOCUSED_SECTION: &str = "omp.picker.block.focused";

// ---------------------------------------------------------------- data

/// Row template (`layout`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Layout {
	#[default]
	Rows,
	Cards,
	Timeline,
	Tree,
	/// The items left to right as tiles, not rows (`div.pk-tiles`).
	Tiles,
}

impl Layout {
	const ALL: [Self; 5] = [Self::Rows, Self::Cards, Self::Timeline, Self::Tree, Self::Tiles];

	fn parse(s: Option<&str>) -> Self {
		match s {
			Some("cards") => Self::Cards,
			Some("timeline") => Self::Timeline,
			Some("tree") => Self::Tree,
			Some("tiles") => Self::Tiles,
			_ => Self::Rows,
		}
	}

	const fn class(self) -> &'static str {
		match self {
			Self::Rows => "rows",
			Self::Cards => "cards",
			Self::Timeline => "timeline",
			Self::Tree => "tree",
			Self::Tiles => "tiles",
		}
	}

	/// The height of an item row (px); on a `phone` 52 for one line, 64 for
	/// two (tags, facts or a detail under the label).
	fn row_h(self, item: Option<&Item>, density: Density) -> f32 {
		if density == Density::Touch {
			let two = self == Self::Cards
				|| item.is_some_and(|i| {
					!i.detail.is_empty()
						|| !i.facts.is_empty()
						|| !i.badges.is_empty()
						|| !i.chips.is_empty()
				});
			return if two { 64.0 } else { 52.0 };
		}
		let snug = density == Density::Snug;
		match self {
			Self::Rows | Self::Tiles if density == Density::Tap => TAP_ROW_H,
			// Tiles draw no rows: the hidden list keeps the rows' heights.
			Self::Rows | Self::Tiles if snug => 30.0,
			Self::Rows | Self::Tiles => 36.0,
			Self::Cards if snug => {
				if item.is_some_and(|i| i.detail.is_empty()) {
					34.0
				} else {
					54.0
				}
			},
			Self::Cards => 54.0,
			Self::Timeline => {
				if item.is_some_and(|i| i.node.as_deref() == Some("user")) {
					34.0
				} else {
					26.0
				}
			},
			Self::Tree => 24.0,
		}
	}
}

/// A fact column's `format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fmt {
	Text,
	Num,
	Price,
	Bar,
	Time,
	Elapsed,
	Dim,
}

impl Fmt {
	fn parse(s: Option<&str>) -> Self {
		match s {
			Some("num") => Self::Num,
			Some("price") => Self::Price,
			Some("bar") => Self::Bar,
			Some("time") => Self::Time,
			Some("elapsed") => Self::Elapsed,
			Some("dim") => Self::Dim,
			_ => Self::Text,
		}
	}

	const fn class(self) -> &'static str {
		match self {
			Self::Text => "f-text",
			Self::Num => "f-num",
			Self::Price => "f-price",
			Self::Bar => "f-bar",
			Self::Time => "f-time",
			Self::Elapsed => "f-elapsed",
			Self::Dim => "f-dim",
		}
	}

	/// Default width (px) of a column in this format.
	const fn width(self) -> f32 {
		match self {
			Self::Bar => 44.0,
			Self::Num | Self::Elapsed => 52.0,
			Self::Price => 76.0,
			Self::Time => 44.0,
			Self::Dim => 64.0,
			Self::Text => 96.0,
		}
	}
}

/// One `columns` entry.
#[derive(Clone, Debug, PartialEq)]
struct Column {
	id:       String,
	head:     String,
	fmt:      Fmt,
	priority: f64,
	/// Its width (px) by format and `min`; it hides rather than narrows
	/// past this.
	width:    f32,
	/// The width (px) its widest value and head take, up to [`TEXT_MAX`]
	/// for a `text` or `dim` column (`width` for others): the room it grows into
	/// while the label keeps [`LABEL_MIN`].
	natural:  f32,
}

/// The width (px) `s` takes as a fact.
#[expect(clippy::cast_precision_loss, reason = "a small cell count")]
fn fact_px(s: &str) -> f32 {
	stencil_textbuf::segment::width(s) as f32 * FACT_CH + 4.0
}

/// Sets each `text` column's [`Column::natural`] width from `items`' values.
fn measure_columns(columns: &mut [Column], items: &HashMap<String, Item>) {
	for col in columns {
		col.natural = col.width;
		// Words (`text`, and `dim` words in a quieter ink) grow to their
		// widest value; numbers and times keep their fixed width.
		if !matches!(col.fmt, Fmt::Text | Fmt::Dim) {
			continue;
		}
		let widest = items
			.values()
			.filter_map(|item| match item.fact(&col.id) {
				Some(Fact::Text(spans)) => Some(fact_px(&text::plain(spans))),
				_ => None,
			})
			.fold(fact_px(&col.head), f32::max);
		col.natural = widest.min(TEXT_MAX).max(col.width);
	}
}

/// The width (px) of each column in a list `list_w` wide and the columns to
/// hide (bit per index): `text` columns grow toward their natural width
/// while the label keeps `label` px, sharing what room there is, and the
/// lowest-priority columns hide while even their base widths leave it less.
fn fit_columns(columns: &[Column], list_w: f32, label: f32) -> (Vec<f32>, u32) {
	let mut order: Vec<usize> = (0..columns.len()).collect();
	order.sort_by(|&a, &b| columns[a].priority.total_cmp(&columns[b].priority));
	let mut order = order.into_iter();
	let room = list_w - label;
	let mut hidden = 0_u32;
	loop {
		let shown = columns
			.iter()
			.enumerate()
			.filter(|(i, _)| hidden & (1 << i) == 0)
			.map(|(_, c)| c);
		let (base, natural) =
			shown.fold((0.0, 0.0), |(b, n), c| (b + c.width + FACT_GAP, n + c.natural + FACT_GAP));
		if list_w <= 0.0 || natural <= room {
			return (columns.iter().map(|c| c.natural).collect(), hidden);
		}
		if base <= room {
			let share = (room - base) / (natural - base);
			let widths = columns
				.iter()
				.map(|c| c.width + (c.natural - c.width) * share)
				.collect();
			return (widths, hidden);
		}
		match order.next() {
			Some(i) => hidden |= 1 << i,
			None => return (columns.iter().map(|c| c.width).collect(), hidden),
		}
	}
}

/// The room (the rows' CSS px) row `row` of a list `list_w` layout px wide
/// at rows' zoom `kz` asks [`fit_columns`] to keep beside its fact columns
/// so its label and every tag show whole; `None` for a row without tags.
/// The tags' strip gives way to the label by dropping whole tags (see
/// `.pk-tags`), so without this room a row with a longer label loses the
/// model chip its neighbours show.
fn line_need(ui: &Document, row: NodeId, list_w: f32, kz: f32) -> Option<f32> {
	let parts = ui.children(row);
	let txt = parts.iter().copied().find(|&c| ui.has_class(c, "pk-txt"))?;
	let l1 = ui
		.children(txt)
		.first()
		.copied()
		.filter(|&c| ui.has_class(c, "pk-l1"))?;
	let tags = ui
		.children(l1)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "pk-tags"))?;
	let kids = ui.children(tags);
	let &first = kids.first()?;
	// The gap between tags: as laid out between two on one line, else as
	// the sheet gives it (scaled like the layout).
	let gap = kids
		.array_windows()
		.find_map(|&[a, b]| {
			let (Vec2 { x: ax, y: ay }, Vec2 { x: bx, y: by }) =
				(ui.offset_in(a, tags), ui.offset_in(b, tags));
			((ay - by).abs() < 0.5).then(|| bx - ax - ui.box_size(a).w)
		})
		.unwrap_or_else(|| ui.node(tags).style().computed.px(P::ColumnGap, 0.0) * kz);
	// The first tag's lead (the strip's zero-width `::before` and the gap
	// after it) when it still sits on the shown line.
	let at = ui.offset_in(first, tags);
	let (lead, top) = (at.x, at.y);
	let lead = if top < 0.5 { lead } else { 0.0 };
	#[expect(clippy::cast_precision_loss, reason = "a handful of tags")]
	let strip =
		lead + kids.iter().map(|&k| ui.box_size(k).w).sum::<f32>() + gap * (kids.len() - 1) as f32;
	// The label and what parts it from the strip, as laid out now.
	let line = ui.offset_in(tags, l1)[0] + strip;
	let facts = parts
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "pk-facts"))
		.map_or(0.0, |f| ui.box_size(f).w);
	// What the row takes besides its text and facts (padding, lead, gaps),
	// less the gap `fit_columns` counts after the last column.
	let chrome = list_w - ui.box_size(txt).w - facts;
	Some((chrome + line) / kz - FACT_GAP)
}

/// A fact value.
#[derive(Clone, Debug, PartialEq)]
enum Fact {
	Text(Vec<Span>),
	Num(f64),
}

/// A role-style chip after the label.
#[derive(Clone, Debug, PartialEq)]
struct Chip {
	text: String,
	on:   bool,
	auto: bool,
	dot:  Option<String>,
}

/// One `TspPickerItem`.
#[derive(Clone, Debug, Default, PartialEq)]
struct Item {
	label:    Vec<Span>,
	detail:   Vec<Span>,
	icon:     Option<Icon>,
	mark:     Option<Mark>,
	dot:      Option<String>,
	mono:     bool,
	facts:    Vec<(String, Fact)>,
	badges:   Vec<(String, Option<String>, Option<String>)>,
	chips:    Vec<Chip>,
	tone:     Option<String>,
	disabled: Option<String>,
	hits:     Vec<(usize, usize)>,
	node:     Option<String>,
	depth:    usize,
	open:     Option<bool>,
	title:    Option<String>,
	/// Document time (ms) it arrived: its running `elapsed` facts count on
	/// from there.
	at:       f64,
}

/// A known tone name, if `v` is one.
fn tone(v: Option<&Value>) -> Option<String> {
	v.and_then(Value::as_str)
		.filter(|t| crate::tokens::TONES.contains(t))
		.map(str::to_owned)
}

/// `disabled`: `true` or a reason; `Some("")` for a bare `true`.
pub(crate) fn disabled(v: Option<&Value>) -> Option<String> {
	match v? {
		Value::Bool(true) => Some(String::new()),
		Value::String(s) => Some(s.clone()),
		_ => None,
	}
}

/// `[from, to)` pairs of a `hits` array.
fn ranges(v: Option<&Value>) -> Vec<(usize, usize)> {
	let Some(arr) = v.and_then(Value::as_array) else {
		return Vec::new();
	};
	arr.iter()
		.filter_map(|r| {
			let r = r.as_array()?;
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				reason = "UTF-16 offsets"
			)]
			let at = |i: usize| {
				r.get(i)
					.and_then(Value::as_f64)
					.filter(|v| *v >= 0.0)
					.map(|v| v as usize)
			};
			Some((at(0)?, at(1)?))
		})
		.collect()
}

/// A `{text, seed?, icon?}` mark: a provider's or person's avatar.
#[derive(Clone, Debug, PartialEq)]
struct Mark {
	/// Initials: its first two non-space chars.
	text: String,
	/// Picks the initials' gradient (default `text`).
	seed: String,
	/// Drawn instead of the initials (a provider's logo) when Tern has it.
	icon: Option<Icon>,
}

/// The mark `v` describes, if it has a `text`.
fn mark(v: Option<&Value>) -> Option<Mark> {
	let o = Props(v?.as_object()?);
	let text = o.str("text")?.to_owned();
	let seed = o.str("seed").map_or_else(|| text.clone(), str::to_owned);
	let icon = o.str("icon").and_then(icons::named);
	Some(Mark { text, seed, icon })
}

impl Item {
	/// Reads item `v`, arriving at document time `at` (ms).
	fn read(v: &Value, at: f64) -> Option<(String, Self)> {
		let o = v.as_object()?;
		let p = Props(o);
		let id = p.str("id")?.to_owned();
		let icon = p
			.str("icon")
			.and_then(icons::named)
			.or_else(|| p.str("role").and_then(icons::for_role));
		// omp names a model's provider twice (`meta: "anthropic"`, `right:
		// "Anthropic"`): the row shows it once.
		let label_text = text::plain(&p.text("label"));
		let facts = p.obj("facts").map_or_default(|f| {
			let right = f.str("right");
			f.0.iter()
				.filter(|(k, v)| {
					k.as_str() != "meta"
						|| v.as_str().is_none_or(|m| {
							!right.is_some_and(|r| r.eq_ignore_ascii_case(m))
								&& !label_text.eq_ignore_ascii_case(m)
						})
				})
				.map(|(k, v)| {
					(
						k.clone(),
						v.as_f64()
							.map_or_else(|| Fact::Text(Span::parse(v)), Fact::Num),
					)
				})
				.collect()
		});
		let badges = p
			.arr("badges")
			.iter()
			.filter_map(|b| {
				let b = Props(b.as_object()?);
				Some((
					sentence_case(b.str("text")?),
					tone(b.get("tone")),
					b.str("title").map(str::to_owned),
				))
			})
			.collect();
		let chips = p
			.arr("chips")
			.iter()
			.filter_map(|c| {
				let c = Props(c.as_object()?);
				Some(Chip {
					text: c.str("text")?.to_owned(),
					on:   c.flag("on"),
					auto: c.flag("auto"),
					dot:  c.str("dot").map(str::to_owned),
				})
			})
			.collect();
		let (label, detail) = sentence_label(p.text("label"), p.text("detail"));
		Some((id, Self {
			label,
			detail,
			icon,
			mark: mark(p.get("mark")),
			dot: tone(p.get("dot")),
			mono: p.flag("mono"),
			facts,
			badges,
			chips,
			tone: p.tone().map(str::to_owned),
			disabled: disabled(p.get("disabled")),
			hits: ranges(p.get("hits")),
			node: p.str("node").map(str::to_owned),
			depth: p.count("depth").unwrap_or(0),
			open: p.bool("open"),
			title: p.str("title").map(str::to_owned),
			at,
		}))
	}

	fn fact(&self, col: &str) -> Option<&Fact> {
		self.facts.iter().find(|(k, _)| k == col).map(|(_, v)| v)
	}
}

/// An ALL CAPS id label (`DEFAULT`) in sentence case: when the detail
/// repeats it (`Default`), the detail becomes the label and the row says
/// it once; otherwise the label alone reads `Default`. Same length, so
/// match ranges hold.
fn sentence_label(label: Vec<Span>, detail: Vec<Span>) -> (Vec<Span>, Vec<Span>) {
	let l = text::plain(&label);
	if sentence_case(&l) == l {
		return (label, detail);
	}
	if text::plain(&detail).eq_ignore_ascii_case(&l) {
		return (detail, Vec::new());
	}
	(vec![Span::plain(&sentence_case(&l))], detail)
}

/// An ALL CAPS word (`TASK`, `DEFAULT`) in sentence case (`Task`); other
/// text as it is.
fn sentence_case(s: &str) -> String {
	let caps = s.chars().count() >= 4
		&& s.chars().any(|c| c.is_ascii_uppercase())
		&& s
			.chars()
			.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
	if !caps {
		return s.to_owned();
	}
	let mut out = s.to_ascii_lowercase();
	if let Some(first) = out.get_mut(..1) {
		first.make_ascii_uppercase();
	}
	out
}

/// One shown row: an item, a group header, or the placeholder of an entry
/// outside the program's `window`.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
	Group { label: Vec<Span>, count: Option<u64> },
	Item(String),
	Pending,
}

impl Entry {
	const fn is_group(&self) -> bool {
		matches!(self, Self::Group { .. })
	}
}

/// Whether `new` only moves the window `old` showed of one list: as long,
/// and every entry loaded in both the same item.
fn window_moved(old: &[Entry], new: &[Entry]) -> bool {
	old.len() == new.len()
		&& old.iter().zip(new).all(|pair| match pair {
			(Entry::Item(a), Entry::Item(b)) => a == b,
			_ => true,
		})
}

// ---------------------------------------------------------------- state

/// The sheet's fixed elements.
#[derive(Clone, Copy, Debug)]
struct Dom {
	dim:      NodeId,
	sheet:    NodeId,
	icon:     NodeId,
	title:    NodeId,
	scopebtn: NodeId,
	search:   NodeId,
	count:    NodeId,
	/// The head's icon actions (`head: true`), before `esc`.
	hacts:    NodeId,
	esc:      NodeId,
	scopes:   NodeId,
	tabs:     NodeId,
	colhead:  NodeId,
	list:     NodeId,
	sticky:   NodeId,
	scroll:   NodeId,
	/// The virtual container of the rows.
	rows:     NodeId,
	selbar:   NodeId,
	confirm:  NodeId,
	state:    NodeId,
	/// The list's and the preview's row, which the preview leaves for the
	/// aside card.
	center:   NodeId,
	pv:       NodeId,
	pv_empty: NodeId,
	pv_slot:  NodeId,
	/// The tiles of `layout: "tiles"`, and the line under them.
	tiles:    NodeId,
	tdesc:    NodeId,
	strip:    NodeId,
	bar:      NodeId,
}

/// A mounted row element, bound to its entry's key ([`entry_key`]).
struct DrawnRow {
	el:         NodeId,
	/// What it shows; `None` until drawn.
	shown:      Option<Shown>,
	sel:        bool,
	/// Fact columns (bit per index) whose running `elapsed` timer ticks in
	/// `State::timers` ([`timer_key`]).
	timed:      u8,
	/// Whether the row last drew a second-line detail (gates the one-shot reveal
	/// animation).
	has_detail: bool,
	/// The row set generation it was last drawn in: a new set's rows
	/// stagger in even where they show what they showed.
	drawn_at:   u64,
}

/// Mounted `elapsed` timers (`State::timers`).
type Timers = HashMap<String, (NodeId, Timer)>;

/// What a mounted row shows: it is drawn again only when this changes,
/// so data elsewhere in the list leaves it (and its running meters and
/// timers) alone.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
	entry:  Entry,
	/// The entry's item, its arrival time kept only while an `elapsed`
	/// column counts on from it.
	item:   Option<Item>,
	/// The query's hits in it, when the program sent them apart.
	hits:   Option<Vec<(usize, usize)>>,
	cur:    bool,
	/// [`PickerState::look`].
	look:   u64,
	/// It carries the column heads (the first group header).
	heads:  bool,
	/// Its height (CSS px bits).
	height: u32,
}

/// The `State::timers` key of the `elapsed` fact in column `col` of the
/// row of the entry keyed `key` ([`entry_key`]) of picker `id`.
fn timer_key(id: &str, key: u64, col: usize) -> String {
	format!("{id}\u{1f}pk{key:x}.{col}")
}

/// Stops the timers in `timed` of the row columns of the entry keyed `key`.
fn stop_timers(timers: &mut Timers, id: &str, key: u64, timed: u8) {
	for col in (0..MAX_COLUMNS).filter(|&c| timed & (1 << c) != 0) {
		timers.remove(&timer_key(id, key, col));
	}
}

/// How tall entries run: the desktop's, snug (`density: "snug"`), or a
/// phone's touch heights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Density {
	Regular,
	Snug,
	/// A phone sheet's rows ([`Layout::row_h`]).
	Touch,
	/// A phone's mention bar: the desktop's one-line rows at a touch height
	/// ([`TAP_ROW_H`]).
	Tap,
}

impl Density {
	/// A group header's height (px).
	const fn group_h(self) -> f32 {
		match self {
			Self::Regular | Self::Tap => GROUP_H,
			Self::Snug => GROUP_H_SNUG,
			Self::Touch => GROUP_H_PHONE,
		}
	}
}

/// The height of entry `e` (the region's CSS px, which its zoom
/// multiplies) at `density`; a placeholder's is `pend_h`.
fn entry_h(
	layout: Layout,
	items: &HashMap<String, Item>,
	e: &Entry,
	density: Density,
	pend_h: f32,
) -> f32 {
	match e {
		Entry::Group { .. } => density.group_h(),
		Entry::Item(id) => layout.row_h(items.get(id), density),
		Entry::Pending => pend_h,
	}
}

/// The virtual-container key of entry `e` at index `i`: an item by its id,
/// a group header or a placeholder by its place.
fn entry_key(e: &Entry, i: usize) -> u64 {
	let mut h = stencil_hash::hasher();
	match e {
		Entry::Item(id) => (0u8, id).hash(&mut h),
		Entry::Group { .. } => (1u8, i).hash(&mut h),
		Entry::Pending => (2u8, i).hash(&mut h),
	}
	h.finish()
}

/// Whether the picker is modal (`modal != false`).
pub fn is_modal(m: &Mounted) -> bool {
	m.get::<PickerState>().is_none_or(|ps| !ps.modeless)
}

/// Whether the program takes text for the picker's search, even before
/// the first character. A confirmation or a pushed role page takes over.
pub fn searching(ui: &Document, m: &Mounted) -> bool {
	m.get::<PickerState>()
		.is_some_and(|ps| ps.query.is_some() && !ps.confirm)
		&& !ui.has_class(m.el, "sq-none")
		&& !ui.has_class(m.el, "ph-page")
}

/// The program's query in picker `m`, when it has a non-empty one: what
/// select all (⌘A, Ctrl+A) takes ([`select_all`]).
pub fn query(m: &Mounted) -> Option<&str> {
	m.get::<PickerState>()
		.and_then(|ps| ps.query.as_ref())
		.map(|(q, _)| q.as_str())
		.filter(|q| !q.is_empty())
}

/// Whether picker `m`'s query is selected whole ([`select_all`]).
pub fn selected(m: &Mounted) -> bool {
	m.get::<PickerState>().is_some_and(|ps| ps.all)
}

/// Selects (`all`) or deselects picker `m`'s whole query and patches its
/// search line in place (`render::draw_search`); false when it has no
/// query to select or nothing changed.
///
/// The program keeps the query: the host turns what replaces the
/// selection into its `clear` action ([`crate::View::edit`]).
pub fn select_all(ui: &mut Document, m: &mut Mounted, all: bool) -> bool {
	if m.get::<PickerState>().is_none() {
		return false;
	}
	let ps = m.state::<PickerState>();
	let Some(dom) = ps.dom else {
		return false;
	};
	let Some((q, cursor)) = ps.query.clone() else {
		return false;
	};
	if ps.all == all || q.is_empty() {
		return false;
	}
	ps.all = all;
	render::draw_search(ui, dom, ps, &q, cursor, all, "");
	true
}

/// A drawn picker.
#[derive(Default)]
struct PickerState {
	/// The node's id, which keys its rows' timers.
	id:           String,
	dom:          Option<Dom>,
	/// Last drawn value of each prop group (skip rebuilds when equal).
	drawn:        HashMap<&'static str, Value>,
	items:        HashMap<String, Item>,
	entries:      Vec<Entry>,
	/// An actual header to measure when budgeting one sticky group in a short
	/// list.
	first_group:  Option<usize>,
	/// `entries` is the whole list of which the program sent a `window`:
	/// the entries it lacks are [`Entry::Pending`].
	windowed:     bool,
	/// A placeholder's height (CSS px): the first loaded item's, else an
	/// item's without a detail line.
	pend_h:       f32,
	/// The last `range` request, until the program supplies all its rows.
	asked:        Option<Range<usize>>,
	hits:         HashMap<String, Vec<(usize, usize)>>,
	columns:      Vec<Column>,
	/// Some column has a head label.
	heads:        bool,
	/// The search sits in the list's top row with the column heads
	/// (`search: "list"`): no head row.
	inline:       bool,
	/// Rows run snug (`density: "snug"`).
	snug:         bool,
	/// The search and head actions sit where `inline` puts them.
	homed:        bool,
	layout:       Layout,
	selected:     Option<String>,
	/// Where the selection bar was put (top, height), until the next render
	/// ([`render::place_selbar`]).
	selbar_at:    Option<(f32, f32)>,
	/// The row clicked last (a second click activates before the program
	/// answers with `selected`).
	clicked:      Option<String>,
	current:      HashSet<String>,
	confirm:      bool,
	generation:   u64,
	/// The row set changed: rows drawn this generation stagger in (in a
	/// list reading up, those not in sight before fade up instead).
	arrive:       bool,
	/// The entries drawn in the previous generation, and in this one so far:
	/// a list reading up fades in only the rows that were not in sight.
	seen:         Vec<Entry>,
	showing:      Vec<Entry>,
	/// The mounted rows by their entry's key ([`entry_key`]): the rows
	/// container binds them ([`stencil_ui::Document::bind_item_rows`]), so
	/// a row follows its entry through moves and keeps its element.
	rows:         HashMap<u64, DrawnRow>,
	/// The entries the rows container wanted at the last fill.
	window:       Range<usize>,
	/// The generation [`Self::showing`] collects.
	showing_at:   u64,
	/// Rows have shown since the list was last empty (later rows do not
	/// replay their meters growing in).
	shown:        bool,
	/// Scroll the selection into view on the next fit.
	reveal:       bool,
	/// Scroll the active scope into view in its column on the next fit
	/// that shows the column.
	reveal_scope: bool,
	/// Scroll the active tab into view in its (redrawn) chip row on the
	/// next fit that shows the row.
	reveal_tab:   bool,
	/// The preview section last scrolled into view as the keys' focus.
	pv_focus:     Option<NodeId>,
	/// Scopes for the narrow head menu: `(id, label)`.
	scopes:       Vec<(String, String)>,
	/// Hidden fact columns (bit per column index).
	hidden:       u32,
	/// Fact column widths drawn (`--pk-w<i>` on the sheet).
	fact_w:       Vec<f32>,
	/// Room (the rows' CSS px) each item's label line asked of the fact
	/// columns when its row was last mounted ([`line_need`]): the label
	/// keeps the most of them (up to [`LABEL_MAX`]), so the lowest-priority
	/// columns hide before a longer label pushes its row's tags out. Rows
	/// scrolled away keep theirs: columns do not come and go with the scroll.
	lines:        HashMap<String, f32>,
	/// Width classes drawn: (narrow, preview below, preview hidden).
	widths:       (bool, bool, bool),
	/// The side preview was asked for.
	pv_side:      bool,
	/// The preview is a card beside the anchored sheet (`preview: "aside"`).
	aside:        bool,
	/// Where the fit last put the aside card; `None` while it hides.
	aside_at:     Option<fit::Aside>,
	/// How far the action bar is folded to fit.
	fold:         Fold,
	/// Width (px) the bar's buttons took at each fold level they overflowed
	/// ([`Fold::None`], [`Fold::Esc`]): it unfolds once that much is back.
	fold_need:    [f32; 2],
	/// An md sheet's height (`--pk-fit`, the region's CSS px): its chrome
	/// and rows when anchored to the composer, [`hold_h`](Self::hold_h)
	/// otherwise; 0 until the first fit.
	fit_h:        f32,
	/// The result viewport limit used for this fit, if this is a short anchored
	/// sheet.
	popup_rows:   Option<u8>,
	/// The tallest height an md sheet's chrome and rows asked for while a
	/// query, another scope or tab or a slider that came or went changed them
	/// (what they ask for now otherwise): a centered sheet keeps it, an
	/// anchored one is placed for it, so shrinking never moves it to the
	/// composer's other side. An anchored sheet's leaves out a slider that
	/// came later ([`level_held`](Self::level_held)). 0 to measure anew.
	hold_h:       f32,
	/// The level slider showed when the sheet opened, or when its anchor or
	/// row budget last changed: [`hold_h`](Self::hold_h) counts it. One that
	/// comes later must not move the sheet to the composer's other side.
	level_held:   bool,
	/// A query is narrowing the rows ([`hold_h`](Self::hold_h)).
	filtering:    bool,
	/// The scope or tab moved or the level slider came or went since the
	/// sheet opened: like a query, a smaller sheet holds
	/// [`hold_h`](Self::hold_h).
	reshaped:     bool,
	/// The program's query and caret (UTF-16) as drawn, while the picker
	/// has a search.
	query:        Option<(String, Option<usize>)>,
	/// The query is selected whole ([`select_all`]): typing replaces it,
	/// ⌫ clears it. A new query or caret ends it.
	all:          bool,
	/// The search line's mounted nodes, patched in place
	/// ([`render::draw_search`]) so the field and its completion survive.
	search_line:  render::SearchLine,
	/// The phone sheet's parts and state; `None` off a phone and for a
	/// phone's mention bar ([`Self::tap`]).
	phone:        Option<picker_phone::Phone>,
	/// A mention bar on a phone (`.pk-tap`, [`touch_bar`]): the desktop's
	/// bar and list at touch sizes, a row tap applies.
	tap:          bool,
	/// A phone row tap only selects, even on repeated taps.
	select_only:  bool,
	/// The level slider docked above the action bar, once mounted.
	level:        Option<picker_level::Level>,
	/// The sheet rises from the composer (`anchor: "composer"` or
	/// `{ caret }`, off a phone sheet).
	at_composer:  bool,
	/// Optional editor id whose caret horizontally anchors the sheet.
	anchor_caret: Option<String>,
	/// Modeless inline palette (`modal: false`): no dim backdrop, keeps
	/// composer focus on pointer interaction.
	modeless:     bool,
	/// The composer or caret the fit actually placed this sheet beside.
	anchor:       Option<fit::Anchor>,
	/// Where the fit last put a sheet anchored to the composer.
	placed:       Option<Rise>,
	/// What the tiles show to fit (`layout: "tiles"`).
	face:         TileFace,
	/// Width (px) the tiles took with each face they overflowed with
	/// ([`TileFace::Label`], [`TileFace::Short`]): that face comes back once
	/// that much room is.
	face_need:    [f32; 2],
	/// The tile under the pointer: it lights and its line shows.
	hot:          Option<String>,
	/// The search and the scopes sit in a bar beside the anchored sheet
	/// (`search: "bar"`).
	barred:       bool,
	/// The scope bar, once a `search: "bar"` built it.
	bar:          Option<bar::Bar>,
	/// The list reads up from the bar (`flow: "up"`): `entries` run in
	/// reverse, so the first sits by it at the bottom and each group's
	/// header under its items, and the sheet always rises.
	up:           bool,
	/// The list's visible height at the last fit: a list reading up reveals
	/// its selection again when it changes.
	view_h:       f32,
	/// Its anchor editor leaves the query's range out of its drawing for
	/// the bar (`anchor.query`, [`view::elide`]).
	elides:       bool,
	/// The keyed lists as drawn: actions, scopes.
	lists:        render::Lists,
	/// The kit tab list and its label slots as drawn ([`render::draw_tabs`]).
	tabs_row:     render::TabsRow,
	/// The tile description line's last drawn content, so a hover that does
	/// not change it leaves it alone ([`render::mark_tiles`]).
	desc:         Option<render::Desc>,
}

/// What each tile of a `tiles` picker shows, tightest last: its label, its
/// short name (the first column's fact), its icon alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum TileFace {
	#[default]
	Label,
	Short,
	Icon,
}

impl TileFace {
	/// Sets the root's `tf-short`/`tf-icon` class for this face.
	fn apply(self, ui: &mut Document, root: NodeId) {
		ui.toggle_class(root, "tf-short", self == Self::Short);
		ui.toggle_class(root, "tf-icon", self == Self::Icon);
	}

	const fn tighter(self) -> Option<Self> {
		match self {
			Self::Label => Some(Self::Short),
			Self::Short => Some(Self::Icon),
			Self::Icon => None,
		}
	}

	const fn looser(self) -> Option<Self> {
		match self {
			Self::Label => None,
			Self::Short => Some(Self::Label),
			Self::Icon => Some(Self::Short),
		}
	}
}

/// How far a bar too narrow for its buttons is folded, in order: the
/// escape action leaves the bar for the head's esc keycap, then secondary
/// actions drop their keycaps (the primary keeps its own).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Fold {
	#[default]
	None,
	Esc,
	Keys,
}

impl Fold {
	/// Sets the root's `fold-esc`/`fold-keys` classes for this level.
	fn apply(self, ui: &mut Document, root: NodeId) {
		ui.toggle_class(root, "fold-esc", self >= Self::Esc);
		ui.toggle_class(root, "fold-keys", self >= Self::Keys);
	}

	const fn tighter(self) -> Option<Self> {
		match self {
			Self::None => Some(Self::Esc),
			Self::Esc => Some(Self::Keys),
			Self::Keys => None,
		}
	}

	const fn looser(self) -> Option<Self> {
		match self {
			Self::None => None,
			Self::Esc => Some(Self::None),
			Self::Keys => Some(Self::Esc),
		}
	}
}

/// Width (layout px) the action bar's buttons take: the last one's right
/// edge plus the bar's end padding. While they fit, the fill stretches and
/// this is the bar's own width.
fn bar_need(ui: &Document, bar: NodeId) -> f32 {
	let Some(&last) = ui.children(bar).last() else {
		return 0.0;
	};
	ui.offset_in(last, bar)[0] + ui.box_size(last).w + ui.node(bar).layout().padding.right
}

impl PickerState {
	/// Sheets and inline bars handle each tap themselves. The hub normally
	/// clicks like a desktop, unless the program asks for selection only.
	fn handles_taps(&self) -> bool {
		self.select_only || self.tap || self.phone.as_ref().is_some_and(|ph| !ph.hub)
	}

	/// Index of the selected entry.
	fn selected_index(&self) -> Option<usize> {
		let sel = self.selected.as_deref()?;
		self
			.entries
			.iter()
			.position(|e| matches!(e, Entry::Item(id) if id == sel))
	}

	/// The scroller's scroll offset in the rows container's space (layout
	/// px).
	fn rows_scroll(ui: &Document, dom: Dom) -> f32 {
		ui.node(dom.scroll).scroll[1] - ui.offset_in(dom.rows, dom.scroll)[1]
	}

	/// Whether the selected row overlaps the scroller's visible part.
	/// `zoom` is the region's ([`State::zoom`]).
	fn selection_in_view(&self, ui: &Document, zoom: f32) -> bool {
		let (Some(dom), Some(i)) = (self.dom, self.selected_index()) else {
			return false;
		};
		let top = Self::rows_scroll(ui, dom);
		let h = ui.client_size(dom.scroll).h;
		let y = ui.item_top(dom.rows, i);
		y + self.entry_h(i) * zoom > top && y < top + h
	}

	/// Entry `i`'s height (the region's CSS px).
	fn entry_h(&self, i: usize) -> f32 {
		self
			.entries
			.get(i)
			.map_or_default(|e| entry_h(self.layout, &self.items, e, self.density(), self.pend_h))
	}

	/// The rows' zoom: the region's `zoom`, times [`SNUG_SCALE`] when snug.
	fn kz(&self, zoom: f32) -> f32 {
		if self.snug { zoom * SNUG_SCALE } else { zoom }
	}

	/// Measures the mounted rows' label lines into [`Self::lines`] for a
	/// list `list_w` layout px wide at rows' zoom `kz`, and returns the room
	/// the label keeps ([`fit_columns`]'s `label`).
	fn label_room(&mut self, ui: &Document, list_w: f32, kz: f32) -> f32 {
		for row in self.rows.values() {
			// The item the row shows, whose tags it measures.
			let Some(Shown { entry: Entry::Item(id), .. }) = &row.shown else {
				continue;
			};
			let Some(need) = line_need(ui, row.el, list_w, kz) else {
				self.lines.remove(id);
				continue;
			};
			if let Some(kept) = self.lines.get_mut(id) {
				*kept = need;
			} else {
				self.lines.insert(id.clone(), need);
			}
		}
		self
			.lines
			.values()
			.fold(LABEL_MIN, |room, &need| room.max(need.min(LABEL_MAX)))
	}

	/// How tall the entries run: touch on a phone, else as `density` asks.
	const fn density(&self) -> Density {
		if self.phone.is_some() {
			Density::Touch
		} else if self.tap {
			Density::Tap
		} else if self.snug {
			Density::Snug
		} else {
			Density::Regular
		}
	}

	/// Gives the rows container the entries as keyed items at their heights.
	/// `zoom` is the region's ([`State::zoom`]).
	fn sync_entries(&self, ui: &mut Document, zoom: f32) {
		let Some(dom) = self.dom else { return };
		let density = self.density();
		let heights: Vec<f32> = self
			.entries
			.iter()
			.map(|e| entry_h(self.layout, &self.items, e, density, self.pend_h) * zoom)
			.collect();
		let animated = self.layout == Layout::Cards && density == Density::Snug;
		ui.sync_items(
			dom.rows,
			stencil_ui::ItemSelection::Widget,
			self
				.entries
				.iter()
				.zip(&heights)
				.enumerate()
				.map(|(i, (e, h))| {
					// Snug cards animate between 1-line and 2-line heights via CSS
					// transitions; keeping their stamp stable preserves the live
					// measured extent so rows glide smoothly instead of snapping on
					// frame 0.
					let stamp = if animated && matches!(e, Entry::Item(_)) {
						(u64::from(self.layout as u8) << 8) | u64::from(density as u8)
					} else {
						u64::from(h.to_bits())
					};
					(entry_key(e, i), stamp)
				}),
			|i, _| heights[i],
		);
	}

	/// Mounts the rows the rows container wants (as of the last layout), in
	/// order, their running `elapsed` facts ticking in `timers` from document
	/// time `now`, and draws the sticky group; true when the DOM changed.
	fn fill(&mut self, ui: &mut Document, timers: &mut Timers, now: f64) -> bool {
		let Some(dom) = self.dom else { return false };
		if self.showing_at != self.generation {
			self.showing_at = self.generation;
			self.seen = std::mem::take(&mut self.showing);
		}
		let wanted = ui.wanted_items(dom.rows);
		// The rows follow their entries' keys: a kept key keeps its row
		// (attached in place, its running CSS transitions with it), a new one
		// gets a detached row, and the rows out of demand or of gone keys are
		// removed.
		let mut bound: Vec<(usize, u64, NodeId)> = Vec::with_capacity(wanted.len());
		let mut changed = false;
		ui.bind_item_rows(dom.rows, |doc, i, key, old| {
			let el = old.unwrap_or_else(|| {
				changed = true;
				let el = doc.create(Tag::Div);
				doc.add_class(el, "pk-row");
				el
			});
			bound.push((i, key, el));
			el
		});
		self.window = wanted.clone();
		let id = &self.id;
		self.rows.retain(|key, row| {
			let live = bound.iter().any(|&(_, k, el)| k == *key && el == row.el);
			if !live {
				stop_timers(timers, id, *key, row.timed);
				changed = true;
			}
			live
		});
		// Rows mounting once the list already showed (a scroll, an update)
		// must not replay the fill growing from zero.
		let fresh = !self.shown;
		let density = self.density();
		let look = self.look();
		// Elapsed facts count on from their item's arrival: only then does a
		// new arrival redraw the row.
		let elapsed = self.columns.iter().any(|c| c.fmt == Fmt::Elapsed);
		let columns = &self.columns;
		for &(i, key, el) in &bound {
			let Some(entry) = self.entries.get(i) else {
				continue;
			};
			let height = entry_h(self.layout, &self.items, entry, density, self.pend_h);
			let shown = Shown {
				entry: entry.clone(),
				item: match entry {
					Entry::Item(id) => self
						.items
						.get(id)
						.map(|item| Item { at: if elapsed { item.at } else { 0.0 }, ..item.clone() }),
					Entry::Group { .. } | Entry::Pending => None,
				},
				hits: match entry {
					Entry::Item(id) => self.hits.get(id).cloned(),
					Entry::Group { .. } | Entry::Pending => None,
				},
				cur: matches!(entry, Entry::Item(id) if self.current.contains(id)),
				look,
				heads: i == 0 && self.heads && !self.inline,
				height: height.to_bits(),
			};
			let row = self.rows.entry(key).or_insert_with(|| DrawnRow {
				el,
				shown: None,
				sel: false,
				timed: 0,
				has_detail: false,
				drawn_at: self.generation,
			});
			if row.shown.as_ref() != Some(&shown) || (self.arrive && row.drawn_at != self.generation) {
				row.drawn_at = self.generation;
				ui.style(row.el).set(P::Height, height);
				let stagger = (self.arrive && !self.up)
					.then(|| i.saturating_sub(wanted.start))
					.filter(|&d| d < STAGGER_MAX);
				let new = self.arrive && self.up && !self.seen.contains(entry);
				if !self.showing.contains(entry) {
					self.showing.push(entry.clone());
				}
				let next_detail = matches!(
					entry,
					Entry::Item(id) if self.items.get(id).is_some_and(|item| !item.detail.is_empty())
				);
				let detail_in = self.shown && !row.has_detail && next_detail;
				row.has_detail = next_detail;
				stop_timers(timers, &self.id, key, std::mem::take(&mut row.timed));
				let ticking = draw_entry(ui, row.el, entry, &Ctx {
					layout: self.layout,
					items: &self.items,
					hits: &self.hits,
					columns,
					heads: (i == 0 && self.heads && !self.inline).then_some(columns.as_slice()),
					current: &self.current,
					stagger,
					new,
					detail_in,
					generation: self.generation,
					fresh,
					now,
					index: i,
				});
				for (col, el, timer) in ticking {
					row.timed |= 1 << col;
					timers.insert(timer_key(&self.id, key, col), (el, timer));
				}
				if let Some(ph) = &self.phone {
					let item = match entry {
						Entry::Item(id) => Some(id.as_str()),
						Entry::Group { .. } | Entry::Pending => None,
					};
					let rows = matches!(self.layout, Layout::Rows | Layout::Tree);
					picker_phone::row(ui, row.el, item, rows, ph);
				}
				row.shown = Some(shown);
				row.sel = false;
				changed = true;
			}
			let sel =
				matches!(entry, Entry::Item(id) if self.selected.as_deref() == Some(id.as_str()));
			if sel != row.sel {
				row.sel = sel;
				ui.toggle_class(row.el, "sel", sel);
				ui.set_attr(row.el, "aria-selected", if sel { "true" } else { "false" });
				changed = true;
			}
		}
		self.shown = !self.entries.is_empty() && (self.shown || !self.rows.is_empty());
		self.sticky(ui);
		changed
	}

	/// What the rows' look hashes to: their layout and the columns their
	/// facts lie in (ids, heads, formats; not their measured widths, which
	/// the rows read from the sheet's `--pk-w*`).
	fn look(&self) -> u64 {
		let mut h = stencil_hash::hasher();
		(self.layout as u8).hash(&mut h);
		for c in &self.columns {
			(&c.id, &c.head, c.fmt.class()).hash(&mut h);
		}
		h.finish()
	}

	/// Asks the program for the mounted entries (`range`) when they include
	/// placeholders, unless that request is still outstanding.
	fn ask(&mut self, st: &mut State) {
		if !self.windowed {
			return;
		}
		let span = self.window.clone();
		let pending = self
			.entries
			.get(span.clone())
			.is_some_and(|mounted| mounted.iter().any(|e| matches!(e, Entry::Pending)));
		if pending && self.asked.as_ref() != Some(&span) {
			st.event(json!({"ev": "range", "id": self.id, "from": span.start, "to": span.end}));
			self.asked = Some(span);
		}
	}

	/// Shows the group of the rows at the list's edge stuck to it while
	/// that group's header is scrolled away: the first visible row's at the
	/// top ([`Self::stuck_top`]), or in a list reading up, whose headers sit
	/// under their items, the last visible row's at the bottom
	/// ([`Self::stuck_bottom`]).
	fn sticky(&self, ui: &mut Document) {
		let Some(dom) = self.dom else { return };
		let stuck = if self.up {
			self.stuck_bottom(ui, dom)
		} else {
			self.stuck_top(ui, dom)
		};
		match stuck.map(|g| &self.entries[g]) {
			Some(Entry::Group { label, count }) => {
				// A list reading up has its column heads on a row of their own.
				let heads = (self.heads && !self.inline && !self.up).then_some(self.columns.as_slice());
				draw_group(ui, dom.sticky, label, *count, heads);
				ui.remove_class(dom.sticky, "sf-hidden");
			},
			_ => ui.add_class(dom.sticky, "sf-hidden"),
		}
	}

	/// The header of the first visible row's group while it is above the
	/// top, unless the next group's header is within a header's height of
	/// the top: that header, in sight, names the rows under it (the copy
	/// would cover it with the group above).
	fn stuck_top(&self, ui: &Document, dom: Dom) -> Option<usize> {
		let end = self.entries.len().checked_sub(1)?;
		let top = Self::rows_scroll(ui, dom);
		let first = ui.item_at(dom.rows, top.max(0.0)).unwrap_or(0).min(end);
		let g = self.entries[..=first].iter().rposition(Entry::is_group)?;
		let next = self.entries[first + 1..]
			.iter()
			.position(Entry::is_group)
			.map(|k| first + 1 + k);
		let header = ui.item_top(dom.rows, g + 1) - ui.item_top(dom.rows, g);
		(ui.item_top(dom.rows, g) < top
			&& next.is_none_or(|n| ui.item_top(dom.rows, n) >= top + header))
		.then_some(g)
	}

	/// In a list reading up: the header under the last visible row's group
	/// while it is below the bottom, unless the previous group's header is
	/// within a header's height of the bottom, naming the rows over it.
	fn stuck_bottom(&self, ui: &Document, dom: Dom) -> Option<usize> {
		let end = self.entries.len().checked_sub(1)?;
		let bottom = Self::rows_scroll(ui, dom) + ui.client_size(dom.scroll).h;
		let last = ui.item_at(dom.rows, bottom).unwrap_or(end).min(end);
		let g = last + self.entries[last..].iter().position(Entry::is_group)?;
		let prev = self.entries[..last].iter().rposition(Entry::is_group);
		let header = ui.item_top(dom.rows, g + 1) - ui.item_top(dom.rows, g);
		(ui.item_top(dom.rows, g + 1) > bottom
			&& prev.is_none_or(|p| ui.item_top(dom.rows, p + 1) <= bottom - header))
		.then_some(g)
	}
}

/// What drawing a row needs.
struct Ctx<'a> {
	layout:     Layout,
	items:      &'a HashMap<String, Item>,
	hits:       &'a HashMap<String, Vec<(usize, usize)>>,
	columns:    &'a [Column],
	/// The column heads a group header carries (the first one; the sticky
	/// copy always does).
	heads:      Option<&'a [Column]>,
	current:    &'a HashSet<String>,
	stagger:    Option<usize>,
	/// The row set changed and this row was not in sight: it fades up.
	new:        bool,
	/// A card row just expanded from one line to two: reveal its detail smoothly
	/// once.
	detail_in:  bool,
	generation: u64,
	/// The row was hidden until now: its meters grow in.
	fresh:      bool,
	/// Document time (ms) of the draw.
	now:        f64,
	/// The entry's index (a placeholder's bars vary their length by it).
	index:      usize,
}

// ---------------------------------------------------------------- helpers

/// Creates `tag.class` under `parent`.
fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	if !class.is_empty() {
		for c in class.split(' ') {
			ui.add_class(e, c);
		}
	}
	ui.append(parent, e);
	e
}

/// The loading skeleton's bars for its row `i` under `row`: a lead, a line
/// of a length varying with `i`, a fact.
fn skeleton_bars(ui: &mut Document, row: NodeId, i: usize) {
	let mut slots =
		view::slots(ui, row, [(Tag::Span, "b lead"), (Tag::Span, "b line"), (Tag::Span, "b fact")]);
	let (b, _) = slots.nth(1).expect("skeleton line");
	#[expect(clippy::cast_precision_loss, reason = "a small percentage")]
	let pct = (38 + (i * 17) % 40) as f32;
	ui.style(b).set(P::Width, Length::Percent(pct));
}

/// A `span.class` with `text`.
fn text_el(ui: &mut Document, parent: NodeId, class: &str, t: &str) -> NodeId {
	let e = el(ui, parent, Tag::Span, class);
	ui.append_text(e, t);
	e
}

fn set_attr_opt(ui: &mut Document, e: NodeId, name: &str, value: Option<&str>) {
	match value {
		Some(v) => ui.set_attr(e, name, v.to_owned()),
		None => ui.remove_attr(e, name),
	}
}

/// Keycaps for `keys` (`["alt","enter"]` → `⌥ ⏎`) inside `parent`.
fn keycaps(ui: &mut Document, parent: NodeId, keys: &[String]) {
	if keys.is_empty() {
		return;
	}
	let wrap = el(ui, parent, Tag::Span, "kbds");
	ui.set_attr(wrap, "aria-hidden", "true");
	stencil_kit::Kbds::default()
		.named_keys(keys)
		.mount_into(ui, wrap);
}

/// Keycaps as tooltip text (`⌥⏎` or `Alt+Enter`).
pub(crate) fn keys_title(keys: &[String]) -> String {
	stencil_kit::named_chord(keys)
}

/// `n` with thousands separators (`1,604`).
fn thousands(n: u64) -> String {
	let s = n.to_string();
	let mut out = String::with_capacity(s.len() + s.len() / 3);
	for (i, c) in s.chars().enumerate() {
		if i > 0 && (s.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// A compact number (`272k`, `1.6M`, `96`).
pub(super) fn compact(n: f64) -> String {
	let (v, unit) = if n.abs() >= 1e9 {
		(n / 1e9, "B")
	} else if n.abs() >= 1e6 {
		(n / 1e6, "M")
	} else if n.abs() >= 1e3 {
		(n / 1e3, "k")
	} else {
		(n, "")
	};
	let s = if v.abs() >= 100.0 || v.fract().abs() < 0.05 {
		format!("{v:.0}")
	} else {
		format!("{v:.1}")
	};
	format!("{s}{unit}")
}

/// UTF-16 `[from, to)` ranges as char ranges of `s`.
fn utf16_to_chars(s: &str, hits: &[(usize, usize)]) -> Vec<Range<usize>> {
	if hits.is_empty() {
		return Vec::new();
	}
	let mut starts = Vec::with_capacity(s.len());
	let mut u = 0;
	for c in s.chars() {
		starts.push(u);
		u += c.len_utf16();
	}
	let mut out: Vec<Range<usize>> = Vec::new();
	for &(a, b) in hits {
		let from = starts.partition_point(|&x| x < a);
		let to = starts.partition_point(|&x| x < b);
		if from < to {
			match out.last_mut() {
				Some(r) if r.end >= from => r.end = r.end.max(to),
				_ => out.push(from..to),
			}
		}
	}
	out
}

/// The path rule for a plain `mono` label: `(dir, name)`, split after the
/// last `/`. The directory draws dim and truncates before the name does.
fn path_split(item: &Item) -> Option<(&str, &str)> {
	if !item.mono {
		return None;
	}
	let [only] = item.label.as_slice() else {
		return None;
	};
	if !only.s.is_empty() {
		return None;
	}
	let at = only.t.rfind('/')?;
	Some(only.t.split_at(at + 1))
}

/// The part of char ranges `marks` inside `win`, relative to its start.
fn marks_in(marks: &[Range<usize>], win: Range<usize>) -> Vec<Range<usize>> {
	marks
		.iter()
		.filter_map(|r| {
			let (from, to) = (r.start.max(win.start), r.end.min(win.end));
			(from < to).then(|| from - win.start..to - win.start)
		})
		.collect()
}

/// A plain span (no token, effect or link).
fn plain(t: &str) -> Span {
	Span {
		t:      t.to_owned(),
		s:      String::new(),
		fx:     String::new(),
		href:   None,
		title:  None,
		cite:   Vec::new(),
		status: None,
	}
}

/// Draws `spans` into `parent`, the char `marks` wrapped in `mark.sf-mark`.
fn draw_marked(ui: &mut Document, parent: NodeId, spans: &[Span], marks: &[Range<usize>]) {
	if marks.is_empty() {
		text::append(ui, parent, spans);
		return;
	}
	for (marked, run) in list::split_marks(spans, marks) {
		if marked {
			let m = el(ui, parent, Tag::Mark, "sf-mark");
			text::append(ui, m, &run);
		} else {
			text::append(ui, parent, &run);
		}
	}
}

/// Fills mark element `m` (the picker's `.pk-mark`, an `avatar`): `icon`
/// (class `logo`), else the initials of `text` on the avatar gradient of
/// `seed`.
pub(crate) fn fill_mark(ui: &mut Document, m: NodeId, text: &str, seed: &str, icon: Option<Icon>) {
	if icon.is_some() {
		ui.add_class(m, "logo");
		ui.style(m).clear(P::Background);
	} else {
		ui.remove_class(m, "logo");
		ui.style(m)
			.set(P::BackgroundImage, stencil_kit::avatar_background(seed));
	}
	fill_glyph(ui, m, text, icon);
}

/// Shows `icon`, else the initials of `text`, in mark element `m`. Only that
/// glyph is replaced: a picture laid over it (an `avatar`'s) stays.
pub(crate) fn fill_glyph(ui: &mut Document, m: NodeId, text: &str, icon: Option<Icon>) {
	ui.reconcile_children(
		m,
		[(m, icon.is_some(), ())],
		|ui, _, _, ()| match icon {
			Some(icon) => chips::append_icon(ui, m, icon),
			None => ui.create_text(&mark_initials(text)),
		},
		|ui, glyph, _, ()| match icon {
			Some(icon) => chips::patch_icon_node(ui, glyph, icon),
			None => ui.set_text(glyph, &mark_initials(text)),
		},
	);
}

/// A mark's initials: the first two non-space chars of `text`.
fn mark_initials(text: &str) -> String {
	text
		.chars()
		.filter(|c| !c.is_whitespace())
		.take(2)
		.collect()
}

/// A row or strip chip's dot, falling back to the sheet's muted ink.
fn fill_chip_dot(ui: &mut Document, dot: NodeId, token: &str) {
	if let Some(color) = crate::tokens::fill_color(token) {
		ui.style(dot).var("--pk-cdot", color);
	} else {
		ui.style(dot).clear_var("--pk-cdot");
	}
}

/// Both the slot and the format are part of the cell's key.
fn fact_cell(ui: &mut Document, i: usize, fmt: Fmt) -> NodeId {
	let cell = ui.create(Tag::Span);
	ui.add_class(cell, "pk-fact");
	ui.add_class(cell, FACT_SLOTS[i].0);
	ui.add_class(cell, fmt.class());
	cell
}

/// The same column heads ride on a group, its sticky copy or their own row.
fn draw_fact_heads(ui: &mut Document, facts: NodeId, columns: &[Column]) {
	let heads = columns
		.iter()
		.enumerate()
		.map(|(i, col)| ((col.id.clone(), i, col.fmt.class()), (i, col)));
	for (h, (_, col)) in view::keyed_rows(ui, facts, heads, |ui, &(i, col)| {
		let h = fact_cell(ui, i, col.fmt);
		ui.add_class(h, "pk-fh");
		h
	}) {
		ui.set_text(h, &col.head);
	}
}

/// A group header's content: the label, its count, and the column heads
/// right-aligned over their columns when given.
fn draw_group(
	ui: &mut Document,
	e: NodeId,
	label: &[Span],
	count: Option<u64>,
	heads: Option<&[Column]>,
) {
	let parts = std::iter::once((Tag::Span, "pk-gl")).chain(
		heads
			.into_iter()
			.flat_map(|_| [(Tag::Span, "pk-facts"), (Tag::Span, "pk-cur")]),
	);
	for (node, part) in view::slots(ui, e, parts) {
		if part == "pk-gl" {
			text::render_cited(ui, node, label, false);
			let count_node = ui
				.children(node)
				.iter()
				.copied()
				.find(|&n| ui.has_class(n, "pk-gc"));
			if let Some(n) = count {
				let c = count_node.unwrap_or_else(|| el(ui, node, Tag::Span, "pk-gc"));
				ui.set_text(c, &thousands(n));
			} else if let Some(c) = count_node {
				ui.remove(c);
			}
		} else if part == "pk-facts"
			&& let Some(columns) = heads
		{
			ui.set_attr(node, "aria-hidden", "true");
			draw_fact_heads(ui, node, columns);
		}
	}
}

/// Rebuilds pooled row `e` for `entry`; returns its running `elapsed`
/// facts' `(column, element, timer)` for the view to tick.
fn draw_entry(
	ui: &mut Document,
	e: NodeId,
	entry: &Entry,
	cx: &Ctx<'_>,
) -> Vec<(usize, NodeId, Timer)> {
	// A phone role inserts its value and disclosure next to the row's
	// managed parts. Remove those decorations before rebinding the pool.
	for class in ["pk-val", "pk-go"] {
		if let Some(node) = ui
			.children(e)
			.iter()
			.copied()
			.find(|&n| ui.has_class(n, class))
		{
			ui.remove(node);
		}
	}
	let parity = cx.generation.is_multiple_of(2);
	ui.toggle_class(e, "arr-a", cx.stagger.is_some() && parity);
	ui.toggle_class(e, "arr-b", cx.stagger.is_some() && !parity);
	ui.toggle_class(e, "new-a", cx.new && parity);
	ui.toggle_class(e, "new-b", cx.new && !parity);
	if let Some(i) = cx.stagger {
		ui.style(e)
			.set(P::AnimationDelay, Duration::from_millis(i as u64 * 24));
	}
	let pend = matches!(entry, Entry::Pending);
	ui.toggle_class(e, "pend", pend);
	if !pend {
		ui.remove_attr(e, "aria-hidden");
	}
	// What only an item row has (a group header and a placeholder drop it).
	let unitem = |ui: &mut Document| {
		for c in ["off", "cur", "sel"] {
			ui.remove_class(e, c);
		}
		ui.set_attr(e, "role", "presentation");
		for a in [
			"data-pk",
			"data-v",
			"data-node",
			"data-tone",
			"title",
			"aria-current",
			"aria-selected",
			"aria-disabled",
			"id",
		] {
			ui.remove_attr(e, a);
		}
	};
	let item = match entry {
		Entry::Group { label, count } => {
			ui.add_class(e, "grp");
			unitem(ui);
			draw_group(ui, e, label, *count, cx.heads);
			return Vec::new();
		},
		// The loading skeleton's bars until the program's window holds the
		// entry; no `data-pk`, so clicks pass it by.
		Entry::Pending => {
			ui.remove_class(e, "grp");
			ui.remove_class(e, "tp-press");
			ui.remove_attr(e, "data-depth");
			unitem(ui);
			ui.set_attr(e, "aria-hidden", "true");
			skeleton_bars(ui, e, cx.index);
			return Vec::new();
		},
		Entry::Item(id) => {
			// The element may have shown the selected item: `fill` lights the
			// selection after the draw, from an unselected row.
			ui.remove_class(e, "grp");
			ui.remove_class(e, "sel");
			ui.set_attr(e, "aria-selected", "false");
			ui.set_attr(e, "role", "option");
			ui.set_attr(e, "data-pk", "row");
			ui.set_attr(e, "data-v", id.clone());
			ui.set_attr(e, "id", format!("pk-{id}"));
			(id, cx.items.get(id))
		},
	};
	let (id, Some(item)) = item else {
		drop(view::slots(ui, e, []));
		return Vec::new();
	};
	let cur = cx.current.contains(id);
	ui.toggle_class(e, "cur", cur);
	set_attr_opt(ui, e, "aria-current", cur.then_some("true"));
	ui.toggle_class(e, "off", item.disabled.is_some());
	set_attr_opt(ui, e, "aria-disabled", item.disabled.is_some().then_some("true"));
	set_attr_opt(ui, e, "data-tone", item.tone.as_deref());
	set_attr_opt(ui, e, "data-node", item.node.as_deref());
	let title = item
		.disabled
		.as_deref()
		.filter(|r| !r.is_empty())
		.or(item.title.as_deref());
	set_attr_opt(ui, e, "title", title);

	// A nested row outside a tree (a role's fallbacks): indented under its
	// parent with a guide.
	if cx.layout != Layout::Tree && item.depth > 0 {
		ui.set_attr(e, "data-depth", item.depth.min(3).to_string());
	} else {
		ui.remove_attr(e, "data-depth");
	}
	let mut ticking = Vec::new();
	let tree = cx.layout == Layout::Tree;
	let parts = [
		tree.then_some((Tag::Span, "pk-guides")),
		tree.then_some((Tag::Span, "pk-chev")),
		Some((Tag::Span, "pk-lead")),
		Some((Tag::Div, "pk-txt")),
		(!cx.columns.is_empty()).then_some((Tag::Div, "pk-facts")),
		Some((Tag::Span, "pk-cur")),
	];
	let mut parts = view::slots(ui, e, parts.into_iter().flatten()).map(|(node, _)| node);
	if tree {
		let guides = parts.next().expect("tree guides");
		ui.set_attr(guides, "aria-hidden", "true");
		let depth = item.depth.min(TREE_DEPTH_MAX);
		for (g, _) in view::slots(ui, guides, std::iter::repeat_n((Tag::Span, "pk-g"), depth)) {
			ui.toggle_class(g, "on", item.dot.as_deref() == Some("accent"));
		}
		let chev = parts.next().expect("tree disclosure");
		chips::set_icon(ui, chev, item.open.map(|_| Icon::ChevR));
		ui.toggle_class(chev, "open", item.open == Some(true));
		ui.toggle_class(chev, "leaf", item.open.is_none());
	}

	// Lead: timeline node, icon, mark or status dot.
	let lead = parts.next().expect("row lead");
	let timeline = cx.layout == Layout::Timeline;
	ui.toggle_class(lead, "pk-tl", timeline);
	let kind = if timeline {
		"node"
	} else if item.mark.is_some() {
		"mark"
	} else if item.icon.is_some() {
		"icon"
	} else if item.dot.is_some() {
		"dot"
	} else {
		"none"
	};
	ui.toggle_class(lead, "none", kind == "none");
	let corner = !tree && matches!(kind, "mark" | "icon") && item.dot.is_some();
	let icons = (kind != "none")
		.then_some(kind)
		.into_iter()
		.chain(corner.then_some("corner"));
	let icons = icons.map(|k| ((k, (k == "node").then(|| item.node.clone())), k));
	for (n, k) in view::keyed_rows(ui, lead, icons, |ui, &k| match k {
		"node" => {
			let n = el(ui, lead, Tag::Span, "pk-node");
			ui.add_class(n, &format!("n-{}", item.node.as_deref().unwrap_or("assistant")));
			n
		},
		"mark" => el(ui, lead, Tag::Span, "pk-mark"),
		"icon" => chips::append_icon(ui, lead, item.icon.expect("lead icon")),
		_ => el(
			ui,
			lead,
			Tag::Span,
			if k == "dot" {
				"pk-dot"
			} else {
				"pk-dot corner"
			},
		),
	}) {
		match k {
			"node" => {
				chips::set_icon(ui, n, item.icon.filter(|_| item.node.as_deref() == Some("tool")))
			},
			"mark" => {
				let mark = item.mark.as_ref().expect("lead mark");
				ui.set_attr(n, "aria-hidden", "true");
				fill_mark(ui, n, &mark.text, &mark.seed, mark.icon);
			},
			"icon" => chips::patch_icon_node(ui, n, item.icon.expect("lead icon")),
			_ => ui.set_attr(n, "data-tone", item.dot.clone().expect("lead dot")),
		}
	}

	let txt = parts.next().expect("row text");
	if let Some(l2) = ui
		.children(txt)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "pk-l2"))
	{
		ui.remove(l2);
	}
	let cards = cx.layout == Layout::Cards;
	let detail = !item.detail.is_empty();
	let text_parts = std::iter::once((Tag::Div, "pk-l1"))
		.chain((cards && detail).then_some((Tag::Div, "pk-detail")));
	let mut text_parts = view::slots(ui, txt, text_parts);
	let l1 = text_parts.next().expect("label line").0;
	let hits = cx.hits.get(id).unwrap_or(&item.hits);
	// Badges then role chips, in one strip that gives way to the label.
	let inline = [
		(!item.badges.is_empty() || !item.chips.is_empty()).then_some((Tag::Span, "pk-tags")),
		(!cards && detail).then_some((Tag::Span, "pk-detail")),
	];
	let mut inline = view::slots(ui, l1, inline.into_iter().flatten());
	// The label precedes the optional tags and detail. A pooled row may
	// previously have shown the phone role's short title instead.
	let key = (id.clone(), item.mono, item.label.clone(), hits.clone());
	ui.reconcile_children(
		l1,
		[(l1, key, ())],
		|ui, _, _, _| {
			let label = el(ui, l1, Tag::Span, "pk-label");
			ui.toggle_class(label, "tabular", item.mono);
			let marks = utf16_to_chars(&text::plain(&item.label), hits);
			match path_split(item) {
				Some((dir, name)) => {
					ui.add_class(label, "path");
					let cut = dir.chars().count();
					let d = el(ui, label, Tag::Span, "dir");
					draw_marked(ui, d, &[plain(dir)], &marks_in(&marks, 0..cut));
					let n = el(ui, label, Tag::Span, "name");
					draw_marked(ui, n, &[plain(name)], &marks_in(&marks, cut..usize::MAX));
				},
				None => draw_marked(ui, label, &item.label, &marks),
			}
			label
		},
		|_, _, _, _| {},
	);
	if !item.badges.is_empty() || !item.chips.is_empty() {
		let tags = inline.next().expect("tags").0;
		let badges = item
			.badges
			.iter()
			.take(3)
			.map(|_| (Tag::Span, "pk-badge"))
			.chain((item.badges.len() > 3).then_some((Tag::Span, "pk-badge more")))
			.chain(item.chips.iter().map(|_| (Tag::Span, "pk-chip")));
		let mut badges = view::slots(ui, tags, badges);
		for (i, (text, tone, title)) in item.badges.iter().enumerate() {
			if i >= 3 {
				break;
			}
			let b = badges.next().expect("badge").0;
			ui.set_text(b, text);
			set_attr_opt(ui, b, "data-tone", tone.as_deref());
			set_attr_opt(ui, b, "title", title.as_deref());
		}
		if item.badges.len() > 3 {
			let rest: Vec<&str> = item.badges[3..].iter().map(|(t, ..)| t.as_str()).collect();
			let more = badges.next().expect("more badges").0;
			ui.set_text(more, &format!("+{}", rest.len()));
			ui.set_attr(more, "title", rest.join(" · "));
		}
		for chip in &item.chips {
			let c = badges.next().expect("role chip").0;
			ui.toggle_class(c, "on", chip.on);
			ui.toggle_class(c, "auto", chip.auto);
			let children = chip
				.dot
				.as_ref()
				.map(|_| (c, true, ()))
				.into_iter()
				.chain([(c, false, ())]);
			ui.reconcile_children(
				c,
				children,
				|ui, _, &dot, _| {
					if dot {
						el(ui, c, Tag::I, "pk-cdot")
					} else {
						ui.create_text(&chip.text)
					}
				},
				|ui, n, &dot, _| {
					if !dot {
						ui.set_text(n, &chip.text);
					}
				},
			);
			if let Some(dot) = &chip.dot {
				let d = ui.children(c)[0];
				fill_chip_dot(ui, d, dot);
			}
		}
	}
	if detail {
		let d = if cards {
			let d = text_parts.next().expect("card detail").0;
			ui.toggle_class(d, "detail-in", cx.detail_in);
			d
		} else {
			let d = inline.next().expect("inline detail").0;
			view::slots(ui, d, [(Tag::Span, "t")])
				.next()
				.expect("detail text")
				.0
		};
		text::render(ui, d, &item.detail);
	}

	// Facts.
	if !cx.columns.is_empty() {
		let facts = parts.next().expect("row facts");
		ui.remove_class(facts, "sf-hidden");
		let columns = cx
			.columns
			.iter()
			.enumerate()
			.take(MAX_COLUMNS)
			.map(|(i, col)| {
				let kind = match item.fact(&col.id) {
					None => "empty",
					Some(Fact::Num(_)) => "num",
					Some(Fact::Text(_)) => "text",
				};
				((col.id.clone(), i, col.fmt.class(), kind), (i, col))
			});
		for (f, (i, col)) in
			view::keyed_rows(ui, facts, columns, |ui, &(i, col)| fact_cell(ui, i, col.fmt))
		{
			ui.remove_attr(f, "title");
			ui.remove_class(f, "nil");
			if let Some(unit) = ui
				.children(f)
				.iter()
				.copied()
				.find(|&n| ui.has_class(n, "u"))
			{
				ui.remove(unit);
			}
			match (col.fmt, item.fact(&col.id)) {
				(Fmt::Bar, Some(Fact::Num(v))) => {
					let track = view::slots(ui, f, [(Tag::Span, "pk-meter")])
						.next()
						.expect("meter")
						.0;
					let fill = view::slots(ui, track, [(Tag::I, "")])
						.next()
						.expect("fill")
						.0;
					ui.toggle_class(fill, "grow", cx.fresh);
					#[expect(clippy::cast_possible_truncation, reason = "a CSS percentage")]
					let pct = (v.clamp(0.0, 1.0) * 100.0) as f32;
					ui.style(fill).set(P::Width, Length::Percent(pct));
					if let Some(t) = &item.title {
						ui.set_attr(f, "title", t.clone());
					}
				},
				// Milliseconds so far, counting on from the item's arrival.
				(Fmt::Elapsed, Some(Fact::Num(v))) => {
					let timer = Timer::new(item.at, v.max(0.0), None, Format::Duration);
					ui.set_text(f, &timer.text(cx.now));
					ui.set_attr(f, "role", "timer");
					ticking.push((i, f, timer));
				},
				(_, Some(Fact::Num(v))) => {
					ui.set_text(f, &compact(*v));
				},
				(_, Some(Fact::Text(spans))) => {
					text::render(ui, f, spans);
					// The whole value, should the column still cut it short.
					ui.set_attr(f, "title", text::plain(spans));
				},
				(_, None) => {},
			}
		}
	}

	// The current item's check (the slot is reserved on every row while
	// some item is current: `.has-cur`).
	let mark = parts.next().expect("current mark");
	chips::set_icon(ui, mark, cur.then_some(Icon::Check));
	ticking
}

// ---------------------------------------------------------------- build

/// Builds the sheet's fixed elements inside `root` and attaches the
/// handlers.
fn build(cx: &mut Cx<'_>, node: &Node, root: NodeId) -> Dom {
	let ui = &mut *cx.ui;
	let dim = el(ui, root, Tag::Div, "pk-dim");
	ui.set_attr(dim, "aria-hidden", "true");
	let sheet = el(ui, root, Tag::Div, "pk-sheet");
	ui.set_attr(sheet, "role", "dialog");
	ui.set_attr(sheet, "aria-modal", "true");

	let head = el(ui, sheet, Tag::Div, "pk-head");
	let icon = el(ui, head, Tag::Span, "pk-ic");
	ui.set_attr(icon, "aria-hidden", "true");
	let title = el(ui, head, Tag::Div, "pk-title");
	let scopebtn = el(ui, head, Tag::Button, "pk-scopebtn");
	ui.set_attr(scopebtn, "data-pk", "menu");
	let search = el(ui, head, Tag::Div, "pk-search");
	ui.set_attr(search, "role", "searchbox");
	let count = el(ui, head, Tag::Span, "pk-count");
	let hacts = el(ui, head, Tag::Span, "pk-hacts sf-hidden");
	let esc = el(ui, head, Tag::Button, "pk-esc");
	ui.set_attr(esc, "data-pk", "act");
	ui.set_attr(esc, "aria-label", tr!("picker.close"));
	stencil_kit::Kbd::default().key("esc").mount_in(ui, esc);

	let body = el(ui, sheet, Tag::Div, "pk-body");
	// The scopes and tabs wrappers carry no role: the kit tablists mounted in
	// them own `role=tablist` and the orientation (and the scopes' name).
	let scopes = el(ui, body, Tag::Div, "pk-scopes sf-hidden");
	let center = el(ui, body, Tag::Div, "pk-center");
	let main = el(ui, center, Tag::Div, "pk-main");
	let tabs = el(ui, main, Tag::Div, "pk-tabs sf-hidden");
	// Filtering the same search must not dismiss a touch keyboard.
	for controls in [scopes, tabs] {
		ui.set_attr(controls, "data-preserve-focus", true);
	}
	let colhead = el(ui, main, Tag::Div, "pk-colhead sf-hidden");
	ui.set_attr(colhead, "aria-hidden", "true");
	let list = el(ui, main, Tag::Div, "pk-list");
	let sticky = el(ui, list, Tag::Div, "pk-sticky pk-row grp sf-hidden");
	ui.set_attr(sticky, "aria-hidden", "true");
	let scroll = el(ui, list, Tag::Div, "pk-scroll");
	let rows = el(ui, scroll, Tag::Div, "pk-rows");
	ui.set_attr(rows, "role", "listbox");
	let selbar = el(ui, rows, Tag::Div, "pk-selbar sf-hidden");
	ui.set_attr(selbar, "aria-hidden", "true");
	let confirm = el(ui, rows, Tag::Div, "pk-confirm sf-hidden");
	ui.set_attr(confirm, "role", "alertdialog");
	let tiles = el(ui, main, Tag::Div, "pk-tiles");
	ui.set_attr(tiles, "role", "listbox");
	ui.set_attr(tiles, "aria-orientation", "horizontal");
	let tdesc = el(ui, main, Tag::Div, "pk-tdesc");
	ui.set_attr(tdesc, "aria-hidden", "true");
	let state = el(ui, main, Tag::Div, "pk-state sf-hidden");
	let pv = el(ui, center, Tag::Div, "pk-pv");
	let pv_empty = text_el(ui, pv, "pk-pv-empty sf-hidden", &tr!("picker.nothing_to_preview"));
	let pv_slot = el(ui, pv, Tag::Div, "pk-pv-slot");

	let strip = el(ui, sheet, Tag::Div, "pk-strip sf-hidden");
	ui.set_attr(strip, "role", "toolbar");
	let bar = el(ui, sheet, Tag::Div, "pk-bar sf-hidden");
	ui.set_attr(bar, "role", "toolbar");

	let pid = node.id().to_owned();
	let id = pid.clone();
	// The engine mounts the rows a scroll reaches (the fit); the sticky
	// group follows every scroll.
	cx.on(scroll, EventKind::Scroll, move |st: &mut State, ui, _e| {
		if let Some(ps) = picker_state(st, &id) {
			ps.sticky(ui);
		}
	});
	let id = pid.clone();
	// A modeless picker leaves the keys where they are: a press on its sheet
	// or its scope bar keeps the editor's focus.
	cx.on(root, EventKind::PointerDown, move |st: &mut State, _ui, e: &mut Event| {
		if picker_state(st, &id).is_some_and(|ps| ps.modeless) {
			e.keep_focus();
		}
	});
	let id = pid.clone();
	cx.on(root, EventKind::Click, move |st: &mut State, ui, e: &mut Event| {
		click(st, ui, e, &id, root, dim);
	});
	let id = pid.clone();
	cx.on(tiles, EventKind::PointerMove, move |st: &mut State, ui, e: &mut Event| {
		let hot = hit(ui, e.target, tiles)
			.filter(|(kind, ..)| kind == "row")
			.map(|(_, v, _)| v);
		hover_tile(st, ui, &id, hot);
	});
	let id = pid.clone();
	cx.on(tiles, EventKind::PointerLeave, move |st: &mut State, ui, _e| {
		hover_tile(st, ui, &id, None);
	});
	let id = pid;
	cx.on(rows, EventKind::DblClick, move |st: &mut State, ui, e: &mut Event| {
		let Some((kind, v, off)) = hit(ui, e.target, rows) else {
			return;
		};
		if kind != "row" || off {
			return;
		}
		e.stop();
		// DblClick follows Click. A phone already handled both taps.
		if picker_state(st, &id)
			.is_some_and(|ps| ps.handles_taps() || ps.clicked.as_deref() == Some(v.as_str()))
		{
			return;
		}
		st.event(json!({ "ev": "activate", "id": id, "item": v }));
	});

	Dom {
		dim,
		sheet,
		icon,
		title,
		scopebtn,
		search,
		count,
		hacts,
		esc,
		scopes,
		tabs,
		colhead,
		list,
		sticky,
		scroll,
		rows,
		selbar,
		confirm,
		state,
		center,
		pv,
		pv_empty,
		pv_slot,
		tiles,
		tdesc,
		strip,
		bar,
	}
}

/// The pointer moved onto tile `hot` (`None`: off the tiles) of picker `id`.
fn hover_tile(st: &mut State, ui: &mut Document, id: &str, hot: Option<String>) {
	let Some(ps) = picker_state(st, id) else {
		return;
	};
	if ps.hot != hot {
		ps.hot = hot;
		render::mark_tiles(ui, ps);
	}
}

/// Whether a picker with props `p` is a mention bar (`modal: false`,
/// `search: "bar"`: omp's `@`, `^` and `#`), which a phone draws as the
/// desktop does, at touch sizes ([`PickerState::tap`]).
fn touch_bar(p: Props<'_>) -> bool {
	p.get("modal") == Some(&Value::Bool(false)) && p.str("search") == Some("bar")
}

fn picker_state<'a>(st: &'a mut State, id: &str) -> Option<&'a mut PickerState> {
	st.nodes
		.get_mut(id)?
		.state
		.as_mut()?
		.downcast_mut::<PickerState>()
}

/// The level slider of picker `id`, once mounted.
pub(crate) fn level_of<'a>(st: &'a mut State, id: &str) -> Option<&'a mut picker_level::Level> {
	picker_state(st, id)?.level.as_mut()
}

/// The phone parts of picker `id` and the props it drew; `None` off a
/// phone.
pub(super) fn phone_of<'a>(
	st: &'a mut State,
	id: &str,
) -> Option<(&'a mut picker_phone::Phone, &'a HashMap<&'static str, Value>)> {
	let ps = picker_state(st, id)?;
	Some((ps.phone.as_mut()?, &ps.drawn))
}

/// The `(data-pk, data-v)` of the nearest tagged element from `target` up
/// to (not including) `stop`, and whether it is disabled (`.off`).
fn hit(ui: &Document, target: NodeId, stop: NodeId) -> Option<(String, String, bool)> {
	let n = ui
		.inclusive_ancestors(target)
		.take_while(|&n| n != stop)
		.find(|&n| ui.attr(n, "data-pk").is_some())?;
	let get = |name: &str| {
		ui.attr(n, name)
			.and_then(|v| v.text())
			.map_or_default(|v| v.into_owned())
	};
	Some((get("data-pk"), get("data-v"), ui.has_class(n, "off")))
}

/// A click anywhere in the picker.
fn click(st: &mut State, ui: &mut Document, e: &mut Event, id: &str, root: NodeId, dim: NodeId) {
	if e.target == dim {
		e.stop();
		let close = ui
			.attr(dim, "data-v")
			.and_then(|v| v.text())
			.map_or_else(|| "close".to_owned(), |v| v.into_owned());
		st.event(json!({ "ev": "action", "id": id, "act": close }));
		return;
	}
	let Some((kind, v, off)) = hit(ui, e.target, root) else {
		return;
	};
	e.stop();
	if off && kind != "row" {
		return;
	}
	match kind.as_str() {
		"row" => {
			let Some(ps) = picker_state(st, id) else {
				return;
			};
			if !off && ps.handles_taps() {
				let select_only = ps.select_only;
				let opened = !select_only
					&& ps
						.phone
						.as_mut()
						.is_some_and(|ph| picker_phone::open_role(ui, ph, &v));
				st.event(json!({ "ev": "select", "id": id, "item": v }));
				if !opened {
					if !select_only {
						st.event(json!({ "ev": "activate", "id": id, "item": v }));
					}
					st.out.push(Output::Haptic(Haptic::Selection));
				}
				return;
			}
			// A disabled row still selects (the program may offer a way to
			// enable it) but never activates.
			let again = !off
				&& (ps.selected.as_deref() == Some(v.as_str())
					|| ps.clicked.as_deref() == Some(v.as_str()));
			ps.clicked = Some(v.clone());
			let ev = if again { "activate" } else { "select" };
			st.event(json!({ "ev": ev, "id": id, "item": v }));
		},
		"scope" | "tab" | "strip" => {
			// A tap on a phone: the selection haptic.
			if picker_state(st, id).is_some_and(|ps| ps.phone.is_some() || ps.tap) {
				st.out.push(Output::Haptic(Haptic::Selection));
			}
			st.event(json!({ "ev": "action", "id": id, "act": kind, "value": v }));
		},
		"act" => st.event(json!({ "ev": "action", "id": id, "act": v })),
		"menu" => {
			let Some(ps) = picker_state(st, id) else {
				return;
			};
			let items: Vec<MenuItem> = ps
				.scopes
				.iter()
				.map(|(s, label)| MenuItem::new(format!("scope={s}"), label.clone()))
				.collect();
			let r = ui.rect(e.target).raw();
			st.out.push(Output::Menu {
				node: id.to_owned(),
				item: None,
				x: r.x,
				y: r.y + r.h,
				items,
				from: None,
			});
		},
		_ => picker_phone::click(st, ui, e, id, &kind, &v),
	}
}

mod bar;
mod fit;
mod render;
#[cfg(test)]
mod tests;

use fit::Rise;
pub use fit::fit;
pub(crate) use fit::float;
pub use render::{built_for_other_device, render, unmount};

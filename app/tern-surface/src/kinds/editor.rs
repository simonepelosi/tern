//! Text input kinds (`docs/src/elements/input.md`): `editor` (multi-line)
//! and `input` (one line).
//!
//! The program owns the text model; Tern only draws it: the text
//! with decorations, the selection, a native caret, inline ghost text, the
//! placeholder, a prompt and a vim mode chip. Keys go to the program as pty
//! input and come back as new `text`/`cursor` props. With `lang` the text is
//! code: kit's highlighter colors it on a background [`Hl`] job (lines keep
//! their last spans while an edit re-highlights, so typing never flashes
//! plain), unless `highlight: false` leaves colors to the program's `decor`.
//!
//! Offsets on the wire are UTF-16 code units (JS strings); [`utf16_to_byte`]
//! and [`utf16_to_char`] map them onto the Rust text (an offset inside a
//! surrogate pair rounds down to the character it splits), and [`pieces`]
//! splits the text into styled runs at every decoration, selection and caret
//! boundary.
//!
//! In a prompt composer, omp's yield-queue prefix (a leading `->` or `=>`
//! that queues the draft as a follow-up) draws as the queued pill's `↳`
//! once omp decorates it ([`queue_prefix`]): `span.sf-ed-queue` keeps its two
//! characters, transparent, so every offset holds, and a caret between them
//! splits the run and shows them as typed.
//!
//! DOM: `div.sf-editor|sf-input(role=textbox)[.focused.readonly.empty.code] >
//! div.sf-ed-scroll > div.sf-ed-text > [span.sf-ed-prompt, runs…,
//! span.sf-ed-ahead?, [span.sf-ed-preedit,
//! span.sf-caret, span.sf-ed-preedit] | [span.sf-caret, span.sf-ed-ghost |
//! span.sf-ed-ph], runs…, span.sf-ed-eol?]`, then `span.sf-ed-mode[data-mode]`
//! and `span.sf-ed-thumb` (a capped field's resting scrollbar thumb,
//! [`place_thumb`]). A run is bare text or a token span
//! ([`crate::text::append`]), inside a `span.tk-*` where the highlighter
//! colored it; selected runs sit in `span.sf-ed-sel`; `span.sf-ed-eol` holds
//! open the empty line a trailing `\n` ends the text on. The caret is one
//! retained element ([`Mounted::caret`]): it blinks while the node has the
//! document's focus and dims otherwise. It sits among the runs but draws over
//! the text, out of its lines ([`place_caret`]): a box in a line is a place for
//! the line to break, and a caret moved through a word would wrap the word at
//! it. `editor` soft-wraps (`pre-wrap`) and with `maxLines` scrolls inside
//! itself; `nowrap` clips a long line like a terminal row instead. Its
//! `gutter` spans draw at each line's start (line numbers, signs) and its
//! `virt` spans at each line's end (inlay hints, diagnostics); neither is
//! part of the text. With `topline` the program owns the scroll: that line
//! sits at the top and the caret no longer scrolls it into view. `input`
//! never wraps and scrolls sideways; [`fit`] keeps the caret in view after
//! layout.
//!
//! Native editing ([`super::editing`], [`edit`]): unless the program edits
//! modally (a vim `mode`) or not at all (`readonly`), the terminal keeps a
//! selection of its own over the drawn text, made with keys the host maps
//! by dragging in the text (`.selecting` while one shows, drawn as the
//! program's selection is). A click places the program's caret; on a field
//! without the focus (and not `readonly`) it asks the program for the keys
//! with a `focus` event instead. A double click selects the word under it
//! in the text itself, whole wherever the caret or a decoration splits its
//! drawing, and dragging on extends that selection by words. A finger's
//! long press in the focused field (not `readonly`) is the field's, not the
//! pane's context menu: it puts the caret under the finger (a native
//! selection stays), dragging on moves the caret through the text, and a
//! lift that did not drag asks the host for the field's menu
//! ([`crate::Output::FieldMenu`]). Undo goes to
//! the program as an `undo` event: the text's history is the program's. On
//! a phone ⌫ at the end of a token omp styles `strong` (a file reference,
//! a mention, a skill) deletes the whole token, as omp's own editor does.
//!
//! Until the program echoes input sent to it (typing and ⌫ its host
//! reports, [`sent`]; each `edit` event), native editing works on the text
//! and caret it is expected to hold ([`super::editing::Predict`]), and the
//! typing expected at the caret draws there at once as typeahead does
//! (`span.sf-ed-ahead`, the caret after it): a program still starting or
//! busy shows what was typed before it reads it, however long that takes,
//! and its own drawing takes over once its frame shows the text, or the
//! expectation lapses ([`heard`], [`lapse`]). [`host_text`] shows the
//! host's text system (a phone keyboard's suggestions, `UIKit`'s text
//! interaction) that text with the selection, the caret and the lines
//! drawn, and [`select`] takes the selection it asks for. `.hosted` marks a
//! field whose caret and selection the host draws ([`set_hosted`]): its own
//! hide and a finger's release leaves the caret to the host, which, placed
//! in the text expected, sits after the letters just typed.
//!
//! An IME composition under way in the focused field ([`compose`]: the
//! host's input field holds it, keys and the commit still go to the
//! program) draws at the caret as `span.sf-ed-preedit` (underlined), the
//! caret at the IME's caret inside it, in place of the ghost or
//! placeholder: the text after the caret makes room for it.
//!
//! Typeahead ([`keeps`], [`keep`], [`send_kept`]): while its program
//! cannot read input yet (the `typeahead` prop), the field keeps what is
//! typed into it (text, and ⌫ over that text) instead of passing it on, and
//! draws it at the caret as `span.sf-ed-ahead`. It goes to the program as
//! typed ([`crate::Output::Typed`]) when the prop clears, or ahead of the
//! first key the field does not keep, and draws on until the program's text
//! changes, or until the prop clears when it went ahead of a key (which may
//! consume it: Enter sends the draft).
//!
//! A picker whose search is a bar beside the field ([`super::picker`]'s
//! `anchor.query`) shows part of the text in the field's place: the field
//! leaves that range out of its drawing ([`elide`]: its runs in
//! `span.sf-ed-elided`, laid out nowhere) and its caret with it
//! (`.elides`). The text, the caret and every offset stay the program's.
//!
//! A context menu over a `typo` decoration offers the window spell
//! checker's guesses for it ([`misspelling_at`]); a pick goes to the
//! program as an `edit` event replacing the word ([`replace`]).
//!
//! omp's composer may draw its Markdown as it will read ([`markdown`],
//! `.markdown` on the field, never `.md`, kit's prose look): each run then
//! sits in a `span.md-*` inside its selection span, its syntax hidden away
//! from the caret.
//!
//! Addons ([`Addons`]): `variant: "field"` frames the field as kit's
//! `.fld` (`[data-variant=field]`), which any addon implies unless the
//! program names a `variant`; in a sans region it takes kit's UI face
//! unless `mono` (`.mono`), and while idle it hides its caret and
//! [`settle`] shows its text from the start. An `input` may lead with a
//! `prefix` well (`span.sf-in-pre.sf-in-well`) and an `icon` (`span.sf-in-ic`),
//! and end with a `unit` (`span.sf-in-unit`), a `clear` × (`button.sf-in-x`,
//! shown while the text is not empty) and `keys` (`span.sf-kbd.sf-in-keys`,
//! shown while idle and empty), all before the mode chip; then `span.sf-in-end`
//! holds what is attached to the ring: a `suffix` well, a `secret` field's
//! eye (`button.sf-in-seg.sf-in-eye`), the `buttons` (default variant as
//! `button.sf-in-seg`, others as an inset sm `button.sf-button.sf-in-btn`)
//! and a `stepper` (`span.sf-in-step > button×2`). An `editor` takes
//! `buttons` alone, at its bottom right. Every acting part is `.sf-in-act`
//! with its `data-act`: a click sends `action` with it (as a pointer action,
//! so `copy` copies the text), never asks for the focus or moves the caret,
//! and sends nothing while the surface does not listen, the part is
//! disabled or busy, or (for `clear`, `inc`, `dec`) the field is
//! `readonly`. A `secret` field draws a `•` per UTF-16 unit of its text and
//! of a composition at its caret (so every offset holds) until its eye
//! reveals it: local state remembered by the node's key
//! ([`Local::checks`](crate::view::Local::checks)), a changed `reveal` prop
//! winning.

mod clip;
mod markdown;

use std::{borrow::Cow, cell::OnceCell, cmp::Ordering, ops::Range, rc::Rc, sync::Arc};

use serde_json::{Value, json};
use stencil_hash::HashMap;
use stencil_highlight::{Grammar, Spans, Token};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_term::{Document as TermDoc, Kind, Node};
use stencil_tex::Paint as TexPaint;
use stencil_textbuf::{
	segment,
	trigger::{self, Start},
};
use stencil_ui::{
	Atom, Document, EditCommand, Event, EventKind, FieldLine, HostText, InlineStyle, NodeId,
	NodeKind, PointerButton, ScrollbarPolicy, SvgElement, Tag, TextPos,
	css::{Length, Property as P, Transform},
	gfx,
	input::{Preedit, selection_range},
};
use tern_icons::Icon;
use xutf::Text as _;

pub use self::clip::{Copied, CopiedDecor, OMP_RICHTEXT_FLAVOR, OMP_RICHTEXT_MIME};
use self::markdown::{DrawnMath, Look, Preview};
use super::editing::{
	self, EXPECT_MS, Echo, Motion, Op, Plan, Predict, Sel, Sent, Splice, byte_to_utf16, len16,
};
use crate::{
	icons,
	kinds::{
		button, chips,
		code::{Hl, Lit, poll},
	},
	props::Props,
	text::{self, Span},
	view::{self, Cx, FitWhen, LocalKey, Mounted, Output, Pass, State},
};

/// A decoration in UTF-16 offsets (`decor` entries).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decor {
	/// Start (UTF-16 offset, inclusive).
	pub from:         usize,
	/// End (UTF-16 offset, exclusive).
	pub to:           usize,
	/// Span style tokens.
	pub s:            String,
	/// Span effect (`shimmer`, `pulse`) or empty.
	pub fx:           String,
	/// Icon drawn over the decoration's first Unicode scalar when available.
	pub leading_icon: Option<Arc<str>>,
	/// The image blob the range stands for: a native copy copies it
	/// ([`Copied`]).
	pub blob:         Option<String>,
	/// Explicit indivisibility; absent means the old phone heuristic may apply.
	pub atom:         Option<bool>,
	/// Structured `RichText` payload, copied without interpreting it.
	pub rich_atom:    Option<Value>,
	/// Plain-text clipboard fallback for the range.
	pub plain:        Option<String>,
	/// What a click on the range opens ([`atom_href`]).
	pub href:         Option<String>,
	/// Whether a click opens this pasted-text atom for editing.
	pub paste:        bool,
}

impl Decor {
	/// Parses one `decor` entry; entries without numeric bounds are `None`.
	fn parse(value: &Value, text: &str, len: usize) -> Option<Self> {
		let p = Props(value.as_object()?);
		let (from, to) = (p.count("from")?, p.count("to")?);
		let atom = p.bool("atom");
		let rich_atom = p.get("richAtom").filter(|atom| atom.is_object());
		let plain = p.str("plain");
		let href = rich_atom.and_then(atom_href).map(str::to_owned);
		let paste = plain.is_some()
			&& rich_atom.is_some_and(|atom| atom.get("type").and_then(Value::as_str) == Some("paste"));
		if from >= to
			|| (atom == Some(true) || rich_atom.is_some() || plain.is_some())
				&& (to > len || utf16_boundary(text, from) != from || utf16_boundary(text, to) != to)
		{
			return None;
		}
		Some(Self {
			from,
			to,
			s: p.str("s").unwrap_or_default().to_owned(),
			fx: p.str("fx").unwrap_or_default().to_owned(),
			leading_icon: p
				.str("leadingIcon")
				.filter(|s| !s.is_empty())
				.map(Arc::from),
			blob: p.str("blob").map(str::to_owned),
			atom,
			rich_atom: rich_atom.cloned(),
			plain: plain.map(str::to_owned),
			href,
			paste,
		})
	}

	/// Serializes this decoration with remapped UTF-16 bounds `from..to`.
	fn to_value(&self, from: usize, to: usize) -> Value {
		let mut map = serde_json::Map::new();
		map.insert("from".into(), Value::from(from));
		map.insert("to".into(), Value::from(to));
		if !self.s.is_empty() {
			map.insert("s".into(), Value::String(self.s.clone()));
		}
		if !self.fx.is_empty() {
			map.insert("fx".into(), Value::String(self.fx.clone()));
		}
		if let Some(icon) = &self.leading_icon {
			map.insert("leadingIcon".into(), Value::from(icon.as_ref()));
		}
		if let Some(blob) = &self.blob {
			map.insert("blob".into(), Value::String(blob.clone()));
		}
		if let Some(atom) = self.atom {
			map.insert("atom".into(), Value::Bool(atom));
		}
		if let Some(rich_atom) = &self.rich_atom {
			map.insert("richAtom".into(), rich_atom.clone());
		}
		if let Some(plain) = &self.plain {
			map.insert("plain".into(), Value::String(plain.clone()));
		}
		Value::Object(map)
	}
}

/// One decoration's bounds in the text being edited. While native edits
/// are pending, these can differ from its bounds as last drawn.
#[derive(Clone, Copy)]
struct EditDecor<'a> {
	from:  usize,
	to:    usize,
	decor: &'a Decor,
}

impl<'a> From<&'a Decor> for EditDecor<'a> {
	fn from(decor: &'a Decor) -> Self {
		Self { from: decor.from, to: decor.to, decor }
	}
}

impl EditDecor<'_> {
	fn is_atom(self) -> bool {
		self.decor.atom == Some(true)
	}
}

fn utf16_boundary(text: &str, at: usize) -> usize {
	byte_to_utf16(text, utf16_to_byte(text, at))
}

/// A caret cannot land inside an atom. Keyboard motion chooses the edge
/// in its direction; a tap chooses the nearer UTF-16 boundary.
fn snap_at<'a>(decor: impl Iterator<Item = EditDecor<'a>>, at: usize, bias: Ordering) -> usize {
	decor
		.filter(|d| d.is_atom())
		.find(|d| d.from < at && at < d.to)
		.map_or(at, |d| match bias {
			Ordering::Less => d.from,
			Ordering::Greater => d.to,
			Ordering::Equal if at - d.from <= d.to - at => d.from,
			Ordering::Equal => d.to,
		})
}

/// Widens a range to hold any partially covered atoms, preserving direction.
fn snap_sel<'a>(decor: impl Iterator<Item = EditDecor<'a>> + Clone, sel: Sel) -> Sel {
	if sel.is_empty() {
		let at = snap_at(decor, sel.head, Ordering::Equal);
		return Sel { anchor: at, head: at };
	}
	let (from, to) = sel.range();
	let from = snap_at(decor.clone(), from, Ordering::Less);
	let to = snap_at(decor, to, Ordering::Greater);
	if sel.anchor < sel.head {
		Sel { anchor: from, head: to }
	} else {
		Sel { anchor: to, head: from }
	}
}

/// One piece of the drawn text, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
	/// A run of text with one look.
	Text {
		/// Byte range in the text.
		range:        Range<usize>,
		/// Style tokens of the decorations covering it (space-separated).
		s:            String,
		/// Effect of the last decoration covering it that has one.
		fx:           String,
		/// Icon at the start of this run, never repeated after a split.
		leading_icon: Option<Arc<str>>,
		/// Inside the selection.
		selected:     bool,
	},
	/// The caret (exactly once).
	Caret,
}

/// The byte index of UTF-16 offset `off` in `text`, clamped to its length;
/// an offset inside a surrogate pair rounds down to the character it
/// splits.
pub fn utf16_to_byte(text: &str, off: usize) -> usize {
	text.unit_offset::<u16>(off)
}

/// The character index of UTF-16 offset `off` in `text` (see
/// [`utf16_to_byte`]).
pub fn utf16_to_char(text: &str, off: usize) -> usize {
	text[..utf16_to_byte(text, off)].chars().count()
}

/// Splits `text` into [`Piece`]s: styled runs and the caret between them.
///
/// Runs break at every decoration and selection boundary and at the caret;
/// adjacent runs with the same look merged, and the caret between them.
/// `cursor`, `anchor` and the decorations are UTF-16 offsets; the selection
/// spans `anchor`..`cursor` (either order; none when equal or absent).
/// Overlapping decorations combine their tokens in `decor` order.
pub fn pieces(text: &str, cursor: usize, anchor: Option<usize>, decor: &[Decor]) -> Vec<Piece> {
	let caret = utf16_to_byte(text, cursor);
	let sel = anchor
		.map(|a| utf16_to_byte(text, a))
		.filter(|&a| a != caret)
		.map(|a| a.min(caret)..a.max(caret));
	let spans: Vec<(Range<usize>, &Decor)> = decor
		.iter()
		.map(|d| (utf16_to_byte(text, d.from)..utf16_to_byte(text, d.to), d))
		.filter(|(r, _)| r.start < r.end)
		.collect();
	let mut cuts = vec![0, text.len(), caret];
	if let Some(sel) = &sel {
		cuts.extend([sel.start, sel.end]);
	}
	for (r, _) in &spans {
		cuts.extend([r.start, r.end]);
	}
	cuts.sort_unstable();
	cuts.dedup();
	let mut starts: Vec<usize> = (0..spans.len()).collect();
	starts.sort_by_key(|&i| spans[i].0.start);
	let mut starts = starts.into_iter().peekable();
	// The decorations over the run at hand, in `decor` order.
	let mut covering: Vec<usize> = Vec::new();
	let mut out = Vec::new();
	for &[a, b] in cuts.array_windows() {
		if a == caret {
			out.push(Piece::Caret);
		}
		// Whether a chat's link starts or ends here.
		let mut link_edge = false;
		covering.retain(|&i| {
			let (r, d) = &spans[i];
			let covers = r.end > a;
			link_edge |= !covers && d.href.is_some();
			covers
		});
		while let Some(i) = starts.next_if(|&i| spans[i].0.start == a) {
			link_edge |= spans[i].1.href.is_some();
			covering.insert(covering.partition_point(|&other| other < i), i);
		}
		let mut s = String::new();
		let mut fx = String::new();
		let mut leading_icon = None;
		for (r, d) in covering.iter().map(|&i| &spans[i]) {
			if r.start == a && d.leading_icon.is_some() {
				leading_icon.clone_from(&d.leading_icon);
			}
			if !d.s.is_empty() {
				if !s.is_empty() {
					s.push(' ');
				}
				s.push_str(&d.s);
			}
			if !d.fx.is_empty() {
				fx.clone_from(&d.fx);
			}
		}
		let selected = sel.as_ref().is_some_and(|r| r.start <= a && r.end >= b);
		if leading_icon.is_none()
			&& let Some(Piece::Text { range, s: ps, fx: pfx, selected: psel, .. }) = out.last_mut()
			&& *ps == s
			&& *pfx == fx
			&& *psel == selected
			// Equally styled neighbours can still open different chats.
			&& !link_edge
		{
			range.end = b;
			continue;
		}
		out.push(Piece::Text { range: a..b, s, fx, leading_icon, selected });
	}
	if caret == text.len() {
		out.push(Piece::Caret);
	}
	out
}

/// Splits the byte range `range` at the styled runs `runs` (sorted,
/// disjoint byte ranges of the whole text: the highlighter's tokens or the
/// Markdown looks): each part with the style on it, `None` between runs.
pub fn tokenize<T: Copy>(
	range: Range<usize>,
	runs: &[(Range<usize>, T)],
) -> Vec<(Range<usize>, Option<T>)> {
	let mut out = Vec::new();
	let mut at = range.start;
	let first = runs.partition_point(|(r, _)| r.end <= range.start);
	for (r, token) in &runs[first..] {
		if r.start >= range.end {
			break;
		}
		let (start, end) = (r.start.max(at), r.end.min(range.end));
		if start > at {
			out.push((at..start, None));
		}
		out.push((start..end, Some(*token)));
		at = end;
	}
	if at < range.end {
		out.push((at..range.end, None));
	}
	out
}

/// The scroll offset that shows `[start, end)` of content `content` long in
/// a viewport `view` long now scrolled to `scroll`: unchanged when it shows,
/// else the least move, clamped to the scrollable range.
pub fn reveal(start: f32, end: f32, scroll: f32, view: f32, content: f32) -> f32 {
	let max = (content - view).max(0.0);
	let to = if start < scroll {
		start
	} else if end > scroll + view {
		end - view
	} else {
		scroll
	};
	to.clamp(0.0, max)
}

/// What the text element shows (compared before redrawing it).
#[derive(Clone, Debug, Default, PartialEq)]
struct Drawn {
	/// The text.
	text:        String,
	/// Its pieces.
	pieces:      Vec<Piece>,
	/// Ghost suffix at the caret ([`Ed::ghost_shown`]).
	ghost:       String,
	/// Placeholder spans (shown when the text is empty).
	placeholder: Vec<Span>,
	/// Prompt spans.
	prompt:      Vec<Span>,
	/// Highlighted token runs (byte ranges of `text`), when it is code.
	syntax:      Vec<(Range<usize>, Token)>,
	/// Markdown looks (byte ranges of `text`), when it draws its Markdown.
	md:          Vec<(Range<usize>, Look)>,
	/// Typeset `$$…$$` formulas drawn in place of their hidden source bytes.
	md_math:     Vec<DrawnMath>,
	/// IME composition at the caret.
	preedit:     Option<Preedit>,
	/// Typing kept or sent for the program ([`Ahead::shown`]), drawn at the
	/// caret.
	ahead:       String,
	/// Per-line gutter spans, drawn at the start of each line.
	gutter:      Vec<Vec<Span>>,
	/// Per-line end-of-line virtual text, drawn at the end of each line.
	virt:        Vec<Vec<Span>>,
	/// The part of the text (bytes) a picker's search bar shows in the
	/// field's place ([`elide`]).
	elided:      Option<Range<usize>>,
	/// The yield-queue prefix (bytes) drawn as `↳` ([`queue_prefix`]).
	queue:       Option<Range<usize>>,
	/// Linked decorations (bytes) and what they open ([`links`]).
	links:       Vec<(Range<usize>, String)>,
	/// Pasted-text decorations (bytes, UTF-16 `from`) that edit on click
	/// ([`pastes`]).
	pastes:      Vec<(Range<usize>, usize)>,
}

/// One line of an editor's code text.
struct Line {
	/// Its text.
	text:  String,
	/// Its highlighted spans (line byte ranges): the last that landed, so
	/// an edited line keeps its colors until the new ones arrive.
	spans: Option<Spans>,
}

/// A drawn editor or input.
#[derive(Default)]
struct Ed {
	/// The scroller.
	scroll:     Option<NodeId>,
	/// The text flow.
	text:       Option<NodeId>,
	/// The caret beam.
	caret:      Option<NodeId>,
	/// The vim mode chip.
	mode:       Option<NodeId>,
	/// The resting scrollbar thumb ([`place_thumb`]).
	thumb:      Option<NodeId>,
	/// Content drawn.
	drawn:      Option<Drawn>,
	/// Mode label drawn.
	shown:      Option<String>,
	/// `maxLines` applied.
	lines:      Option<usize>,
	/// The text's grammar (`lang`).
	grammar:    Option<Grammar>,
	/// The text's lines while it has a grammar.
	code:       Vec<Line>,
	/// The highlight of the text (running, or finished and resumable).
	hl:         Option<Hl>,
	/// The text's Markdown structure while it draws its Markdown.
	preview:    Option<Preview>,
	/// The node has the document's focus: its syntax shows at the caret.
	focused:    bool,
	/// The program's caret (UTF-16, within the text) as drawn: as last
	/// sent, or where a native edit just moved it.
	cursor:     usize,
	/// The program's caret as it last sent it.
	reported:   usize,
	/// The program's ghost (a suffix it suggests at its caret) as last
	/// sent; none for a secret.
	ghost:      String,
	/// A key accepting the ghost went to the program, which has changed
	/// neither it nor the text since ([`take_suggestion`]).
	accepted:   bool,
	/// The text and caret expected once the program reads the input sent
	/// to it ([`editing::Predict`]).
	predict:    Predict,
	/// A whole-field edit sent over a wake checkpoint. Unlike ordinary
	/// typing this can replace any text and leave the caret anywhere.
	/// `Some(true)` is a predicted submission, not a recoverable edit.
	replay_end: Option<bool>,
	/// What the user edited while the program's link was lost
	/// ([`go_offline`]), drawn in place of the program's text until the
	/// program shows it ([`resend`]).
	unsent:     Option<Unsent>,
	/// The text's geometry as last read for the host's text system
	/// ([`host_text`]); dropped when the text draws anew.
	geom:       Option<Geom>,
	/// The last committed caret box read for the host's text system.
	host_caret: Option<HostCaret>,
	/// The program's selection anchor as last sent.
	anchor:     Option<usize>,
	/// The decorations as last sent.
	decor:      Vec<Decor>,
	/// Legacy phone fallback: ⌫ at a bold token's end takes it whole.
	atomic:     bool,
	/// The program edits modally (a vim `mode`) or not at all (`readonly`):
	/// native editing steps aside.
	modal:      bool,
	/// Prompt composers filter completions on edits, not visual preedit.
	prompt:     bool,
	/// The native selection, drawn instead of the program's caret and
	/// anchor; dropped when the text changes.
	sel:        Option<Sel>,
	/// The word (text bytes) a double click selected, while its button
	/// stays down: moves extend the selection from it by words.
	word:       Option<(usize, usize)>,
	/// A finger held in the focused field ([`hold`]), until it lifts.
	hold:       Option<Hold>,
	/// The host's text system selected under the finger or pen still down
	/// ([`select`]: its long press or double tap, Android's): the lift is
	/// that selection's, not a click placing the caret ([`pointer_up`]).
	host_held:  bool,
	/// The x (viewport px) a run of ↑/↓ keeps to.
	goal:       Option<f32>,
	/// Where the caret is drawn: its offset from the text flow's padding
	/// box (layout px, [`place_caret`]).
	at:         Vec2,
	/// The translation written on the caret for it: [`Self::at`] in the
	/// flow's CSS px, which change with its zoom too.
	shift:      Vec2,
	/// Where the caret was last scrolled into view ([`scroll_to`]).
	revealed:   Option<Revealed>,
	/// The IME composition drawn at the caret ([`compose`]).
	preedit:    Option<Preedit>,
	/// Typing kept for a program that cannot read input yet.
	ahead:      Ahead,
	/// Gutter padding applied to `text` (`PaddingLeft` in CSS px), when
	/// non-zero.
	gutter_pad: Option<f32>,
	/// The addons drawn.
	addons:     Option<Addons>,
	/// Their elements, removed when the addons change.
	parts:      Vec<NodeId>,
	/// A secret field's eye button.
	eye:        Option<NodeId>,
	/// The program's text while the field is `secret` (what is drawn may
	/// be its dots).
	secret:     Option<String>,
	/// A secret field shows its text.
	showing:    bool,
	/// The `reveal` prop last drawn (`None` before the first draw or while
	/// not secret).
	reveal:     Option<bool>,
	/// The node's local-state identity while secret (the eye's choice).
	key:        Option<LocalKey<'static>>,
}

/// A draft edited while the program's link was lost ([`Ed::unsent`]).
#[derive(Clone, Debug)]
struct Unsent {
	/// Its text and caret (UTF-16).
	draft: Echo,
	/// The program's text the last `edit` sending it was measured against,
	/// and when that went (document ms): over the same connection it goes
	/// again only once the program's text moved on ([`resend`]). `None` until
	/// it goes over the current one: losing the link clears it
	/// ([`go_offline`]).
	over:  Option<(String, f64)>,
}

/// A finger's long press in the focused field ([`hold`]).
#[derive(Clone, Copy)]
struct Hold {
	/// Where the long press fired (viewport px).
	at:      Vec2,
	/// The finger moved past the touch slop since: it drags the caret, and
	/// its lift asks for no menu.
	dragged: bool,
}

/// Where an editor's text is drawn, for the host's text system
/// ([`HostText::lines`]).
struct Geom {
	/// The text flow's viewport box it was read in: a box moved since
	/// (scrolled, resized) reads it anew.
	at:    gfx::Rect,
	/// The lines.
	lines: Vec<FieldLine>,
}

/// A caret's viewport box and the document state it was read from.
struct HostCaret {
	node:       NodeId,
	generation: u64,
	placement:  stencil_ui::layout::PlacementEpoch,
	scale:      f32,
	rect:       gfx::Rect,
}

impl HostCaret {
	fn read(cache: &mut Option<Self>, ui: &Document, node: NodeId) -> gfx::Rect {
		if ui.needs_flush() || ui.placement_animating(node) {
			*cache = None;
			return ui.rect_now(node).raw();
		}
		let generation = ui.generation();
		let placement = ui.placement_epoch();
		let scale = ui.scale;
		if let Some(old) = cache.as_ref()
			&& (old.node, old.generation, old.placement, old.scale)
				== (node, generation, placement, scale)
		{
			return old.rect;
		}
		let rect = ui.rect_now(node).raw();
		*cache = Some(Self { node, generation, placement, scale, rect });
		rect
	}
}

/// Typing a field keeps while its program cannot read input yet (the
/// `typeahead` prop, `docs/src/protocol/input.md`): drawn at the caret as
/// if typed there, it goes to the program as typed when the prop clears, or
/// first when a key the field does not keep goes to the program
/// ([`send_kept`]). Sent, it draws until the program's text changes, or,
/// sent ahead of a key while the prop is set, until the prop clears.
#[derive(Default)]
struct Ahead {
	/// The prop is set on a field edited as typed (no `mode`, not
	/// `readonly`): text typed into it is kept.
	on:   bool,
	/// Typed and kept from the program.
	kept: String,
	/// Sent to the program, drawn until its text moves on from `over` (or
	/// the prop clears, when it went ahead of a key).
	sent: String,
	/// The program's text when `sent` went out.
	over: String,
}

impl Ahead {
	/// What draws at the caret: the text sent, then the text kept.
	fn shown(&self) -> String {
		format!("{}{}", self.sent, self.kept)
	}

	/// Takes the kept text for sending; it draws as sent until the program's
	/// `text` changes. `None` when nothing is kept.
	fn send(&mut self, text: &str) -> Option<String> {
		if self.kept.is_empty() {
			return None;
		}
		text.clone_into(&mut self.over);
		let kept = std::mem::take(&mut self.kept);
		self.sent.push_str(&kept);
		Some(kept)
	}
}

/// One text node drawing part of the editor's text.
#[derive(Clone, Copy, Debug)]
struct Run {
	/// The text node.
	node:  NodeId,
	/// Its first byte in the text.
	start: usize,
	/// Its length in bytes.
	len:   usize,
}
/// An editor's [`runs`], read once for all the ops of one [`accepts`] pass:
/// a long draft has thousands.
#[derive(Default)]
pub struct TextRuns(OnceCell<Option<Vec<Run>>>);

/// A misspelled word drawn in an editor (a `typo` decoration) and its
/// replacement guesses, for a context menu ([`crate::View::misspelling_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Misspelling {
	/// The editor node.
	pub node:    String,
	/// The word's UTF-16 range in the editor's text.
	pub range:   Range<usize>,
	/// The word.
	pub word:    String,
	/// Replacements, best first (possibly none).
	pub guesses: Vec<String>,
}

/// What a native edit hands the host ([`crate::View::edit`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edited {
	/// The `edit` event for the program (its `sf` unset).
	pub event: Option<Value>,
	/// What goes on the clipboard.
	pub copy:  Option<Copied>,
	/// The input still goes on to the program, after the event: text typed
	/// over a picker's selected query, which the event clears first.
	pub pass:  bool,
}

impl Ed {
	/// The decorations in the text native editing operates on.
	fn edit_decor(&self, now: f64) -> impl Iterator<Item = EditDecor<'_>> + Clone {
		let splices = self.predict.splices(now);
		self.decor.iter().filter_map(move |decor| {
			let (from, to) = splices
				.clone()
				.try_fold((decor.from, decor.to), |(from, to), splice| splice.preserve(from, to))?;
			Some(EditDecor { from, to, decor })
		})
	}

	/// Clipboard projections for the decorations the copied range covers.
	fn copied(&self, text: String, from: usize, now: f64) -> Copied {
		let to = from + len16(&text);
		let mut decor: Vec<_> = self
			.edit_decor(now)
			.filter(|d| from <= d.from && d.from < d.to && d.to <= to)
			.map(|d| CopiedDecor {
				range:     utf16_to_byte(&text, d.from - from)..utf16_to_byte(&text, d.to - from),
				blob:      d.decor.blob.clone(),
				rich_atom: d.decor.rich_atom.clone(),
				plain:     d.decor.plain.clone(),
			})
			.collect();
		decor.sort_by_key(|d| {
			(d.range.start, d.rich_atom.is_none(), d.plain.is_none(), d.blob.is_none())
		});
		Copied { text, decor }
	}

	/// The selection `op` works on, or the whole atom it deletes at `cursor`.
	fn sel_for(
		&self,
		text: &str,
		op: Op<'_>,
		cursor: usize,
		now: f64,
		mut drawn: impl FnMut(usize, Motion) -> Option<usize>,
	) -> Option<Sel> {
		let mut decor = self.edit_decor(now);
		let sel = self
			.sel
			.filter(|_| !(self.predict.expired(now) && self.predict.has_splices()))
			.or_else(|| {
				self
					.predict
					.newest()
					.is_none()
					.then_some(Sel { anchor: self.anchor?, head: cursor })
			});
		if let Some(sel) = sel.filter(|s| !s.is_empty()) {
			return Some(snap_sel(decor, sel));
		}
		let motion = match op {
			Op::Command(EditCommand::DeleteBackward) => Motion::Left,
			Op::Command(EditCommand::DeleteForward) => Motion::Right,
			Op::Command(EditCommand::DeleteWordBackward) => Motion::WordLeft,
			Op::Command(EditCommand::DeleteWordForward) => Motion::WordRight,
			Op::Command(EditCommand::DeleteToLineStart) => Motion::LineStart,
			Op::Command(EditCommand::DeleteToLineEnd) => Motion::LineEnd,
			_ => return None,
		};
		if decor.clone().any(EditDecor::is_atom) {
			let head = if motion.is_drawn() {
				drawn(cursor, motion)
			} else {
				None
			}
			.unwrap_or_else(|| editing::step(text, cursor, motion));
			let sel = Sel { anchor: cursor, head };
			let (from, to) = sel.range();
			if from < to
				&& decor
					.clone()
					.any(|d| d.is_atom() && from < d.to && d.from < to)
			{
				return Some(snap_sel(decor, sel));
			}
		}
		if motion == Motion::Left && self.atomic {
			return decor
				.find(|d| {
					d.from < d.to
						&& d.to == cursor
						&& d.decor.atom.is_none()
						&& d.decor.s.split_whitespace().any(|t| t == "strong")
				})
				.map(|d| Sel { anchor: d.from, head: d.to });
		}
		None
	}

	/// Plans native editing with indivisible atoms; ordinary moves without
	/// a selection remain the program's except when stepping over an atom.
	/// `local` (no program runs: its surface hibernated) plans here what
	/// would be the program's too ([`editing::plan_local`]), a delete
	/// taking whole any atom it reaches into.
	#[expect(clippy::too_many_arguments, reason = "the plan's inputs, all read once")]
	fn plan(
		&self,
		text: &str,
		cursor: usize,
		sel: Option<Sel>,
		op: Op<'_>,
		now: f64,
		drawn: impl FnMut(usize, Motion) -> Option<usize>,
		local: bool,
	) -> Option<Plan> {
		let decor = self.edit_decor(now);
		let motion = match op {
			Op::Command(cmd) => Motion::of(cmd),
			Op::Insert(_) => None,
		};
		if sel.is_none()
			&& let Some((
				m @ (Motion::Left | Motion::Right | Motion::WordLeft | Motion::WordRight),
				false,
			)) = motion
			&& decor.clone().any(EditDecor::is_atom)
		{
			let at = editing::step(text, cursor, m);
			let (from, to) = (at.min(cursor), at.max(cursor));
			if from < to
				&& decor
					.clone()
					.any(|d| d.is_atom() && from < d.to && d.from < to)
			{
				return Some(Plan::Caret(snap_at(decor, at, at.cmp(&cursor))));
			}
		}
		let plan = match editing::plan(text, cursor, sel, op, drawn) {
			Some(plan) => plan,
			None if local => match editing::plan_local(text, cursor, op)? {
				Plan::Replace { mut from, mut to, text, copy } if from < to => {
					for d in decor.clone() {
						if d.is_atom() && from < d.to && d.from < to {
							from = from.min(d.from);
							to = to.max(d.to);
						}
					}
					Plan::Replace { from, to, text, copy }
				},
				plan => plan,
			},
			None => return None,
		};
		let origin = sel.map_or(cursor, |s| s.head);
		let bias = |at: usize| match motion {
			Some((m, _)) if m.is_vertical() => Ordering::Equal,
			Some((m, _)) if m.backward() => Ordering::Less,
			Some(_) => Ordering::Greater,
			None => at.cmp(&origin),
		};
		Some(match plan {
			Plan::Select(mut s) => {
				s.head = snap_at(decor.clone(), s.head, bias(s.head));
				Plan::Select(snap_sel(decor, s))
			},
			Plan::Caret(at) => Plan::Caret(snap_at(decor, at, bias(at))),
			plan => plan,
		})
	}

	/// The text and caret native editing works on at `now`: the program's
	/// newest expected state ([`editing::Predict`]), else the text it last
	/// sent with the caret drawn. `None` before the first draw.
	fn state(&self, now: f64) -> Option<(&str, usize)> {
		if let Some(u) = &self.unsent {
			return Some((u.draft.text.as_str(), u.draft.cursor));
		}
		if let Some(e) = self.predict.newest().filter(|_| !self.predict.expired(now)) {
			return Some((e.text.as_str(), e.cursor));
		}
		let d = self.drawn.as_ref()?;
		Some((d.text.as_str(), self.cursor))
	}

	/// [`Ed::state`], owned.
	fn echo(&self, now: f64) -> Option<Echo> {
		self
			.state(now)
			.map(|(text, cursor)| Echo { text: text.to_owned(), cursor })
	}

	/// Expects the program to show `next` after input sent just now. Never
	/// for a field drawn as dots, whose drawing is not its text.
	fn expect(&mut self, next: Echo, splice: Option<Splice>) {
		let (Some(d), false) = (&self.drawn, self.masked()) else {
			return;
		};
		let reported = self.reported;
		self
			.predict
			.expect(|| Echo { text: d.text.clone(), cursor: reported }, next, splice);
	}

	fn expect_edit(&mut self, next: Echo, from: usize, to: usize, inserted: usize) {
		let splice = (from != to || inserted != 0).then_some(Splice { from, to, inserted });
		self.expect(next, splice);
	}

	fn clear_prediction(&mut self) {
		if self.predict.has_splices() {
			self.sel = None;
		}
		self.predict.clear();
	}

	/// Input of unknown effect went to the program
	/// ([`editing::Predict::hold`]).
	fn hold(&mut self) {
		let (Some(d), false) = (&self.drawn, self.masked()) else {
			return;
		};
		let reported = self.reported;
		self
			.predict
			.hold(|| Echo { text: d.text.clone(), cursor: reported });
	}

	/// Input that leaves nothing to expect went to the program
	/// ([`editing::Predict::forwarded`]).
	fn forwarded(&mut self) {
		let (Some(d), false) = (&self.drawn, self.masked()) else {
			self.clear_prediction();
			return;
		};
		if self.predict.has_splices() {
			self.sel = None;
		}
		let reported = self.reported;
		self
			.predict
			.forwarded(|| Echo { text: d.text.clone(), cursor: reported });
	}

	fn expire_prediction(&mut self, now: f64) {
		if self.predict.expired(now) && self.predict.has_splices() {
			self.sel = None;
		}
		self.predict.expire(now);
	}

	/// Maps a caret in the text the program will hold back to its drawing.
	fn shown_caret(&self, at: usize, now: f64) -> usize {
		let at = self
			.predict
			.splices(now)
			.rev()
			.fold(at, |at, s| s.inverse().point(at, true));
		snap_at(self.decor.iter().map(EditDecor::from), at, Ordering::Equal)
	}

	/// Picks whole atoms in the drawing and maps that selection into the
	/// text the program will hold when Copy, Cut or Paste reaches it.
	fn select_drawn(&mut self, sel: Sel, now: f64) {
		let sel = snap_sel(self.decor.iter().map(EditDecor::from), sel);
		let sel = editing::project_selection(sel, self.predict.splices(now));
		let sel = snap_sel(self.edit_decor(now), sel);
		self.sel = (!sel.is_empty()).then_some(sel);
	}

	/// The caret and anchor drawn: the native selection's, else the
	/// program's.
	fn selection(&self, now: f64) -> (usize, Option<usize>) {
		if let Some(sel) = self.sel {
			let shown =
				editing::project_selection(sel, self.predict.splices(now).rev().map(Splice::inverse));
			let shown = snap_sel(self.decor.iter().map(EditDecor::from), shown);
			(shown.head, (!shown.is_empty()).then_some(shown.anchor))
		} else {
			(self.cursor, self.anchor)
		}
	}

	/// The ghost drawn after the caret and the typing `ahead` of the program
	/// at it: the program's while the caret drawn is its own, less the
	/// typing when the ghost leads with it (else none, the program's next
	/// frame places it anew); none at a native selection's head or at a
	/// caret moved ahead of the program.
	fn ghost_shown(&self, ahead: &str) -> &str {
		if self.sel.is_none() && self.cursor == self.reported {
			self.ghost.strip_prefix(ahead).unwrap_or_default()
		} else {
			""
		}
	}

	/// Whether the text draws as dots (a secret field its eye has not
	/// revealed).
	const fn masked(&self) -> bool {
		self.secret.is_some() && !self.showing
	}

	/// The IME composition as drawn: as dots while [`Ed::masked`], each
	/// UTF-16 unit one as the text's are, its caret at the same offset.
	fn preedit_shown(&self) -> Option<Preedit> {
		let p = self.preedit.as_ref()?;
		if !self.masked() {
			return Some(p.clone());
		}
		let at = |byte: usize| byte_to_utf16(&p.text, byte) * '•'.len_utf8();
		Some(Preedit {
			text:   mask(&p.text),
			cursor: p.cursor.map(|(start, end)| (at(start), at(end))),
		})
	}

	/// The typing drawn at the caret over program text `text`: kept or sent
	/// for the program ([`Ahead::shown`], as dots while [`Ed::masked`]), else
	/// the typing expected there ([`Ed::expected_typing`]).
	fn ahead_shown(&self, text: &str, now: f64) -> Cow<'_, str> {
		if self.ahead.sent.is_empty() && self.ahead.kept.is_empty() {
			return Cow::Borrowed(self.expected_typing(text, now).unwrap_or_default());
		}
		let ahead = self.ahead.shown();
		Cow::Owned(if self.masked() { mask(&ahead) } else { ahead })
	}

	/// What the newest expectation types at the caret over program text
	/// `text` while nothing is selected: `None` unless it inserts that and
	/// changes nothing else (a ⌫ or an `edit` event draws once the program
	/// echoes it).
	fn expected_typing(&self, text: &str, now: f64) -> Option<&str> {
		if self.sel.is_some() || self.predict.expired(now) {
			return None;
		}
		let e = self.predict.newest()?;
		let at = utf16_to_byte(text, self.cursor);
		let typed = e.text.strip_circumfix(&text[..at], &text[at..])?;
		(!typed.is_empty() && e.cursor == self.cursor + len16(typed)).then_some(typed)
	}

	/// The Markdown looks and typeset formulas of `text` around the caret and
	/// selection drawn; none unless it draws its Markdown.
	fn md(&self, text: &str, now: f64) -> (Vec<(Range<usize>, Look)>, Vec<DrawnMath>) {
		let Some(preview) = &self.preview else {
			return (Vec::new(), Vec::new());
		};
		let caret = self.focused.then(|| {
			let (cursor, anchor) = self.selection(now);
			let (a, b) = (utf16_to_byte(text, cursor), utf16_to_byte(text, anchor.unwrap_or(cursor)));
			a.min(b)..a.max(b)
		});
		(preview.looks(text.len(), caret.clone()), preview.math(caret))
	}

	/// The text byte drawn under viewport point `at`; `None` off the text
	/// (on its prompt, ghost or placeholder) or before it is drawn.
	fn byte_under(&self, ui: &Document, at: Vec2) -> Option<usize> {
		let d = self.drawn.as_ref()?;
		let runs = runs(ui, self.text?, d)?;
		byte_at(ui, &runs, ui.text_position_at(at)?)
	}

	/// Selects from the double-clicked word `origin` through the word at
	/// text byte `at`, either way, as a text field's double-click drag does.
	fn select_words(&mut self, origin: (usize, usize), at: usize, now: f64) {
		let Some(d) = &self.drawn else { return };
		let (a, b) = segment::word_at(d.text.as_str(), at);
		let (anchor, head) = if a < origin.0 {
			(origin.1, a)
		} else {
			(origin.0, b.max(origin.1))
		};
		self.select_drawn(
			Sel { anchor: byte_to_utf16(&d.text, anchor), head: byte_to_utf16(&d.text, head) },
			now,
		);
		self.goal = None;
	}

	/// Redraws the text after the native selection or the caret changed
	/// locally.
	fn reselect(&mut self, ui: &mut Document, el: NodeId) {
		ui.toggle_class(el, "selecting", self.sel.is_some());
		let (cursor, anchor) = self.selection(ui.now);
		let (Some(flow), Some(caret), Some(d)) = (self.text, self.caret, self.drawn.as_ref()) else {
			return;
		};
		let next = pieces(&d.text, cursor, anchor, &self.decor);
		let (md, md_math) = self.md(&d.text, ui.now);
		// No typing draws ahead of the program over a native selection.
		let ahead = self.ahead_shown(&d.text, ui.now);
		let ahead = (d.ahead != *ahead).then(|| ahead.into_owned());
		let shown = self.ghost_shown(ahead.as_deref().unwrap_or(&d.ahead));
		let ghost = (d.ghost != shown).then(|| shown.to_owned());
		let Some(d) = self.drawn.as_mut() else { return };
		if d.pieces != next
			|| d.md != md
			|| d.md_math != md_math
			|| ghost.is_some()
			|| ahead.is_some()
		{
			// Markdown syntax shows at the caret and hides away from it, and
			// the text after the caret makes room for a ghost or typing.
			if d.md != md || d.md_math != md_math || ghost.is_some() || ahead.is_some() {
				self.geom = None;
			}
			d.pieces = next;
			d.md = md;
			d.md_math = md_math;
			if let Some(ghost) = ghost {
				d.ghost = ghost;
			}
			if let Some(ahead) = ahead {
				mark_draft(ui, el, &d.text, &ahead);
				d.ahead = ahead;
			}
			draw(ui, flow, caret, d);
		}
	}

	/// Takes `text` in `grammar`; starts a highlight when either changed and
	/// returns its generation for [`poll`].
	fn highlight(&mut self, text: &str, grammar: Option<Grammar>) -> Option<u64> {
		if grammar != self.grammar {
			self.code.clear();
			self.hl = None;
			self.grammar = grammar;
		}
		let grammar = self.grammar.clone()?;
		// The first line that changed: the highlight resumes above it.
		let mut changed = None;
		let mut rows = Vec::new();
		let mut at = 0;
		for (i, t) in text.split('\n').enumerate() {
			rows.push(at..at + t.len());
			at += t.len() + 1;
			match self.code.get_mut(i) {
				Some(l) if l.text == t => {},
				Some(l) => {
					t.clone_into(&mut l.text);
					changed.get_or_insert(i);
				},
				None => {
					self.code.push(Line { text: t.to_owned(), spans: None });
					changed.get_or_insert(i);
				},
			}
		}
		if self.code.len() > rows.len() {
			self.code.truncate(rows.len());
			changed.get_or_insert(rows.len());
		}
		let changed = changed?;
		let (source, rows): (Arc<str>, Arc<[Range<usize>]>) = (Arc::from(text), Arc::from(rows));
		match &mut self.hl {
			Some(hl) => hl.edit(grammar, source, rows, changed),
			None => self.hl = Some(Hl::source(grammar, source, rows, usize::MAX)),
		}
		self.hl.as_ref().map(Hl::generation)
	}

	/// The token runs over the whole text; stale spans that no longer fit
	/// their line's characters are dropped.
	fn syntax(&self) -> Vec<(Range<usize>, Token)> {
		let mut out = Vec::new();
		let mut at = 0;
		for l in &self.code {
			for (token, r) in l.spans.iter().flatten() {
				if l.text.get(r.clone()).is_some_and(|s| !s.is_empty()) {
					out.push((at + r.start..at + r.end, *token));
				}
			}
			at += l.text.len() + 1;
		}
		out
	}
}

impl Lit for Ed {
	fn hl(&mut self) -> &mut Option<Hl> {
		&mut self.hl
	}

	fn land(&mut self, _ui: &mut Document, stream: usize, line: usize, spans: Spans) {
		if let Some(l) = self.code.get_mut(line).filter(|_| stream == 0) {
			l.spans = Some(spans);
		}
	}

	fn settle(&mut self, ui: &mut Document) {
		let syntax = self.syntax();
		let (Some(flow), Some(caret), Some(d)) = (self.text, self.caret, self.drawn.as_mut()) else {
			return;
		};
		if d.syntax != syntax {
			d.syntax = syntax;
			draw(ui, flow, caret, d);
			self.geom = None;
		}
	}
}

/// The per-line spans of prop `key` (`gutter`, `virt`): one `TspText` entry
/// per line, parsed as spans.
fn lines(p: Props, key: &str) -> Vec<Vec<Span>> {
	p.arr(key).iter().map(Span::parse).collect()
}

/// Builds or patches an `editor` or `input`.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let multi = node.kind() == Kind::Editor;
	let focused = cx.doc().focus() == Some(node.id());
	let composer = cx.env.markdown_composer && multi && in_composer(cx.doc(), node);
	// The yield-queue prefix draws only in a prompt composer.
	let prompt = stencil_term::surface::part::in_prompt_composer(cx.doc(), node);
	let el = m.el;
	if pass.first {
		let id = node.id().to_owned();
		let (down, held, moved, canceled) = (id.clone(), id.clone(), id.clone(), id.clone());
		cx.on(el, EventKind::PointerDown, move |st, ui, ev| pointer_down(st, ui, ev, &down));
		// Before the node's own `menu` actions.
		cx.on_capture(el, EventKind::PointerDown, move |st, ui, ev| hold(st, ui, ev, &held));
		cx.on(el, EventKind::PointerMove, move |st, ui, ev| pointer_move(st, ui, ev, &moved));
		cx.on(el, EventKind::PointerCancel, move |st, _, _| {
			if let Some(m) = st.nodes.get_mut(&canceled) {
				let ed = m.state::<Ed>();
				ed.word = None;
				ed.hold = None;
				ed.host_held = false;
			}
		});
		let clicked = id.clone();
		cx.on(el, EventKind::PointerUp, move |st, ui, ev| pointer_up(st, ui, ev, &id));
		cx.on(el, EventKind::Click, move |st, ui, ev| click(st, ui, ev, el, &clicked));
	}
	if pass.first || m.get::<Ed>().is_none_or(|ed| ed.text.is_none()) {
		build(cx.ui, m);
		hook_scroll(cx, node.id(), m);
	}
	let ui = &mut *cx.ui;
	let p = Props(node.props());
	let ed = m.state::<Ed>();
	// A wake replay draws in place of the checkpoint, but only while the
	// program still reports that checkpoint. Match later typing against
	// the real echo once it arrives, not against this local drawing.
	let replay = if ed.replay_end.is_some() && focused && prompt {
		let text = node.text();
		let len = len16(text);
		let cursor = utf16_boundary(text, p.count("cursor").unwrap_or(len).min(len));
		ed.predict.first_over(text, cursor, ui.now)
	} else {
		None
	};
	if replay.is_none() {
		ed.replay_end = None;
	}
	let unsent = ed.unsent.is_some();
	let queued = cx
		.st
		.editing
		.queued
		.as_deref()
		.filter(|(id, _)| id == node.id())
		.map(|(_, e)| e);
	let draft = ed
		.unsent
		.as_ref()
		.map(|u| &u.draft)
		.or(queued)
		.or(replay)
		.cloned();
	let text = draft
		.as_ref()
		.map_or_else(|| node.text(), |d| d.text.as_str());
	let readonly = p.flag("readonly");
	let placeholder = p.text("placeholder");
	let placeholder_text = text::plain(&placeholder);
	let addons = Addons::parse(p, multi);
	let secret = addons.secret;
	// A secret field's eye: the local choice, until the program's `reveal`
	// changes from what was drawn.
	let asked = p.flag("reveal");
	let local = view::local_key(node);
	let ed = m.state::<Ed>();
	if secret && ed.reveal.is_some_and(|was| was != asked) {
		cx.st.local.checks.remove(&local);
	}
	ed.reveal = secret.then_some(asked);
	let showing = secret && cx.st.local.checks.get(&local).copied().unwrap_or(asked);
	ed.key = secret.then(|| local.into_owned());
	let redrawn = ed.addons.as_ref() != Some(&addons);
	if redrawn {
		draw_addons(ui, el, ed, &addons);
		ed.addons = Some(addons);
	}
	if redrawn || ed.showing != showing {
		show_eye(ui, el, ed.eye, showing);
	}
	ed.showing = showing;
	ed.secret = secret.then(|| text.to_owned());
	let shown: Cow<'_, str> = if ed.masked() {
		Cow::Owned(mask(text))
	} else {
		Cow::Borrowed(text)
	};
	ui.toggle_class(el, "focused", focused);
	ui.toggle_class(el, "readonly", readonly);
	ui.toggle_class(el, "unsent", unsent);
	ui.set_attr(el, "role", "textbox");
	ui.set_attr(el, "aria-multiline", if multi { "true" } else { "false" });
	if readonly {
		ui.set_attr(el, "aria-readonly", "true");
	} else {
		ui.remove_attr(el, "aria-readonly");
	}
	// A name when the program sends no `aria`: the composer's placeholder is
	// a rotating tip, so the editor is the message box; an input is named by
	// its placeholder ("Summary"), else it is a picker's filter field.
	if p.str("aria").is_none() {
		let name = match (multi, placeholder_text.as_str()) {
			(true, _) => tr!("editor.message"),
			(false, "") if secret => tr!("editor.password"),
			(false, "") => tr!("editor.search"),
			(false, ph) => std::borrow::Cow::Borrowed(ph),
		};
		ui.set_attr(el, "aria-label", name.into_owned());
	}
	if placeholder_text.is_empty() {
		ui.remove_attr(el, "aria-placeholder");
	} else {
		ui.set_attr(el, "aria-placeholder", placeholder_text);
	}
	let cursor = draft
		.as_ref()
		.map_or_else(|| p.count("cursor").unwrap_or(usize::MAX), |d| d.cursor);
	let anchor = p.count("anchor").filter(|_| draft.is_none());
	let len = len16(text);
	// The program's decorations mark its own text, not a draft's.
	let decor: Vec<_> = if draft.is_some() {
		Vec::new()
	} else {
		p.arr("decor")
			.iter()
			.filter_map(|d| Decor::parse(d, text, len))
			.collect()
	};
	let gutter = lines(p, "gutter");
	let virt = lines(p, "virt");
	// A secret is never highlighted: its colors would tell its tokens.
	let grammar = p
		.str("lang")
		.filter(|l| !l.is_empty() && !secret)
		.map(|l| Grammar::Name(l.to_owned()));
	ui.toggle_class(el, "code", grammar.is_some());
	// A shell-mode draft is code (`lang`), never Markdown.
	let markdown = composer && grammar.is_none();
	ui.toggle_class(el, "markdown", markdown);
	ui.toggle_class(el, "nowrap", p.flag("nowrap"));
	let mode = p.str("mode").filter(|s| !s.is_empty()).map(str::to_owned);
	let ed = m.state::<Ed>();
	let on = p.flag("typeahead") && mode.is_none() && !readonly;
	// The program's text moved on: what was sent reached it (or never will).
	// Or it reads input again after text went ahead of a key while it could
	// not: that key may have consumed it (Enter sends the draft), leaving the
	// text as it was.
	if !ed.ahead.sent.is_empty() && (ed.ahead.over != text || (ed.ahead.on && !on)) {
		ed.ahead.sent.clear();
	}
	ed.ahead.on = on;
	let typed = if ed.ahead.on {
		None
	} else {
		ed.ahead.send(text)
	};
	let started = ed.highlight(text, grammar.filter(|_| p.bool("highlight") != Some(false)));
	let edited = ed.drawn.as_ref().is_some_and(|d| d.text != shown);
	if !markdown {
		ed.preview = None;
	} else if edited || ed.preview.is_none() {
		ed.preview = Some(Preview::parse(text));
	}
	if edited || ed.focused != focused {
		ed.revealed = None;
	}
	ed.focused = focused;
	let cursor = utf16_boundary(text, cursor.min(len));
	// A selection made over the text expected (the host picking a word
	// typed a moment ago) holds once the program's frame shows that text.
	ed.expire_prediction(ui.now);
	let foreseen = ed.predict.newest().is_some_and(|e| e.text == text);
	let pending_text = ed.predict.has_splices();
	// A secret's drawing is not its text, and keys go to the field the
	// program focuses: input sent to this one went elsewhere.
	if ed.masked() || !focused {
		ed.clear_prediction();
	} else if ed.replay_end.is_none() {
		ed.predict.reconcile(text, cursor, ui.now);
	}
	if edited {
		ed.word = None;
	}
	if ((edited || pending_text) && !foreseen && ed.predict.newest().is_none())
		|| mode.is_some()
		|| readonly
	{
		ed.sel = None;
		ed.word = None;
		ed.goal = None;
	}
	let shown_sel = snap_sel(decor.iter().map(EditDecor::from), Sel {
		anchor: utf16_boundary(text, anchor.unwrap_or(cursor).min(len)),
		head:   cursor,
	});
	// The program moved its caret itself (←/→, typing): a run of ↑/↓
	// starts over from where it is.
	if ed.cursor != shown_sel.head {
		ed.goal = None;
	}
	ed.cursor = shown_sel.head;
	ed.reported = cursor;
	ed.anchor = anchor.map(|_| shown_sel.anchor);
	ed.modal = mode.is_some() || readonly;
	ed.prompt = prompt;
	let ghost = p.str("ghost").filter(|_| !secret).unwrap_or_default();
	if edited || ed.ghost != ghost {
		ed.accepted = false;
	}
	ed.ghost.clear();
	ed.ghost.push_str(ghost);
	// Atom boundaries can change without changing the styled runs.
	let atom = |d: &Decor| (d.atom == Some(true)).then_some((d.from, d.to));
	if ed.geom.is_some()
		&& ed
			.decor
			.iter()
			.filter_map(atom)
			.ne(decor.iter().filter_map(atom))
	{
		ed.geom = None;
	}
	ed.decor = decor;
	ed.atomic = cx.env.phone;
	let ahead = ed.ahead_shown(&shown, ui.now).into_owned();
	let ghost = ed.ghost_shown(&ahead).to_owned();
	mark_draft(ui, el, text, &ahead);
	let (cursor, anchor) = ed.selection(ui.now);
	ui.toggle_class(el, "selecting", ed.sel.is_some());
	let elided = cx
		.st
		.editing
		.elided
		.as_ref()
		.filter(|(id, _)| id == node.id())
		.map(|&(_, range)| range);
	ui.toggle_class(el, "elides", elided.is_some());
	let (md, md_math) = ed.md(text, ui.now);
	let next = Drawn {
		elided: elided.and_then(|range| elided_bytes(&shown, range)),
		pieces: pieces(&shown, cursor, anchor, &ed.decor),
		queue: prompt.then(|| queue_prefix(&shown, &ed.decor)).flatten(),
		links: links(&shown, &ed.decor),
		pastes: pastes(&shown, &ed.decor),
		text: shown.into_owned(),
		ghost,
		placeholder,
		prompt: p.text("prompt"),
		syntax: ed.syntax(),
		md,
		md_math,
		preedit: ed.preedit_shown(),
		ahead,
		gutter,
		virt,
	};
	let lines = if multi {
		p.count("maxLines").filter(|&n| n > 0)
	} else {
		None
	};
	let (Some(scroll), Some(flow), Some(caret), Some(chip)) =
		(ed.scroll, ed.text, ed.caret, ed.mode)
	else {
		return;
	};
	if ed.drawn.as_ref() != Some(&next) {
		// Only preserve a hidden label's width while the source gutter is
		// unchanged.
		if next.preedit.is_some()
			&& ed.gutter_pad.is_some()
			&& ed.drawn.as_ref().is_some_and(|d| d.gutter != next.gutter)
		{
			ed.gutter_pad = None;
			ui.style(flow).clear(P::PaddingLeft);
		}
		draw(ui, flow, caret, &next);
		ed.drawn = Some(next);
		ed.geom = None;
	}
	if ed.shown != mode {
		if let Some(label) = &mode {
			// omp says NORMAL / VISUAL; the chip reads it in sentence case.
			let lower = label.to_ascii_lowercase();
			let mut shown = lower.clone();
			if let Some(first) = shown.get_mut(..1) {
				first.make_ascii_uppercase();
			}
			ui.set_text(chip, &shown);
			ui.set_attr(chip, "data-mode", lower);
			ui.set_attr(chip, "title", tr!("editor.mode_named", label = label));
			// The caret's shape follows the mode (block in normal, beam in
			// insert).
			ui.set_attr(el, "data-mode", label.to_ascii_lowercase());
		} else {
			ui.remove_attr(chip, "data-mode");
			ui.remove_attr(el, "data-mode");
		}
		ui.toggle_class(chip, "on", mode.is_some());
		ed.shown = mode;
	}
	// The cap is the sheet's (`input.css`), so a host's sheet may tighten it
	// (omp's composer: `omp-composer.css`). On the scroller: the editor's own
	// inline style is its common props'.
	if ed.lines != lines {
		match lines {
			Some(n) => ui.style(scroll).var("--sf-ed-lines", n),
			None => ui.style(scroll).clear_var("--sf-ed-lines"),
		};
		ui.toggle_class(el, "capped", lines.is_some());
		ed.lines = lines;
	}
	if let Some(epoch) = started {
		poll::<Ed>(cx.ui, Rc::downgrade(cx.rc), el, node.id().to_owned(), epoch);
	}
	if let Some(text) = typed {
		cx.typed(text);
	}
}

/// Draws IME composition `preedit` at editor `m`'s caret (`None` or empty
/// text: none); true when what it draws changed.
pub fn compose(ui: &mut Document, m: &mut Mounted, preedit: Option<&Preedit>) -> bool {
	let preedit = preedit.filter(|p| !p.text.is_empty());
	let ed = m.state::<Ed>();
	if ed.preedit.as_ref() == preedit {
		return false;
	}
	ed.preedit = preedit.cloned();
	ed.revealed = None;
	ed.geom = None;
	let shown = ed.preedit_shown();
	let (Some(flow), Some(caret), Some(d)) = (ed.text, ed.caret, ed.drawn.as_mut()) else {
		return true;
	};
	d.preedit = shown;
	draw(ui, flow, caret, d);
	true
}

/// Leaves `range` (UTF-16 offsets) of editor `m`'s text, and its caret, out
/// of its drawing (`None`: draws them again).
///
/// True when the text it draws changed. A picker's search bar shows them
/// instead ([`view::elide`]); the editor's next frames keep the range
/// through [`Editing::elided`](view::Editing::elided).
pub fn elide(ui: &mut Document, m: &mut Mounted, range: Option<(usize, usize)>) -> bool {
	let el = m.el;
	ui.toggle_class(el, "elides", range.is_some());
	let ed = m.state::<Ed>();
	let (Some(flow), Some(caret), Some(d)) = (ed.text, ed.caret, ed.drawn.as_mut()) else {
		return false;
	};
	let elided = range.and_then(|range| elided_bytes(&d.text, range));
	if d.elided == elided {
		return false;
	}
	d.elided = elided;
	ed.geom = None;
	draw(ui, flow, caret, d);
	true
}

/// The bytes of `text` the UTF-16 range `range` covers, within the text;
/// `None` when it covers none.
fn elided_bytes(text: &str, (from, to): (usize, usize)) -> Option<Range<usize>> {
	let (from, to) = (utf16_to_byte(text, from), utf16_to_byte(text, to));
	(from < to).then_some(from..to)
}

/// Whether editor `m` is a `secret` field (its text a password, drawn as
/// dots until its eye reveals it).
pub fn is_secret(m: &Mounted) -> bool {
	m.get::<Ed>().is_some_and(|ed| ed.secret.is_some())
}

/// Whether editor `m` shows blank text: the program's as last drawn or
/// expected ([`Ed::state`]) is empty or whitespace, and the editor keeps
/// no typing for it ([`holds`]). False before its first draw.
pub fn is_blank(ui: &Document, m: &Mounted) -> bool {
	m.get::<Ed>().is_some_and(|ed| {
		ed.ahead.kept.is_empty()
			&& ed
				.state(ui.now)
				.is_some_and(|(text, _)| text.trim().is_empty())
	})
}

/// Takes the suggestion editor `m` draws in an empty field, for a key that
/// accepts it: true once, until the program changes its text or ghost.
///
/// Never over text (the program's, typed ahead of it or composed), nor in a
/// field edited modally or not at all.
pub fn take_suggestion(m: &mut Mounted) -> bool {
	if m.get::<Ed>().is_none() {
		return false;
	}
	let ed = m.state::<Ed>();
	let shown = !ed.modal
		&& !ed.accepted
		&& ed.drawn.as_ref().is_some_and(|d| {
			d.text.is_empty() && d.ahead.is_empty() && d.preedit.is_none() && !d.ghost.is_empty()
		});
	ed.accepted |= shown;
	shown
}

/// Whether editor `m` keeps `op` from its program ([`Ahead`]): text typed
/// while its `typeahead` prop is set (no line breaks or other control
/// characters, which go as a paste), and ⌫ while it holds kept text.
pub fn keeps(m: &Mounted, op: Op<'_>) -> bool {
	let Some(ahead) = m.get::<Ed>().map(|ed| &ed.ahead).filter(|a| a.on) else {
		return false;
	};
	match op {
		Op::Insert(text) => !text.is_empty() && !text.contains(char::is_control),
		Op::Command(EditCommand::DeleteBackward) => !ahead.kept.is_empty(),
		Op::Command(_) => false,
	}
}

/// Whether editor `m` holds kept text: the keys it does not keep wait for
/// [`send_kept`] to send it first, and native editing steps aside (its
/// edits would land before the text).
pub fn holds(m: &Mounted) -> bool {
	m.get::<Ed>().is_some_and(|ed| !ed.ahead.kept.is_empty())
}

/// Keeps `op` in editor `m` ([`keeps`]): appends typed text, or erases the
/// last character kept; false when it does not keep `op`.
pub fn keep(ui: &mut Document, m: &mut Mounted, op: Op<'_>) -> bool {
	if !keeps(m, op) {
		return false;
	}
	let ahead = &mut m.state::<Ed>().ahead;
	match op {
		Op::Insert(text) => ahead.kept.push_str(text),
		Op::Command(_) => {
			let at = segment::prev_grapheme(ahead.kept.as_str(), ahead.kept.len());
			ahead.kept.truncate(at);
		},
	}
	redraw_ahead(ui, m);
	true
}

/// Takes the text editor `m` kept, for the host to send its program ahead of
/// a key it does not keep; it draws until the program's text shows it.
pub fn send_kept(m: &mut Mounted) -> Option<String> {
	let ed = m.state::<Ed>();
	// A secret field's own text, not its dots.
	let text = ed
		.secret
		.as_deref()
		.unwrap_or_else(|| ed.drawn.as_ref().map_or_default(|d| d.text.as_str()));
	ed.ahead.send(text)
}

/// Draws the typing at editor `m`'s caret anew ([`Ed::ahead_shown`]), and
/// the ghost after it, when it changed; whether it did.
fn redraw_ahead(ui: &mut Document, m: &mut Mounted) -> bool {
	let el = m.el;
	let ed = m.state::<Ed>();
	let Some(text) = ed.drawn.as_ref().map(|d| d.text.as_str()) else {
		return false;
	};
	let ahead = ed.ahead_shown(text, ui.now);
	if ed.drawn.as_ref().is_some_and(|d| d.ahead == *ahead) {
		return false;
	}
	let ahead = ahead.into_owned();
	let ghost = ed.ghost_shown(&ahead).to_owned();
	let (Some(flow), Some(caret), Some(d)) = (ed.text, ed.caret, ed.drawn.as_mut()) else {
		return false;
	};
	mark_draft(ui, el, &d.text, &ahead);
	d.ahead = ahead;
	d.ghost = ghost;
	draw(ui, flow, caret, d);
	ed.geom = None;
	true
}

/// Marks editor `el` `.empty` while it draws nothing, and publishes how many
/// characters it draws (the program's `text`, then the typing `ahead` at the
/// caret) as `--sf-chars` on the composer holding it
/// (`[data-composer-part=composer]`), for styles that react to typing.
fn mark_draft(ui: &mut Document, el: NodeId, text: &str, ahead: &str) {
	ui.toggle_class(el, "empty", text.is_empty() && ahead.is_empty());
	let composer = ui.ancestors(el).find(|&a| {
		ui.attr(a, "data-composer-part")
			.and_then(|v| v.text())
			.is_some_and(|v| v == "composer")
	});
	if let Some(composer) = composer {
		let chars = text.chars().count() + ahead.chars().count();
		ui.style(composer).var("--sf-chars", chars);
	}
}

/// The yield-queue prefix omp recognizes at the start of a draft (`->` or
/// `=>`: the draft queues as a follow-up), once a decoration covers exactly
/// its two characters, as omp's composer marks it.
fn queue_prefix(text: &str, decor: &[Decor]) -> Option<Range<usize>> {
	let marked = decor.iter().any(|d| (d.from, d.to) == (0, 2));
	(marked && (text.starts_with("->") || text.starts_with("=>"))).then_some(0..2)
}

/// Whether `node` is an editor for a prompt written in Markdown: its composer
/// takes one ([`stencil_term::surface::part::in_markdown_composer`]) and its
/// draft is not code of its own (`lang`).
pub fn takes_markdown_prompt(doc: &TermDoc, node: &Node) -> bool {
	node.kind() == Kind::Editor
		&& Props(node.props()).str("lang").is_none_or(str::is_empty)
		&& stencil_term::surface::part::in_markdown_composer(doc, node)
}

/// Whether this editor requests Markdown drawing, directly or on its container.
fn in_composer(doc: &TermDoc, node: &Node) -> bool {
	let mut at = Some(node);
	while let Some(n) = at {
		if let Some(markdown) = Props(n.props()).bool("markdown") {
			return markdown;
		}
		if stencil_term::surface::part::composer(n) == Some("composer") {
			return true;
		}
		at = n.parent().and_then(|id| doc.get(id));
	}
	false
}

/// Whether native editing applies `op` to editor `m` now.
///
/// Uses the same motion and selection rules as [`edit`], `local` as there.
/// `text_runs` is shared by the ops asked about while nothing changes.
pub fn accepts(ui: &Document, m: &Mounted, op: Op<'_>, local: bool, text_runs: &TextRuns) -> bool {
	edit_plan(ui, m, op, local, text_runs).is_some()
}

/// Plan against the program's expected text and caret. Input dispatch needs
/// an immediate answer; until layout matches that text, use logical lines.
fn edit_plan(
	ui: &Document,
	m: &Mounted,
	op: Op<'_>,
	local: bool,
	text_runs: &TextRuns,
) -> Option<(Plan, Option<Sel>, Option<f32>)> {
	let ed = m.get::<Ed>().filter(|ed| !ed.modal)?;
	let d = ed.drawn.as_ref()?;
	let flow = ed.text?;
	// The program breaks the line where its caret is; one planned here on a
	// caret about to move would land elsewhere.
	if !local && op == Op::Command(EditCommand::InsertNewline) && ed.predict.unconfirmed(ui.now) {
		return None;
	}
	let (text, cursor) = ed.state(ui.now)?;
	let current = !ui.styles().dirty && !ui.layout().dirty && d.text == text;
	let mut goal = ed.goal;
	let mut drawn_at = |at, m| {
		let runs = current
			.then(|| text_runs.0.get_or_init(|| runs(ui, flow, d)).as_deref())
			.flatten();
		drawn(ui, flow, runs, text, at, m, &mut goal)
	};
	let sel = ed.sel_for(text, op, cursor, ui.now, &mut drawn_at);
	let plan = ed.plan(text, cursor, sel, op, ui.now, drawn_at, local)?;
	Some((plan, sel, goal))
}

/// Applies `op` to editor `id` natively ([`super::editing::plan`]).
///
/// Moves
/// its selection, or returns the `edit` event and clipboard text the host
/// passes on. `None` when native editing does not apply (the key goes on to
/// the program). With `local` (no program runs: its surface hibernated),
/// typing and the deletes and moves at the caret apply here too
/// ([`super::editing::plan_local`]): the text expected changes at once, and
/// the `edit` event is the host's to hand the program it wakes.
pub fn edit(
	ui: &mut Document,
	m: &mut Mounted,
	id: &str,
	op: Op<'_>,
	local: bool,
) -> Option<Edited> {
	let (plan, sel, goal) = edit_plan(ui, m, op, local, &TextRuns::default())?;
	let el = m.el;
	let now = ui.now;
	let ed = m.state::<Ed>();
	ed.expire_prediction(now);
	let upright =
		matches!(op, Op::Command(c) if Motion::of(c).is_some_and(|(m, _)| m.is_vertical()));
	ed.goal = goal.filter(|_| upright);
	let mut out = Edited::default();
	match plan {
		// As a mouse selection does ([`pointer_up`]), it replaces the
		// document's, so Copy finds this one.
		Plan::Select(s) => {
			ed.anchor = None;
			ed.sel = (!s.is_empty()).then_some(s);
			ui.clear_selection();
		},
		Plan::Copy(copied) => {
			let from = sel.map_or(0, |s| s.range().0);
			out.copy = Some(ed.copied(copied, from, now));
		},
		// The caret moves at once; the program's next frame confirms it.
		Plan::Caret(at) => {
			let Echo { text, .. } = ed.echo(now)?;
			ed.anchor = None;
			ed.sel = None;
			ed.cursor = ed.shown_caret(at, now);
			out.event = Some(edit_event(id, &text, (at, at), "", at));
			ed.expect(Echo { text, cursor: at }, None);
		},
		// Keys typed before the program answers go to it as usual, landing
		// after the replacement.
		Plan::Replace { from, to, text: with, copy } => {
			let Echo { text, cursor } = ed.echo(now)?;
			ed.anchor = None;
			ed.sel = None;
			out.copy = copy.map(|copy| ed.copied(copy, from, now));
			let inserted = len16(&with);
			out.event = Some(edit_event(id, &text, (from, to), &with, from + inserted));
			ed.expect_edit(Echo { text, cursor }.replaced(from, to, &with), from, to, inserted);
		},
		// The program's next frame shows the text undone, whatever it was.
		Plan::Undo => {
			ed.sel = None;
			ed.predict.clear();
			out.event = Some(json!({ "ev": "undo", "id": id }));
		},
	}
	ed.reselect(ui, el);
	Some(out)
}

/// The program's link is lost: what editor `m` expects it to show at `now`
/// (input that may never reach it) becomes its unsent draft, which native
/// editing edits here from now on ([`drafted`]) and which goes to the
/// program once the link is back ([`resend`]).
///
/// True when this captured a new draft, so the editor must draw again.
/// False when it expected nothing new, is a secret, or already kept a draft:
/// that one draws as before, but the `edit` that last sent it may be lost
/// with the link, so it goes again over the next connection.
pub fn go_offline(m: &mut Mounted, now: f64) -> bool {
	if m.get::<Ed>().is_none() {
		return false;
	}
	let ed = m.state::<Ed>();
	if let Some(unsent) = &mut ed.unsent {
		unsent.over = None;
		return false;
	}
	if ed.masked() || ed.predict.expired(now) {
		return false;
	}
	// A submission clearing the prompt isn't an edit to resend over a
	// draft the program still holds. Later typing is a real edit.
	if ed.replay_end == Some(true) && !ed.predict.has_splices() {
		return false;
	}
	let Some(draft) = ed.predict.newest().cloned() else {
		return false;
	};
	ed.predict.clear();
	ed.unsent = Some(Unsent { draft, over: None });
	true
}

/// Native editing just applied an edit to editor `m` here ([`edit`] with
/// `local`), as its program's link is lost or what was typed meanwhile has
/// yet to reach it: the text and caret it now expects are the draft, sent
/// again from scratch ([`resend`]).
pub fn drafted(m: &mut Mounted) {
	let ed = m.state::<Ed>();
	let Some(draft) = ed.predict.newest().cloned() else {
		return;
	};
	ed.predict.clear();
	ed.unsent = Some(Unsent { draft, over: None });
}

/// Whether editor `m` keeps a draft its program has not shown yet
/// ([`go_offline`]).
pub fn unsent(m: &Mounted) -> bool {
	m.get::<Ed>().is_some_and(|ed| ed.unsent.is_some())
}

/// Whether editor `m` holds input its program does not have: a draft it has
/// not shown yet ([`unsent`]) or typing kept until it reads ([`Ahead`]).
pub fn holds_input(m: &Mounted) -> bool {
	m.get::<Ed>()
		.is_some_and(|ed| ed.unsent.is_some() || !ed.ahead.kept.is_empty())
}

/// Takes the input editor `m` holds ([`holds_input`]) as the text and caret
/// (UTF-16) it draws with it; `None` without any and for a secret field's,
/// which is dropped.
pub fn take_draft(m: &mut Mounted) -> Option<(String, usize)> {
	if !holds_input(m) {
		return None;
	}
	let ed = m.state::<Ed>();
	let ahead = std::mem::take(&mut ed.ahead);
	let (Echo { mut text, cursor }, typed) = if let Some(Unsent { draft, .. }) = ed.unsent.take() {
		// What went out already is part of the draft.
		(draft, ahead.kept)
	} else {
		let text = ed.drawn.as_ref().map_or_default(|d| d.text.clone());
		(Echo { text, cursor: ed.cursor }, ahead.shown())
	};
	if ed.secret.is_some() {
		return None;
	}
	text.insert_str(utf16_to_byte(&text, cursor), &typed);
	Some((text, cursor + typed.encode_utf16().count()))
}

/// The `edit` event bringing editor `m`'s program (node `id`, its text
/// `program`) to the draft edited while its link was lost, the link being
/// back at `now`: all of the program's text replaced, measured against it.
/// Each new connection sends it anew ([`go_offline`]), unless the program
/// already shows it. Over the same one it goes again only once the program's
/// text moved on from what the last one was measured against: an edit that
/// went before the link was lost, landing late, makes the program drop this
/// one (the event's `len`).
/// The draft settles once the program shows its text, or [`EXPECT_MS`]
/// after the program kept showing what the last one was measured against
/// (it took the draft its own way, or would not take it): `None` then, as
/// while nothing is to send.
pub fn resend(m: &mut Mounted, id: &str, program: &str, now: f64) -> Option<Value> {
	if !unsent(m) {
		return None;
	}
	let ed = m.state::<Ed>();
	let unsent = ed.unsent.as_mut()?;
	if unsent.draft.text == program {
		ed.unsent = None;
		return None;
	}
	if let Some((over, at)) = &unsent.over
		&& over == program
	{
		if now - at > EXPECT_MS {
			ed.unsent = None;
		}
		return None;
	}
	unsent.over = Some((program.to_owned(), now));
	let len = len16(program);
	let cursor = unsent.draft.cursor.min(len16(&unsent.draft.text));
	Some(edit_event(id, program, (0, len), &unsent.draft.text, cursor))
}

/// Keep the replay in the normal echo queue, but draw it as a replacement
/// (not a splice over the old caret, nor an offline draft to resend).
pub fn replayed(m: &mut Mounted, draft: Option<String>, cursor: usize, typed: &[String]) {
	let ed = m.state::<Ed>();
	ed.clear_prediction();
	ed.replay_end = Some(draft.is_none());
	let text = draft.unwrap_or_default();
	let cursor = byte_to_utf16(&text, cursor.min(text.len()));
	ed.expect(Echo { text, cursor }, None);
	for text in typed {
		let Some(base) = ed.predict.newest() else {
			break;
		};
		ed.expect_edit(base.typed(text), base.cursor, base.cursor, len16(text));
	}
}

/// Submission or expiry retired the replay outside the render pass.
pub fn replay_finished(m: &Mounted) -> bool {
	m.get::<Ed>()
		.is_some_and(|ed| ed.replay_end.is_some() && ed.predict.newest().is_none())
}

/// The host wrote `sent` to editor `m`'s program at its caret; whether the
/// drawing changed.
///
/// Typing and ⌫ leave what the text and caret will become
/// ([`editing::Predict`]), and the typing expected draws at the caret at
/// once ([`Ed::expected_typing`]). A key of unknown effect leaves it drawn
/// until the program answers ([`editing::Predict::hold`]); one that sends
/// the text drops it. Until then the text and caret are
/// [`editing::Predict::unconfirmed`].
pub fn sent(ui: &mut Document, m: &mut Mounted, sent: Sent<'_>) -> bool {
	if m.get::<Ed>().is_none() {
		return false;
	}
	let now = ui.now;
	let ed = m.state::<Ed>();
	ed.expire_prediction(now);
	let Some(at) = ed.echo(now) else {
		return false;
	};
	match sent {
		Sent::Text(typed) if !typed.is_empty() && !typed.contains(char::is_control) => {
			ed.expect_edit(at.typed(typed), at.cursor, at.cursor, len16(typed));
		},
		Sent::Backspace => {
			let next = at.backspace();
			if next != at {
				let from = next.cursor;
				ed.expect_edit(next, from, at.cursor, 0);
			}
		},
		Sent::Other => ed.hold(),
		Sent::Text(_) | Sent::Submit => ed.forwarded(),
	}
	redraw_ahead(ui, m)
}

/// Editor `m`'s program drew at `now`: the wait of what the editor expects
/// starts ([`editing::Predict::heard`]). Its length (ms) if it started: the
/// host then runs [`lapse`] once it may be over, as no frame may follow.
pub fn heard(m: &mut Mounted, now: f64) -> Option<f64> {
	m.get::<Ed>()?;
	m.state::<Ed>().predict.heard(now)
}

/// Drops what editor `m` expects once its wait is over without a match
/// ([`editing::Predict::expire`]), and the typing drawn for it; whether the
/// drawing changed.
pub fn lapse(ui: &mut Document, m: &mut Mounted) -> bool {
	if m.get::<Ed>().is_none() {
		return false;
	}
	let el = m.el;
	let ed = m.state::<Ed>();
	let selected = ed.sel.is_some();
	ed.expire_prediction(ui.now);
	if selected && ed.sel.is_none() {
		ed.reselect(ui, el);
		return true;
	}
	redraw_ahead(ui, m)
}

/// The host's text system moved editor `m`'s (node `id`) selection to
/// `anchor..focus` (UTF-16 offsets into the text expected, [`host_text`]).
///
/// A caret moves the program's (an `edit` event replacing nothing,
/// returned while it moved, as a click does); a range becomes the native
/// selection. `None` when native editing does not apply.
pub fn select(
	ui: &mut Document,
	m: &mut Mounted,
	id: &str,
	anchor: usize,
	focus: usize,
) -> Option<Edited> {
	let el = m.el;
	if m
		.get::<Ed>()
		.is_none_or(|ed| ed.modal || ed.drawn.is_none())
	{
		return None;
	}
	let now = ui.now;
	let ed = m.state::<Ed>();
	ed.expire_prediction(now);
	let Echo { text, cursor } = ed.echo(now)?;
	let len = len16(&text);
	let sel = snap_sel(ed.edit_decor(now), Sel { anchor: anchor.min(len), head: focus.min(len) });
	let (anchor, focus) = (utf16_boundary(&text, sel.anchor), utf16_boundary(&text, sel.head));
	let mut out = Edited::default();
	ed.goal = None;
	ed.word = None;
	// A long press or double tap selecting while its finger is down: its
	// lift keeps what it selected.
	ed.host_held = ui
		.input()
		.pressed_pointer()
		.is_some_and(|(p, _)| ui.direct(p));
	if anchor == focus {
		ed.anchor = None;
		ed.sel = None;
		if focus != cursor {
			ed.cursor = ed.shown_caret(focus, now);
			out.event = Some(edit_event(id, &text, (focus, focus), "", focus));
			ed.expect(Echo { text, cursor: focus }, None);
		}
	} else {
		ed.sel = Some(Sel { anchor, head: focus });
		ui.clear_selection();
	}
	ed.reselect(ui, el);
	Some(out)
}

/// Editor `m`'s text as the host's text system reads it
/// ([`HostText`]), `None` while native editing steps aside from it (a
/// modal or `readonly` field, typing kept for the program, a `secret`).
///
/// The text and caret are the ones expected ([`Ed::state`]); the selection
/// is the native one, else the program's caret and anchor (while nothing
/// is expected). The frame is the field's visible text box and the caret
/// its caret's; the lines are read off the layout (and kept until the text
/// draws anew or moves), none while the text drawn is not the text expected
/// (the program's, or that with the typing expected at its caret,
/// [`Ed::expected_typing`]), an IME composition draws in it, or layout is
/// stale and nothing was read yet.
pub fn host_text(ui: &Document, m: &mut Mounted) -> Option<HostText> {
	let ed = m.get::<Ed>()?;
	if ed.modal || ed.secret.is_some() || !ed.ahead.kept.is_empty() {
		return None;
	}
	let (scroll, flow) = (ed.scroll?, ed.text?);
	let now = ui.now;
	let (text, cursor) = ed.state(now)?;
	let (anchor, focus) = match ed.sel {
		Some(s) => (s.anchor, s.head),
		None if ed.predict.newest().is_none() => (ed.anchor.unwrap_or(cursor), cursor),
		None => (cursor, cursor),
	};
	let text = text.to_owned();
	let selection = (utf16_to_byte(&text, anchor), utf16_to_byte(&text, focus));
	let live = ed.prompt
		&& match &ed.preedit {
			Some(p) if p.text.contains(char::is_whitespace) => false,
			Some(p) => {
				let before = &text[..selection.0.min(selection.1)];
				let marked = &p.text[..preedit_caret(p)];
				live_completion(marked, before.chars().next_back()) || live_completion(before, None)
			},
			None => live_completion(&text[..selection.1], None),
		};
	let frame = ui.rect_now(scroll).raw();
	let caret = ed.caret;
	let typed = ed
		.drawn
		.as_ref()
		.filter(|_| ed.preedit.is_none())
		.and_then(|d| typed_in(d, ed.cursor, &text));
	let current = !ui.styles().dirty && !ui.layout().dirty;
	let at = ui.rect_now(flow).raw();
	let ed = m.state::<Ed>();
	let caret = caret.map_or(frame, |c| HostCaret::read(&mut ed.host_caret, ui, c));
	let lines = match (typed, ed.drawn.as_ref()) {
		(Some(typed), Some(d)) => {
			if let Some(g) = ed.geom.as_ref().filter(|g| !current || g.at == at) {
				g.lines.clone()
			} else if current {
				let mut lines = text_runs(ui, flow, d, ed.cursor, typed)
					.and_then(|runs| field_lines(ui, &runs, &text))
					.unwrap_or_default();
				for atom in ed.edit_decor(now).filter(|d| d.is_atom()) {
					let from = utf16_to_byte(&text, atom.from);
					let to = utf16_to_byte(&text, atom.to);
					keep_atom_edges(&mut lines, from..to);
				}
				ed.geom = Some(Geom { at, lines: lines.clone() });
				lines
			} else {
				Vec::new()
			}
		},
		_ => Vec::new(),
	};
	Some(HostText { element: m.el, text, live, selection, frame, caret, lines })
}

fn live_completion(before: &str, preceding: Option<char>) -> bool {
	let caret = before.len();
	(preceding.is_none()
		&& trigger::find(before, caret, "/", Start::Line, None).is_some_and(|m| m.range.start == 0))
		|| ["@", "^", "#"]
			.iter()
			.any(|prefix| trigger::find(before, caret, prefix, Start::Token, preceding).is_some())
}

/// How many bytes of typing drawn at the caret (`cursor`, UTF-16 into the
/// program's text) make drawing `d` show `text`, the text expected: 0 when
/// the program's text is `text` itself, the typing's length when `text` is
/// that with `d.ahead` typed at the caret; `None` when it shows other text.
fn typed_in(d: &Drawn, cursor: usize, text: &str) -> Option<usize> {
	if d.text == text {
		return Some(0);
	}
	let at = utf16_to_byte(&d.text, cursor);
	let typed = text.strip_circumfix(&d.text[..at], &d.text[at..])?;
	(!d.ahead.is_empty() && typed == d.ahead).then_some(typed.len())
}

/// The text nodes drawing the text expected over drawing `d` ([`runs`]):
/// the program's, and the `typed` bytes ([`typed_in`]) its
/// `span.sf-ed-ahead` draws at the caret (`cursor`, UTF-16).
fn text_runs(
	ui: &Document,
	flow: NodeId,
	d: &Drawn,
	cursor: usize,
	typed: usize,
) -> Option<Vec<Run>> {
	let mut runs = runs(ui, flow, d)?;
	if typed == 0 {
		return Some(runs);
	}
	let span = ui
		.children(flow)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "sf-ed-ahead"))?;
	let node = ui.children(span).first().copied()?;
	let at = utf16_to_byte(&d.text, cursor);
	// The caret splits the program's text: no run straddles it.
	let i = runs.partition_point(|r| r.start < at);
	for r in &mut runs[i..] {
		r.start += typed;
	}
	runs.insert(i, Run { node, start: at, len: typed });
	Some(runs)
}

/// Marks editor `m` as drawn by the host's text interaction (`.hosted`,
/// [`stencil_ui::HostCaps::text_interaction`]): its own caret and selection
/// hide.
pub fn set_hosted(ui: &mut Document, m: &Mounted, hosted: bool) {
	ui.toggle_class(m.el, "hosted", hosted);
}

/// The host can only place a caret at the same edges as native editing.
/// Keep both ends of each visual line even when the label wraps.
fn keep_atom_edges(lines: &mut [FieldLine], atom: Range<usize>) {
	let first = lines.partition_point(|l| l.stops.last().is_some_and(|s| s.0 <= atom.start));
	for line in &mut lines[first..] {
		let stops = &mut line.stops;
		if stops[0].0 >= atom.end {
			break;
		}
		let from = stops.partition_point(|s| s.0 <= atom.start).max(1);
		let to = stops
			.partition_point(|s| s.0 < atom.end)
			.min(stops.len() - 1);
		if from < to {
			stops.drain(from..to);
		}
	}
}

/// The drawn lines of `text` (its `runs`) for the host's text system, in
/// viewport px ([`FieldLine`]): a stop at each grapheme's left edge and at
/// the line's end, a line breaking where the next grapheme draws on
/// another line or after a `\n` (which no line holds). Characters drawn as
/// nothing (Markdown syntax hidden away from the caret) stop where their
/// line has got to. `None` when layout cannot place the text.
fn field_lines(ui: &Document, runs: &[Run], text: &str) -> Option<Vec<FieldLine>> {
	/// A line being read.
	struct Open {
		/// Its box's top.
		y:     f32,
		/// Its box's height.
		h:     f32,
		/// Its stops so far.
		stops: Vec<(usize, f32)>,
		/// The right edge of its last glyph.
		right: f32,
	}
	fn close(open: Open, end: usize, lines: &mut Vec<FieldLine>) {
		let mut stops = open.stops;
		stops.push((end, open.right));
		let (left, right) = stops
			.iter()
			.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &(_, x)| (lo.min(x), hi.max(x)));
		lines.push(FieldLine {
			rect: gfx::Rect::new(left, open.y, right - left, open.h),
			vertical: false,
			stops,
		});
	}
	// The box of each character laid out, by its text bytes, in text order:
	// one pass over the layout, however long the text.
	let starts: HashMap<NodeId, usize> = runs.iter().map(|r| (r.node, r.start)).collect();
	let mut drawn: Vec<(Range<usize>, gfx::Rect)> = ui
		.char_rects(pos_of(ui, runs, 0)?, pos_of(ui, runs, text.len())?)
		.into_iter()
		.filter_map(|(node, range, rect)| {
			let start = starts.get(&node)?;
			Some((start + range.start..start + range.end, rect))
		})
		.collect();
	drawn.sort_by_key(|(range, _)| range.start);
	// A line with no glyph (empty, or only hidden characters): its stops
	// and end at the caret's place, where its line break (`at`) draws.
	let bare =
		|pending: &mut Vec<usize>, at: Option<gfx::Rect>, end: usize, lines: &mut Vec<FieldLine>| {
			let c = at.or_else(|| ui.caret_rect(pos_of(ui, runs, end)?))?;
			let stops = pending.drain(..).map(|b| (b, c.x)).collect();
			close(Open { y: c.y, h: c.h, stops, right: c.x }, end, lines);
			Some(())
		};
	let mut lines = Vec::new();
	let mut open: Option<Open> = None;
	// Hidden characters before the line's first glyph.
	let mut pending = Vec::new();
	// The first of `drawn` not ending at or before the grapheme read.
	let mut scan = 0;
	let mut b = 0;
	while b < text.len() {
		let next = segment::next_grapheme(text, b);
		while drawn.get(scan).is_some_and(|(range, _)| range.end <= b) {
			scan += 1;
		}
		let at = drawn
			.get(scan)
			.filter(|(range, _)| range.start <= b)
			.map(|&(_, rect)| rect);
		if text[b..next].ends_with('\n') {
			match open.take() {
				Some(o) => close(o, b, &mut lines),
				None => bare(&mut pending, at, b, &mut lines)?,
			}
			b = next;
			continue;
		}
		// Drawn with no width is drawn as nothing.
		match at.filter(|g| g.w > 0.0) {
			Some(g) => {
				let mid = g.center().y;
				if open
					.as_ref()
					.is_some_and(|o| (mid - (o.y + o.h / 2.0)).abs() >= o.h * 0.5)
					&& let Some(o) = open.take()
				{
					close(o, b, &mut lines);
				}
				let o = open.get_or_insert_with(|| Open {
					y:     g.y,
					h:     g.h,
					stops: std::mem::take(&mut pending)
						.into_iter()
						.map(|p| (p, g.x))
						.collect(),
					right: g.x,
				});
				o.stops.push((b, g.x));
				o.right = g.x + g.w;
			},
			None => match open.as_mut() {
				Some(o) => o.stops.push((b, o.right)),
				None => pending.push(b),
			},
		}
		b = next;
	}
	match open {
		Some(o) => close(o, text.len(), &mut lines),
		None => bare(&mut pending, None, text.len(), &mut lines)?,
	}
	Some(lines)
}

/// The `typo` decoration of editor `m` (node `id`) under viewport point `at`,
/// with the document's spell checker's guesses for it. `None` off a typo or
/// without a checker. Needs layout.
pub fn misspelling_at(ui: &Document, m: &Mounted, id: &str, at: Vec2) -> Option<Misspelling> {
	let checker = ui.spell_checker()?;
	let hit = ui.hit_test(at.x, at.y)?;
	let typo = ui.closest(hit, ".sf-t-typo")?;
	if !ui.ancestors(typo).any(|a| a == m.el) {
		return None;
	}
	let ed = m.get::<Ed>()?;
	let (flow, d) = (ed.text?, ed.drawn.as_ref()?);
	let runs = runs(ui, flow, d)?;
	let off = byte_to_utf16(&d.text, byte_at(ui, &runs, ui.text_position_at(at)?)?);
	let decor = ed
		.decor
		.iter()
		.find(|x| x.from <= off && off < x.to && x.s.split(' ').any(|t| t == "typo"))?;
	let bytes = utf16_to_byte(&d.text, decor.from)..utf16_to_byte(&d.text, decor.to);
	let word = d.text.get(bytes.clone())?.to_owned();
	Some(Misspelling {
		node: id.to_owned(),
		range: decor.from..decor.to,
		word,
		guesses: checker.guesses(&d.text, bytes),
	})
}

/// The `edit` event replacing `typo` in editor `m` with `with`, the caret
/// after it; `None` when the editor's text no longer holds the word there.
pub fn replace(m: &Mounted, typo: &Misspelling, with: &str) -> Option<Value> {
	let text = &m.get::<Ed>()?.drawn.as_ref()?.text;
	let bytes = utf16_to_byte(text, typo.range.start)..utf16_to_byte(text, typo.range.end);
	(text.get(bytes) == Some(typo.word.as_str())).then(|| {
		let (from, to) = (typo.range.start, typo.range.end);
		edit_event(&typo.node, text, (from, to), with, from + len16(with))
	})
}

/// Editor `m`'s text and caret (UTF-16) as native editing works on them
/// ([`Ed::state`]), for a host to edit elsewhere ([`crate::View::draft`]).
///
/// `None` before its first draw, and while native editing steps aside from
/// it: a modal or `readonly` field, a `secret`, typing kept for its program.
pub fn content(ui: &Document, m: &Mounted) -> Option<(String, usize)> {
	editable(ui, m).map(|(text, cursor)| (text.to_owned(), cursor))
}

/// Editor `m`'s text, caret (UTF-16), and remapped `decor` as native editing
/// works on them ([`Ed::state`], [`Ed::edit_decor`]).
///
/// Returns `Some(Value::Null)` for `decor` when the node previously had
/// decorations that were all removed by local edits, `Some(Value::Array(_))`
/// when remapped decorations remain, or `None` when the node had no
/// decorations.
pub fn content_with_decor(ui: &Document, m: &Mounted) -> Option<(String, usize, Option<Value>)> {
	let ed = m.get::<Ed>()?;
	if ed.modal || ed.secret.is_some() || !ed.ahead.kept.is_empty() {
		return None;
	}
	let (text, cursor) = ed.state(ui.now)?;
	let decor = if ed.decor.is_empty() {
		None
	} else {
		let remapped: Vec<Value> = ed
			.edit_decor(ui.now)
			.map(|d| d.decor.to_value(d.from, d.to))
			.collect();
		if remapped.is_empty() {
			Some(Value::Null)
		} else {
			Some(Value::Array(remapped))
		}
	};
	Some((text.to_owned(), cursor, decor))
}

/// Whether editor `m` has [`content`] now, without copying its text.
pub fn has_content(ui: &Document, m: &Mounted) -> bool {
	editable(ui, m).is_some()
}

/// [`content`], borrowed from editor `m`.
fn editable<'m>(ui: &Document, m: &'m Mounted) -> Option<(&'m str, usize)> {
	let ed = m.get::<Ed>()?;
	if ed.modal || ed.secret.is_some() || !ed.ahead.kept.is_empty() {
		return None;
	}
	ed.state(ui.now)
}

/// The `edit` event putting `with` in editor `m` (node `id`) in place of its
/// text, the caret at `cursor` (UTF-16 into `with`), and expects the program
/// to show it. `None` where [`content`] is.
///
/// The last `kept` bytes of `with` are text the editor ends in already: the
/// edit stops ahead of them, so the program keeps the pasted texts and
/// pictures it has there.
pub fn rewrite(
	ui: &mut Document,
	m: &mut Mounted,
	id: &str,
	with: &str,
	kept: usize,
	cursor: usize,
) -> Option<Value> {
	let el = m.el;
	let (text, _) = content(ui, m)?;
	let now = ui.now;
	let cursor = cursor.min(len16(with));
	let ed = m.state::<Ed>();
	ed.expire_prediction(now);
	ed.sel = None;
	ed.goal = None;
	let (head, tail) = with.split_at(with.len() - kept);
	let (head, to) = match text.strip_suffix(tail) {
		Some(replaced) => (head, len16(replaced)),
		None => (with, len16(&text)),
	};
	let event = edit_event(id, &text, (0, to), head, cursor);
	ed.expect_edit(Echo { text: with.to_owned(), cursor }, 0, to, len16(head));
	ed.reselect(ui, el);
	Some(event)
}

/// Whether editor `m`'s text takes more than one line as last laid out: a
/// line break, or a line wrapping. False while it is empty.
pub fn multiline(ui: &Document, m: &Mounted) -> bool {
	let Some(ed) = m.get::<Ed>() else {
		return false;
	};
	let Some(d) = ed.drawn.as_ref().filter(|d| !d.text.is_empty()) else {
		return false;
	};
	if d.text.contains('\n') {
		return true;
	}
	let (Some(flow), Some(caret)) = (ed.text, ed.caret) else {
		return false;
	};
	let line = ui.box_size(caret).h;
	line > 0.0 && ui.box_size(flow).h > 1.5 * line
}

/// The `edit` event (`docs/src/protocol/input.md`): replace `from..to` of
/// `text` with `with` and put
/// the caret at `cursor`; `len` lets the program drop it when its text has
/// moved on since.
fn edit_event(
	id: &str,
	text: &str,
	(from, to): (usize, usize),
	with: &str,
	cursor: usize,
) -> Value {
	json!({
		"ev": "edit",
		"id": id,
		"from": from,
		"to": to,
		"text": with,
		"cursor": cursor,
		"len": len16(text),
	})
}

/// A primary press in editor `id`: a double click on the focused one
/// selects the word under it in the editor's own text, not the document's
/// word (which stops at every text node, and the caret its first click
/// placed splits the word into two), and holds it for [`pointer_move`] to
/// extend until the release.
fn pointer_down(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str) {
	if ev.button != PointerButton::Primary {
		return;
	}
	// An addon's button is pointer-only, as the `button` kind: the press
	// leaves focus where it is, and selects nothing.
	if st
		.nodes
		.get(id)
		.is_some_and(|m| part_at(ui, m.el, ev.target).is_some())
	{
		ev.keep_focus();
		return;
	}
	let native = st.host.native_edit && st.editing.focus.as_deref() == Some(id);
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	let ed = m.state::<Ed>();
	ed.word = None;
	ed.host_held = false;
	if ev.clicks != 2 || ui.direct(ev.pointer) || !native || ed.modal {
		return;
	}
	let Some(at) = ed.byte_under(ui, Vec2::new(ev.x, ev.y)) else {
		return;
	};
	let Some(d) = &ed.drawn else {
		return;
	};
	let word = segment::word_at(d.text.as_str(), at);
	// No document selection starts under the press: this one is.
	ev.prevent();
	ui.clear_selection();
	ed.word = Some(word);
	ed.select_words(word, at, ui.now);
	ed.reselect(ui, el);
}

/// A secondary press in editor `id`: a finger's long press (the context
/// menu's press of `stencil_ui`'s touch rules) in the focused field, unless
/// `readonly` or on an addon's button, is the field's own, not the pane's
/// context menu. It puts the caret under the finger unless text is selected
/// natively (for the menu to cut or copy); moves past the touch slop drag
/// the caret ([`drag_hold`]), and a lift without them asks the host for the
/// field's menu ([`Output::FieldMenu`], [`pointer_up`]). Without native
/// editing the caret stays where the program has it.
fn hold(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str) {
	// The finger's own press is still down (an assistive context menu
	// request has none).
	if ev.button != PointerButton::Secondary
		|| !ui.direct(ev.pointer)
		|| ui.input().pressed() != Some(PointerButton::Primary)
		|| st.editing.focus.as_deref() != Some(id)
	{
		return;
	}
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	if ui.has_class(m.el, "readonly") || part_at(ui, m.el, ev.target).is_some() {
		return;
	}
	ev.prevent();
	ev.stop();
	// The finger's moves and lift come here wherever it goes.
	ui.set_pointer_capture(m.el);
	let ed = m.state::<Ed>();
	ed.word = None;
	ed.hold = Some(Hold { at: Vec2::new(ev.x, ev.y), dragged: false });
	let selected = ed.sel.is_some_and(|s| !s.is_empty());
	if st.host.native_edit && !selected {
		caret_under(st, ui, id, Vec2::new(ev.x, ev.y));
	}
}

/// The finger holding editor `id` ([`hold`]) moved: once past the touch
/// slop from where it held, it drags the caret, which follows it to the
/// text under it. Its moves are the field's (the pane would pan under
/// them). Whether a hold is under way.
fn drag_hold(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str) -> bool {
	let slop = ui.host_config().tuning.touch_slop;
	let Some(hold) = st
		.nodes
		.get_mut(id)
		.and_then(|m| m.state::<Ed>().hold.as_mut())
	else {
		return false;
	};
	let hold_at = hold.at;
	hold.dragged |= (Vec2::new(ev.x, ev.y) - hold_at).length() > slop;
	let dragged = hold.dragged;
	ev.stop();
	if dragged && st.host.native_edit {
		caret_under(st, ui, id, Vec2::new(ev.x, ev.y));
	}
	true
}

/// Puts editor `id`'s caret at the text under viewport point `at`
/// ([`place`]), drawn there at once, and sends the program its `edit`
/// event when it moved. Nothing off the text, before it is drawn, or while
/// the program edits modally.
fn caret_under(st: &mut State, ui: &mut Document, id: &str, at: Vec2) {
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	let ed = m.state::<Ed>();
	let (Some(flow), Some(d), false) = (ed.text, &ed.drawn, ed.modal) else {
		return;
	};
	let Some(runs) = runs(ui, flow, d) else {
		return;
	};
	let Some(b) = math_byte_at(ui, flow, &d.md_math, at)
		.or_else(|| ui.text_position_at(at).and_then(|p| byte_at(ui, &runs, p)))
	else {
		return;
	};
	let at = byte_to_utf16(&d.text, b);
	let event = place(ed, id, at, ui.now);
	ed.goal = None;
	ed.reselect(ui, el);
	if let Some(event) = event {
		st.event(event);
	}
	st.refit.push(id.to_owned());
	st.dirty = true;
}

/// Puts editor `id`'s caret at UTF-16 offset `shown` in the drawing, as a
/// click does: the native selection goes, and the `edit` event moving the
/// program's caret is returned when it moved. Coordinates from the last
/// drawing are translated through pending edits before sending an event.
fn place(ed: &mut Ed, id: &str, shown: usize, now: f64) -> Option<Value> {
	let shown = snap_at(ed.decor.iter().map(EditDecor::from), shown, Ordering::Equal);
	ed.anchor = None;
	ed.sel = None;
	let Echo { text, cursor } = ed.echo(now)?;
	let at = ed
		.predict
		.splices(now)
		.fold(shown, |at, s| s.point(at, true));
	let at = snap_at(ed.edit_decor(now), at, Ordering::Equal);
	ed.cursor = shown;
	if at == cursor {
		return None;
	}
	let event = edit_event(id, &text, (at, at), "", at);
	ed.expect(Echo { text, cursor: at }, None);
	Some(event)
}

/// The pointer moved over editor `id`: a finger holding it drags the caret
/// ([`drag_hold`]); while a double click's button stays down, the selection
/// runs from its word through the word under the pointer.
fn pointer_move(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str) {
	if drag_hold(st, ui, ev, id) {
		return;
	}
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	let Some(word) = m.get::<Ed>().and_then(|ed| ed.word) else {
		return;
	};
	let ed = m.state::<Ed>();
	if let Some(at) = ed.byte_under(ui, Vec2::new(ev.x, ev.y)) {
		ed.select_words(word, at, ui.now);
		ed.reselect(ui, el);
	}
}

/// A primary press ending in editor `id`: on a field without the focus it
/// first asks the program for it (the `focus` event). Then text selected by
/// dragging (or a triple click) inside it becomes its native selection, a
/// double click keeps the words it selected ([`pointer_down`]), as a finger
/// keeps what the host's text system selected under it ([`select`]: the
/// edit menu its lift offers acts on that), and a plain click places the
/// program's caret, except on the click that activated the window
/// ([`Pointer::activating`](stencil_ui::Pointer::activating)). A finger that
/// held the field ([`hold`]) and did not drag asks the host for the field's
/// menu where it lifts.
fn pointer_up(st: &mut State, ui: &mut Document, ev: &Event, id: &str) {
	if ev.button != PointerButton::Primary {
		return;
	}
	if let Some(hold) = st
		.nodes
		.get_mut(id)
		.and_then(|m| m.state::<Ed>().hold.take())
	{
		if !hold.dragged {
			st.out.push(Output::FieldMenu { x: ev.x, y: ev.y });
		}
		return;
	}
	// A press of an addon's button is its click's ([`click`]).
	if st
		.nodes
		.get(id)
		.is_some_and(|m| part_at(ui, m.el, ev.target).is_some())
	{
		return;
	}
	if st.nodes.get_mut(id).is_some_and(|m| {
		let ed = m.state::<Ed>();
		let word = ed.word.take().is_some();
		std::mem::take(&mut ed.host_held) || word
	}) {
		return;
	}
	// A press on a link run (a skill or chat chip) is its click's: placing the
	// caret would redraw the runs and detach the pressed span, and the document
	// sends no click for a detached target ([`view::State::link_click`]
	// opens it).
	if st.link_click(ui, ev).is_some() {
		return;
	}
	// A plain click on an inline paste atom (`span.sf-ed-paste`) opens it
	// for editing in the host's draft editor without placing the caret.
	if !ev.mods.shift
		&& !ev.mods.primary
		&& !ev.mods.alt
		&& !ev.mods.secondary
		&& !ev.pointer.activating
		&& st.host.features.edit
		&& !view::click_selected(ui)
		&& let Some(span) = ui.closest(ev.target, ".sf-ed-paste")
		&& let Some(from) = ui
			.attr(span, "data-paste")
			.and_then(|v| v.text())
			.and_then(|v| v.parse::<usize>().ok())
		&& st
			.nodes
			.get(id)
			.and_then(|m| m.get::<Ed>())
			.filter(|ed| !ed.modal)
			.is_some_and(|ed| ed.decor.iter().any(|d| d.paste && d.from == from))
	{
		view::queue_edit_paste(st, id, from, ev.mods);
		return;
	}
	if st.editing.focus.as_deref() != Some(id) {
		let readonly = st
			.nodes
			.get(id)
			.is_some_and(|m| ui.has_class(m.el, "readonly"));
		if readonly {
			return;
		}
		st.event(json!({ "ev": "focus", "id": id }));
	}
	// The click that brought the window forward (macOS) only focuses.
	if !st.host.native_edit || ev.pointer.activating {
		return;
	}
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	// The host's text interaction places the caret and selects under a
	// finger (UIKit's taps and handles), telling the field through its
	// host text ([`select`]).
	if ui.direct(ev.pointer) && ui.has_class(el, "hosted") {
		return;
	}
	let Some(ed) = m.get::<Ed>().filter(|ed| !ed.modal) else {
		return;
	};
	let (Some(flow), Some(d)) = (ed.text, &ed.drawn) else {
		return;
	};
	let text = &d.text;
	let now = ui.now;
	let Some(runs) = runs(ui, flow, d) else {
		return;
	};
	let mut picked: Option<(usize, usize)> = None;
	for r in &runs {
		if let Some((a, b)) = selection_range(ui, r.node).filter(|(a, b)| a < b) {
			let (a, b) = (r.start + a, r.start + b);
			picked = Some(picked.map_or((a, b), |(x, y)| (x.min(a), y.max(b))));
		}
	}
	let mut selection = None;
	let mut click = None;
	if let Some((a, b)) = picked {
		let reversed = ui.input().selection().is_some_and(
			|s| matches!((byte_at(ui, &runs, s.anchor), byte_at(ui, &runs, s.focus)), (Some(a), Some(b)) if a > b),
		);
		let (anchor, head) = if reversed { (b, a) } else { (a, b) };
		selection =
			Some(Sel { anchor: byte_to_utf16(text, anchor), head: byte_to_utf16(text, head) });
		ui.clear_selection();
	} else if let Some(b) = math_byte_at(ui, flow, &d.md_math, Vec2::new(ev.x, ev.y)).or_else(|| {
		ui.text_position_at(Vec2::new(ev.x, ev.y))
			.and_then(|p| byte_at(ui, &runs, p))
	}) {
		click = Some(byte_to_utf16(text, b));
	} else {
		return;
	}
	let ed = m.state::<Ed>();
	// Shift extends the selection (or the caret) to the click, as in any
	// text field.
	let selection = selection.or_else(|| {
		let head = click.filter(|_| ev.mods.shift)?;
		let (cursor, anchor) = ed.selection(now);
		Some(Sel { anchor: anchor.unwrap_or(cursor), head })
	});
	let event = if let Some(sel) = selection {
		ed.select_drawn(sel, now);
		None
	} else {
		click.and_then(|at| place(ed, id, at, now))
	};
	ed.goal = None;
	ed.reselect(ui, el);
	if let Some(event) = event {
		st.event(event);
	}
	st.refit.push(id.to_owned());
	st.dirty = true;
}

/// The text nodes drawing the editor's text (not its prompt, ghost or
/// placeholder), in source order; `None` if they cannot account for the source
/// bytes.
fn runs(ui: &Document, flow: NodeId, d: &Drawn) -> Option<Vec<Run>> {
	const APART: [&str; 9] = [
		"sf-ed-prompt",
		"sf-ed-ghost",
		"sf-ed-ph",
		"sf-ed-preedit",
		"sf-ed-ahead",
		"sf-caret",
		"sf-ed-gutter",
		"sf-ed-virt",
		"sf-ed-math",
	];
	let apart = APART.map(Atom::new);
	let caret = Atom::new("sf-caret");
	let mut out = Vec::new();
	let mut at = 0;
	let mut stack: Vec<NodeId> = ui.children(flow).iter().rev().copied().collect();
	while let Some(n) = stack.pop() {
		let node = ui.node(n);
		if node.pseudo.is_some() {
			continue;
		}
		match &node.kind {
			NodeKind::Text(t) => {
				out.push(Run { node: n, start: at, len: t.len() });
				at += t.len();
			},
			NodeKind::Element(_) => {
				// The caret separates the visible runs on either side of the
				// replaced selection.
				if d.preedit.is_some() && node.has_class(caret) {
					for piece in &d.pieces {
						if let Piece::Text { selected: true, range, .. } = piece {
							at += range.len();
						}
					}
				} else if !apart.iter().any(|&class| node.has_class(class)) {
					stack.extend(ui.children(n).iter().rev());
				}
			},
		}
	}
	(at == d.text.len()).then_some(out)
}

/// The text byte at document position `pos`, when it is in one of `runs`.
fn byte_at(ui: &Document, runs: &[Run], pos: TextPos) -> Option<usize> {
	if !pos.is_current(ui) {
		return None;
	}
	runs
		.iter()
		.find(|r| r.node == pos.node && pos.offset <= r.len)
		.map(|r| r.start + pos.offset)
}

/// The document position of text byte `byte`: in the run holding it, the
/// later one at a boundary (the caret splits the text there); the last run's
/// end at the text's end.
fn pos_of(ui: &Document, runs: &[Run], byte: usize) -> Option<TextPos> {
	runs
		.iter()
		.find(|r| byte < r.start + r.len)
		.or_else(|| runs.last())
		.map(|r| TextPos::new(ui, r.node, byte.saturating_sub(r.start).min(r.len)))
}

/// Motion `m` (one of [`Motion::is_drawn`]) from UTF-16 offset `at` in
/// `text` as drawn in `flow`: `None` for ↑/↓ past the first or last line.
fn drawn(
	ui: &Document,
	flow: NodeId,
	runs: Option<&[Run]>,
	text: &str,
	at: usize,
	m: Motion,
	goal: &mut Option<f32>,
) -> Option<usize> {
	match m {
		Motion::Up | Motion::Down => vertical(ui, flow, runs, text, at, m == Motion::Down, goal),
		_ => Some(
			runs
				.and_then(|runs| line_edge(ui, flow, runs, text, at, m == Motion::LineEnd))
				.unwrap_or_else(|| editing::step(text, at, m)),
		),
	}
}

/// The start or `end` of the drawn line holding UTF-16 offset `at`. At a soft
/// wrap the end stops before the break, so the caret stays on the line.
/// `None` when layout cannot tell (the point lands on a prompt or ghost).
fn line_edge(
	ui: &Document,
	flow: NodeId,
	runs: &[Run],
	text: &str,
	at: usize,
	end: bool,
) -> Option<usize> {
	let r = line_of(ui, runs, text, utf16_to_byte(text, at))?;
	// The text's highlight has a rect per drawn line and per inline block on
	// it (an `icon` span, such as an image chip's): this line spans them all.
	let (left, right) = ui
		.text_rects(pos_of(ui, runs, 0)?, pos_of(ui, runs, text.len())?)
		.into_iter()
		.filter(|l| (l.center().y - r.center().y).abs() < r.h * 0.5)
		.map(|l| (l.x, l.x + l.w))
		.reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))?;
	let x = if end { right - 0.5 } else { left + 0.5 };
	let mut b = byte_at(ui, runs, ui.text_position_in(flow, Vec2::new(x, r.center().y))?)?;
	if end && line_of(ui, runs, text, b).is_some_and(|l| (l.y - r.y).abs() >= r.h * 0.5) {
		b = segment::prev_grapheme(text, b);
	}
	Some(byte_to_utf16(text, b))
}

/// The drawn line up or down from UTF-16 offset `at`, at x `goal` (set from
/// the caret on the first of a run of ↑/↓); `None` past the first or last
/// line. Without a layout to read ([`runs`] failed), logical lines
/// ([`editing::line`]).
fn vertical(
	ui: &Document,
	flow: NodeId,
	runs: Option<&[Run]>,
	text: &str,
	at: usize,
	down: bool,
	goal: &mut Option<f32>,
) -> Option<usize> {
	let here = runs.and_then(|runs| Some((runs, line_of(ui, runs, text, utf16_to_byte(text, at))?)));
	let Some((runs, r)) = here else {
		return editing::line(text, at, down);
	};
	let x = *goal.get_or_insert(r.x);
	let y = if down {
		r.y + r.h * 1.5
	} else {
		r.y - r.h * 0.5
	};
	let p = ui.text_position_in(flow, Vec2::new(x, y))?;
	let b = byte_at(ui, runs, p)?;
	// A hit on the same line: there is no line past it.
	let line = line_of(ui, runs, text, b)?;
	((line.y - r.y).abs() >= r.h * 0.5).then(|| byte_to_utf16(text, b))
}

/// Where byte `b` of `text` is drawn, as a caret rect spanning its line box:
/// the left edge of the character at `b` (at a soft wrap, on the line that
/// character starts), the caret's own at a line's or the text's end.
fn line_of(ui: &Document, runs: &[Run], text: &str, b: usize) -> Option<gfx::Rect> {
	let at = pos_of(ui, runs, b)?;
	let next = segment::next_grapheme(text, b);
	if next == b || text[b..].starts_with('\n') {
		return ui.caret_rect(at);
	}
	let glyph = *ui.text_rects(at, pos_of(ui, runs, next)?).first()?;
	Some(gfx::Rect::from_origin_size(glyph.origin(), gfx::Size::new(0.0, glyph.h)))
}

/// What a field draws around its text (see the module docs): `variant`,
/// `icon`, `keys`, `clear`, `prefix`, `suffix`, `unit`, `stepper`, `secret`
/// and `buttons` (an `editor` takes `variant` and `buttons` only).
#[derive(Clone, Debug, Default, PartialEq)]
struct Addons {
	/// Kit's framed field (`variant: "field"`, implied by any addon).
	field:   bool,
	/// The field keeps the terminal's mono face in a sans region (`mono`).
	mono:    bool,
	/// The leading icon.
	icon:    Option<Icon>,
	/// Key names drawn as keycaps at the end while the field is idle and
	/// empty.
	keys:    Vec<String>,
	/// A × that sends `clear` while the text is not empty.
	clear:   bool,
	/// The leading well's text.
	prefix:  String,
	/// The trailing well's text.
	suffix:  String,
	/// The unit after the text.
	unit:    String,
	/// Attached ⌃⌄ that send `inc` and `dec`.
	stepper: bool,
	/// Dots for the text, with an eye to reveal it.
	secret:  bool,
	/// The attached buttons.
	buttons: Vec<Btn>,
}

impl Addons {
	/// Reads the addon props of an `input` (an `editor` when `multi`).
	fn parse(p: Props<'_>, multi: bool) -> Self {
		let buttons = p.arr("buttons").iter().filter_map(Btn::parse).collect();
		let mut add = if multi {
			Self { buttons, ..Self::default() }
		} else {
			let s = |key: &str| p.str(key).unwrap_or_default().to_owned();
			let keys = match p.get("keys") {
				Some(Value::String(k)) if !k.is_empty() => vec![k.clone()],
				_ => p
					.arr("keys")
					.iter()
					.filter_map(Value::as_str)
					.map(str::to_owned)
					.collect(),
			};
			Self {
				icon: p.str("icon").and_then(icons::named),
				keys,
				clear: p.flag("clear"),
				prefix: s("prefix"),
				suffix: s("suffix"),
				unit: s("unit"),
				stepper: p.flag("stepper"),
				secret: p.flag("secret"),
				buttons,
				..Self::default()
			}
		};
		add.field = match p.str("variant") {
			Some("field") => true,
			Some("well") => false,
			_ => add != Self::default(),
		};
		add.mono = p.flag("mono");
		add
	}
}

/// One of a field's `buttons`.
#[derive(Clone, Debug, PartialEq)]
struct Btn {
	/// The act a click sends.
	act:      String,
	/// The label (empty: icon-only).
	text:     String,
	/// The icon.
	icon:     Option<Icon>,
	/// Key names drawn as keycaps after the label (inset buttons).
	keys:     Vec<String>,
	/// `default` (an attached segment), `primary`, `quiet` or `danger`
	/// (inset buttons).
	variant:  &'static str,
	/// The tooltip.
	title:    Option<String>,
	/// Disabled: `Some("")`, or the reason the tooltip shows.
	disabled: Option<String>,
	/// Working: a ring in the icon's place, inert.
	busy:     bool,
}

impl Btn {
	/// Reads a `buttons` entry; entries without an `act` are skipped.
	fn parse(v: &Value) -> Option<Self> {
		let p = Props(v.as_object()?);
		let act = p.str("act").filter(|a| !a.is_empty())?.to_owned();
		let look = button::Look::from_props(p);
		Some(Self {
			act,
			text: look.text.to_owned(),
			icon: look.icon,
			keys: look.keys.iter().map(|&k| k.to_owned()).collect(),
			variant: look.variant,
			title: p.str("title").map(str::to_owned),
			disabled: button::disabled(p).map(str::to_owned),
			busy: look.busy,
		})
	}

	/// How it draws as an inset button.
	fn look(&self) -> button::Look<'_> {
		button::Look {
			text:     &self.text,
			icon:     self.icon,
			keys:     self.keys.iter().map(String::as_str).collect(),
			variant:  self.variant,
			size:     "sm",
			on:       false,
			disabled: self.disabled.is_some(),
			busy:     self.busy,
		}
	}
}

/// Draws `add` into field element `el` anew (see the module docs for where
/// each part goes), removing the parts drawn before.
fn draw_addons(ui: &mut Document, el: NodeId, ed: &mut Ed, add: &Addons) {
	for part in ed.parts.drain(..) {
		ui.remove(part);
	}
	ed.eye = None;
	if add.field {
		ui.set_attr(el, "data-variant", "field");
	} else {
		ui.remove_attr(el, "data-variant");
	}
	if add.mono || ed.addons.as_ref().is_some_and(|was| was.mono) {
		ui.toggle_class(el, "mono", add.mono);
	}
	if add.secret || ed.addons.as_ref().is_some_and(|was| was.secret) {
		ui.toggle_class(el, "secret", add.secret);
	}
	let (Some(scroll), Some(mode)) = (ed.scroll, ed.mode) else {
		return;
	};
	let mut put = |ui: &mut Document, part: NodeId, before: Option<NodeId>| {
		ui.insert_before(el, part, before);
		ed.parts.push(part);
	};
	// Before the text.
	if !add.prefix.is_empty() {
		let well = new(ui, Tag::Span, "sf-in-pre");
		ui.add_class(well, "sf-in-well");
		ui.append_text(well, &add.prefix);
		put(ui, well, Some(scroll));
	}
	if let Some(icon) = add.icon {
		let ic = new(ui, Tag::Span, "sf-in-ic");
		ui.set_attr(ic, "aria-hidden", "true");
		chips::append_icon(ui, ic, icon);
		put(ui, ic, Some(scroll));
	}
	// After the text, inside the field.
	if !add.unit.is_empty() {
		let unit = new(ui, Tag::Span, "sf-in-unit");
		ui.append_text(unit, &add.unit);
		put(ui, unit, Some(mode));
	}
	if add.clear {
		let x = act_button(ui, "sf-in-x", "clear", &tr!("editor.clear"));
		chips::append_icon(ui, x, Icon::X);
		put(ui, x, Some(mode));
	}
	if !add.keys.is_empty() {
		let caps = new(ui, Tag::Span, "sf-kbd");
		ui.add_class(caps, "kbds");
		ui.add_class(caps, "sf-in-keys");
		ui.set_attr(caps, "aria-hidden", "true");
		stencil_kit::Kbds::default()
			.named_keys(&add.keys)
			.mount_into(ui, caps);
		put(ui, caps, Some(mode));
	}
	// Attached to the ring, at the end.
	if add.suffix.is_empty() && !add.secret && add.buttons.is_empty() && !add.stepper {
		return;
	}
	let end = new(ui, Tag::Span, "sf-in-end");
	put(ui, end, None);
	if !add.suffix.is_empty() {
		let well = new(ui, Tag::Span, "sf-in-suf");
		ui.add_class(well, "sf-in-well");
		ui.append_text(well, &add.suffix);
		ui.append(end, well);
	}
	if add.secret {
		let eye = act_button(ui, "sf-in-seg", "", &tr!("editor.show"));
		ui.add_class(eye, "sf-in-eye");
		ui.add_class(eye, "only-ic");
		ui.append(end, eye);
		ed.eye = Some(eye);
	}
	for b in &add.buttons {
		let tip = b
			.title
			.clone()
			.or_else(|| b.disabled.clone().filter(|r| !r.is_empty()));
		let btn = if b.variant == "default" {
			let seg = act_button(ui, "sf-in-seg", &b.act, "");
			if let Some(icon) = b.icon {
				chips::append_icon(ui, seg, icon);
			}
			if b.text.is_empty() {
				ui.add_class(seg, "only-ic");
				let name = tip.clone().unwrap_or_else(|| b.act.clone());
				ui.set_attr(seg, "aria-label", name);
			} else {
				let label = new(ui, Tag::Span, "sf-in-label");
				ui.append_text(label, &b.text);
				ui.append(seg, label);
			}
			ui.toggle_class(seg, "disabled", b.disabled.is_some());
			ui.toggle_class(seg, "busy", b.busy);
			if b.disabled.is_some() {
				ui.set_attr(seg, "aria-disabled", "true");
			}
			if let Some(tip) = &tip {
				ui.set_attr(seg, "title", tip.clone());
			}
			seg
		} else {
			let look = b.look();
			let btn = ui.create(Tag::Button);
			button::draw(ui, btn, &look);
			ui.add_class(btn, "sf-in-btn");
			ui.add_class(btn, "sf-in-act");
			ui.set_attr(btn, "data-act", b.act.clone());
			if let Some(tip) = button::tooltip(&look, b.title.as_deref(), b.disabled.as_deref()) {
				ui.set_attr(btn, "title", tip);
			}
			if look.text.is_empty() {
				ui.set_attr(btn, "aria-label", tip.unwrap_or_else(|| b.act.clone()));
			}
			btn
		};
		ui.append(end, btn);
	}
	if add.stepper {
		let step = new(ui, Tag::Span, "sf-in-step");
		ui.set_attr(step, "role", "group");
		for (act, label, icon) in [
			("inc", tr!("editor.increment"), Icon::ChevUp),
			("dec", tr!("editor.decrement"), Icon::Chev),
		] {
			let b = act_button(ui, "sf-in-stepb", act, &label);
			chips::append_icon(ui, b, icon);
			ui.append(step, b);
		}
		ui.append(end, step);
	}
}

/// A new `<tag class=class>`.
fn new(ui: &mut Document, tag: Tag, class: &str) -> NodeId {
	let el = ui.create(tag);
	ui.add_class(el, class);
	el
}

/// A new acting part: `button.<class>.sf-in-act[data-act=act]`, named
/// `label` (none when empty) for assistive technology and the tooltip.
fn act_button(ui: &mut Document, class: &str, act: &str, label: &str) -> NodeId {
	let b = new(ui, Tag::Button, class);
	ui.add_class(b, "sf-in-act");
	if !act.is_empty() {
		ui.set_attr(b, "data-act", act.to_owned());
	}
	if !label.is_empty() {
		ui.set_attr(b, "aria-label", label.to_owned());
		ui.set_attr(b, "title", label.to_owned());
	}
	b
}

/// The acting addon part (`.sf-in-act`) of field `el` that `target` is in.
fn part_at(ui: &Document, el: NodeId, target: NodeId) -> Option<NodeId> {
	ui.inclusive_ancestors(target)
		.take_while(|&n| n != el)
		.find(|&n| ui.has_class(n, "sf-in-act"))
}

/// A click in field `id` (element `el`): on an addon's button it sends the
/// button's act on the next sync ([`view::run_action`]), or flips a secret
/// field's eye at once ([`flip_secret`]); inert while the surface does not
/// listen or the button is disabled or busy, and `clear`, `inc` and `dec`
/// while the field is `readonly`.
fn click(st: &mut State, ui: &mut Document, ev: &mut Event, el: NodeId, id: &str) {
	let Some(part) = part_at(ui, el, ev.target) else {
		return;
	};
	ev.stop();
	if !st.host.listens || ui.has_class(part, "disabled") || ui.has_class(part, "busy") {
		return;
	}
	if ui.has_class(part, "sf-in-eye") {
		flip_secret(st, ui, id);
		return;
	}
	let Some(act) = ui
		.attr(part, "data-act")
		.and_then(|v| v.text())
		.map(Cow::into_owned)
	else {
		return;
	};
	if ui.has_class(el, "readonly") && matches!(act.as_str(), "clear" | "inc" | "dec") {
		return;
	}
	view::run_action(st, ui, id, &act, ev);
}

/// Flips secret field `id` between its dots and its text at once, as its
/// eye does, remembering the choice by the node's key.
fn flip_secret(st: &mut State, ui: &mut Document, id: &str) {
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	let ed = m.state::<Ed>();
	let (Some(key), Some(real)) = (ed.key.clone(), ed.secret.as_deref()) else {
		return;
	};
	let showing = !ed.showing;
	let text = if showing { real.to_owned() } else { mask(real) };
	ed.showing = showing;
	show_eye(ui, el, ed.eye, showing);
	let ahead = ed.ahead_shown(&text, ui.now).into_owned();
	let preedit = ed.preedit_shown();
	let (cursor, anchor) = ed.selection(ui.now);
	if let (Some(flow), Some(caret), Some(d)) = (ed.text, ed.caret, ed.drawn.as_mut()) {
		d.pieces = pieces(&text, cursor, anchor, &ed.decor);
		d.links = links(&text, &ed.decor);
		d.pastes = pastes(&text, &ed.decor);
		d.text = text;
		d.ahead = ahead;
		d.preedit = preedit;
		draw(ui, flow, caret, d);
	}
	st.local.checks.insert(key, showing);
	st.refit.push(id.to_owned());
	st.dirty = true;
}

/// Draws field `el`'s eye (`eye`) as showing its text or not.
fn show_eye(ui: &mut Document, el: NodeId, eye: Option<NodeId>, showing: bool) {
	ui.toggle_class(el, "revealed", showing);
	let Some(eye) = eye else {
		return;
	};
	chips::set_icon(ui, eye, Some(if showing { Icon::EyeOff } else { Icon::Eye }));
	let label = if showing { "Hide" } else { "Show" };
	ui.set_attr(eye, "aria-label", label);
	ui.set_attr(eye, "title", label);
	ui.set_attr(eye, "aria-pressed", if showing { "true" } else { "false" });
	ui.toggle_class(eye, "on", showing);
}

/// `text` as a secret field draws it: a dot per UTF-16 unit, so every
/// offset into it is one into the text.
fn mask(text: &str) -> String {
	"•".repeat(len16(text))
}

/// Builds the retained elements into `m.el`.
fn build(ui: &mut Document, m: &mut Mounted) {
	let scroll = ui.create(Tag::Div);
	ui.add_class(scroll, "sf-ed-scroll");
	let flow = ui.create(Tag::Div);
	ui.add_class(flow, "sf-ed-text");
	ui.append(scroll, flow);
	ui.append(m.el, scroll);
	let caret = ui.create(Tag::Span);
	ui.add_class(caret, "sf-caret");
	ui.set_attr(caret, "aria-hidden", "true");
	let mode = ui.create(Tag::Span);
	ui.add_class(mode, "sf-ed-mode");
	ui.append(m.el, mode);
	let thumb = ui.create(Tag::Span);
	ui.add_class(thumb, "sf-ed-thumb");
	ui.set_attr(thumb, "aria-hidden", "true");
	ui.append(m.el, thumb);
	m.caret = Some(caret);
	m.fit = Some(FitWhen { resize: true, ..FitWhen::default() });
	*m.state::<Ed>() = Ed {
		scroll: Some(scroll),
		text: Some(flow),
		caret: Some(caret),
		mode: Some(mode),
		thumb: Some(thumb),
		..Ed::default()
	};
}

/// Moves editor `m`'s (node `id`) resting thumb along as its text scrolls.
fn hook_scroll(cx: &mut Cx<'_>, id: &str, m: &Mounted) {
	let Some(scroll) = m.get::<Ed>().and_then(|ed| ed.scroll) else {
		return;
	};
	let key = id.to_owned();
	cx.on(scroll, EventKind::Scroll, move |st, ui, ev| {
		if ev.target != scroll {
			return;
		}
		if let Some(m) = st.nodes.get(&key)
			&& let Some(ed) = m.get::<Ed>()
		{
			place_thumb(ui, m.el, ed);
		}
	});
}

/// Draws editor `ed`'s (element `el`) resting scrollbar thumb
/// (`.sf-ed-thumb.on`) while its capped text overflows, where the overlay
/// scrollbar's thumb runs (the document's [`ScrollbarPolicy`]): a long text
/// shows it holds more before anyone scrolls it, and the overlay's own thumb
/// draws over it while that shows.
fn place_thumb(ui: &mut Document, el: NodeId, ed: &Ed) {
	let (Some(scroll), Some(thumb)) = (ed.scroll, ed.thumb) else {
		return;
	};
	let view = ui.client_size(scroll);
	let total = ui.scroll_size(scroll).h;
	let on = ed.lines.is_some() && view.h > 0.0 && total > view.h + 0.5;
	ui.toggle_class(thumb, "on", on);
	if !on {
		return;
	}
	let ScrollbarPolicy { thumb: width, inset, .. } = ui.host_config().scrollbars;
	let len = (view.h - 2.0 * inset).max(0.0);
	let size = (len * view.h / total).max(24.0).min(len);
	let along = (ui.node(scroll).scroll[1] / (total - view.h)).clamp(0.0, 1.0);
	let at = ui.offset_in(scroll, el);
	let z = zoom(ui, el).max(0.01);
	ui.style(thumb)
		.set(P::Left, (at.x + view.w - inset - width) / z)
		.set(P::Top, (at.y + inset + along * (len - size)) / z)
		.set(P::Width, width / z)
		.set(P::Height, size / z);
}

/// Redraws the text flow `flow` from `d`, re-inserting the retained `caret`.
fn draw(ui: &mut Document, flow: NodeId, caret: NodeId, d: &Drawn) {
	if ui.parent(caret).is_some() {
		ui.detach(caret);
	}
	for c in ui.children(flow).to_vec() {
		if ui.node(c).pseudo.is_none() {
			ui.remove(c);
		}
	}
	if !d.prompt.is_empty() {
		let prompt = ui.create(Tag::Span);
		ui.add_class(prompt, "sf-ed-prompt");
		text::append(ui, prompt, &d.prompt);
		ui.append(flow, prompt);
	}
	let lined = !d.gutter.is_empty() || !d.virt.is_empty();
	let mut line = 0_usize;
	let mut start = 0;
	let mut gutter_pending = lined;
	for piece in &d.pieces {
		// A replacement starts on this line even when its hidden text precedes
		// the caret.
		if gutter_pending {
			gutter_pending = false;
			draw_gutter(ui, flow, d, line, start);
		}
		match piece {
			Piece::Caret => {
				if !d.ahead.is_empty() {
					let ahead = ui.create(Tag::Span);
					ui.add_class(ahead, "sf-ed-ahead");
					ui.append_text(ahead, &d.ahead);
					ui.append(flow, ahead);
				}
				if let Some(p) = &d.preedit {
					let at = preedit_caret(p);
					for (i, part) in [&p.text[..at], &p.text[at..]].into_iter().enumerate() {
						if i == 1 {
							ui.append(flow, caret);
						}
						if !part.is_empty() {
							let marked = ui.create(Tag::Span);
							ui.add_class(marked, "sf-ed-preedit");
							ui.append_text(marked, part);
							ui.append(flow, marked);
						}
					}
					continue;
				}
				ui.append(flow, caret);
				// Typing drawn ahead of the program stands in for its
				// placeholder; its ghost goes on after it ([`Ed::ghost_shown`]).
				if !d.ghost.is_empty() {
					let ghost = ui.create(Tag::Span);
					ui.add_class(ghost, "sf-ed-ghost");
					ui.append_text(ghost, &d.ghost);
					ui.append(flow, ghost);
				} else if d.text.is_empty()
					&& d.ahead.is_empty()
					&& d.placeholder.iter().any(|s| !s.t.is_empty())
				{
					let ph = ui.create(Tag::Span);
					ui.add_class(ph, "sf-ed-ph");
					text::append(ui, ph, &d.placeholder);
					ui.append(flow, ph);
				}
			},
			// The IME hides the selection, but decorations still index the source
			// lines.
			Piece::Text { selected: true, range, .. } if d.preedit.is_some() => {
				if lined {
					line += d.text[range.clone()].matches('\n').count();
				}
			},
			Piece::Text { range, s, fx, leading_icon, selected } => {
				let style = RunStyle {
					s,
					fx,
					leading_icon: leading_icon.as_deref().map(|name| (range.start, name)),
					selected: *selected,
				};
				// Preserve contiguous text runs when there are no line decorations.
				if !lined {
					draw_run(ui, flow, d, range.clone(), style);
					continue;
				}
				let mut at = range.start;
				while at < range.end {
					if gutter_pending {
						gutter_pending = false;
						draw_gutter(ui, flow, d, line, start);
					}
					let nl = d.text[at..range.end].find('\n').map(|i| at + i);
					let end = nl.unwrap_or(range.end);
					if end > at {
						draw_run(ui, flow, d, at..end, style);
					}
					if nl.is_some() {
						draw_virt(ui, flow, d, line);
						ui.append_text(flow, "\n");
						line += 1;
						gutter_pending = true;
						at = end + 1;
						start = at;
					} else {
						at = end;
					}
				}
			},
		}
	}
	let virt = lined && {
		if gutter_pending {
			draw_gutter(ui, flow, d, line, start);
		}
		draw_virt(ui, flow, d, line)
	};
	// A text ending in a line break ends on an empty line, which no line box
	// holds unless something draws there: the line's virtual text, or the
	// typing, a composition or ghost at a caret there.
	let held = virt
		|| (d.pieces.last() == Some(&Piece::Caret)
			&& (!d.ahead.is_empty() || d.preedit.is_some() || !d.ghost.is_empty()));
	if d.text.ends_with('\n') && !held {
		let eol = ui.create(Tag::Span);
		ui.add_class(eol, "sf-ed-eol");
		ui.set_attr(eol, "aria-hidden", "true");
		ui.append(flow, eol);
	}
}

/// The icon stays at its source byte even as lines, elision, Markdown and
/// syntax highlighting split the run into smaller parts.
#[derive(Clone, Copy)]
struct RunStyle<'a> {
	s:            &'a str,
	fx:           &'a str,
	leading_icon: Option<(usize, &'a str)>,
	selected:     bool,
}

/// Draws one run `range` of the text ([`draw_text`]), the part of it a
/// picker's search bar shows ([`elide`]) inside a `span.sf-ed-elided`: in
/// the text, so every offset holds, and laid out nowhere.
fn draw_run(ui: &mut Document, flow: NodeId, d: &Drawn, range: Range<usize>, style: RunStyle<'_>) {
	let Some(elided) = d
		.elided
		.as_ref()
		.map(|e| e.start.max(range.start)..e.end.min(range.end))
		.filter(|e| e.start < e.end)
	else {
		draw_text(ui, flow, d, range, style);
		return;
	};
	if range.start < elided.start {
		draw_text(ui, flow, d, range.start..elided.start, style);
	}
	let away = ui.create(Tag::Span);
	ui.add_class(away, "sf-ed-elided");
	ui.append(flow, away);
	draw_text(ui, away, d, elided.clone(), style);
	if elided.end < range.end {
		draw_text(ui, flow, d, elided.end..range.end, style);
	}
}

/// Draws one run `range` of the text: Markdown looks, then highlighted
/// token runs, inside a selection span when selected.
fn draw_text(ui: &mut Document, flow: NodeId, d: &Drawn, range: Range<usize>, style: RunStyle<'_>) {
	let parent = if style.selected {
		let sel = ui.create(Tag::Span);
		ui.add_class(sel, "sf-ed-sel");
		ui.append(flow, sel);
		sel
	} else {
		flow
	};
	// Only a run holding the whole prefix draws the arrow: a caret or
	// selection edge between its characters shows them.
	let parent = if d.queue.as_ref() == Some(&range) {
		let queue = ui.create(Tag::Span);
		ui.add_class(queue, "sf-ed-queue");
		ui.append(parent, queue);
		queue
	} else {
		parent
	};
	// A chat's label is one control even when its syntax has several runs.
	// Keep the address out of the text renderer's generic link tooltip.
	let link = d
		.links
		.iter()
		.find(|(link, _)| link.start <= range.start && range.end <= link.end);
	let (parent, href) =
		if let Some((link, href)) = link.filter(|(_, href)| href.starts_with("tern://omp?")) {
			let chip = ui.create(Tag::Span);
			ui.add_class(chip, "sf-ed-chat");
			ui.set_attr(chip, "data-href", href.clone());
			if range.start == link.start {
				ui.set_attr(chip, "role", "link");
				ui.set_attr(chip, "aria-label", d.text[link.clone()].to_owned());
				ui.set_attr(chip, "tabindex", "0");
				ui.on_event(chip, EventKind::KeyDown, move |doc, ev| {
					if ev.key == Some(stencil_ui::Key::Enter) && ev.target == chip {
						ev.prevent();
						ev.stop();
						if !ev.repeat {
							doc.click(chip);
						}
					}
				});
			}
			ui.append(parent, chip);
			(chip, None)
		} else {
			(parent, link.map(|(_, href)| href))
		};
	for (stretch, look) in tokenize(range, &d.md) {
		let md_parent = match look {
			Some(look) => {
				let md = ui.create(Tag::Span);
				for class in look.classes() {
					ui.add_class(md, class);
				}
				ui.append(parent, md);
				md
			},
			None => parent,
		};
		for (part, token) in tokenize(stretch.clone(), &d.syntax) {
			let paste_from = (link.is_none())
				.then(|| {
					d.pastes
						.iter()
						.find(|(paste, _)| paste.start <= part.start && part.end <= paste.end)
						.map(|&(_, from)| from)
				})
				.flatten();
			let into = match paste_from {
				Some(from) => {
					let paste = ui.create(Tag::Span);
					ui.add_class(paste, "sf-ed-paste");
					ui.set_attr(paste, "data-paste", from.to_string());
					ui.append(md_parent, paste);
					paste
				},
				None => md_parent,
			};
			let into = match token {
				Some(token) => {
					let tk = ui.create(Tag::Span);
					ui.add_class(tk, token.class());
					ui.append(into, tk);
					tk
				},
				None => into,
			};
			// A shimmer paints the text and clears its color, so a logo in that
			// color would leave a hole: the character stays.
			let icon = style
				.leading_icon
				.filter(|(at, _)| *at == part.start && style.fx != "shimmer")
				.and_then(|(_, name)| crate::icons::named(name));
			let span = Span {
				t: d.text[part].to_owned(),
				s: style.s.to_owned(),
				fx: style.fx.to_owned(),
				href: href.cloned(),
				..Span::default()
			};
			text::append_with_icon(ui, into, std::slice::from_ref(&span), icon);
		}
		for (idx, m) in d.md_math.iter().enumerate() {
			if m.range.end > stretch.start && m.range.end <= stretch.end {
				draw_math(ui, parent, idx, m);
			}
		}
	}
}

/// What a click on the chip of `atom` opens: a skill's `SKILL.md`, or the omp
/// chat a mention links to. A mention names its chat by `link` beside a `url`
/// only omp reads (`session://…`), or by a `tern://omp` `url` alone.
fn atom_href(atom: &Value) -> Option<&str> {
	let field = |name| atom.get(name).and_then(Value::as_str);
	match field("type")? {
		"skill" => field("path").filter(|path| !path.is_empty()),
		"mention" => [field("link"), field("url")]
			.into_iter()
			.flatten()
			.find(|url| url.starts_with("tern://omp?")),
		_ => None,
	}
}

/// The byte ranges of `text` that decorations with an `href` cover, and
/// what each opens: their runs draw as links or chat chips, which a click
/// opens as any link on the surface does ([`crate::view::State::link_click`]).
fn links(text: &str, decor: &[Decor]) -> Vec<(Range<usize>, String)> {
	decor
		.iter()
		.filter_map(|d| {
			let href = d.href.clone()?;
			Some((utf16_to_byte(text, d.from)..utf16_to_byte(text, d.to), href))
		})
		.collect()
}

/// The byte ranges of `text` that pasted-text decorations cover, with each
/// decoration's UTF-16 `from` offset for click lookup.
fn pastes(text: &str, decor: &[Decor]) -> Vec<(Range<usize>, usize)> {
	decor
		.iter()
		.filter(|d| d.paste)
		.map(|d| (utf16_to_byte(text, d.from)..utf16_to_byte(text, d.to), d.from))
		.collect()
}

/// Appends the typeset SVG widget for rendered formula `m` into `parent`.
fn draw_math(ui: &mut Document, parent: NodeId, idx: usize, m: &DrawnMath) {
	let span = ui.create(Tag::Span);
	ui.add_class(span, "sf-ed-math");
	if m.block {
		ui.add_class(span, "display");
	}
	ui.set_attr(span, "data-math-index", idx.to_string());
	ui.set_attr(span, "aria-hidden", "true");
	let total = m.math.height + m.math.depth;
	let svg = ui.create(Tag::Svg);
	ui.set_attr(svg, "viewBox", format!("0 {} {} {total}", -m.math.height, m.math.width));
	let mut style = InlineStyle::new()
		.with(P::Width, Length::Em(m.math.width))
		.with(P::Height, Length::Em(total));
	if !m.block {
		style = style.with(P::VerticalAlign, Length::Em(-m.math.depth));
	}
	ui.set_style(svg, style);
	ui.set_attr(svg, "role", "img");
	ui.set_attr(svg, "aria-label", m.tex.clone());
	for shape in &m.math.shapes {
		let path = ui.create(Tag::SvgElement(SvgElement::Path));
		ui.set_attr(path, "d", shape.d.clone());
		let color = shape
			.color
			.map_or_else(|| "currentColor".to_owned(), |c| c.to_string());
		match shape.paint {
			TexPaint::Fill => ui.set_attr(path, "fill", color),
			TexPaint::Stroke(width) => {
				ui.set_attr(path, "fill", "none");
				ui.set_attr(path, "stroke", color);
				ui.set_attr(path, "stroke-width", width.to_string());
			},
		}
		ui.append(svg, path);
	}
	ui.append(span, svg);
	ui.append(parent, span);
}

/// The byte inside a rendered `.sf-ed-math` formula under viewport point `at`:
/// clicking a formula places the caret inside its `$$…$$` body (left half at
/// the body's start, right half at its end) so it turns back to text.
fn math_byte_at(ui: &Document, flow: NodeId, md_math: &[DrawnMath], at: Vec2) -> Option<usize> {
	if md_math.is_empty() {
		return None;
	}
	let hit = ui.hit_test(at.x, at.y)?;
	let el = ui.closest(hit, ".sf-ed-math")?;
	if !ui.ancestors(el).any(|a| a == flow) {
		return None;
	}
	let idx: usize = ui
		.attr(el, "data-math-index")
		.and_then(|v| v.text())
		.and_then(|s| s.parse().ok())?;
	let m = md_math.get(idx)?;
	let target = ui.children(el).first().copied().unwrap_or(el);
	let r = ui.rect_now(target).raw();
	let byte = if at.x < r.x + r.w * 0.5 {
		(m.range.start + 2).min(m.range.end.saturating_sub(1))
	} else {
		m.range.end.saturating_sub(2).max(m.range.start + 1)
	};
	Some(byte)
}

/// Draws a gutter outside the text column, positioned after layout.
fn draw_gutter(ui: &mut Document, flow: NodeId, d: &Drawn, line: usize, start: usize) {
	if let Some(el) = draw_line_spans(ui, flow, &d.gutter, line, "sf-ed-gutter") {
		ui.set_attr(el, "data-offset", start.to_string());
	}
}

/// Draws a line's end-of-line virtual text; whether it has any.
fn draw_virt(ui: &mut Document, flow: NodeId, d: &Drawn, line: usize) -> bool {
	draw_line_spans(ui, flow, &d.virt, line, "sf-ed-virt").is_some()
}

/// Appends decorative spans without adding them to the editor's text model.
fn draw_line_spans(
	ui: &mut Document,
	flow: NodeId,
	lines: &[Vec<Span>],
	line: usize,
	class: &str,
) -> Option<NodeId> {
	let spans = lines
		.get(line)
		.filter(|s| s.iter().any(|span| !span.t.is_empty()))?;
	let el = ui.create(Tag::Span);
	ui.add_class(el, class);
	ui.set_attr(el, "aria-hidden", "true");
	text::append(ui, el, spans);
	ui.append(flow, el);
	Some(el)
}

/// The byte of composition `p` the caret draws at: the IME's caret (its
/// selection's end), else after the composition.
fn preedit_caret(p: &Preedit) -> usize {
	segment::floor_char(&p.text, p.cursor.map_or(p.text.len(), |c| c.1))
}

/// Reserves a shared gutter column and puts the caret at its place
/// ([`place_caret`]).
///
/// A fit that moves the text (its gutter changed) leaves the caret to the
/// refit after that is laid out: placed now, it would read the text where
/// it was.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let ed = m.state::<Ed>();
	let mut moved = false;
	// A replacement can temporarily hide the widest source gutter label.
	if let Some(flow) = ed.text
		&& (ed.preedit.is_none() || ed.gutter_pad.is_none())
	{
		let width = cx
			.ui
			.children(flow)
			.iter()
			.copied()
			.filter(|&child| cx.ui.has_class(child, "sf-ed-gutter"))
			.map(|child| cx.ui.box_size(child).w)
			.fold(0.0_f32, f32::max);
		if width > 0.0 {
			let pad = width / zoom(cx.ui, flow);
			if ed.gutter_pad != Some(pad) {
				ed.gutter_pad = Some(pad);
				cx.ui.style(flow).set(P::PaddingLeft, pad);
				moved = true;
			}
		} else if ed.gutter_pad.take().is_some() {
			cx.ui.style(flow).clear(P::PaddingLeft);
			moved = true;
		}
	}
	if moved {
		cx.st.refit.push(node.id().to_owned());
	} else {
		place_caret(cx.ui, ed);
	}
}

/// Applies program-owned scrolling, otherwise reveals the caret when
/// enabled; then draws the resting scrollbar thumb ([`place_thumb`]).
pub fn settle(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	scroll_to(cx, node, m);
	if let Some(ed) = m.get::<Ed>() {
		place_thumb(cx.ui, m.el, ed);
	}
}

/// Applies program-owned scrolling, otherwise reveals the caret when enabled
/// and it moved, or the scroller resized while the text was where the last
/// reveal left it ([`Ed::revealed`]).
fn scroll_to(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let multi = node.kind() == Kind::Editor;
	let top = Props(node.props()).count("topline").filter(|_| multi);
	let ed = m.state::<Ed>();
	place_gutters(cx.ui, ed);
	let (Some(scroll), Some(caret)) = (ed.scroll, ed.caret) else {
		return;
	};
	if Props(node.props()).bool("followCursor") == Some(false) && top.is_none() {
		return;
	}
	if multi && ed.lines.is_none() && top.is_none() {
		return;
	}
	let ui = &mut *cx.ui;
	if ui.parent(caret).is_none() {
		return;
	}
	let s = ui.rect_now(scroll).raw();
	let at = ui.node(scroll).scroll;
	let view = ui.client_size(scroll);
	let content = ui.scroll_size(scroll);
	// The program owns the scroll: the named line sits at the top and the
	// caret does not move it.
	if let Some(top) = top {
		ed.revealed = None;
		let max = (content.h - view.h).max(0.0);
		let scale = if view.h > 0.0 { s.h / view.h } else { 1.0 };
		let y = line_rect(ui, ed, top)
			.map_or_default(|r| (r.y - s.y) / scale.max(f32::EPSILON) + at[1])
			.clamp(0.0, max);
		ui.set_scroll(scroll, at[0], y);
		return;
	}
	// An idle framed field reads from its start, as kit's do.
	if !multi && ed.addons.as_ref().is_some_and(|a| a.field) && !ed.focused {
		ed.revealed = None;
		ui.set_scroll(scroll, 0.0, at[1]);
		return;
	}
	// As in a text field, the caret comes into view when it moves, not on
	// every fit: text scrolled away from it by finger, wheel or scrollbar
	// stays where it was put. A resize can change the caret's physical line
	// without moving its logical cursor. Do not resume following that line
	// once someone else has scrolled the draft (even back to the same offset).
	let size = [view.w, view.h];
	if ed.revealed.as_ref().is_some_and(|r| {
		r.cursor == ed.cursor
			&& (r.revision != ui.scroll_revision(scroll) || (r.at == ed.at && r.size == size))
	}) {
		return;
	}
	let c = ui.rect_now(caret).raw();
	let to = if multi {
		// The beam's line, not only the beam.
		let inset = ed.text.map_or_default(|flow| beam_inset(ui, flow, caret));
		let top = c.y - s.y + at[1];
		Vec2::new(at[0], reveal(top - inset, top + c.h + inset, at[1], view.h, content.h))
	} else {
		let air = cx.env.cell.w;
		let left = c.x - s.x + at[0];
		Vec2::new(reveal(left - air, left + c.w + air, at[0], view.w, content.w), at[1])
	};
	ui.set_scroll(scroll, to.x, to.y);
	ed.revealed =
		Some(Revealed { at: ed.at, size, cursor: ed.cursor, revision: ui.scroll_revision(scroll) });
}

/// Where editor [`Ed`]'s caret was last scrolled into view ([`scroll_to`]).
struct Revealed {
	/// The caret place ([`Ed::at`]).
	at:       Vec2,
	/// The scroller's client size (w, h).
	size:     [f32; 2],
	/// Logical UTF-16 position, independent of reflow.
	cursor:   usize,
	/// Offset writer revision after this reveal.
	revision: u64,
}

/// A replacement can wrap before the first surviving source glyph.
fn line_pos(ui: &Document, flow: NodeId, d: &Drawn, runs: &[Run], start: usize) -> Option<TextPos> {
	if d.preedit.is_some() && start < d.text.len() {
		let i = runs.partition_point(|r| r.start + r.len <= start);
		if runs.get(i).is_none_or(|r| start < r.start) {
			let &marked = ui
				.children(flow)
				.iter()
				.find(|&&n| ui.has_class(n, "sf-ed-preedit"))?;
			return Some(TextPos::new(ui, *ui.children(marked).first()?, 0));
		}
	}
	pos_of(ui, runs, start)
}

/// Aligns gutter entries with logical line starts, including wrapped lines.
fn place_gutters(ui: &mut Document, ed: &Ed) {
	let (Some(flow), Some(d)) = (ed.text, ed.drawn.as_ref()) else {
		return;
	};
	if d.gutter.is_empty() {
		return;
	}
	let Some(runs) = runs(ui, flow, d) else {
		return;
	};
	let origin = ui.rect_now(flow).raw();
	let height = ui.client_size(flow).h;
	let zoom = zoom(ui, flow);
	let scale = if height > 0.0 { origin.h / height } else { 1.0 };
	for i in 0..ui.children(flow).len() {
		let gutter = ui.children(flow)[i];
		if !ui.has_class(gutter, "sf-ed-gutter") {
			continue;
		}
		let offset = ui
			.attr(gutter, "data-offset")
			.and_then(|value| value.text())
			.and_then(|offset| offset.parse::<usize>().ok());
		let rect = offset
			.and_then(|start| line_pos(ui, flow, d, &runs, start))
			.and_then(|pos| ui.caret_rect(pos));
		let top = rect.map_or_default(|rect| (rect.y - origin.y) / (scale * zoom).max(f32::EPSILON));
		if top != 0.0 || ui.node(gutter).inline.is_some() {
			ui.style(gutter).set(P::Top, top);
		}
	}
}

/// The viewport rect of the start of logical line `line` (0-based) in
/// editor `ed`, when it is drawn. Needs layout.
fn line_rect(ui: &Document, ed: &Ed, line: usize) -> Option<gfx::Rect> {
	let (flow, d) = (ed.text?, ed.drawn.as_ref()?);
	let runs = runs(ui, flow, d)?;
	ui.caret_rect(line_pos(ui, flow, d, &runs, line_start_byte(&d.text, line))?)
}

/// The byte index where logical line `line` (0-based) starts in `text`;
/// `text.len()` past its last line.
fn line_start_byte(text: &str, line: usize) -> usize {
	let mut n = 0;
	for (i, c) in text.char_indices() {
		if n == line {
			return i;
		}
		if c == '\n' {
			n += 1;
		}
	}
	text.len()
}

/// The CSS zoom field `el` is drawn at: the region's, times that of a sheet
/// scaled to its room (`forms_phone.rs`).
fn zoom(ui: &Document, el: NodeId) -> f32 {
	ui.node(el).style().computed.zoom()
}

/// Moves editor `ed`'s caret, drawn out of the text's lines at its flow's
/// padding-box origin (`input.css`), to its place in the text
/// ([`caret_place`]), else to the start of the flow's content.
fn place_caret(ui: &mut Document, ed: &mut Ed) {
	let (Some(flow), Some(caret)) = (ed.text, ed.caret) else {
		return;
	};
	if ui.parent(caret) != Some(flow) {
		return;
	}
	let layout = ui.node(flow).layout();
	let (border, padding) = (
		Vec2::new(layout.border.left, layout.border.top),
		Vec2::new(layout.padding.left, layout.padding.top),
	);
	// A heading or inline formula can make this line taller than the field's
	// own line. Center the beam in it, in layout space even mid-transform.
	let p = match caret_place(ui, flow, caret).and_then(|r| ui.to_local(flow, r.x, r.center().y)) {
		Some(mid) => mid - Vec2::new(0.0, ui.box_size(caret).h * 0.5),
		None => border + padding + Vec2::new(0.0, beam_inset(ui, flow, caret)),
	};
	ed.at = p - border;
	let shift = ed.at / zoom(ui, flow);
	if shift != ed.shift {
		ed.shift = shift;
		ui.style(caret)
			.set(P::Transform, Transform::translate(shift.x, shift.y));
	}
}

/// How far caret `caret` stops short of each edge of a line of its flow
/// `flow`: the leading a beam as tall as the font leaves (`input.css`),
/// none for a caret that fills its cell, negative where the font outgrows
/// the line.
fn beam_inset(ui: &mut Document, flow: NodeId, caret: NodeId) -> f32 {
	let line = ui
		.font_metrics(flow)
		.map_or_default(|font| font.line_height);
	(line - ui.box_size(caret).h) * 0.5
}

/// Where caret `caret` goes among the text its flow `flow` draws (a
/// viewport rect spanning its line box): at the start of the text drawn
/// after it, which a soft wrap there puts on the line below; at the end of
/// the text drawn before it when only a ghost, a placeholder or a line's
/// virtual text follows. `None` with no text either side. Text not laid
/// out (a hidden prompt, Markdown syntax hidden away from the caret) and
/// the gutters do not count.
fn caret_place(ui: &Document, flow: NodeId, caret: NodeId) -> Option<gfx::Rect> {
	let kids = ui.children(flow);
	let at = kids.iter().position(|&n| n == caret)?;
	anchors(ui, &kids[at + 1..], false)
		.map_while(|a| match a {
			Anchor::Text(node, _, false) => Some(Anchor::Text(node, 0, false)),
			Anchor::Text(_, _, true) => None,
			Anchor::Math(el) => Some(Anchor::Math(el)),
		})
		.find_map(|a| match a {
			Anchor::Text(node, ..) => ui.caret_rect(TextPos::new(ui, node, 0)),
			Anchor::Math(el) => math_caret_rect(ui, el, false),
		})
		.or_else(|| {
			anchors(ui, &kids[..at], true).find_map(|a| match a {
				Anchor::Text(node, len, _) => ui.caret_rect(TextPos::new(ui, node, len)),
				Anchor::Math(el) => math_caret_rect(ui, el, true),
			})
		})
}

/// Caret rect at the left (`!after`) or right (`after`) edge of rendered
/// formula `el`'s `<svg>`.
fn math_caret_rect(ui: &Document, el: NodeId, after: bool) -> Option<gfx::Rect> {
	let target = ui.children(el).first().copied().unwrap_or(el);
	let r = ui.rect_now(target).raw();
	if r.w <= 0.0 && r.h <= 0.0 {
		return None;
	}
	let x = if after { r.x + r.w } else { r.x };
	Some(gfx::Rect::new(x, r.y, 0.0, r.h))
}

/// One laid-out item inside `flow` that can anchor the caret.
enum Anchor {
	/// Non-empty text node, its byte length, and whether it is an aside.
	Text(NodeId, usize, bool),
	/// A rendered `.sf-ed-math` formula.
	Math(NodeId),
}

/// The non-empty text nodes and rendered math elements in `nodes` and below,
/// in document order (`rev`: last first). Gutters and generated content are
/// left out.
fn anchors<'a>(ui: &'a Document, nodes: &[NodeId], rev: bool) -> impl Iterator<Item = Anchor> + 'a {
	const ASIDES: [&str; 3] = ["sf-ed-ghost", "sf-ed-ph", "sf-ed-virt"];
	// Popped last first: the next node in order is on top.
	let push = move |stack: &mut Vec<(NodeId, bool)>, kids: &[NodeId], aside: bool| {
		let kids = kids.iter().map(|&n| (n, aside));
		if rev {
			stack.extend(kids);
		} else {
			stack.extend(kids.rev());
		}
	};
	let mut stack = Vec::new();
	push(&mut stack, nodes, false);
	std::iter::from_fn(move || {
		while let Some((n, aside)) = stack.pop() {
			let node = ui.node(n);
			if node.pseudo.is_some() {
				continue;
			}
			match &node.kind {
				NodeKind::Text(t) if !t.is_empty() => return Some(Anchor::Text(n, t.len(), aside)),
				NodeKind::Text(_) => {},
				NodeKind::Element(_) if ui.has_class(n, "sf-ed-gutter") => {},
				NodeKind::Element(_) if ui.has_class(n, "sf-ed-math") => {
					if !aside {
						return Some(Anchor::Math(n));
					}
				},
				NodeKind::Element(_) => {
					let aside = aside || ASIDES.iter().any(|c| ui.has_class(n, c));
					push(&mut stack, ui.children(n), aside);
				},
			}
		}
		None
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn text_piece(range: Range<usize>, s: &str, selected: bool) -> Piece {
		Piece::Text { range, s: s.to_owned(), fx: String::new(), leading_icon: None, selected }
	}

	fn decor(from: usize, to: usize, s: &str) -> Decor {
		Decor { from, to, s: s.to_owned(), ..Decor::default() }
	}

	#[test]
	fn utf16_offsets_map_through_surrogate_pairs() {
		// "a😀b": 😀 is 2 UTF-16 units and 4 bytes.
		let t = "a😀b";
		assert_eq!(utf16_to_byte(t, 0), 0);
		assert_eq!(utf16_to_byte(t, 1), 1);
		// Inside the pair rounds down to the emoji's start.
		assert_eq!(utf16_to_byte(t, 2), 1);
		assert_eq!(utf16_to_byte(t, 3), 5);
		assert_eq!(utf16_to_byte(t, 4), 6);
		assert_eq!(utf16_to_byte(t, 99), 6);
		assert_eq!(utf16_to_char(t, 2), 1);
		assert_eq!(utf16_to_char(t, 3), 2);
		assert_eq!(utf16_to_char(t, 4), 3);
		// BMP non-ASCII: one unit, several bytes.
		assert_eq!(utf16_to_byte("é!", 1), 2);
	}

	#[test]
	fn caret_alone_splits_plain_text() {
		assert_eq!(pieces("abc", 1, None, &[]), vec![
			text_piece(0..1, "", false),
			Piece::Caret,
			text_piece(1..3, "", false),
		]);
		assert_eq!(pieces("", 0, None, &[]), vec![Piece::Caret]);
		assert_eq!(pieces("ab", 2, Some(2), &[]), vec![text_piece(0..2, "", false), Piece::Caret]);
	}

	#[test]
	fn selection_runs_either_direction() {
		let forward = pieces("hello", 4, Some(1), &[]);
		assert_eq!(forward, vec![
			text_piece(0..1, "", false),
			text_piece(1..4, "", true),
			Piece::Caret,
			text_piece(4..5, "", false),
		]);
		let backward = pieces("hello", 1, Some(4), &[]);
		assert_eq!(backward, vec![
			text_piece(0..1, "", false),
			Piece::Caret,
			text_piece(1..4, "", true),
			text_piece(4..5, "", false),
		]);
	}

	#[test]
	fn decorations_overlapping_selection_combine() {
		// "@file rest": mention 0..5, selection 3..7, caret at 7.
		let d = [decor(0, 5, "accent"), decor(4, 8, "mark")];
		assert_eq!(pieces("@file rest", 7, Some(3), &d), vec![
			text_piece(0..3, "accent", false),
			text_piece(3..4, "accent", true),
			text_piece(4..5, "accent mark", true),
			text_piece(5..7, "mark", true),
			Piece::Caret,
			text_piece(7..8, "mark", false),
			text_piece(8..10, "", false),
		]);
	}

	#[test]
	fn decorations_use_utf16_offsets() {
		// "😀x": the decoration covers the emoji (units 0..2).
		assert_eq!(pieces("😀x", 3, None, &[decor(0, 2, "em")]), vec![
			text_piece(0..4, "em", false),
			text_piece(4..5, "", false),
			Piece::Caret,
		]);
		// Empty and out-of-range decorations are ignored or clamped.
		assert_eq!(pieces("ab", 0, None, &[decor(1, 1, "em"), decor(1, 50, "dim")]), vec![
			Piece::Caret,
			text_piece(0..1, "", false),
			text_piece(1..2, "dim", false),
		]);
	}

	#[test]
	fn line_start_byte_counts_newlines() {
		assert_eq!(line_start_byte("a\nbb\nc", 0), 0);
		assert_eq!(line_start_byte("a\nbb\nc", 1), 2);
		assert_eq!(line_start_byte("a\nbb\nc", 2), 5);
		assert_eq!(line_start_byte("a\nbb\nc", 3), 6);
		assert_eq!(line_start_byte("a\n", 1), 2);
		assert_eq!(line_start_byte("", 0), 0);
	}

	#[test]
	fn tokenize_splits_pieces_at_token_runs() {
		let syntax = [(0..3, Token::Keyword), (4..6, Token::String), (8..12, Token::Number)];
		// A piece starting inside one run and ending inside another.
		assert_eq!(tokenize(1..9, &syntax), vec![
			(1..3, Some(Token::Keyword)),
			(3..4, None),
			(4..6, Some(Token::String)),
			(6..8, None),
			(8..9, Some(Token::Number)),
		]);
		// Between runs, and past the last one.
		assert_eq!(tokenize(6..8, &syntax), vec![(6..8, None)]);
		assert_eq!(tokenize(12..15, &syntax), vec![(12..15, None)]);
		assert_eq!(tokenize::<Token>(0..2, &[]), vec![(0..2, None)]);
	}

	#[test]
	fn reveal_moves_least_and_clamps() {
		// Visible: unchanged.
		assert_eq!(reveal(20.0, 37.0, 0.0, 100.0, 300.0), 0.0);
		// Below: bottom aligns.
		assert_eq!(reveal(120.0, 137.0, 0.0, 100.0, 300.0), 37.0);
		// Above: top aligns.
		assert_eq!(reveal(10.0, 27.0, 50.0, 100.0, 300.0), 10.0);
		// Clamped to the scrollable range.
		assert_eq!(reveal(-5.0, 12.0, 50.0, 100.0, 300.0), 0.0);
		assert_eq!(reveal(290.0, 320.0, 0.0, 100.0, 300.0), 200.0);
	}
}

//! Text (`docs/src/elements/text.md`): styled spans, their DOM and the
//! fitting rules.
//!
//! The terminal owns truncation at the end, start or middle (path-aware:
//! whole directory components go first) and clamping to a number of lines.
//!
//! Surface text is set in the terminal's monospace face, so fitting counts
//! cells (a wide character, CJK or emoji, takes two) against the cell
//! width; the pure functions here
//! ([`truncate`], [`clamp_lines`]) do the counting and the text kind applies
//! their result after layout.
//!
//! Span DOM: a span with no style is a bare text node; a styled one is
//! `span.sf-t-<token>…` (omp theme tokens mapped by [`crate::tokens`],
//! colored by the host theme's variable for the token when it sets one);
//! `href` spans are `span.sf-link` that open on ⌘-click (PC: Ctrl-click),
//! titled so ([`link_title`]); `fx:"shimmer"` and `fx:"pulse"` add
//! `sf-fx-*`, their loops phased to the document clock so a redrawn span
//! carries on where the last one was. `icon` spans hold a Nerd
//! Font codepoint and render at icon metrics in the Nerd-patched mono face,
//! with a small gap on each side text touches ([`icon_gaps`]). A Nerd
//! codepoint anywhere else (an editor's buffer, markdown prose) becomes such
//! an `icon` span too
//! ([`icon_runs`]): drawn inline, a Nerd glyph is wider than its advance and
//! covers the space after it.
//!
//! A span with `cite` (one source or several) is `span.sf-cite[data-href]`:
//! its text in `span.run`, then `span.mk` with every look's marker (numbered
//! chips `span.n`, the domain `span.pill`, and `span.cp`, the `[1]` a copy
//! keeps, selectable but unseen); the sheet of the `text` kind's `cite` look
//! shows one ([`append_cited`]). Sources are numbered per text by first
//! appearance of their `href`, an explicit `n` winning ([`sources`]).

use std::fmt::Write as _;

use serde_json::Value;
use stencil_i18n::tr;
use stencil_textbuf::segment;
use stencil_ui::{
	Document, Keymap, NodeId, Tag,
	css::{Property as P, Value as CssValue},
};
use tern_icons::Icon;

use crate::tokens;

/// Keep the first character in the text flow for selection and editor
/// offsets. Return the remaining label to draw in the same styled run.
pub(crate) fn append_leading_icon<'a>(
	ui: &mut Document,
	parent: NodeId,
	text: &'a str,
	icon: Option<Icon>,
) -> &'a str {
	let Some(icon) = icon else { return text };
	let Some(first) = text.chars().next() else {
		return text;
	};
	let (fallback, label) = text.split_at(first.len_utf8());
	let slot = ui.create(Tag::Span);
	ui.add_class(slot, "sf-t-icon");
	ui.add_class(slot, "sf-leading-icon");
	ui.append(parent, slot);
	let glyph = ui.create(Tag::Span);
	ui.append(slot, glyph);
	ui.append_text(glyph, fallback);
	crate::kinds::chips::append_icon(ui, slot, icon);
	label
}

/// One styled run (`TspSpan`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
	/// The text.
	pub t:      String,
	/// Style tokens, space-separated (`"muted path"`).
	pub s:      String,
	/// Effect: `shimmer`, `pulse` or empty.
	pub fx:     String,
	/// Link target.
	pub href:   Option<String>,
	/// Tooltip (`title`); a link's own title wins.
	pub title:  Option<String>,
	/// The sources the span cites (`cite`: one object or an array).
	pub cite:   Vec<Cite>,
	/// A fleet item's state (`status`: `needs`, `failed`, `queued`,
	/// `running`, `done`, `stopped`) on a mention of it (`href`
	/// `agent://<id>` or `job://<id>`, [`crate::kinds::md`]).
	pub status: Option<String>,
}

/// A source a span cites (`TspCite`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Cite {
	/// The number the program gives it; numbered by appearance without.
	pub n:       Option<u32>,
	/// The source's title.
	pub title:   String,
	/// Where it is.
	pub href:    String,
	/// Its site's name; the `href`'s host without.
	pub site:    Option<String>,
	/// A quote from it.
	pub snippet: Option<String>,
}

impl Cite {
	/// Parses one `cite` object; `None` without an `href`.
	fn parse(value: &Value) -> Option<Self> {
		let o = value.as_object()?;
		let s = |k: &str| o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
		Some(Self {
			n:       o
				.get("n")
				.and_then(Value::as_u64)
				.and_then(|n| u32::try_from(n).ok())
				.filter(|&n| n > 0),
			title:   s("title").unwrap_or_default().to_owned(),
			href:    s("href")?.to_owned(),
			site:    s("site").map(str::to_owned),
			snippet: s("snippet").map(str::to_owned),
		})
	}

	/// Parses a span's `cite`: an object or an array of them.
	fn parse_all(value: Option<&Value>) -> Vec<Self> {
		match value {
			Some(Value::Array(items)) => items.iter().filter_map(Self::parse).collect(),
			Some(v) => Self::parse(v).into_iter().collect(),
			None => Vec::new(),
		}
	}

	/// The site's name: `site`, else the `href`'s host (`www.` dropped).
	pub fn site(&self) -> &str {
		self.site.as_deref().unwrap_or_else(|| host(&self.href))
	}

	/// The `href` without its scheme or a trailing `/`.
	pub fn url(&self) -> &str {
		let rest = self
			.href
			.split_once("://")
			.map_or(self.href.as_str(), |(_, r)| r);
		let rest = rest.strip_prefix("www.").unwrap_or(rest);
		rest.strip_suffix('/').unwrap_or(rest)
	}

	/// The dot's hue, 0–3, from the site's name.
	fn hue(&self) -> u32 {
		self
			.site()
			.bytes()
			.fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)))
			% 4
	}
}

/// The host of `href`, `www.` dropped (`https://www.a.dev/x` → `a.dev`).
fn host(href: &str) -> &str {
	let rest = href.split_once("://").map_or(href, |(_, r)| r);
	let rest = rest.strip_prefix("www.").unwrap_or(rest);
	rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// The sources `spans` cite, numbered: an explicit `n`, else the next number
/// no source claims, in order of first appearance; one entry per `href`.
pub fn sources(spans: &[Span]) -> Vec<(u32, &Cite)> {
	let all = || spans.iter().flat_map(|s| &s.cite);
	let claimed: Vec<u32> = all().filter_map(|c| c.n).collect();
	let mut out: Vec<(u32, &Cite)> = Vec::new();
	let mut next = 1;
	for cite in all() {
		if out.iter().any(|(_, c)| c.href == cite.href) {
			continue;
		}
		let n = cite.n.unwrap_or_else(|| {
			while claimed.contains(&next) || out.iter().any(|&(m, _)| m == next) {
				next += 1;
			}
			next
		});
		out.push((n, cite));
	}
	out
}

/// The number `cite` has among `sources`.
fn number(sources: &[(u32, &Cite)], cite: &Cite) -> u32 {
	sources
		.iter()
		.find(|(_, c)| c.href == cite.href)
		.map_or(0, |&(n, _)| n)
}

/// What a copy of `spans` puts on the clipboard: their text, each cited run
/// followed by its sources' markers (`[1][2]`).
pub fn copy(spans: &[Span]) -> String {
	let sources = sources(spans);
	let mut out = String::new();
	for span in spans {
		out.push_str(&span.t);
		for cite in &span.cite {
			let _ = write!(out, "[{}]", number(&sources, cite));
		}
	}
	out
}

/// A cited span as drawn ([`append_cited`]).
#[derive(Clone, Debug)]
pub struct CiteEl {
	/// `span.sf-cite`, the run and its marker.
	pub el:    NodeId,
	/// Each source's chip `span.n` with the source.
	pub chips: Vec<(NodeId, Cite)>,
	/// `span.pill`, the first source's domain and `+N`.
	pub pill:  NodeId,
	/// The span's sources.
	pub cites: Vec<Cite>,
}

/// How a text that does not fit is cut (`truncate`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Truncate {
	/// Keep the start: `abcd…`.
	#[default]
	End,
	/// Keep the end: `…wxyz`.
	Start,
	/// Keep both ends: `ab…yz`; path spans drop directories first.
	Middle,
}

impl Truncate {
	/// Parses the wire value; unknown values read as `End`.
	pub fn parse(value: Option<&str>) -> Self {
		match value {
			Some("start") => Self::Start,
			Some("middle") => Self::Middle,
			_ => Self::End,
		}
	}
}

/// The ellipsis every cut shows.
pub const ELLIPSIS: char = '…';

impl Span {
	/// An unstyled span.
	pub fn plain(text: &str) -> Self {
		Self { t: text.to_owned(), ..Self::default() }
	}

	/// Parses a `TspText`: a string is one plain span, an array holds span
	/// objects (strings inside it are plain spans too); anything else is
	/// empty.
	pub fn parse(value: &Value) -> Vec<Self> {
		match value {
			Value::String(s) => vec![Self::plain(s)],
			Value::Array(items) => items.iter().filter_map(Self::parse_item).collect(),
			_ => Vec::new(),
		}
	}

	/// Parses one item in a `TspText` span array.
	pub(crate) fn parse_item(item: &Value) -> Option<Self> {
		match item {
			Value::String(s) => Some(Self::plain(s)),
			Value::Object(o) => Some(Self {
				t:      o
					.get("t")
					.and_then(Value::as_str)
					.unwrap_or_default()
					.to_owned(),
				s:      o
					.get("s")
					.and_then(Value::as_str)
					.unwrap_or_default()
					.to_owned(),
				fx:     o
					.get("fx")
					.and_then(Value::as_str)
					.unwrap_or_default()
					.to_owned(),
				href:   o.get("href").and_then(Value::as_str).map(str::to_owned),
				title:  o.get("title").and_then(Value::as_str).map(str::to_owned),
				cite:   Cite::parse_all(o.get("cite")),
				status: o.get("status").and_then(Value::as_str).map(str::to_owned),
			}),
			_ => None,
		}
	}

	/// Whether the span's style names `token`.
	pub fn has(&self, token: &str) -> bool {
		self.s.split_ascii_whitespace().any(|t| t == token)
	}

	/// Width in cells ([`cells`]; the surface face is monospace).
	pub fn width(&self) -> usize {
		cells(&self.t)
	}
}

/// Cells `s` takes in the monospace face: two for a wide character (CJK,
/// emoji), none for a combining mark or line break, one for the rest.
pub fn cells(s: &str) -> usize {
	s.chars().map(segment::char_width).sum()
}

/// Bytes `a` and `b` share from their start, on a character boundary: what
/// a changed text kept of the last (a reply typing on, a streamed code line).
pub fn common_prefix(a: &str, b: &str) -> usize {
	if b.starts_with(a) {
		return a.len();
	}
	let same = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
	b.floor_char_boundary(same)
}

/// The spans' text joined.
pub fn plain(spans: &[Span]) -> String {
	spans.iter().map(|s| s.t.as_str()).collect()
}

/// Width of `spans` in cells.
pub fn width(spans: &[Span]) -> usize {
	spans.iter().map(Span::width).sum()
}

/// Replaces `parent`'s children with `spans`.
pub fn render(ui: &mut Document, parent: NodeId, spans: &[Span]) {
	if let [span] = spans
		&& span.cite.is_empty()
		&& tokens::span_classes(&span.s).is_empty()
		&& !matches!(span.fx.as_str(), "shimmer" | "pulse")
		&& span.href.is_none()
		&& span.title.is_none()
		&& tokens::theme_color(&span.s).is_none()
	{
		ui.set_text(parent, &span.t);
		return;
	}
	ui.set_text(parent, "");
	append(ui, parent, spans);
}

/// Whether `c` is a Private Use Area codepoint: a Nerd Font icon in omp's
/// text (the ranges omp's `normalizeIconSpans` splits out).
pub const fn is_icon(c: char) -> bool {
	matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
}

/// Whether `text` already opens with an inline icon glyph (a Nerd PUA
/// codepoint or a non-ASCII symbol/emoji such as `📷`, `🎬`, `🎵`, `📄`, `✦`)
/// rather than a filename or prose word, so [`crate::files`] does not stamp a
/// duplicate muted file icon in front of it.
fn has_leading_icon(text: &str) -> bool {
	let Some(first) = text.trim_start().chars().next() else {
		return false;
	};
	is_icon(first)
		|| (!first.is_ascii()
			&& !first.is_alphanumeric()
			&& !matches!(
				first,
				'…' | '‘'
					| '’'
					| '“'
					| '”'
					| '«'
					| '»'
					| '「'
					| '」'
					| '『'
					| '』'
					| '（'
					| '）'
					| '【'
					| '】'
			))
}

/// Which sides of icon `spans[i]` text touches, before and after: omp drops
/// the space that padded an icon from its neighbours ("the terminal spaces
/// icons itself"), so the icon keeps that room itself (`.sf-t-icon.gap-*`).
/// An icon before it keeps the room between them. `None` for other spans.
fn icon_gaps(spans: &[Span], i: usize) -> Option<(bool, bool)> {
	if !spans[i].has("icon") {
		return None;
	}
	let before = spans[..i]
		.iter()
		.rev()
		.find(|s| !s.t.is_empty())
		.is_some_and(|s| !s.has("icon") && !s.t.ends_with(char::is_whitespace));
	let after = spans[i + 1..]
		.iter()
		.find(|s| !s.t.is_empty())
		.is_some_and(|s| !s.t.starts_with(char::is_whitespace));
	Some((before, after))
}

/// Whether `spans[i]` is already represented by a preceding `icon` span
/// carrying the same `href` (split by [`icon_runs`] or omp's
/// `normalizeIconSpans`).
fn follows_linked_icon(spans: &[Span], i: usize, href: &str) -> bool {
	spans[..i]
		.iter()
		.rev()
		.find(|s| !s.t.is_empty())
		.is_some_and(|prev| prev.has("icon") && prev.href.as_deref() == Some(href))
}

/// `spans` with every run of Nerd codepoints outside an `icon` span moved
/// into its own span, keeping the style and adding `icon`; `None` when there
/// is none.
pub fn icon_runs(spans: &[Span]) -> Option<Vec<Span>> {
	let bare = |s: &Span| !s.has("icon") && s.t.chars().any(is_icon);
	if !spans.iter().any(bare) {
		return None;
	}
	let mut out = Vec::with_capacity(spans.len() + 2);
	for span in spans {
		if !bare(span) {
			out.push(span.clone());
			continue;
		}
		let first = out.len();
		let mut rest = span.t.as_str();
		while let Some(start) = rest.find(is_icon) {
			let end = rest[start..]
				.find(|c| !is_icon(c))
				.map_or(rest.len(), |n| start + n);
			if start > 0 {
				out.push(Span { t: rest[..start].to_owned(), ..span.clone() });
			}
			let s = if span.s.is_empty() {
				"icon".to_owned()
			} else {
				format!("{} icon", span.s)
			};
			out.push(Span { t: rest[start..end].to_owned(), s, ..span.clone() });
			rest = &rest[end..];
		}
		if !rest.is_empty() {
			out.push(Span { t: rest.to_owned(), ..span.clone() });
		}
		// Only the last piece carries the marker.
		let last = out.len() - 1;
		for piece in &mut out[first..last] {
			piece.cite.clear();
		}
	}
	Some(out)
}

/// Appends `spans` to `parent` (see the module docs for the DOM).
pub fn append(ui: &mut Document, parent: NodeId, spans: &[Span]) {
	append_cited(ui, parent, spans);
}

/// The tooltip of a link to `href`: the target, then the click that opens it
/// ([`crate::view::State::link_click`]), with the shortcut modifier as this
/// platform names it (`⌘-click`, `Ctrl-click`).
pub fn link_title(href: &str) -> String {
	let key = match stencil_kit::shortcut_keymap() {
		Keymap::Apple => "⌘",
		Keymap::Pc => "Ctrl",
	};
	tr!("text.open_link", url = href, key = key)
}

/// Retains styled runs and their citation hosts. A marker depends on the
/// whole paragraph's numbering; a linked icon also affects its neighbour.
pub(crate) fn render_cited(
	ui: &mut Document,
	parent: NodeId,
	spans: &[Span],
	list: bool,
) -> Vec<CiteEl> {
	#[derive(Clone, PartialEq, Eq, Hash)]
	enum Part {
		Run(Span, Option<(bool, bool)>, bool, Vec<u32>),
		Sources(Vec<(u32, Cite)>),
	}
	let split = icon_runs(spans);
	let spans = split.as_deref().unwrap_or(spans);
	let numbered = sources(spans);
	let rows = spans.iter().enumerate().filter_map(|(i, span)| {
		if span.t.is_empty() && span.cite.is_empty() {
			return None;
		}
		let gaps = icon_gaps(spans, i);
		let linked = span
			.href
			.as_ref()
			.is_some_and(|href| follows_linked_icon(spans, i, href));
		let numbers = span
			.cite
			.iter()
			.map(|cite| number(&numbered, cite))
			.collect();
		Some((Part::Run(span.clone(), gaps, linked, numbers), Some(i)))
	});
	let sources = (list && !numbered.is_empty())
		.then(|| (Part::Sources(numbered.iter().map(|&(n, c)| (n, c.clone())).collect()), None));
	let nodes = crate::view::keyed_rows(ui, parent, rows.chain(sources), |doc, &index| {
		let Some(i) = index else {
			return source_list(doc, parent, numbered.clone());
		};
		let span = &spans[i];
		if span.cite.is_empty() {
			return append_run(doc, parent, spans, i, None);
		}
		let bare = Span { cite: Vec::new(), ..span.clone() };
		let cite = cite_el(doc, parent, &bare, &span.cite, &numbered, None);
		let el = cite.el;
		doc.set_state(el, cite);
		el
	});
	nodes
		.into_iter()
		.filter_map(|(el, _)| ui.state::<CiteEl>(el).cloned())
		.collect()
}

/// [`append`], returning the cited spans drawn, in order.
pub fn append_cited(ui: &mut Document, parent: NodeId, spans: &[Span]) -> Vec<CiteEl> {
	append_with_icon(ui, parent, spans, None)
}

/// A mark or decoration may split into several runs. Only the first
/// character of the original range gets the overlay.
pub(crate) fn append_with_icon(
	ui: &mut Document,
	parent: NodeId,
	spans: &[Span],
	mut icon: Option<Icon>,
) -> Vec<CiteEl> {
	let split = icon_runs(spans);
	let spans = split.as_deref().unwrap_or(spans);
	let numbered = sources(spans);
	let mut cited = Vec::new();
	for (i, span) in spans.iter().enumerate() {
		if span.t.is_empty() && span.cite.is_empty() {
			continue;
		}
		if !span.cite.is_empty() {
			let bare = Span { cite: Vec::new(), ..span.clone() };
			cited.push(cite_el(ui, parent, &bare, &span.cite, &numbered, icon.take()));
			continue;
		}
		append_run(ui, parent, spans, i, icon.take());
	}
	cited
}

fn append_run(
	ui: &mut Document,
	parent: NodeId,
	spans: &[Span],
	i: usize,
	icon: Option<Icon>,
) -> NodeId {
	let span = &spans[i];
	let classes = tokens::span_classes(&span.s);
	let fx = matches!(span.fx.as_str(), "shimmer" | "pulse");
	let theme = tokens::theme_color(&span.s);
	if icon.is_none()
		&& classes.is_empty()
		&& !fx
		&& span.href.is_none()
		&& span.title.is_none()
		&& theme.is_none()
	{
		return ui.append_text(parent, &span.t);
	}
	let el = ui.create(Tag::Span);
	for class in &classes {
		ui.add_class(el, tokens::class(class));
	}
	if let Some((before, after)) = icon_gaps(spans, i) {
		if before {
			ui.add_class(el, "gap-before");
		}
		if after {
			ui.add_class(el, "gap-after");
		}
		ui.set_attr(el, "aria-hidden", "true");
	}
	if fx {
		effect(ui, el, &span.fx);
	}
	if let Some(title) = &span.title {
		ui.set_attr(el, "title", title.clone());
	}
	if let Some(href) = &span.href {
		ui.add_class(el, "sf-link");
		ui.set_attr(el, "data-href", href.clone());
		ui.set_attr(el, "title", link_title(href));
		if crate::files::names_path(href)
			&& icon.is_none()
			&& !classes.contains(&"icon")
			&& !has_leading_icon(&span.t)
			&& !follows_linked_icon(spans, i, href)
		{
			crate::files::note(ui, el);
		}
	}
	if let Some(color) = theme {
		ui.style(el).text(P::Color, color);
	}
	let label = append_leading_icon(ui, el, &span.t, icon);
	if label.is_empty() {
		ui.append(parent, el);
		return el;
	}
	if classes.contains(&"key") && is_key_id(label) {
		let cap = stencil_kit::named_chord(&label.split('+').collect::<Vec<_>>());
		ui.set_attr(el, "title", label.to_owned());
		ui.append_text(el, &cap);
	} else if classes.contains(&"path") {
		// Give Markdown's location spans the same isolation as its file chips.
		if span.href.is_some() && label.contains(':') && stencil_markdown::location(label).is_some() {
			ui.add_class(el, "md-loc");
		}
		// Dim directory, strong file name, quiet position.
		let (file, position) = split_line_suffix(label);
		let cut = file
			.trim_end_matches(['/', '\\'])
			.rfind(['/', '\\'])
			.map_or_default(|i| i + 1);
		if cut > 0 {
			let dir = ui.create(Tag::Span);
			ui.add_class(dir, "dir");
			ui.append_text(dir, &file[..cut]);
			ui.append(el, dir);
		}
		ui.append_text(el, &file[cut..]);
		if !position.is_empty() {
			let ln = ui.create(Tag::Span);
			ui.add_class(ln, "ln");
			ui.append_text(ln, position);
			ui.append(el, ln);
		}
	} else {
		ui.append_text(el, label);
	}
	ui.append(parent, el);
	el
}

/// Draws cited span `bare` (its `cite` taken off) and its marker for
/// `cites` into `parent` (see the module docs).
fn cite_el(
	ui: &mut Document,
	parent: NodeId,
	bare: &Span,
	cites: &[Cite],
	numbered: &[(u32, &Cite)],
	icon: Option<Icon>,
) -> CiteEl {
	let el = ui.create(Tag::Span);
	ui.add_class(el, "sf-cite");
	ui.set_attr(el, "data-href", cites[0].href.clone());
	let run = ui.create(Tag::Span);
	ui.add_class(run, "run");
	append_with_icon(ui, run, std::slice::from_ref(bare), icon);
	ui.append(el, run);
	let mk = ui.create(Tag::Span);
	ui.add_class(mk, "mk");
	let cp = ui.create(Tag::Span);
	ui.add_class(cp, "cp");
	let marks = cites.iter().fold(String::new(), |mut s, c| {
		let _ = write!(s, "[{}]", number(numbered, c));
		s
	});
	ui.append_text(cp, &marks);
	ui.append(mk, cp);
	let mut chips = Vec::with_capacity(cites.len());
	for cite in cites {
		let n = number(numbered, cite);
		let chip = ui.create(Tag::Span);
		ui.add_class(chip, "n");
		ui.set_attr(chip, "role", "link");
		ui.set_attr(chip, "data-href", cite.href.clone());
		let name = if cite.title.is_empty() {
			cite.site()
		} else {
			cite.title.as_str()
		};
		ui.set_attr(chip, "aria-label", tr!("text.source_named", number = n, name = name));
		ui.append_text(chip, &n.to_string());
		ui.append(mk, chip);
		chips.push((chip, cite.clone()));
	}
	let pill = ui.create(Tag::Span);
	ui.add_class(pill, "pill");
	ui.set_attr(pill, "role", "link");
	ui.set_attr(pill, "data-href", cites[0].href.clone());
	ui.set_attr(pill, "aria-label", tr!("text.source_site", site = cites[0].site()));
	let dot = ui.create(Tag::Span);
	ui.add_class(dot, "dot");
	ui.set_attr(dot, "data-c", cites[0].hue().to_string());
	ui.append(pill, dot);
	let site = ui.create(Tag::Span);
	ui.add_class(site, "site");
	ui.append_text(site, cites[0].site());
	ui.append(pill, site);
	if cites.len() > 1 {
		let more = ui.create(Tag::Span);
		ui.add_class(more, "more");
		ui.append_text(more, &format!("+{}", cites.len() - 1));
		ui.append(pill, more);
	}
	ui.append(mk, pill);
	ui.append(el, mk);
	ui.append(parent, el);
	CiteEl { el, chips, pill, cites: cites.to_vec() }
}

/// Fills hover card `card` with `cites`: per source a colored dot, its
/// title, its URL and a quote.
pub fn cite_card(ui: &mut Document, card: NodeId, cites: &[Cite]) {
	ui.add_class(card, "sf-cite-card");
	for cite in cites {
		let src = ui.create(Tag::Div);
		ui.add_class(src, "src");
		let head = ui.create(Tag::Div);
		ui.add_class(head, "head");
		let dot = ui.create(Tag::Span);
		ui.add_class(dot, "dot");
		ui.set_attr(dot, "data-c", cite.hue().to_string());
		ui.append(head, dot);
		let title = ui.create(Tag::Span);
		ui.add_class(title, "ttl");
		let name = if cite.title.is_empty() {
			cite.site()
		} else {
			cite.title.as_str()
		};
		ui.append_text(title, name);
		ui.append(head, title);
		ui.append(src, head);
		let url = ui.create(Tag::Div);
		ui.add_class(url, "url");
		ui.append_text(url, cite.url());
		ui.append(src, url);
		if let Some(snippet) = &cite.snippet {
			let quote = ui.create(Tag::Div);
			ui.add_class(quote, "snip");
			ui.append_text(quote, snippet);
			ui.append(src, quote);
		}
		ui.append(card, src);
	}
}

/// Appends the numbered list of the sources `spans` cite to `parent`:
/// `div.sf-cite-list` of `div.src[data-href]` rows (number, URL, title);
/// nothing without one.
fn source_list(ui: &mut Document, parent: NodeId, mut numbered: Vec<(u32, &Cite)>) -> NodeId {
	numbered.sort_by_key(|&(n, _)| n);
	let list = ui.create(Tag::Div);
	ui.add_class(list, "sf-cite-list");
	ui.set_attr(list, "role", "list");
	ui.set_attr(list, "aria-label", tr!("text.sources"));
	for (n, cite) in numbered {
		let row = ui.create(Tag::Div);
		ui.add_class(row, "src");
		ui.set_attr(row, "role", "listitem");
		ui.set_attr(row, "data-href", cite.href.clone());
		ui.set_attr(row, "title", cite.href.clone());
		for (class, text) in
			[("n", n.to_string()), ("url", cite.url().to_owned()), ("ttl", cite.title.clone())]
		{
			if text.is_empty() {
				continue;
			}
			let part = ui.create(Tag::Span);
			ui.add_class(part, class);
			ui.append_text(part, &text);
			ui.append(row, part);
		}
		ui.append(list, row);
	}
	ui.append(parent, list);
	list
}

/// A path and the position written after it: `src/a.ts:13-36` →
/// (`src/a.ts`, `:13-36`), `a.rs:7:2` → (`a.rs`, `:7:2`), `a.rs#L3-L9` →
/// (`a.rs`, `#L3-L9`); no position, (`raw`, "").
pub fn split_line_suffix(raw: &str) -> (&str, &str) {
	if let Some(at) = raw.rfind("#L")
		&& raw[at + 2..].starts_with(|c: char| c.is_ascii_digit())
		&& raw[at + 2..]
			.bytes()
			.all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'L' | b'C'))
	{
		return raw.split_at(at);
	}
	let numbers = |tail: &str| {
		!tail.is_empty()
			&& tail
				.bytes()
				.all(|b| b.is_ascii_digit() || b == b'-' || b == b',')
	};
	let mut cut = raw.len();
	// At most `:line:col`; a drive (`C:x`) is no position.
	for _ in 0..2 {
		match raw[..cut].rfind(':') {
			Some(at) if numbers(&raw[at + 1..cut]) => cut = at,
			_ => break,
		}
	}
	raw.split_at(cut)
}

/// Whether `text` is a key id in omp's syntax: `+`-joined names without
/// spaces (`ctrl+r`, `f5`), not a lone `+` or free text.
fn is_key_id(text: &str) -> bool {
	!text.is_empty()
		&& !text.contains(char::is_whitespace)
		&& text.split('+').all(|part| !part.is_empty())
}

/// Puts span effect `fx` (`shimmer`, `pulse`) on `el`, over all the text
/// inside it: a shimmer is one band crossing the whole element.
///
/// Redraws recreate effect elements (an editor rebuilds its runs on every
/// keystroke, a working label on every new text), so the loop starts on the
/// document clock's phase, on the beat, and carries on instead of restarting.
pub fn effect(ui: &mut Document, el: NodeId, fx: &str) {
	ui.add_class(el, &format!("sf-fx-{fx}"));
	let phase = ui.frame_policy().beat_floor(ui.now);
	// A negative delay: `Duration` cannot say it, so the seconds go in as-is.
	#[expect(clippy::cast_possible_truncation, reason = "CSS times are f32 seconds")]
	let delay = CssValue::Times([(-phase / 1000.0) as f32].into());
	ui.style(el).set(P::AnimationDelay, delay);
}

/// `spans` cut to at most `max` cells by `mode`, an ellipsis where text went.
///
/// Unchanged when they fit. [`Truncate::Middle`] first shortens a
/// `path` span by whole leading directory components (`…/src/cell.rs`),
/// then cuts the middle of the whole text if that was not enough.
pub fn truncate(spans: &[Span], max: usize, mode: Truncate) -> Vec<Span> {
	let total = width(spans);
	if total <= max {
		return spans.to_vec();
	}
	if max == 0 {
		return Vec::new();
	}
	if mode == Truncate::Middle
		&& let Some(at) = spans.iter().position(|s| s.has("path"))
	{
		let excess = total - max;
		let path = &spans[at].t;
		if let Some(short) = shorten_path(path, excess) {
			let mut out = spans.to_vec();
			out[at].t = short;
			if width(&out) <= max {
				return out;
			}
			return cut(&out, max, mode);
		}
	}
	cut(spans, max, mode)
}

/// `path` with leading directory components replaced by `…/` until it is at
/// least `excess` cells shorter; `None` when even `…/<file>` is not.
fn shorten_path(path: &str, excess: usize) -> Option<String> {
	let len = cells(path);
	let parts: Vec<&str> = path.split('/').collect();
	// Drop 1..n-1 leading components; the file name always stays.
	(1..parts.len()).find_map(|drop| {
		let rest = parts[drop..].join("/");
		let short = format!("{ELLIPSIS}/{rest}");
		(len.saturating_sub(cells(&short)) >= excess).then_some(short)
	})
}

/// `spans` cut by characters to at most `max` cells, the ellipsis counted.
fn cut(spans: &[Span], max: usize, mode: Truncate) -> Vec<Span> {
	let total = width(spans);
	let keep = max.saturating_sub(1);
	let (head, tail) = match mode {
		Truncate::End => (keep, 0),
		Truncate::Start => (0, keep),
		Truncate::Middle => (keep.div_ceil(2), keep / 2),
	};
	let from = total.saturating_sub(tail);
	// Keep the characters wholly within cells [0, head) and those starting
	// at `from` or later (a wide character across the cut goes); the
	// ellipsis goes before the first character not kept at the head,
	// styled like the span it interrupts.
	let mut out = Vec::new();
	let mut at = 0;
	let mut placed = false;
	for span in spans {
		let mut text = String::new();
		for c in span.t.chars() {
			let w = segment::char_width(c);
			let in_head = at < head && at + w <= head;
			if !in_head && !placed {
				placed = true;
				text.push(ELLIPSIS);
			}
			if in_head || at >= from {
				text.push(c);
			}
			at += w;
		}
		if !text.is_empty() {
			out.push(Span { t: text, ..span.clone() });
		}
	}
	out
}

/// How lines wrap (`wrap`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wrap {
	/// Break between words, words longer than a line by character.
	#[default]
	Word,
	/// Break anywhere.
	Char,
	/// Never break (the text is one line per `\n`).
	None,
}

impl Wrap {
	/// Parses the wire value; unknown values read as `Word`.
	pub fn parse(value: Option<&str>) -> Self {
		match value {
			Some("char") => Self::Char,
			Some("none") => Self::None,
			_ => Self::Word,
		}
	}
}

/// How many leading characters of `text` fit in `lines` lines of `cols`
/// cells when wrapped by `wrap`; `None` when all of it fits.
pub fn fits_in_lines(text: &str, cols: usize, lines: usize, wrap: Wrap) -> Option<usize> {
	let cols = cols.max(1);
	let chars: Vec<char> = text.chars().collect();
	let mut line = 0;
	let mut at = 0;
	while at < chars.len() {
		if line == lines {
			return Some(at);
		}
		// The characters of this visual line: up to `cols`, stopping at `\n`.
		let rest = &chars[at..];
		let newline = rest.iter().position(|&c| c == '\n');
		let limit = newline.unwrap_or(rest.len());
		let take = if wrap == Wrap::None {
			// One visual line per logical line; the overflow is clipped.
			limit
		} else if limit <= cols {
			limit
		} else if wrap == Wrap::Char {
			cols
		} else {
			// Break after the last space within the line, else mid-word.
			rest[..=cols]
				.iter()
				.rposition(|c| c.is_whitespace())
				.map_or(cols, |space| space + 1)
		};
		at += take;
		if at < chars.len() && chars[at] == '\n' && take == limit {
			at += 1;
		}
		line += 1;
	}
	None
}

/// `spans` clamped to `lines` lines of `cols` cells (the `lines` prop), ending
/// in an ellipsis when cut; unchanged when they fit.
pub fn clamp_lines(spans: &[Span], cols: usize, lines: usize, wrap: Wrap) -> Vec<Span> {
	let text = plain(spans);
	let Some(keep) = fits_in_lines(&text, cols, lines, wrap) else {
		return spans.to_vec();
	};
	let kept: Vec<char> = text.chars().take(keep).collect();
	let trimmed = |mut end: usize| {
		while end > 0 && kept[end - 1].is_whitespace() {
			end -= 1;
		}
		end
	};
	// Drop the space the last line breaks at first: it hangs past the edge
	// in CSS, but the ellipsis that replaces it takes a cell of its own.
	let mut end = trimmed(keep);
	// Then make room for the ellipsis when the last line is full.
	let cols = cols.max(1);
	let start = lines
		.checked_sub(1)
		.and_then(|n| fits_in_lines(&text, cols, n, wrap))
		.unwrap_or(0);
	if end.saturating_sub(start) >= cols {
		end = trimmed(start + cols - 1);
	}
	let kept_cells: usize = kept[..end].iter().copied().map(segment::char_width).sum();
	cut(spans, kept_cells + 1, Truncate::End)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn positions_split_off_paths() {
		assert_eq!(split_line_suffix("src/a.ts:13-36"), ("src/a.ts", ":13-36"));
		assert_eq!(split_line_suffix("src/a.ts:7:2"), ("src/a.ts", ":7:2"));
		assert_eq!(split_line_suffix("src/a.ts#L3-L9"), ("src/a.ts", "#L3-L9"));
		assert_eq!(split_line_suffix("src/a.ts"), ("src/a.ts", ""));
		assert_eq!(split_line_suffix("docs/a.md#Lists"), ("docs/a.md#Lists", ""));
		assert_eq!(split_line_suffix("C:x"), ("C:x", ""));
	}

	fn span(t: &str, s: &str) -> Span {
		Span { t: t.into(), s: s.into(), ..Span::default() }
	}

	#[test]
	fn inline_shortcut_keeps_the_chord_readable_in_plain_text() {
		let mut doc = Document::new();
		let body = doc.body();
		append(&mut doc, body, &[span("ctrl+r", "key"), span(" ", ""), span("cmd+k", "key")]);
		let (expected, modifier) = match stencil_kit::shortcut_keymap() {
			Keymap::Pc => ("Ctrl+R Ctrl+K", "Ctrl"),
			Keymap::Apple => ("⌃R ⌘K", "⌘"),
		};
		assert_eq!(doc.text_content(body), expected);
		assert!(link_title("https://example.org").contains(modifier));
	}

	#[test]
	fn nerd_runs_split_into_icon_spans_keeping_the_style() {
		let spans = [span("\u{f03e} #1 and \u{f15c}\u{f0219}", "accent"), span("x", "")];
		assert_eq!(icon_runs(&spans).expect("split"), [
			span("\u{f03e}", "accent icon"),
			span(" #1 and ", "accent"),
			span("\u{f15c}\u{f0219}", "accent icon"),
			span("x", ""),
		]);
		assert_eq!(icon_runs(&[span("\u{f03e}", "")]).expect("split"), [span("\u{f03e}", "icon")]);
		assert_eq!(icon_runs(&[span("\u{f03e}", "icon"), span("plain", "")]), None);
	}

	#[test]
	fn fitting_text_is_untouched() {
		let spans = [span("hello", "")];
		assert_eq!(truncate(&spans, 5, Truncate::Middle), spans);
	}

	#[test]
	fn end_start_and_middle_keep_their_ends_and_count_the_ellipsis() {
		let spans = [span("abcdefghij", "")];
		assert_eq!(plain(&truncate(&spans, 5, Truncate::End)), "abcd…");
		assert_eq!(plain(&truncate(&spans, 5, Truncate::Start)), "…ghij");
		assert_eq!(plain(&truncate(&spans, 5, Truncate::Middle)), "ab…ij");
		assert_eq!(plain(&truncate(&spans, 1, Truncate::End)), "…");
		assert!(truncate(&spans, 0, Truncate::End).is_empty());
	}

	#[test]
	fn wide_characters_take_two_cells_and_are_never_split() {
		let spans = [span("캐시 읽기", "")];
		assert_eq!(width(&spans), 9);
		assert_eq!(truncate(&spans, 9, Truncate::End), spans);
		assert_eq!(plain(&truncate(&spans, 6, Truncate::End)), "캐시 …");
		assert_eq!(plain(&truncate(&spans, 5, Truncate::End)), "캐시…");
		assert_eq!(plain(&truncate(&spans, 5, Truncate::Start)), "…읽기");
		assert_eq!(plain(&truncate(&spans, 6, Truncate::Middle)), "캐…기");
	}

	#[test]
	fn cuts_across_spans_keep_each_spans_style() {
		let spans = [span("Edited ", "muted"), span("main.rs", "path")];
		let out = truncate(&spans, 10, Truncate::End);
		assert_eq!(out, [span("Edited ", "muted"), span("ma…", "path")]);
	}

	#[test]
	fn middle_drops_whole_directories_of_a_path_span_first() {
		let spans = [span("Edited ", "muted"), span("crates/term/src/cell.rs", "path")];
		// 30 cells; 25 allowed: dropping `crates/` alone saves 5 (… plus /).
		let out = truncate(&spans, 25, Truncate::Middle);
		assert_eq!(plain(&out), "Edited …/term/src/cell.rs");
		let out = truncate(&spans, 20, Truncate::Middle);
		assert_eq!(plain(&out), "Edited …/src/cell.rs");
	}

	#[test]
	fn middle_falls_back_to_a_plain_middle_cut_when_the_file_name_alone_is_too_long() {
		let spans = [span("a/very-long-file-name.rs", "path")];
		let out = truncate(&spans, 10, Truncate::Middle);
		assert_eq!(plain(&out).chars().count(), 10);
		assert!(plain(&out).contains('…'));
	}

	#[test]
	fn word_wrap_breaks_after_spaces_and_counts_newlines_as_breaks() {
		// A word ending exactly at the edge stays on the line.
		assert_eq!(fits_in_lines("aaa bbb ccc", 7, 1, Wrap::Word), Some(8));
		assert_eq!(fits_in_lines("aaa bbb ccc", 7, 2, Wrap::Word), None);
		assert_eq!(fits_in_lines("aaaa bbbb cccc", 7, 1, Wrap::Word), Some(5));
		assert_eq!(fits_in_lines("aaaa bbbb cccc", 7, 2, Wrap::Word), Some(10));
		assert_eq!(
			fits_in_lines("abcdefghijk", 4, 1, Wrap::Word),
			Some(4),
			"a long word breaks mid-word"
		);
		assert_eq!(fits_in_lines("abcdefghij", 4, 2, Wrap::Char), Some(8));
		assert_eq!(fits_in_lines("one\ntwo\nthree", 80, 2, Wrap::Word), Some(8));
		assert_eq!(fits_in_lines("", 10, 0, Wrap::Word), None);
	}

	#[test]
	fn clamp_ends_the_last_kept_line_in_an_ellipsis() {
		let spans = [span("one two three four five", "")];
		assert_eq!(plain(&clamp_lines(&spans, 9, 2, Wrap::Word)), "one two three…");
		assert_eq!(
			plain(&clamp_lines(&[span("line one\nline two\nline three", "")], 40, 2, Wrap::Word)),
			"line one\nline two…"
		);
		assert_eq!(clamp_lines(&spans, 80, 2, Wrap::Word), spans);
	}

	#[test]
	fn clamp_keeps_the_ellipsis_inside_a_last_line_that_fills_the_width() {
		// `bbbbbbb` fills the 7-cell second line exactly and a space follows.
		let out = plain(&clamp_lines(&[span("aaa bbbbbbb ccc", "")], 7, 2, Wrap::Word));
		assert_eq!(out, "aaa bbbbbb…");
		let out = plain(&clamp_lines(&[span("abcdefg hij", "")], 7, 1, Wrap::Char));
		assert_eq!(out, "abcdef…");
	}
}

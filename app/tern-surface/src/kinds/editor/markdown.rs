//! The composer's Markdown drawn as it will read
//! ([`crate::Env::markdown_composer`]): emphasis, code, links, headings, lists,
//! quotes and rules styled in place, the syntax that spells them hidden until
//! the caret reaches it, as Notion or a live-preview editor shows it.
//!
//! The text is never rewritten: every source byte stays in a text node (the
//! program owns the text and native editing maps layout back to bytes), so
//! "hidden" is a class (`md-hide`, `display:none`) on the syntax's bytes.
//! A construct's syntax shows (`md-syn`, dim) while the caret or the
//! selection touches the construct, so the caret never sits in hidden text;
//! an unfocused editor hides all of it. A quote's `>` keeps its width and
//! draws as a bar (`md-bar`); a bullet draws as a dot (`md-bullet`) in a
//! widened column (`md-indent`), as wide shown or not, so its list reads
//! indented as the transcript draws it.
//!
//! [`Preview::parse`] reads the structure once per text (`stencil-markdown`'s
//! [`SourceMap`]); [`Preview::looks`] places it around the caret on every
//! caret move.

use std::{collections::BTreeSet, ops::Range, sync::Arc};

use stencil_markdown::{
	AtomKind, Block, BlockKind, Cell, Definitions, Document, Inline, Marks, Math, Options, RunKind,
	SourceMap, parse_mapped,
};
use stencil_tex::{Math as TypesetMath, Style as MathStyle};

/// How a stretch of text reads: a set of `md-*` classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look(u32);

impl Look {
	/// A quote's `>` drawn as a bar.
	pub const BAR: Self = Self(1 << 12);
	/// A list bullet drawn as a dot.
	pub const BULLET: Self = Self(1 << 13);
	/// Every flag with its class, in class order.
	const CLASSES: [(Self, &'static str); 22] = [
		(Self::HIDE, "md-hide"),
		(Self::SYNTAX, "md-syn"),
		(Self::STRONG, "md-b"),
		(Self::EM, "md-i"),
		(Self::DEL, "md-s"),
		(Self::CODE, "md-code"),
		(Self::LINK, "md-link"),
		(Self::HEADING[0], "md-h1"),
		(Self::HEADING[1], "md-h2"),
		(Self::HEADING[2], "md-h3"),
		(Self::HEADING[3], "md-h4"),
		(Self::QUOTE, "md-quote"),
		(Self::BAR, "md-bar"),
		(Self::INDENT, "md-indent"),
		(Self::BULLET, "md-bullet"),
		(Self::NUMBER, "md-num"),
		(Self::TASK, "md-task"),
		(Self::DONE, "md-done"),
		(Self::FENCE, "md-fence"),
		(Self::PRE, "md-pre"),
		(Self::RULE, "md-rule"),
		(Self::MATH_ERR, "md-math-err"),
	];
	/// Inline code.
	pub const CODE: Self = Self(1 << 5);
	/// `~~deleted~~`.
	pub const DEL: Self = Self(1 << 4);
	/// A checked task item's text.
	pub const DONE: Self = Self(1 << 16);
	/// `*emphasis*`.
	pub const EM: Self = Self(1 << 3);
	/// A code block's fence lines.
	pub const FENCE: Self = Self(1 << 17);
	/// Heading levels 1–4 (deeper levels read as 4).
	const HEADING: [Self; 4] = [Self(1 << 7), Self(1 << 8), Self(1 << 9), Self(1 << 10)];
	/// Syntax not drawn.
	pub const HIDE: Self = Self(1);
	/// A bullet's column, widened so its list reads indented: the bullet and
	/// the blank under it on its item's later lines.
	pub const INDENT: Self = Self(1 << 20);
	/// A link's text.
	pub const LINK: Self = Self(1 << 6);
	/// TeX source that failed to typeset.
	pub const MATH_ERR: Self = Self(1 << 21);
	/// Plain text.
	pub const NONE: Self = Self(0);
	/// An ordered list's number.
	pub const NUMBER: Self = Self(1 << 14);
	/// A code block's lines.
	pub const PRE: Self = Self(1 << 18);
	/// Text in a block quote.
	pub const QUOTE: Self = Self(1 << 11);
	/// A thematic break drawn as a line.
	pub const RULE: Self = Self(1 << 19);
	/// `**strong**`.
	pub const STRONG: Self = Self(1 << 2);
	/// Syntax shown (the caret is in its construct).
	pub const SYNTAX: Self = Self(1 << 1);
	/// A task item's `[ ]` / `[x]`.
	pub const TASK: Self = Self(1 << 15);

	/// The look of a level `level` heading's text.
	pub fn heading(level: u8) -> Self {
		Self::HEADING[usize::from(level.clamp(1, 4)) - 1]
	}

	/// Whether every flag of `other` is set.
	pub const fn contains(self, other: Self) -> bool {
		self.0 & other.0 == other.0
	}

	/// Whether no flag is set.
	pub const fn is_empty(self) -> bool {
		self.0 == 0
	}

	/// The classes drawing it.
	pub fn classes(self) -> impl Iterator<Item = &'static str> {
		Self::CLASSES
			.into_iter()
			.filter(move |&(flag, _)| self.contains(flag))
			.map(|(_, class)| class)
	}

	/// The look of text inside inline `marks`.
	fn of(marks: Marks) -> Self {
		[
			(Marks::STRONG, Self::STRONG),
			(Marks::EM, Self::EM),
			(Marks::DEL, Self::DEL),
			(Marks::CODE, Self::CODE),
			(Marks::LINK, Self::LINK),
		]
		.into_iter()
		.filter(|&(mark, _)| marks.contains(mark))
		.fold(Self::NONE, |look, (_, l)| look | l)
	}
}

impl std::ops::BitOr for Look {
	type Output = Self;

	fn bitor(self, rhs: Self) -> Self {
		Self(self.0 | rhs.0)
	}
}

impl std::ops::BitOrAssign for Look {
	fn bitor_assign(&mut self, rhs: Self) {
		self.0 |= rhs.0;
	}
}

/// Syntax that draws as `drawn` until the caret touches `scope`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Syntax {
	/// Its bytes.
	bytes: Range<usize>,
	/// The construct it spells: the caret anywhere in it, either end
	/// included, shows the syntax.
	scope: Range<usize>,
	/// How it draws meanwhile: hidden, or as a bullet, bar or rule.
	drawn: Look,
}

/// A closed `$$…$$` formula parsed from the composer's text.
#[derive(Clone, Debug, PartialEq)]
struct MathAtom {
	/// Full source range including both `$$` delimiters.
	range: Range<usize>,
	/// Opening `$$` byte range.
	open:  Range<usize>,
	/// Closing `$$` byte range.
	close: Range<usize>,
	/// Trimmed TeX body.
	tex:   String,
	/// Multiline fenced block (`$$\n…\n$$`): rendered centered in display style.
	block: bool,
	/// Pre-typeset formula; `None` when TeX fails to parse.
	math:  Option<Arc<TypesetMath>>,
}

/// One rendered formula the composer draws in place of its hidden source bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnMath {
	/// Full source range in the editor text (`$$…$$`).
	pub range: Range<usize>,
	/// TeX source (for `aria-label`).
	pub tex:   String,
	/// Display block (`$$\n…\n$$`) vs inline.
	pub block: bool,
	/// Typeset shapes and metrics.
	pub math:  Arc<TypesetMath>,
}

/// The Markdown structure of one text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preview {
	/// Looks that hold wherever the caret is (byte ranges, may overlap:
	/// they combine).
	looks:     Vec<(Range<usize>, Look)>,
	/// Syntax drawn one way away from the caret, shown near it.
	syntax:    Vec<Syntax>,
	/// Looks that hold only while the caret is off a range: a heading whose
	/// setext underline is a lone `-` reads as a heading only once the caret
	/// leaves the underline's line, since a `-` being typed there is a list
	/// starting, not an underline (`(scope, bytes, look)`).
	tentative: Vec<(Range<usize>, Range<usize>, Look)>,
	/// Closed `$$…$$` formulas (sorted, disjoint by `range`).
	math:      Vec<MathAtom>,
}

impl Preview {
	/// Reads `text`'s Markdown structure.
	pub fn parse(text: &str) -> Self {
		let opts = Options { math: Math::Double, ..Options::default() };
		let (doc, map) = parse_mapped(text, &opts, &Definitions::default());
		let mut out = Self::default();
		let mut formulas = Vec::new();
		collect_math(&doc, &mut formulas);
		let mut formula_idx = 0;
		for run in &map.runs {
			let src = span(&run.src);
			match run.kind {
				RunKind::Text(marks) if !marks.is_empty() => out.looks.push((src, Look::of(marks))),
				// The backslash of `\*` hides; the character it escapes stays.
				RunKind::Escape => out.hide(src.start..src.start + 1, src),
				RunKind::Atom(AtomKind::Math) => {
					if let Some(tex) = formulas.get(formula_idx) {
						formula_idx += 1;
						out.add_math(text, src, tex);
					}
				},
				_ => {},
			}
		}
		for pair in &map.pairs {
			let (open, close) =
				(span(&map.runs[pair.open as usize].src), span(&map.runs[pair.close as usize].src));
			let scope = open.start..close.end;
			out.hide(open, scope.clone());
			out.hide(close, scope);
		}
		let mut bars = BTreeSet::new();
		for block in &map.blocks {
			let at = span(&block.span);
			match &block.kind {
				BlockKind::Heading { level, marker } => out.heading(text, at, *level, span(marker)),
				BlockKind::ListItem { marker, task } => {
					out.item(text, &map, at, span(marker), task.as_ref().map(span));
				},
				// A `:::` directive's callout is no quote.
				BlockKind::Quote | BlockKind::Callout if !text[at.clone()].starts_with(':') => {
					out.looks.push((at.clone(), Look::QUOTE));
					bars.extend(quote_bars(text, &map, at));
				},
				BlockKind::Code { open, body, .. } => {
					let body = span(body);
					if text[span(open)].starts_with(['`', '~']) {
						out.looks.push((at.start..body.start, Look::FENCE));
						out.looks.push((body.end..at.end, Look::FENCE));
						out.looks.push((body, Look::PRE));
					} else {
						out.looks.push((at, Look::PRE));
					}
				},
				BlockKind::Rule => {
					out.syntax
						.push(Syntax { bytes: at.clone(), scope: at, drawn: Look::RULE });
				},
				_ => {},
			}
		}
		for b in bars {
			out.syntax
				.push(Syntax { bytes: b..b + 1, scope: b..b + 1, drawn: Look::BAR });
		}
		out
	}

	/// Records a closed `$$…$$` formula spanning `src` with TeX body `tex`.
	fn add_math(&mut self, text: &str, src: Range<usize>, tex: &str) {
		let trimmed = tex.trim();
		if trimmed.is_empty() || src.len() < 4 {
			return;
		}
		let raw = &text[src.clone()];
		let Some(open_rel) = raw.find("$$") else {
			return;
		};
		let Some(close_rel) = raw.rfind("$$") else {
			return;
		};
		if close_rel < open_rel + 2 {
			return;
		}
		let open = src.start + open_rel..src.start + open_rel + 2;
		let close = src.start + close_rel..src.start + close_rel + 2;
		let block = raw.contains('\n');
		let style = if block {
			MathStyle::Display
		} else {
			MathStyle::Inline
		};
		let math = stencil_tex::render(trimmed, style).ok().map(Arc::new);
		self
			.math
			.push(MathAtom { range: src, open, close, tex: trimmed.to_owned(), block, math });
	}

	/// Hides `bytes` until the caret touches `scope`.
	fn hide(&mut self, bytes: Range<usize>, scope: Range<usize>) {
		self.syntax.push(Syntax { bytes, scope, drawn: Look::HIDE });
	}

	/// A heading spanning `at`: its text sized by `level`; an ATX heading's
	/// `#`s and the blanks after them hidden until the caret is on it, a
	/// setext underline dim. A lone `-` underline sizes the text only while
	/// the caret is off its line: there it is a list being typed.
	fn heading(&mut self, text: &str, at: Range<usize>, level: u8, marker: Range<usize>) {
		let look = Look::heading(level);
		if marker.start == at.start {
			let blanks = text[marker.end..at.end].len()
				- text[marker.end..at.end]
					.trim_start_matches([' ', '\t'])
					.len();
			self.looks.push((at.clone(), look));
			self.hide(marker.start..marker.end + blanks, at);
		} else if &text[marker.clone()] == "-" {
			let line = text[..marker.start].rfind('\n').map_or_default(|i| i + 1)
				..text[marker.end..]
					.find('\n')
					.map_or(text.len(), |i| marker.end + i);
			self.tentative.push((line, at.start..marker.start, look));
			self.looks.push((marker, Look::SYNTAX));
		} else {
			self.looks.push((at.start..marker.start, look));
			self.looks.push((marker, Look::SYNTAX));
		}
	}

	/// A list item spanning `at`: a bullet drawn as a dot until the caret
	/// touches it, a number dim; a task box dim, a checked one's text struck.
	/// A bullet's column widens, and so does the blank under it in the
	/// container prefix of the item's later lines, so its continuations and
	/// nested items stay under its text.
	fn item(
		&mut self,
		text: &str,
		map: &SourceMap,
		at: Range<usize>,
		marker: Range<usize>,
		task: Option<Range<usize>>,
	) {
		if text[marker.clone()].starts_with(['-', '*', '+']) {
			self.looks.push((marker.clone(), Look::INDENT));
			let col = marker.start - text[..marker.start].rfind('\n').map_or_default(|i| i + 1);
			if let Some(nl) = text[marker.end..at.end].find('\n') {
				let mut start = marker.end + nl + 1;
				for line in text[start..at.end].split('\n') {
					let end = start + line.len();
					let under = start + col;
					if under < map.content_start(start..end) && text.as_bytes()[under] == b' ' {
						self.looks.push((under..under + 1, Look::INDENT));
					}
					start = end + 1;
				}
			}
			self
				.syntax
				.push(Syntax { bytes: marker.clone(), scope: marker, drawn: Look::BULLET });
		} else {
			self.looks.push((marker, Look::NUMBER));
		}
		if let Some(task) = task {
			if text[task.clone()].contains(['x', 'X']) {
				self.looks.push((task.end..at.end, Look::DONE));
			}
			self.looks.push((task, Look::TASK));
		}
	}

	/// The styled stretches of a text `len` bytes long with the caret (or
	/// selection) at bytes `caret`, `None` when the editor is not focused:
	/// sorted, disjoint byte ranges, unstyled text between them.
	pub fn looks(&self, len: usize, caret: Option<Range<usize>>) -> Vec<(Range<usize>, Look)> {
		let mut bytes = vec![Look::NONE; len];
		let mut paint = |r: &Range<usize>, look: Look| {
			for b in &mut bytes[r.start.min(len)..r.end.min(len)] {
				*b |= look;
			}
		};
		for (r, look) in &self.looks {
			paint(r, *look);
		}
		for (scope, r, look) in &self.tentative {
			let near = caret
				.as_ref()
				.is_some_and(|c| c.start <= scope.end && c.end >= scope.start);
			if !near {
				paint(r, *look);
			}
		}
		for s in &self.syntax {
			let near = caret
				.as_ref()
				.is_some_and(|c| c.start <= s.scope.end && c.end >= s.scope.start);
			paint(&s.bytes, if near { Look::SYNTAX } else { s.drawn });
		}
		for m in &self.math {
			if m.math.is_none() {
				paint(&m.open, Look::SYNTAX);
				paint(&m.close, Look::SYNTAX);
				if m.open.end < m.close.start {
					paint(&(m.open.end..m.close.start), Look::MATH_ERR);
				}
			} else if math_revealed(&m.range, caret.as_ref()) {
				paint(&m.open, Look::SYNTAX);
				paint(&m.close, Look::SYNTAX);
			} else {
				paint(&m.range, Look::HIDE);
			}
		}
		let mut out: Vec<(Range<usize>, Look)> = Vec::new();
		for (i, &look) in bytes.iter().enumerate() {
			match out.last_mut() {
				Some((r, l)) if r.end == i && *l == look => r.end = i + 1,
				_ if look.is_empty() => {},
				_ => out.push((i..i + 1, look)),
			}
		}
		out
	}

	/// The formulas drawn as typeset SVG when the caret (or selection) is at
	/// `caret` (`None` when unfocused): sorted, disjoint by source range.
	pub fn math(&self, caret: Option<Range<usize>>) -> Vec<DrawnMath> {
		self
			.math
			.iter()
			.filter(|m| !math_revealed(&m.range, caret.as_ref()))
			.filter_map(|m| {
				Some(DrawnMath {
					range: m.range.clone(),
					tex:   m.tex.clone(),
					block: m.block,
					math:  Arc::clone(m.math.as_ref()?),
				})
			})
			.collect()
	}
}

/// Whether the formula spanning `range` reveals its raw `$$…$$` source: true
/// when a collapsed caret is strictly inside it (so closing `$$` converts
/// immediately with the caret at `range.end`, and moving back in reveals it)
/// or when a non-empty selection overlaps it.
fn math_revealed(range: &Range<usize>, caret: Option<&Range<usize>>) -> bool {
	caret.is_some_and(|c| {
		if c.start == c.end {
			let pos = c.start;
			pos > range.start && pos < range.end
		} else {
			c.start < range.end && c.end > range.start
		}
	})
}

/// Collects every `Block::Math` and `Inline::Math` TeX body in pre-order
/// (matching `SourceMap::runs`'s `AtomKind::Math` order).
fn collect_math(doc: &Document<'_>, out: &mut Vec<String>) {
	collect_blocks(&doc.blocks, out);
}

fn collect_blocks(blocks: &[Block<'_>], out: &mut Vec<String>) {
	for block in blocks {
		match block {
			Block::Math { tex } => out.push(tex.to_string()),
			Block::Paragraph(inlines) | Block::Heading { content: inlines, .. } => {
				collect_inlines(inlines, out);
			},
			Block::Quote(inner)
			| Block::Callout { blocks: inner, .. }
			| Block::Details { blocks: inner, .. } => {
				collect_blocks(inner, out);
			},
			Block::Tabs(panes) | Block::Columns(panes) => {
				for pane in panes {
					collect_blocks(&pane.blocks, out);
				}
			},
			Block::List { items, .. } => {
				for item in items {
					collect_blocks(&item.blocks, out);
				}
			},
			Block::Table { head, rows, .. } => {
				for cell in head {
					collect_inlines(cell, out);
				}
				for row in rows {
					for cell in row {
						if let Cell::Inline(inlines) = cell {
							collect_inlines(inlines, out);
						}
					}
				}
			},
			_ => {},
		}
	}
}

fn collect_inlines(inlines: &[Inline<'_>], out: &mut Vec<String>) {
	for inline in inlines {
		match inline {
			Inline::Math { tex, .. } => out.push(tex.to_string()),
			Inline::Strong(inner)
			| Inline::Em(inner)
			| Inline::Del(inner)
			| Inline::Link { content: inner, .. }
			| Inline::Note { content: inner, .. } => collect_inlines(inner, out),
			_ => {},
		}
	}
}

/// A source map range as byte indices.
const fn span(r: &Range<u32>) -> Range<usize> {
	r.start as usize..r.end as usize
}

/// The `>` markers of quote `at`: every `>` in each of its lines' container
/// prefix (the bytes before the line's first drawn run), so nested quotes
/// mark every level and a `>` written as text never counts.
fn quote_bars(text: &str, map: &SourceMap, at: Range<usize>) -> Vec<usize> {
	let mut out = Vec::new();
	let mut start = at.start;
	for line in text[at].split('\n') {
		let end = start + line.len();
		let prefix = start..map.content_start(start..end);
		out.extend(
			text[prefix.clone()]
				.match_indices('>')
				.map(|(i, _)| prefix.start + i),
		);
		start = end + 1;
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `text` drawn with the caret at `caret`, as `(text, classes)` runs.
	fn drawn(text: &str, caret: Option<usize>) -> Vec<(&str, String)> {
		Preview::parse(text)
			.looks(text.len(), caret.map(|c| c..c))
			.into_iter()
			.map(|(r, look)| (&text[r], look.classes().collect::<Vec<_>>().join(" ")))
			.collect()
	}

	fn run<'a>(t: &'a str, classes: &str) -> (&'a str, String) {
		(t, classes.to_owned())
	}

	#[test]
	fn emphasis_hides_its_delimiters_until_the_caret_touches_it() {
		let text = "a **bold** b";
		let away = vec![run("**", "md-hide"), run("bold", "md-b"), run("**", "md-hide")];
		assert_eq!(drawn(text, Some(12)), away);
		assert_eq!(drawn(text, None), away, "unfocused: all syntax hidden");
		// Either edge of the construct counts as inside it.
		let near = vec![run("**", "md-syn"), run("bold", "md-b"), run("**", "md-syn")];
		assert_eq!(drawn(text, Some(2)), near);
		assert_eq!(drawn(text, Some(10)), near);
		assert_eq!(drawn(text, Some(11)), away);
	}

	#[test]
	fn a_selection_reaching_into_a_construct_shows_its_syntax() {
		let text = "x `code` y";
		let looks = Preview::parse(text).looks(text.len(), Some(0..3));
		assert_eq!(looks[0], (2..3, Look::SYNTAX));
	}

	#[test]
	fn heading_marks_hide_while_the_caret_is_off_the_heading() {
		assert_eq!(drawn("## Title\nbody", Some(13)), vec![
			run("## ", "md-hide md-h2"),
			run("Title", "md-h2")
		]);
		assert_eq!(drawn("## Title\nbody", Some(5)), vec![
			run("## ", "md-syn md-h2"),
			run("Title", "md-h2")
		]);
		// Deeper levels read as the fourth.
		assert_eq!(drawn("###### Deep", None)[1], run("Deep", "md-h4"));
	}

	#[test]
	fn a_dash_being_typed_under_a_line_starts_a_list_not_a_heading() {
		// Typing `Thoughts:` Enter `-` Space `item`: no step reads as a heading.
		for text in ["Thoughts:\n-", "Thoughts:\n- ", "Thoughts:\n- item"] {
			assert!(
				drawn(text, Some(text.len()))
					.iter()
					.all(|(_, c)| !c.split(' ').any(|c| c == "md-h1" || c == "md-h2")),
				"{text:?} drew a heading while typed"
			);
		}
		// The caret off the underline: CommonMark's setext heading, as sent.
		assert_eq!(drawn("Thoughts:\n-", Some(3)), vec![
			run("Thoughts:\n", "md-h2"),
			run("-", "md-syn"),
		]);
		assert_eq!(drawn("Thoughts:\n-", None)[0], run("Thoughts:\n", "md-h2"));
		// A deliberate underline reads as a heading with the caret on it.
		assert_eq!(
			drawn("Title\n---", Some(9)),
			vec![run("Title\n", "md-h2"), run("---", "md-syn"),]
		);
		assert_eq!(drawn("Title\n===", Some(9))[0], run("Title\n", "md-h1"));
	}

	#[test]
	fn bullets_draw_as_dots_until_the_caret_reaches_the_marker() {
		let text = "- one\n- [x] done\n1. first";
		assert_eq!(drawn(text, Some(5)), vec![
			run("-", "md-indent md-bullet"),
			run("-", "md-indent md-bullet"),
			run("[x]", "md-task"),
			run(" done", "md-done"),
			run("1.", "md-num"),
		]);
		// At the bullet (typing at the line's start) it shows as written, in
		// the same column: the line's text holds still.
		assert_eq!(drawn("- one", Some(0))[0], run("-", "md-syn md-indent"));
		// Just after "- " it is already a dot: the list formed as typed.
		assert_eq!(drawn("- ", Some(2))[0], run("-", "md-indent md-bullet"));
	}

	#[test]
	fn the_blank_under_a_bullet_widens_with_it() {
		// A nested item and a continuation sit under the item's text; a lazy
		// line has no blank there, and a number's column keeps its width.
		let text = "- one\n  - two\n\n  more\nlazy\n1. x\n   - y";
		assert_eq!(drawn(text, None), vec![
			run("-", "md-indent md-bullet"),
			run(" ", "md-indent"),
			run("-", "md-indent md-bullet"),
			run(" ", "md-indent"),
			run("1.", "md-num"),
			run("-", "md-indent md-bullet"),
		]);
		let under: Vec<usize> = Preview::parse(text)
			.looks(text.len(), None)
			.into_iter()
			.filter(|(_, look)| *look == Look::INDENT)
			.map(|(r, _)| r.start)
			.collect();
		assert_eq!(under, [6, 15]);
	}

	#[test]
	fn quotes_draw_a_bar_per_level() {
		let text = "> a\n> > b";
		assert_eq!(drawn(text, None), vec![
			run(">", "md-quote md-bar"),
			run(" a\n", "md-quote"),
			run(">", "md-quote md-bar"),
			run(" ", "md-quote"),
			run(">", "md-quote md-bar"),
			run(" b", "md-quote"),
		]);
		// A `>` in the quote's text is text.
		assert_eq!(
			drawn("> 1 > 0", None)
				.iter()
				.filter(|(_, c)| c.contains("md-bar"))
				.count(),
			1
		);
	}

	#[test]
	fn a_quote_before_a_tab_title_keeps_its_literal_greater_than() {
		let text = ":::tabs\n> a > b\n\n:::tab Title\nbody\n:::\n:::\n";
		let bars: Vec<_> = Preview::parse(text)
			.looks(text.len(), None)
			.into_iter()
			.filter(|(_, look)| look.contains(Look::BAR))
			.map(|(r, _)| r.start)
			.collect();
		assert_eq!(bars, [8]);
	}

	#[test]
	fn fenced_code_keeps_its_fences_visible() {
		assert_eq!(drawn("```rs\nlet x;\n```", None), vec![
			run("```rs\n", "md-fence"),
			run("let x;", "md-pre"),
			run("\n```", "md-fence"),
		]);
	}

	#[test]
	fn escapes_hide_their_backslash() {
		assert_eq!(drawn(r"a \* b", None), vec![run(r"\", "md-hide")]);
		assert_eq!(drawn(r"a \* b", Some(4)), vec![run(r"\", "md-syn")]);
	}

	#[test]
	fn double_dollar_math_converts_on_closure_and_reveals_when_caret_enters() {
		// Single `$` and unclosed `$$` stay plain text.
		for raw in ["and fix $O(n^2)$ if relevant", "and fix $$O(n^2)", "and fix $$O(n^2)$"] {
			let p = Preview::parse(raw);
			assert!(p.math(None).is_empty(), "{raw:?} must not render as math");
			assert!(drawn(raw, Some(raw.len())).is_empty());
		}

		// Closed `$$…$$`: converts immediately on closure (caret at end of `$$`).
		let text = "and fix $$O(n^2)$$ if relevant";
		let p = Preview::parse(text);
		assert_eq!(p.math(Some(18..18)).len(), 1);
		assert_eq!(p.math(Some(18..18))[0].tex, "O(n^2)");
		assert!(!p.math(Some(18..18))[0].block);
		assert_eq!(drawn(text, Some(18)), vec![run("$$O(n^2)$$", "md-hide")]);
		// Caret right before opening `$$` also renders as math.
		assert_eq!(p.math(Some(8..8)).len(), 1);
		assert_eq!(drawn(text, Some(8)), vec![run("$$O(n^2)$$", "md-hide")]);
		// Unfocused renders as math.
		assert_eq!(p.math(None).len(), 1);

		// Moving caret strictly inside (`9..=17`) turns it back to text with dim
		// `$$`.
		for at in [9, 13, 17] {
			assert!(p.math(Some(at..at)).is_empty(), "caret at {at} reveals source");
			assert_eq!(drawn(text, Some(at)), vec![run("$$", "md-syn"), run("$$", "md-syn")]);
		}

		// Selection overlapping the formula reveals its text.
		assert!(p.math(Some(0..10)).is_empty());

		// Multiline `$$\n...\n$$` renders as a display block.
		let block = "$$\n\\frac{a}{b}\n$$";
		let pb = Preview::parse(block);
		assert_eq!(pb.math(Some(block.len()..block.len())).len(), 1);
		assert!(pb.math(Some(block.len()..block.len()))[0].block);
		assert!(pb.math(Some(5..5)).is_empty());

		// Invalid TeX stays visible with error styling instead of hiding.
		let bad = "a $$\\frac{a}$$ b";
		let pbad = Preview::parse(bad);
		assert!(pbad.math(None).is_empty());
		assert_eq!(drawn(bad, None), vec![
			run("$$", "md-syn"),
			run("\\frac{a}", "md-math-err"),
			run("$$", "md-syn"),
		]);
	}
}

//! Native editing of a program-owned `editor`/`input` (native editing,
//! `docs/src/protocol/input.md`): the selection a GUI text field has, kept
//! by the terminal over text the program owns.
//!
//! The program keeps the text and its caret; keys still reach it as pty
//! input. The terminal adds what a terminal program cannot see: a selection
//! made with ⇧ and the arrows (or the mouse), select all, copy and cut, and
//! the moves that depend on where the text wraps (↑/↓ between drawn lines,
//! ⌘←/⌘→ to a drawn line's ends): the program wraps its draft at its own
//! cell width, not where the terminal draws it.
//! [`plan`] decides what an editing operation does to it. Moving the
//! selection is local (the view redraws); a change to the text or caret goes
//! back to the program as one `edit` event ([`Plan::Replace`],
//! [`Plan::Caret`]), after which the program's next frame shows the result.
//!
//! Offsets are UTF-16 code units, as on the wire.
//!
//! Input the program has not echoed yet ([`Predict`]): typing and ⌫ sent to
//! it at its caret, and each `edit` event, leave an expected text and
//! caret. Until its frames catch up, [`plan`] runs on the newest
//! expectation, so an event's offsets (and its `len`) fit the text the
//! program will hold once it reads the input queued ahead of the event.

use std::collections::VecDeque;

use stencil_markdown::{OrderedMarker, follows_list_item, in_code_block, ordered_marker};
use stencil_textbuf::segment;
use stencil_ui::EditCommand;

use super::editor::utf16_to_byte;

/// The terminal's selection: `anchor` stays, `head` moves (UTF-16 offsets
/// into the program's text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sel {
	/// Where the selection started.
	pub anchor: usize,
	/// The moving end, where the caret draws.
	pub head:   usize,
}

impl Sel {
	/// The selected range, start first.
	pub const fn range(self) -> (usize, usize) {
		if self.anchor <= self.head {
			(self.anchor, self.head)
		} else {
			(self.head, self.anchor)
		}
	}

	/// Whether nothing is selected.
	pub const fn is_empty(self) -> bool {
		self.anchor == self.head
	}
}

/// What an editing operation asks of the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op<'a> {
	/// A text-editing command (a key the host maps, a keybind, a menu).
	Command(EditCommand),
	/// Text typed, committed by an IME or pasted.
	Insert(&'a str),
}

/// A caret motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
	/// One grapheme left.
	Left,
	/// One grapheme right.
	Right,
	/// To the start of the word before.
	WordLeft,
	/// To the end of the word after.
	WordRight,
	/// To the start of the line.
	LineStart,
	/// To the end of the line.
	LineEnd,
	/// One (visual) line up.
	Up,
	/// One (visual) line down.
	Down,
	/// To the start of the text.
	DocStart,
	/// To the end of the text.
	DocEnd,
	/// One grapheme back, then to the start of that paragraph (logical
	/// line), as AppKit's ⌥↑: from a paragraph's start, the one before's.
	ParagraphBackward,
	/// One grapheme on, then to the end of that paragraph, as AppKit's ⌥↓:
	/// from a paragraph's end, the one after's.
	ParagraphForward,
}

impl Motion {
	/// The motion of a move command and whether it extends the selection.
	pub const fn of(cmd: EditCommand) -> Option<(Self, bool)> {
		Some(match cmd {
			EditCommand::MoveLeft { extend } => (Self::Left, extend),
			EditCommand::MoveRight { extend } => (Self::Right, extend),
			EditCommand::MoveWordLeft { extend } => (Self::WordLeft, extend),
			EditCommand::MoveWordRight { extend } => (Self::WordRight, extend),
			EditCommand::MoveLineStart { extend } => (Self::LineStart, extend),
			EditCommand::MoveLineEnd { extend } => (Self::LineEnd, extend),
			EditCommand::MoveUp { extend } => (Self::Up, extend),
			EditCommand::MoveDown { extend } => (Self::Down, extend),
			EditCommand::MoveDocStart { extend } => (Self::DocStart, extend),
			EditCommand::MoveDocEnd { extend } => (Self::DocEnd, extend),
			EditCommand::MoveParagraphBackward { extend } => (Self::ParagraphBackward, extend),
			EditCommand::MoveParagraphForward { extend } => (Self::ParagraphForward, extend),
			_ => return None,
		})
	}

	/// Whether the motion goes by visual lines (the view resolves it from
	/// layout).
	pub const fn is_vertical(self) -> bool {
		matches!(self, Self::Up | Self::Down)
	}

	/// Whether the motion depends on where the text wraps (the view
	/// resolves it from layout, the program cannot).
	pub const fn is_drawn(self) -> bool {
		matches!(self, Self::Up | Self::Down | Self::LineStart | Self::LineEnd)
	}

	/// Whether the motion heads towards the text's start.
	pub(super) const fn backward(self) -> bool {
		matches!(
			self,
			Self::Left
				| Self::WordLeft
				| Self::LineStart
				| Self::Up
				| Self::DocStart
				| Self::ParagraphBackward
		)
	}
}

/// What an operation does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
	/// The selection becomes this (drawn locally, the program not told).
	Select(Sel),
	/// Tell the program to replace `from..to` with `text` and put its caret
	/// after it; `copy` goes on the clipboard first (cut). The selection
	/// ends.
	Replace {
		/// Start (UTF-16).
		from: usize,
		/// End (UTF-16).
		to:   usize,
		/// The replacement.
		text: String,
		/// Text for the clipboard.
		copy: Option<String>,
	},
	/// Tell the program to move its caret here; the selection ends.
	Caret(usize),
	/// Put this on the clipboard; the selection stays.
	Copy(String),
	/// Tell the program to undo its text's last change (its own history,
	/// where an `edit` is one step); the selection ends.
	Undo,
}

/// What `op` does to an editor showing `text`, or `None` to pass the key on.
///
/// The program's caret is at
/// `cursor` and the terminal's selection is `sel`; `None`: nothing here, the
/// key goes on to the program. `drawn(at, m)` resolves a motion that
/// depends on wrapping ([`Motion::is_drawn`]) from `at` through layout:
/// `None` for ↑/↓ past the first or last drawn line.
///
/// With no selection, only the operations that start one apply (extending
/// moves, select all), and the drawn-line moves (↑/↓ while there is a line
/// to reach, a line's start and end), and the moves to the text's or a
/// paragraph's start and end while the caret is elsewhere, and the word and
/// line deletes (⌥⌫/⌥⌦, ⌘⌫/⌘⌦, Ctrl+⌫/Ctrl+Del) while they reach
/// something, a line's to its drawn start or end as ⌘←/⌘→ go; everything
/// else is the program's own editing (⌫ and ⌦ among it), and so is ↑ on the
/// first line and ↓ on the last (omp's history). With one, moves collapse it,
/// and deletes, typing, cut and copy act on it. An empty text has nothing to
/// select: every key stays the program's (omp's ⇧↑ recalls a queued message
/// there). Undo always applies, so a draft cleared by mistake comes back.
/// A line break applies in an ordered list item only ([`continue_list`]).
pub fn plan(
	text: &str,
	cursor: usize,
	sel: Option<Sel>,
	op: Op<'_>,
	mut drawn: impl FnMut(usize, Motion) -> Option<usize>,
) -> Option<Plan> {
	if op == Op::Command(EditCommand::Undo) {
		return Some(Plan::Undo);
	}
	let len = len16(text);
	if len == 0 {
		return None;
	}
	let sel = sel.filter(|s| !s.is_empty());
	let mut go = |at: usize, m: Motion| {
		if m.is_drawn() {
			// Past the first or last line: the text's start or end.
			drawn(at, m).map_or_else(|| step(text, at, m), |to| to.min(len))
		} else {
			step(text, at, m)
		}
	};
	let cmd = match op {
		Op::Insert(typed) => {
			let (from, to) = sel?.range();
			return Some(Plan::Replace { from, to, text: typed.to_owned(), copy: None });
		},
		Op::Command(EditCommand::InsertNewline) => {
			let at = cursor.min(len);
			return continue_list(text, sel.map_or((at, at), Sel::range));
		},
		Op::Command(cmd) => cmd,
	};
	if let Some((m, extend)) = Motion::of(cmd) {
		return match (extend, sel) {
			(true, _) => {
				let from =
					sel.unwrap_or_else(|| Sel { anchor: cursor.min(len), head: cursor.min(len) });
				Some(Plan::Select(Sel { anchor: from.anchor, head: go(from.head, m) }))
			},
			(false, Some(s)) => {
				let (start, end) = s.range();
				Some(Plan::Caret(match m {
					Motion::Left => start,
					Motion::Right => end,
					// The selection collapses first, as AppKit's: to its own
					// paragraph's start or end.
					Motion::ParagraphBackward => step(text, start, Motion::LineStart),
					Motion::ParagraphForward => step(text, end, Motion::LineEnd),
					_ if m.backward() => go(start, m),
					_ => go(end, m),
				}))
			},
			(false, None) if m.is_drawn() => {
				drawn(cursor.min(len), m).map(|to| Plan::Caret(to.min(len)))
			},
			// ⌘↑/⌘↓ (Ctrl+Home/End): the text's start or end, and ⌥↑/⌥↓ a
			// paragraph's, as a text field's; already there, the key goes
			// on (the app's prompt jumps, omp's dequeue).
			(false, None)
				if matches!(
					m,
					Motion::DocStart
						| Motion::DocEnd
						| Motion::ParagraphBackward
						| Motion::ParagraphForward
				) =>
			{
				let to = step(text, cursor.min(len), m);
				(to != cursor.min(len)).then_some(Plan::Caret(to))
			},
			(false, None) => None,
		};
	}
	let (from, to) = match (cmd, sel) {
		(EditCommand::SelectAll, _) => return Some(Plan::Select(Sel { anchor: 0, head: len })),
		(_, None) => {
			let at = cursor.min(len);
			let (from, to) = match cmd {
				EditCommand::DeleteWordBackward => (go(at, Motion::WordLeft), at),
				EditCommand::DeleteWordForward => (at, go(at, Motion::WordRight)),
				EditCommand::DeleteToLineStart => (go(at, Motion::LineStart), at),
				EditCommand::DeleteToLineEnd => (at, go(at, Motion::LineEnd)),
				_ => return None,
			};
			// Nothing to take (at the line's start): the key goes on.
			return (from < to).then(|| Plan::Replace { from, to, text: String::new(), copy: None });
		},
		(_, Some(s)) => s.range(),
	};
	let selected = || slice16(text, from, to).to_owned();
	match cmd {
		EditCommand::Copy => Some(Plan::Copy(selected())),
		EditCommand::Cut => {
			Some(Plan::Replace { from, to, text: String::new(), copy: Some(selected()) })
		},
		EditCommand::DeleteBackward
		| EditCommand::DeleteForward
		| EditCommand::DeleteWordBackward
		| EditCommand::DeleteWordForward
		| EditCommand::DeleteToLineStart
		| EditCommand::DeleteToLineEnd => {
			Some(Plan::Replace { from, to, text: String::new(), copy: None })
		},
		_ => None,
	}
}

/// A line break over `from..to` (UTF-16) in an ordered Markdown list item:
/// the next line starts with the next number, indented alike.
///
/// On an item left empty after another of its list ([`follows_list_item`]) it
/// ends the list instead, clearing the marker; an empty first item still
/// continues, so a list can be numbered before it is written. `None` outside
/// an item's content and in a code block.
fn continue_list(text: &str, (from, to): (usize, usize)) -> Option<Plan> {
	let at = utf16_to_byte(text, from);
	let (start, end) = (
		utf16_to_byte(text, step(text, from, Motion::LineStart)),
		utf16_to_byte(text, step(text, from, Motion::LineEnd)),
	);
	let line = &text[start..end];
	let item = line.trim_start_matches([' ', '\t']);
	let indent = &line[..line.len() - item.len()];
	let OrderedMarker { number, delim, width } = ordered_marker(item)?;
	let marker = start + indent.len();
	if at < marker + width || in_code_block(text, at) {
		return None;
	}
	let empty = from == to && item[width..].trim().is_empty();
	if empty && follows_list_item(text, marker) {
		return Some(Plan::Replace {
			from: byte_to_utf16(text, start),
			to:   byte_to_utf16(text, end),
			text: String::new(),
			copy: None,
		});
	}
	let text = format!("\n{indent}{}{delim} ", number + 1);
	Some(Plan::Replace { from, to, text, copy: None })
}

/// What `op` does at the caret (`cursor`, UTF-16) of a hibernated editor.
///
/// Where [`plan`] leaves the key to the program, typing inserts at the
/// caret, the deletes take the
/// grapheme, word or line start they reach, and a move without ⇧ moves the
/// caret by logical lines. `None` for what has no local effect.
pub fn plan_local(text: &str, cursor: usize, op: Op<'_>) -> Option<Plan> {
	let at = cursor.min(len16(text));
	let cmd = match op {
		Op::Insert(typed) => {
			return Some(Plan::Replace { from: at, to: at, text: typed.to_owned(), copy: None });
		},
		Op::Command(cmd) => cmd,
	};
	if let Some((m, false)) = Motion::of(cmd) {
		let to = step(text, at, m);
		return (to != at).then_some(Plan::Caret(to));
	}
	let (from, to) = match cmd {
		EditCommand::DeleteBackward => (step(text, at, Motion::Left), at),
		EditCommand::DeleteForward => (at, step(text, at, Motion::Right)),
		EditCommand::DeleteWordBackward => (step(text, at, Motion::WordLeft), at),
		EditCommand::DeleteWordForward => (at, step(text, at, Motion::WordRight)),
		EditCommand::DeleteToLineStart => (step(text, at, Motion::LineStart), at),
		EditCommand::DeleteToLineEnd => (at, step(text, at, Motion::LineEnd)),
		_ => return None,
	};
	(from < to).then(|| Plan::Replace { from, to, text: String::new(), copy: None })
}

/// Moves `at` by motion `m` in `text` (UTF-16 offsets). `Up`/`Down` go by
/// logical lines here, keeping the column: the fallback when layout cannot
/// tell visual lines.
pub fn step(text: &str, at: usize, m: Motion) -> usize {
	let b = utf16_to_byte(text, at);
	let line_start = |b: usize| text[..b].rfind('\n').map_or_default(|i| i + 1);
	let line_end = |b: usize| text[b..].find('\n').map_or(text.len(), |i| b + i);
	let to = match m {
		Motion::Left => segment::prev_grapheme(text, b),
		Motion::Right => segment::next_grapheme(text, b),
		Motion::WordLeft => segment::word_left(text, b),
		Motion::WordRight => segment::word_right(text, b),
		Motion::LineStart => line_start(b),
		Motion::LineEnd => line_end(b),
		Motion::DocStart => 0,
		Motion::DocEnd => text.len(),
		Motion::ParagraphBackward => line_start(segment::prev_grapheme(text, b)),
		Motion::ParagraphForward => line_end(segment::next_grapheme(text, b)),
		Motion::Up => return line(text, at, false).unwrap_or(0),
		Motion::Down => return line(text, at, true).unwrap_or_else(|| len16(text)),
	};
	byte_to_utf16(text, to)
}

/// The logical line up or down from `at` in `text` at the same column
/// (UTF-16 offsets), `None` from the first or last line: the fallback when
/// layout cannot tell drawn lines.
pub fn line(text: &str, at: usize, down: bool) -> Option<usize> {
	let b = utf16_to_byte(text, at);
	let line_start = |b: usize| text[..b].rfind('\n').map_or_default(|i| i + 1);
	let line_end = |b: usize| text[b..].find('\n').map_or(text.len(), |i| b + i);
	let start = line_start(b);
	let col = text[start..b].chars().count();
	let (from, to) = if down {
		let end = line_end(b);
		if end == text.len() {
			return None;
		}
		(end + 1, line_end(end + 1))
	} else {
		if start == 0 {
			return None;
		}
		let end = start - 1;
		(line_start(end), end)
	};
	let to = text[from..to]
		.char_indices()
		.nth(col)
		.map_or(to, |(i, _)| from + i);
	Some(byte_to_utf16(text, to))
}

/// How long expectations wait for a frame that matches one (ms of the
/// document clock) before [`Predict`] drops them, counted from the
/// program's first frame after the latest input or match.
///
/// Not from the input: a program that draws nothing has not read it yet
/// (it is starting, or its event loop is busy), however long that takes.
/// Seconds once it draws: a program paced by frame credits holds its echo
/// until the window acknowledges the frames before it, and over a phone's
/// link during a streaming agent turn that takes more than a second.
/// Dropping them sooner turns the slow echo into an outside change to the
/// text the host's keyboard is editing (the typing vanishes; Android's
/// keyboard drops the word it is composing).
pub const EXPECT_MS: f64 = 5000.0;

/// [`EXPECT_MS`] once input of unknown effect followed what is expected
/// ([`Predict::hold`]): longer than a busy program takes to read it, short
/// as it may have undone the typing (a word typed and deleted in one read
/// changes nothing the program would report).
pub const HOLD_MS: f64 = 1000.0;

/// A program's text and caret (UTF-16): one it reported, or one it is
/// expected to report ([`Predict`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Echo {
	/// The text.
	pub text:   String,
	/// The caret (UTF-16).
	pub cursor: usize,
}

impl Echo {
	/// Whether the program reporting `text` with its caret at `cursor` is
	/// this.
	fn is(&self, text: &str, cursor: usize) -> bool {
		self.cursor == cursor && self.text == text
	}

	/// This with `typed` inserted at the caret, the caret after it.
	#[must_use]
	pub fn typed(&self, typed: &str) -> Self {
		let at = utf16_to_byte(&self.text, self.cursor);
		let mut text = String::with_capacity(self.text.len() + typed.len());
		text.push_str(&self.text[..at]);
		text.push_str(typed);
		text.push_str(&self.text[at..]);
		Self { text, cursor: byte_to_utf16(&self.text, at) + len16(typed) }
	}

	/// This after ⌫: the grapheme before the caret deleted (nothing at the
	/// text's start).
	#[must_use]
	pub fn backspace(&self) -> Self {
		let at = utf16_to_byte(&self.text, self.cursor);
		let from = segment::prev_grapheme(&self.text, at);
		let mut text = self.text.clone();
		text.replace_range(from..at, "");
		Self { text, cursor: byte_to_utf16(&self.text, from) }
	}

	/// This after an `edit` event replacing `from..to` (UTF-16) with `with`,
	/// the caret after it ([`Plan::Replace`]).
	#[must_use]
	pub fn replaced(&self, from: usize, to: usize, with: &str) -> Self {
		let (a, b) = (utf16_to_byte(&self.text, from), utf16_to_byte(&self.text, to.max(from)));
		let mut text = self.text.clone();
		text.replace_range(a..b, with);
		Self { text, cursor: byte_to_utf16(&self.text, a) + len16(with) }
	}
}

/// What the terminal sent a program that keeps its own text, at its caret
/// ([`Predict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent<'a> {
	/// Typed text, written as typed.
	Text(&'a str),
	/// ⌫, unmodified.
	Backspace,
	/// Return, or another key that sends what the field holds: its text goes.
	Submit,
	/// Any other key, or a paste: what it does to the text is unknown.
	Other,
}

/// One unacknowledged UTF-16 replacement in the text sent to the program.
#[derive(Clone, Copy, Debug)]
pub(super) struct Splice {
	pub from:     usize,
	pub to:       usize,
	pub inserted: usize,
}

impl Splice {
	/// The same transform from the expected text back to the old text.
	pub const fn inverse(self) -> Self {
		Self {
			from:     self.from,
			to:       self.from + self.inserted,
			inserted: self.to - self.from,
		}
	}

	/// Maps a point through the replacement. `after` associates a point on
	/// the replaced range with the material after it, rather than before it.
	pub const fn point(self, at: usize, after: bool) -> usize {
		if at < self.from || (at == self.from && !after) {
			at
		} else if at > self.to || (at == self.to && after) {
			at - self.to + self.from + self.inserted
		} else if after {
			self.from + self.inserted
		} else {
			self.from
		}
	}

	/// Moves a decoration if untouched, otherwise drops it.
	pub const fn preserve(self, from: usize, to: usize) -> Option<(usize, usize)> {
		if to <= self.from {
			Some((from, to))
		} else if from >= self.to {
			Some((self.point(from, true), self.point(to, true)))
		} else {
			None
		}
	}
}

/// Maps the endpoints of a selection; insertions exactly at its edges don't
/// belong to it, and if all the selected text is replaced, it collapses.
pub(super) fn project_selection(mut sel: Sel, splices: impl Iterator<Item = Splice>) -> Sel {
	for splice in splices {
		let (from, to) = sel.range();
		let left = splice.point(from, true);
		let right = splice.point(to, false).max(left);
		sel = if sel.anchor <= sel.head {
			Sel { anchor: left, head: right }
		} else {
			Sel { anchor: right, head: left }
		};
	}
	sel
}

#[derive(Clone, Debug)]
struct Pending {
	next:   Echo,
	splice: Option<Splice>,
}

/// The program's text and caret as expected after input it has not echoed
/// yet: one expectation per input, oldest first.
///
/// When the program reports its state ([`Predict::reconcile`]): the newest
/// expectation clears them all; an older one drops those through it; the
/// state the program had when the oldest went out (the base) keeps them
/// waiting; anything else drops them (its state wins). They wait as long as
/// the program draws nothing after the latest input or match: it has not
/// read that input yet. Once it draws ([`Predict::heard`]), they go after
/// [`EXPECT_MS`] without a match ([`Predict::expire`]), so typing on while
/// the program is slow never drops them, and input it took without showing
/// never leaves them standing.
///
/// Input of unknown effect after them ([`Predict::hold`]: an arrow, a paste)
/// keeps them, as the program reads them first, but nothing after it is
/// expected until the program answers, and the wait is [`HOLD_MS`].
///
/// Such input is also counted until the program answers it
/// ([`Predict::unconfirmed`]). Each new state the program reports answers
/// one; a match answers all that went out before it, as input is read in
/// order; the rest go [`EXPECT_MS`] after the program drew.
#[derive(Clone, Debug, Default)]
pub struct Predict {
	/// The program's state when the oldest pending expectation went out.
	base:   Echo,
	/// Pending expectations, oldest first.
	queue:  VecDeque<Pending>,
	/// Input not answered yet from which on the program's state is unknown.
	unread: usize,
	/// When the program first drew after the latest input or match
	/// (document ms), where the wait runs from; `None` while it has drawn
	/// nothing since.
	drew:   Option<f64>,
	/// Input not answered yet that went out after the queue's, the first of
	/// unknown effect. Only while expectations are pending.
	held:   usize,
}

impl Predict {
	/// The newest expectation: the state the program will show once it
	/// reads what was sent; `None` without any.
	pub fn newest(&self) -> Option<&Echo> {
		self.queue.back().map(|pending| &pending.next)
	}

	/// The first pending edit while the program still shows its original
	/// text and caret. Later typing may already be queued behind it.
	pub(super) fn first_over(&self, text: &str, cursor: usize, now: f64) -> Option<&Echo> {
		let first = &self.queue.front()?.next;
		(self.base.is(text, cursor) && !first.is(text, cursor) && !self.expired(now)).then_some(first)
	}

	pub(super) fn has_splices(&self) -> bool {
		self.queue.iter().any(|pending| pending.splice.is_some())
	}

	/// Edits from the last acknowledged text to the newest prediction.
	pub(super) fn splices(&self, now: f64) -> impl DoubleEndedIterator<Item = Splice> + Clone + '_ {
		let current = !self.expired(now);
		self
			.queue
			.iter()
			.take(if current { self.queue.len() } else { 0 })
			.filter_map(|pending| pending.splice)
	}

	/// Expects the program to show `next` after input sent just now, while
	/// its last report is `shown` (the base when nothing was pending); the
	/// wait starts over at its next frame. Nothing while held: where that
	/// input lands is unknown.
	pub(super) fn expect(
		&mut self,
		shown: impl FnOnce() -> Echo,
		next: Echo,
		splice: Option<Splice>,
	) {
		if self.held > 0 {
			self.held += 1;
			return;
		}
		if self.queue.is_empty() {
			self.base = shown();
		}
		self.drew = None;
		self.queue.push_back(Pending { next, splice });
	}

	/// Input of unknown effect went out while the program's last report is
	/// `shown`: what is expected so far still shows first, so it stays until
	/// the program answers or [`HOLD_MS`] after its next frame.
	pub(super) fn hold(&mut self, shown: impl FnOnce() -> Echo) {
		if self.queue.is_empty() {
			self.base = shown();
			self.unread += 1;
			self.drew = None;
			return;
		}
		if self.held == 0 {
			self.drew = None;
		}
		self.held += 1;
	}

	/// Input that leaves nothing to expect (a Return sending the text) went
	/// out while the program's last report is `shown`: the program has all
	/// that is pending to answer.
	pub(super) fn forwarded(&mut self, shown: impl FnOnce() -> Echo) {
		if self.queue.is_empty() {
			self.base = shown();
		}
		self.forget();
		self.unread += 1;
		self.drew = None;
	}

	/// Expects nothing any more, but still counts what the program has yet
	/// to answer.
	fn forget(&mut self) {
		self.unread += self.queue.len() + self.held;
		self.queue.clear();
		self.held = 0;
	}

	/// Whether the text or caret may still change by input that went out
	/// with an unknown effect, at `now`.
	pub fn unconfirmed(&self, now: f64) -> bool {
		self.unread + self.held > 0 && !self.drew.is_some_and(|at| now - at > EXPECT_MS)
	}

	/// Whether the program has input to answer.
	const fn waits(&self) -> bool {
		self.unread > 0 || !self.queue.is_empty()
	}

	/// How long the program's answers are waited for once it draws (ms).
	const fn wait(&self) -> f64 {
		if self.held > 0 { HOLD_MS } else { EXPECT_MS }
	}

	/// The program drew at `now`: the wait for its answers starts, unless it
	/// already runs. Its length (ms) if it started; `None` with nothing to
	/// answer.
	pub const fn heard(&mut self, now: f64) -> Option<f64> {
		if !self.waits() || self.drew.is_some() {
			return None;
		}
		self.drew = Some(now);
		Some(self.wait())
	}

	/// Drops every expectation and what the program had yet to answer: its
	/// state stands as reported.
	pub fn clear(&mut self) {
		self.queue.clear();
		self.unread = 0;
		self.held = 0;
	}

	/// Whether the answers were waited for past [`EXPECT_MS`] ([`HOLD_MS`]
	/// while held) at `now` since the program drew after the latest input or
	/// match.
	pub fn expired(&self, now: f64) -> bool {
		self.waits() && self.drew.is_some_and(|at| now - at > self.wait())
	}

	/// Drops the expectations once [`Predict::expired`]. The input held
	/// after them stays unconfirmed for the rest of [`EXPECT_MS`].
	pub fn expire(&mut self, now: f64) {
		if !self.expired(now) {
			return;
		}
		self.forget();
		if self.expired(now) {
			self.clear();
		}
	}

	/// The program reported `text` with its caret at `cursor` (UTF-16) at
	/// `now`; see [`Predict`] for what that does to the expectations.
	pub fn reconcile(&mut self, text: &str, cursor: usize, now: f64) {
		self.expire(now);
		if !self.waits() {
			return;
		}
		if self.newest().is_some_and(|next| next.is(text, cursor)) {
			// Only what was held after it is left to answer.
			self.base = Echo { text: text.to_owned(), cursor };
			self.queue.clear();
			self.unread = std::mem::take(&mut self.held);
			self.drew = None;
		} else if let Some(i) = self.queue.iter().position(|e| e.next.is(text, cursor)) {
			self.base = self
				.queue
				.drain(..=i)
				.next_back()
				.expect("matched expectation")
				.next;
			// It read part of the input: the wait for the rest starts over.
			self.drew = None;
			self.unread = 0;
		} else if !self.base.is(text, cursor) {
			if self.unread + self.held == 0 {
				self.queue.clear();
				return;
			}
			self.forget();
			self.unread -= 1;
			self.base = Echo { text: text.to_owned(), cursor };
			self.drew = None;
		}
	}
}

/// The UTF-16 length of `text`.
pub fn len16(text: &str) -> usize {
	text.encode_utf16().count()
}

/// The UTF-16 offset of byte index `byte` in `text` (clamped; inside a
/// character rounds down to its start).
pub fn byte_to_utf16(text: &str, byte: usize) -> usize {
	let byte = segment::floor_char(text, byte);
	len16(&text[..byte])
}

/// `text[from..to]` for UTF-16 offsets.
fn slice16(text: &str, from: usize, to: usize) -> &str {
	&text[utf16_to_byte(text, from)..utf16_to_byte(text, to)]
}

#[cfg(test)]
mod tests {
	use super::*;

	/// No layout: vertical motions take the logical-line fallback.
	fn run(text: &str, cursor: usize, sel: Option<Sel>, op: Op<'_>) -> Option<Plan> {
		plan(text, cursor, sel, op, |at, m| match m {
			Motion::Up | Motion::Down => line(text, at, m == Motion::Down),
			_ => Some(step(text, at, m)),
		})
	}

	const fn sel(anchor: usize, head: usize) -> Sel {
		Sel { anchor, head }
	}

	fn cmd(c: EditCommand) -> Op<'static> {
		Op::Command(c)
	}

	#[test]
	fn without_a_selection_only_selecting_applies() {
		let t = "hello world";
		assert_eq!(
			run(t, 5, None, cmd(EditCommand::MoveLeft { extend: true })),
			Some(Plan::Select(Sel { anchor: 5, head: 4 }))
		);
		assert_eq!(
			run(t, 5, None, cmd(EditCommand::SelectAll)),
			Some(Plan::Select(Sel { anchor: 0, head: 11 }))
		);
		// ↑/↓ reach the drawn line past, where there is one; the program
		// keeps them on the first and last (its history).
		let t2 = "one two\nthree";
		assert_eq!(
			run(t2, 10, None, cmd(EditCommand::MoveUp { extend: false })),
			Some(Plan::Caret(2))
		);
		assert_eq!(
			run(t2, 2, None, cmd(EditCommand::MoveDown { extend: false })),
			Some(Plan::Caret(10))
		);
		assert_eq!(run(t2, 2, None, cmd(EditCommand::MoveUp { extend: false })), None);
		assert_eq!(run(t2, 10, None, cmd(EditCommand::MoveDown { extend: false })), None);
		// ⌘↑/⌘↓ reach the text's start and end; already there, they pass on.
		assert_eq!(
			run(t2, 10, None, cmd(EditCommand::MoveDocStart { extend: false })),
			Some(Plan::Caret(0))
		);
		assert_eq!(
			run(t2, 2, None, cmd(EditCommand::MoveDocEnd { extend: false })),
			Some(Plan::Caret(13))
		);
		assert_eq!(run(t2, 0, None, cmd(EditCommand::MoveDocStart { extend: false })), None);
		assert_eq!(run(t2, 13, None, cmd(EditCommand::MoveDocEnd { extend: false })), None);
		assert_eq!(run("", 0, None, cmd(EditCommand::MoveDocStart { extend: false })), None);
		// ⌥↑/⌥↓ reach the paragraph's start or end, then the one before's or
		// after's; at the text's start or end, they pass on (omp's dequeue).
		let t3 = "one two\nthree four\nfive";
		let back =
			|at, sel| run(t3, at, sel, cmd(EditCommand::MoveParagraphBackward { extend: false }));
		let on = |at, sel| run(t3, at, sel, cmd(EditCommand::MoveParagraphForward { extend: false }));
		assert_eq!(on(10, None), Some(Plan::Caret(18)));
		assert_eq!(on(18, None), Some(Plan::Caret(23)));
		assert_eq!(on(23, None), None);
		assert_eq!(back(10, None), Some(Plan::Caret(8)));
		assert_eq!(back(8, None), Some(Plan::Caret(0)));
		assert_eq!(back(0, None), None);
		// A selection collapses to its own paragraph's start or end first.
		assert_eq!(back(12, Some(sel(8, 12))), Some(Plan::Caret(8)));
		assert_eq!(on(12, Some(sel(12, 18))), Some(Plan::Caret(18)));
		// ⇧⌥↓ extends a paragraph at a time.
		assert_eq!(
			run(t3, 8, None, cmd(EditCommand::MoveParagraphForward { extend: true })),
			Some(Plan::Select(sel(8, 18)))
		);
		assert_eq!(
			run(t3, 18, Some(sel(8, 18)), cmd(EditCommand::MoveParagraphForward { extend: true })),
			Some(Plan::Select(sel(8, 23)))
		);
		// The program keeps its own editing.
		for c in [
			EditCommand::MoveLeft { extend: false },
			EditCommand::DeleteBackward,
			EditCommand::DeleteForward,
			EditCommand::Copy,
			EditCommand::Cut,
			EditCommand::InsertNewline,
		] {
			assert_eq!(run(t, 5, None, cmd(c)), None, "{c:?}");
		}
		assert_eq!(run(t, 5, None, Op::Insert("x")), None);
		// An empty text keeps every key the program's.
		assert_eq!(run("", 0, None, cmd(EditCommand::MoveUp { extend: true })), None);
		assert_eq!(run("", 0, None, cmd(EditCommand::SelectAll)), None);
		// An empty selection is none.
		assert_eq!(run(t, 5, Some(sel(3, 3)), cmd(EditCommand::DeleteBackward)), None);
	}

	/// ⌥⌫/⌥⌦ and ⌘⌫/⌘⌦ act at the caret without a selection, as a text
	/// field's: one `edit` taking the word, or the drawn line's part before
	/// or after the caret; with nothing to take the key goes on.
	#[test]
	fn word_and_line_deletes_act_at_the_caret() {
		let t = "say hello world";
		let del = |at, c| run(t, at, None, cmd(c));
		let gone = |from, to| Some(Plan::Replace { from, to, text: String::new(), copy: None });
		assert_eq!(del(9, EditCommand::DeleteWordBackward), gone(4, 9));
		assert_eq!(del(4, EditCommand::DeleteWordForward), gone(4, 9));
		assert_eq!(del(9, EditCommand::DeleteToLineStart), gone(0, 9));
		assert_eq!(del(9, EditCommand::DeleteToLineEnd), gone(9, 15));
		assert_eq!(del(0, EditCommand::DeleteToLineStart), None);
		assert_eq!(del(15, EditCommand::DeleteToLineEnd), None);
		// The line is the drawn one: wrapped after "say ", ⌘⌫ stops there.
		let wrapped = plan(t, 9, None, cmd(EditCommand::DeleteToLineStart), |at, m| match m {
			Motion::LineStart => Some(4),
			_ => Some(step(t, at, m)),
		});
		assert_eq!(wrapped, gone(4, 9));
		// A selection is what they take.
		assert_eq!(run(t, 0, Some(sel(4, 9)), cmd(EditCommand::DeleteToLineEnd)), gone(4, 9));
	}

	#[test]
	fn extending_keeps_the_anchor() {
		let t = "one two\nthree";
		let s = run(t, 4, Some(sel(4, 7)), cmd(EditCommand::MoveWordLeft { extend: true }));
		assert_eq!(s, Some(Plan::Select(Sel { anchor: 4, head: 4 })));
		let s = run(t, 0, Some(sel(2, 5)), cmd(EditCommand::MoveDown { extend: true }));
		assert_eq!(s, Some(Plan::Select(Sel { anchor: 2, head: 13 })));
		let s = run(t, 0, Some(sel(2, 10)), cmd(EditCommand::MoveUp { extend: true }));
		assert_eq!(s, Some(Plan::Select(Sel { anchor: 2, head: 2 })));
		// With none, the program's caret anchors it.
		let s = run(t, 9, None, cmd(EditCommand::MoveDocStart { extend: true }));
		assert_eq!(s, Some(Plan::Select(Sel { anchor: 9, head: 0 })));
	}

	#[test]
	fn plain_moves_collapse_to_the_edge_they_head_for() {
		let t = "one two three";
		let backward = Some(sel(8, 4));
		assert_eq!(
			run(t, 0, backward, cmd(EditCommand::MoveLeft { extend: false })),
			Some(Plan::Caret(4))
		);
		assert_eq!(
			run(t, 0, backward, cmd(EditCommand::MoveRight { extend: false })),
			Some(Plan::Caret(8))
		);
		// Other motions move on from that edge.
		assert_eq!(
			run(t, 0, backward, cmd(EditCommand::MoveWordRight { extend: false })),
			Some(Plan::Caret(13))
		);
		assert_eq!(
			run(t, 0, backward, cmd(EditCommand::MoveLineStart { extend: false })),
			Some(Plan::Caret(0))
		);
	}

	#[test]
	fn edits_replace_the_selection() {
		let t = "say hello";
		assert_eq!(
			run(t, 0, Some(sel(9, 4)), cmd(EditCommand::Cut)),
			Some(Plan::Replace { from: 4, to: 9, text: String::new(), copy: Some("hello".into()) })
		);
		assert_eq!(
			run(t, 0, Some(sel(4, 9)), cmd(EditCommand::Copy)),
			Some(Plan::Copy("hello".into()))
		);
		assert_eq!(
			run(t, 0, Some(sel(4, 9)), cmd(EditCommand::DeleteWordBackward)),
			Some(Plan::Replace { from: 4, to: 9, text: String::new(), copy: None })
		);
		assert_eq!(
			run(t, 0, Some(sel(0, 3)), Op::Insert("shout")),
			Some(Plan::Replace { from: 0, to: 3, text: "shout".into(), copy: None })
		);
		// Enter, Tab, Escape stay the program's.
		assert_eq!(run(t, 0, Some(sel(0, 3)), cmd(EditCommand::InsertNewline)), None);
	}

	/// The text after a line break at `cursor` or over `sel`, its caret as `|`;
	/// `None` when the key stays the program's.
	fn broken(text: &str, cursor: usize, sel: Option<Sel>) -> Option<String> {
		match run(text, cursor, sel, cmd(EditCommand::InsertNewline))? {
			Plan::Replace { from, to, text: with, copy: None } => {
				let after = Echo { text: text.to_owned(), cursor }.replaced(from, to, &with);
				Some(after.typed("|").text)
			},
			plan => panic!("not a replacement: {plan:?}"),
		}
	}

	#[test]
	fn a_line_break_numbers_the_next_list_item() {
		let at_end = |text: &str| broken(text, len16(text), None);
		assert_eq!(at_end("1.").as_deref(), Some("1.\n2. |"));
		assert_eq!(at_end("1. ").as_deref(), Some("1. \n2. |"));
		assert_eq!(at_end("Do:\n9. añade 😀").as_deref(), Some("Do:\n9. añade 😀\n10. |"));
		assert_eq!(at_end("1) one").as_deref(), Some("1) one\n2) |"));
		assert_eq!(at_end("1. one\n   1. in").as_deref(), Some("1. one\n   1. in\n   2. |"));
		// Inside an item the rest of its line moves to the new one.
		assert_eq!(broken("1. onetwo\nend", 6, None).as_deref(), Some("1. one\n2. |two\nend"));
		// A selection is replaced.
		assert_eq!(broken("1. one two", 0, Some(sel(10, 6))).as_deref(), Some("1. one\n2. |"));
	}

	#[test]
	fn a_line_break_on_an_empty_item_ends_the_list() {
		assert_eq!(broken("1. one\n2. ", 10, None).as_deref(), Some("1. one\n|"));
		assert_eq!(broken("1. one\n2. \nend", 9, None).as_deref(), Some("1. one\n|\nend"));
		let at_end = |text: &str| broken(text, len16(text), None);
		// Past an item's further lines, a nested list and blank lines.
		assert_eq!(at_end("1. a\n   b\n   1. c\n\n2. ").as_deref(), Some("1. a\n   b\n   1. c\n\n|"));
		// Markdown numbers a list from its first item, whatever the rest say.
		assert_eq!(at_end("1. one\n1. ").as_deref(), Some("1. one\n|"));
		assert_eq!(at_end("1. one\n5.").as_deref(), Some("1. one\n|"));
	}

	#[test]
	fn a_line_break_never_clears_a_number_that_starts_a_list() {
		let at_end = |text: &str| broken(text, len16(text), None);
		assert_eq!(at_end("Answers:\n3.").as_deref(), Some("Answers:\n3.\n4. |"));
		// Another delimiter starts another list.
		assert_eq!(at_end("1. one\n2) ").as_deref(), Some("1. one\n2) \n3) |"));
		assert_eq!(at_end("1. one\n   2.").as_deref(), Some("1. one\n   2.\n   3. |"));
	}

	#[test]
	fn a_line_break_in_a_code_block_is_the_programs() {
		let at_end = |text: &str| broken(text, len16(text), None);
		assert_eq!(at_end("```\n1. raw"), None);
		assert_eq!(at_end("~~~sh\n1. a\n2. "), None);
		// Four columns in, a fence line is the block's code and closes nothing.
		assert_eq!(broken("~~~\n    ~~~\n1. raw\n~~~", 18, None), None);
		assert_eq!(at_end("text\n\n    1. raw"), None);
		// The break after an item's own opening fence is in its block.
		assert_eq!(at_end("1. ```sh"), None);
		// An item's own fence, under its marker or on its line.
		assert_eq!(at_end("10. run\n    ```\n    1. raw"), None);
		let after = "1. ```sh\n   ls\n   ```\n2. next";
		assert_eq!(at_end(after), Some(format!("{after}\n3. |")));
		assert_eq!(at_end("```\nraw\n```\n1. one").as_deref(), Some("```\nraw\n```\n1. one\n2. |"));
	}

	#[test]
	fn a_line_break_outside_a_list_item_is_the_programs() {
		for text in ["one", "- one", "1.5 times", "1.one", "2024", "1. one\nplain"] {
			assert_eq!(broken(text, len16(text), None), None, "{text:?}");
		}
		// Before or inside the marker.
		assert_eq!(broken("1. one", 0, None), None);
		assert_eq!(broken("1. one", 1, None), None);
	}

	#[test]
	fn offsets_are_utf16_and_graphemes_move_whole() {
		// "a😀b": the emoji is two units; 👍🏽 (thumb + skin tone) is one grapheme
		// of four.
		let t = "a😀b👍🏽";
		assert_eq!(len16(t), 8);
		assert_eq!(step(t, 1, Motion::Right), 3);
		assert_eq!(step(t, 3, Motion::Left), 1);
		assert_eq!(step(t, 4, Motion::Right), 8);
		assert_eq!(run(t, 0, Some(sel(1, 3)), cmd(EditCommand::Copy)), Some(Plan::Copy("😀".into())));
		assert_eq!(byte_to_utf16(t, 3), 1);
	}

	fn echo(text: &str, cursor: usize) -> Echo {
		Echo { text: text.to_owned(), cursor }
	}

	/// Expectations `a`, `ab`, `abc` typed from an empty text.
	fn typed_abc() -> Predict {
		let mut p = Predict::default();
		let mut at = echo("", 0);
		for c in ["a", "b", "c"] {
			let next = at.typed(c);
			p.expect(
				|| echo("", 0),
				next.clone(),
				Some(Splice { from: at.cursor, to: at.cursor, inserted: 1 }),
			);
			at = next;
		}
		p
	}

	#[test]
	fn the_newest_expectation_clears_the_queue() {
		let mut p = typed_abc();
		assert_eq!(p.newest(), Some(&echo("abc", 3)));
		p.reconcile("abc", 3, 10.0);
		assert_eq!(p.newest(), None);
	}

	#[test]
	fn an_older_expectation_drops_those_through_it() {
		let mut p = typed_abc();
		assert_eq!(p.heard(10.0), Some(EXPECT_MS));
		p.reconcile("ab", 2, 10.0);
		assert_eq!(p.newest(), Some(&echo("abc", 3)));
		// The matched state is the new base: reporting it again waits on.
		p.reconcile("ab", 2, 20.0);
		assert_eq!(p.newest(), Some(&echo("abc", 3)));
		// Its match restarted the wait, from the program's next frame.
		assert!(!p.expired(20.0 + EXPECT_MS));
		assert_eq!(p.heard(20.0), Some(EXPECT_MS));
		assert!(p.expired(21.0 + EXPECT_MS));
	}

	#[test]
	fn the_base_keeps_waiting_and_anything_else_wins() {
		let mut p = typed_abc();
		p.reconcile("", 0, 10.0);
		assert_eq!(p.newest(), Some(&echo("abc", 3)), "the program has not read it yet");
		// Same text, another caret: not an expected state.
		p.reconcile("ab", 0, 20.0);
		assert_eq!(p.newest(), None);
	}

	#[test]
	fn expectations_wait_out_a_program_that_draws_nothing_then_expire() {
		let mut p = typed_abc();
		// Drawing nothing, the program has not read the input, however long.
		assert!(!p.expired(10.0 * EXPECT_MS));
		let at = 10.0 * EXPECT_MS;
		assert_eq!(p.heard(at), Some(EXPECT_MS));
		assert_eq!(p.heard(at + 1.0), None, "the wait already runs");
		assert!(!p.expired(at + EXPECT_MS));
		// Typing on stops the wait until the program draws again.
		p.expect(|| echo("", 0), echo("abcd", 4), None);
		assert!(!p.expired(at + 3.0 * EXPECT_MS));
		assert_eq!(p.heard(at + 3.0 * EXPECT_MS), Some(EXPECT_MS));
		p.reconcile("", 0, at + 3.0 * EXPECT_MS);
		assert_eq!(p.newest(), Some(&echo("abcd", 4)), "the program has not read it yet");
		// Drawing on without showing it, it took the input some other way.
		assert!(p.expired(at + 4.0 * EXPECT_MS + 1.0));
		p.reconcile("", 0, at + 4.0 * EXPECT_MS + 1.0);
		assert_eq!(p.newest(), None);
		// A new queue takes its base and wait afresh.
		p.expect(|| echo("x", 1), echo("xy", 2), None);
		p.reconcile("x", 1, at + 6.0 * EXPECT_MS);
		assert_eq!(p.newest(), Some(&echo("xy", 2)));
	}

	#[test]
	fn input_of_unknown_effect_is_unconfirmed_until_the_program_answers_all_of_it() {
		let shown = || echo("abc", 3);
		let mut p = Predict::default();
		assert!(!p.unconfirmed(0.0));
		// Two arrows: the frame of the first leaves the second.
		p.hold(shown);
		p.hold(shown);
		p.reconcile("abc", 3, 10.0);
		assert!(p.unconfirmed(10.0), "the same state again answers nothing");
		p.reconcile("abc", 2, 20.0);
		assert!(p.unconfirmed(20.0));
		p.reconcile("abc", 1, 30.0);
		assert!(!p.unconfirmed(30.0));

		// Typing on its way before the arrow is answered first.
		let mut p = typed_abc();
		p.hold(|| echo("", 0));
		for (text, cursor) in [("a", 1), ("ab", 2), ("abc", 3)] {
			p.reconcile(text, cursor, 40.0);
			assert!(p.unconfirmed(40.0), "{text}");
		}
		p.reconcile("abc", 2, 50.0);
		assert!(!p.unconfirmed(50.0));

		// Typing after a key that moved nothing shows as expected: both read.
		p.hold(|| echo("abc", 2));
		p.expect(|| echo("abc", 2), echo("abxc", 3), None);
		p.reconcile("abxc", 3, 60.0);
		assert!(!p.unconfirmed(60.0));
	}

	#[test]
	fn a_key_the_program_never_answers_is_waited_for_no_longer_than_typing() {
		let mut p = Predict::default();
		p.hold(|| echo("abc", 0));
		assert!(p.unconfirmed(10.0 * EXPECT_MS), "it has drawn nothing since");
		let at = 10.0 * EXPECT_MS;
		assert_eq!(p.heard(at), Some(EXPECT_MS));
		assert!(p.unconfirmed(at + EXPECT_MS));
		assert!(!p.unconfirmed(at + EXPECT_MS + 1.0));
	}

	#[test]
	fn input_of_unknown_effect_holds_what_was_typed_until_the_program_answers() {
		let mut p = typed_abc();
		assert_eq!(p.heard(10.0), Some(EXPECT_MS));
		p.hold(|| echo("", 0));
		// Typed after it: nobody knows where that lands.
		p.expect(|| echo("", 0), echo("abcd", 4), None);
		assert_eq!(p.newest(), Some(&echo("abc", 3)));
		// The wait starts over at the program's next frame, and is shorter.
		assert!(!p.expired(10.0 + 2.0 * EXPECT_MS));
		assert_eq!(p.heard(20.0), Some(HOLD_MS));
		assert!(!p.expired(20.0 + HOLD_MS));
		assert!(p.expired(21.0 + HOLD_MS));
		// The program reads the typing first, then the key.
		p.reconcile("ab", 2, 30.0);
		assert_eq!(p.newest(), Some(&echo("abc", 3)));
		p.reconcile("abc", 3, 40.0);
		assert_eq!(p.newest(), None);
		// It answered: typing is expected again.
		p.expect(|| echo("abc", 2), echo("abdc", 3), None);
		assert_eq!(p.newest(), Some(&echo("abdc", 3)));
	}

	#[test]
	fn typing_dropped_while_held_leaves_the_key_after_it_unconfirmed() {
		let mut p = typed_abc();
		p.hold(|| echo("", 0));
		assert_eq!(p.heard(0.0), Some(HOLD_MS));
		p.expire(HOLD_MS + 1.0);
		assert_eq!(p.newest(), None);
		assert!(p.unconfirmed(EXPECT_MS));
		assert!(!p.unconfirmed(EXPECT_MS + 1.0));
	}

	#[test]
	fn a_sent_text_is_unconfirmed_and_expects_nothing() {
		let mut p = typed_abc();
		p.forwarded(|| echo("", 0));
		assert_eq!(p.newest(), None);
		assert!(p.unconfirmed(10.0));
	}

	#[test]
	fn echoes_follow_typing_deleting_and_edits_in_utf16() {
		let e = echo("héllo 👋", 8);
		assert_eq!(e.typed("!"), echo("héllo 👋!", 9));
		assert_eq!(e.backspace(), echo("héllo ", 6), "the emoji goes whole");
		assert_eq!(echo("", 0).backspace(), echo("", 0));
		assert_eq!(e.replaced(1, 5, "ola"), echo("hola 👋", 4));
	}

	#[test]
	fn edits_planned_on_a_prediction_fit_the_text_it_will_have() {
		// "ab" went out typed after "x": the program will hold "xab".
		let next = echo("x", 1).typed("ab");
		assert_eq!(
			run(&next.text, next.cursor, Some(sel(1, 3)), Op::Insert("cd")),
			Some(Plan::Replace { from: 1, to: 3, text: "cd".into(), copy: None })
		);
		let start = cmd(EditCommand::MoveDocStart { extend: false });
		assert_eq!(run(&next.text, next.cursor, None, start), Some(Plan::Caret(0)));
	}
	#[test]
	fn logical_lines_keep_the_column_and_stop_at_the_ends() {
		let t = "abcdef\nxy\nlonger";
		assert_eq!(step(t, 5, Motion::Down), 9);
		assert_eq!(step(t, 9, Motion::Down), 12);
		assert_eq!(step(t, 12, Motion::Up), 9);
		assert_eq!(step(t, 3, Motion::Up), 0);
		assert_eq!(step(t, 12, Motion::Down), len16(t));
	}
}

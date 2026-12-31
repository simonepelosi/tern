//! The text-input document [`StencilView`](super::view::StencilView) shows
//! the input system: the focused field's value with the IME's marked text
//! spliced in over its selection, addressed by UTF-16 offsets (`UIKit`'s
//! `NSString` indices), and the field's glyph geometry, which Apple Pencil's
//! writing and gestures (scratching words out, circling them, writing between
//! them) are measured against.
//!
//! Without a field (an element whose app owns its text, such as a terminal
//! or a program's composer in one, or a password) the document is the
//! marked text, the caret at its end, after what the input system typed
//! there itself when the element takes prose (a composer, not a terminal's
//! commands or a password) since it last could lose track of the app's
//! text (focus moved, a key other than delete, a touch that ended as a tap
//! or long press: [`Document::lifted`]; pans, scrolls and pinches move no
//! caret): autocorrection
//! reads the word it corrects there and dictation the words it revises,
//! and their replacements of that text become deletes and typing
//! ([`Document::retype`]). It starts with [`APP_TEXT`], standing for the
//! app's text before all that, so the caret is never at the document's
//! start: `UIKit` stops repeating a held delete key there.
//! Platform-independent: tested everywhere.

use std::borrow::Cow;

use crate::{DRect, DVec2, TextField, TextInput, TextLine, input::utf16_to_byte};

/// Without a field, the document's start: the app's own text before the
/// caret, which the input system cannot read, as one space. With the caret
/// at the document's start `UIKit` takes the text as all deleted and stops a
/// held delete key after its first delete (its autodelete checks
/// `_selectionAtDocumentStart` on every repeat), yet a terminal's line or a
/// program's draft usually has more to delete there. A space reads to the
/// keyboard as a word break, so the words typed after it stay whole.
const APP_TEXT: &str = " ";

/// What the input system reads and edits.
#[derive(Debug, Default)]
pub struct Document {
	/// The text input the app last set; `None` while text input is off.
	input:            Option<TextInput>,
	/// The IME's marked text, spliced in over the field's selection.
	marked:           String,
	/// The IME's selection inside `marked` (UTF-16 start, end).
	marked_selection: (usize, usize),
	/// The keyboard's floating cursor (the space bar held as a trackpad)
	/// is dragging the caret: points stay inside the field's box
	/// ([`Self::closest`]).
	floating:         bool,
	/// Without a field, in an input taking prose: what the input system
	/// typed, the document before the marked text (see the module docs).
	typed:            String,
	/// How many times the document's text changed ([`Self::revision`]).
	revision:         u64,
	/// The contacts on the view since the first of them landed.
	press:            Press,
	/// How far (points) a contact travels before it pans instead of tapping
	/// or long-pressing: the app document's touch slop
	/// ([`Self::set_touch_slop`]), so the presses that may move the app's
	/// caret are the ones it takes for taps and long presses.
	touch_slop:       f64,
}

/// The contacts on the view since the first of them landed, as far as they
/// tell whether they may move the app's caret.
#[derive(Clone, Copy, Debug, Default)]
struct Press {
	/// How many contacts are down.
	contacts: usize,
	/// Where the first one landed, view points.
	start:    DVec2,
	/// They panned, pinched or `UIKit` canceled one: no tap, no long press.
	moved:    bool,
}

/// How the contacts on the view ended ([`Document::lifted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lift {
	/// Contacts are still down.
	Down,
	/// One contact landed and lifted without traveling: a tap or a long
	/// press, which may move the app's caret.
	Tap,
	/// One contact landed and `UIKit` canceled it without its traveling: a
	/// gesture recognizer (the text interaction's tap or loupe) took it.
	Taken,
	/// The contacts panned, pinched or swiped.
	Moved,
}

/// What [`Document::set_input`] changed: the text and the selection, which
/// the input delegate hears of, and the geometry, which only moves what
/// draws the selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
	/// The document's text (another field, its value, or the composition
	/// ended).
	pub text:      bool,
	/// The selection.
	pub selection: bool,
	/// Where the same field's selection shows: its box, its lines or the
	/// caret moved. Every edit moves them a frame later, the input system's
	/// own included, so they say nothing of who changed the text.
	pub geometry:  bool,
}

/// One rect of a range's highlight (`selectionRectsForRange:`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Highlight {
	/// Its box, view points.
	pub rect:     DRect,
	/// The selection belongs to a vertical line.
	pub vertical: bool,
	/// It holds the range's start.
	pub start:    bool,
	/// It holds the range's end.
	pub end:      bool,
}

impl Document {
	/// Whether text input is on.
	pub const fn is_on(&self) -> bool {
		self.input.is_some()
	}

	/// Whether the text system may correct the words typed into the
	/// focused input ([`TextInput::autocorrect`]).
	pub fn autocorrects(&self) -> bool {
		self.input.as_ref().is_some_and(|input| input.autocorrect)
	}

	/// Whether the focused input takes a secret ([`TextInput::secret`]).
	pub fn secret(&self) -> bool {
		self.input.as_ref().is_some_and(|input| input.secret)
	}

	/// The focused field, when the app reported one.
	pub fn field(&self) -> Option<&TextField> {
		self.input.as_ref()?.field.as_ref()
	}

	/// The caret the app reported (at least a point wide), where the IME
	/// places its candidates; empty while text input is off.
	pub fn caret(&self) -> DRect {
		let caret = self
			.input
			.as_ref()
			.map_or_default(|input| input.caret.as_drect());
		DRect { w: caret.w.max(1.0), ..caret }
	}

	/// Whether `at` is inside the focused field's box, where touches and
	/// writing go to it unless the app shows something over it.
	pub fn writes_at(&self, at: DVec2) -> bool {
		self
			.field()
			.is_some_and(|field| contains(field.frame.as_drect(), at))
	}

	/// What taking the app's text input `input` changes.
	pub fn changes(&self, input: Option<&TextInput>) -> Changes {
		let ended = input.is_none() && self.is_composing();
		let old = self.field();
		let new = input.and_then(|input| input.field.as_ref());
		let forgets = self.forgets(input);
		let value = self.changes_value(input);
		let selection = old.map(|f| f.selection) != new.map(|f| f.selection);
		let caret = self.input.as_ref().map(|old| old.caret) != input.map(|new| new.caret);
		let geometry = match (old, new) {
			(Some(old), Some(new)) if old.id == new.id => {
				caret || old.frame != new.frame || (old.lines != new.lines && !keeps_lines(old, new))
			},
			_ => false,
		};
		Changes { text: ended || forgets || value, selection: forgets || selection, geometry }
	}

	/// Whether `input` shows another field or another value than the
	/// document's.
	fn changes_value(&self, input: Option<&TextInput>) -> bool {
		let new = input.and_then(|input| input.field.as_ref());
		self.field().map(|f| (f.id, &f.text)) != new.map(|f| (f.id, &f.text))
	}

	/// Takes the app's text input (`None`: text input off, which ends any
	/// composition). The typed text goes with the element it was typed in.
	/// A report of the same field and value without lines keeps the lines
	/// it had: the app lays the field out a frame after the caret moves
	/// (a program's composer redraws its suggestion away, its Markdown at
	/// the caret), meanwhile positions still have their places
	/// ([`Self::closest`], [`Self::caret_rect`]).
	pub fn set_input(&mut self, mut input: Option<TextInput>) {
		let forgets = self.forgets(input.as_ref());
		let ended = input.is_none() && self.is_composing();
		if forgets || ended || self.changes_value(input.as_ref()) {
			self.revision += 1;
		}
		if forgets {
			self.typed.clear();
		}
		if input.is_none() {
			self.marked.clear();
			self.marked_selection = (0, 0);
		}
		let old = self.input.take().and_then(|old| old.field);
		if let Some(new) = input.as_mut().and_then(|input| input.field.as_mut())
			&& let Some(old) = old.filter(|old| keeps_lines(old, new))
		{
			new.lines = old.lines;
		}
		self.input = input;
	}

	/// The keyboard's floating cursor began (`true`) or ended dragging the
	/// caret. `UIKit` moves the caret itself, to the position nearest the
	/// cursor at every step ([`Self::closest`]).
	pub const fn set_floating(&mut self, floating: bool) {
		self.floating = floating;
	}

	/// Whether taking `input` drops the typed text: text input goes off,
	/// focus moves to another element, a field shows instead or the input
	/// stops taking prose (a terminal's composer gave way to its cells).
	fn forgets(&self, input: Option<&TextInput>) -> bool {
		!self.typed.is_empty()
			&& input.is_none_or(|new| {
				!new.autocorrect
					|| new.field.is_some()
					|| self
						.input
						.as_ref()
						.is_none_or(|old| old.element != new.element)
			})
	}

	/// The input system typed (committed) `text` at the caret: without a
	/// field, in an input taking prose ([`Self::autocorrects`]: not a
	/// terminal's commands or a password), the document keeps it.
	pub fn typed(&mut self, text: &str) {
		if self.autocorrects() && self.field().is_none() && !text.is_empty() {
			self.typed.push_str(text);
			self.revision += 1;
		}
	}

	/// The input system deleted the character before the caret: without a
	/// field, the typed text's last.
	pub fn delete_typed(&mut self) {
		if self.field().is_none() && self.typed.pop().is_some() {
			self.revision += 1;
		}
	}

	/// Whether the document holds typed text.
	pub const fn has_typed(&self) -> bool {
		!self.typed.is_empty()
	}

	/// The app's text may have changed or its caret moved without the input
	/// system: the typed text no longer tells what is before the caret.
	pub fn forget_typed(&mut self) {
		if !self.typed.is_empty() {
			self.typed.clear();
			self.revision += 1;
		}
	}

	/// A contact (a finger or Apple Pencil) landed at `at`.
	pub const fn pressed(&mut self, at: DVec2) {
		let press = &mut self.press;
		if press.contacts == 0 {
			*press = Press { contacts: 0, start: at, moved: false };
		} else {
			press.moved = true;
		}
		press.contacts += 1;
	}

	/// Takes the app document's touch slop (points), which the window
	/// runtime pushes before it turns text input on and whenever it changes.
	pub const fn set_touch_slop(&mut self, slop: f64) {
		self.touch_slop = slop;
	}

	/// A contact moved to `at`: past the touch slop
	/// ([`Self::set_touch_slop`]) from where it landed, it pans.
	pub fn dragged(&mut self, at: DVec2) {
		let press = &mut self.press;
		let d = at - press.start;
		if press.contacts == 1 && d.length() > self.touch_slop {
			press.moved = true;
		}
	}

	/// A contact lifted (`canceled`: `UIKit` canceled it): how the contacts
	/// ended once the last one lifted. A tap or long press may have moved
	/// the app's caret, which the typed text then no longer is before
	/// ([`Self::forget_typed`]); pans, scrolls and pinches move none.
	pub const fn lifted(&mut self, canceled: bool) -> Lift {
		let press = &mut self.press;
		if press.contacts == 0 {
			return Lift::Moved;
		}
		press.contacts -= 1;
		match (press.contacts, press.moved, canceled) {
			(1.., ..) => {
				press.moved |= canceled;
				Lift::Down
			},
			(0, true, _) => Lift::Moved,
			(0, false, false) => Lift::Tap,
			(0, false, true) => Lift::Taken,
		}
	}

	/// Where the contacts down landed (the first of them).
	pub const fn press_start(&self) -> DVec2 {
		self.press.start
	}

	/// Replaces UTF-16 `start..end` of the document, inside the typed text,
	/// with `text` (autocorrection and its undo, dictation revising its
	/// words), the caret staying at the end: returns how many characters
	/// before the caret the app's text loses and what is typed after, which
	/// together put `text` and the typed text that followed the range there
	/// (what already reads so stays). `None` while composing, with a field,
	/// in an input not taking prose, or for a range outside the typed text.
	pub fn retype(&mut self, start: usize, end: usize, text: &str) -> Option<(usize, String)> {
		if !self.autocorrects() || self.is_composing() || self.field().is_some() {
			return None;
		}
		let app = utf16_len(APP_TEXT);
		let (start, end) = (start.min(end).checked_sub(app)?, start.max(end).checked_sub(app)?);
		if end > utf16_len(&self.typed) {
			return None;
		}
		let (from, to) = (utf16_to_byte(&self.typed, start), utf16_to_byte(&self.typed, end));
		let after = [text, &self.typed[to..]].concat();
		let old = &self.typed[from..];
		let same: usize = old
			.chars()
			.zip(after.chars())
			.take_while(|(a, b)| a == b)
			.map(|(a, _)| a.len_utf8())
			.sum();
		let gone = old[same..].chars().count();
		let typed = after[same..].to_owned();
		self.typed.truncate(from);
		self.typed.push_str(&after);
		self.revision += 1;
		Some((gone, typed))
	}

	/// Whether an IME composition is open.
	pub const fn is_composing(&self) -> bool {
		!self.marked.is_empty()
	}

	/// Replaces the marked text; `location` and `length` select inside it
	/// (UTF-16). Returns the selection as byte offsets into `text`.
	pub fn set_marked(&mut self, text: String, location: usize, length: usize) -> (usize, usize) {
		let len = utf16_len(&text);
		let start = location.min(len);
		let end = location.saturating_add(length).min(len);
		self.marked_selection = (start, end);
		let cursor = (utf16_to_byte(&text, start), utf16_to_byte(&text, end));
		if self.marked != text {
			self.marked = text;
			self.revision += 1;
		}
		cursor
	}

	/// Ends the composition, returning its marked text.
	pub fn take_marked(&mut self) -> String {
		self.marked_selection = (0, 0);
		if !self.marked.is_empty() {
			self.revision += 1;
		}
		std::mem::take(&mut self.marked)
	}

	/// The revision of the document's text: it counts every change to it,
	/// the input system's edits and the app's alike. The positions and
	/// ranges the view hands out carry it (`text::Stamp`), which tells one
	/// the input system kept across a change ([`Self::moved`]).
	pub const fn revision(&self) -> u64 {
		self.revision
	}

	/// The document's end: its length in UTF-16 units.
	pub fn end(&self) -> usize {
		self.parts().into_iter().map(utf16_len).sum()
	}

	/// UTF-16 position `at`, handed out at text revision `revision`, moved by
	/// `offset`: `None` past either end of the document.
	///
	/// A position from before the text last changed ([`Self::revision`]) is
	/// one the input system went on holding: the ranges of the corrections
	/// and dictation alternatives it underlined, which it moves by the
	/// length an edit before them changed and keeps whatever it gets (a nil
	/// range aborts the app in `_UITextChoiceAccelerationAssistant`). The
	/// text they were in may be gone or shorter: the app dropped what the
	/// input system typed ([`Self::forget_typed`]: Return sent it, focus
	/// moved), replaced the field's value (a picker took a typed command),
	/// or has yet to take its edit (a remote program's field). Moving one
	/// stays inside the document, a position past the end standing for the
	/// end. A current position keeps the strict ends, which the input
	/// system's walks over the text stop at.
	pub fn moved(&self, at: usize, offset: isize, revision: u64) -> Option<usize> {
		let end = self.end();
		if at > end || revision != self.revision {
			return Some(at.min(end).saturating_add_signed(offset).min(end));
		}
		at.checked_add_signed(offset).filter(|&moved| moved <= end)
	}

	/// The document's text between UTF-16 offsets `start` and `end`.
	pub fn text_in(&self, start: usize, end: usize) -> String {
		utf16_slice(&self.text(), start, end).to_owned()
	}

	/// The selection (UTF-16, ordered): the IME's inside the marked text
	/// while composing, else the field's (without one, the caret after the
	/// typed text).
	pub fn selection(&self) -> (usize, usize) {
		if self.is_composing() {
			let base = self.marked_start();
			return (base + self.marked_selection.0, base + self.marked_selection.1);
		}
		let Some(field) = self.field() else {
			let end = self.typed_end();
			return (end, end);
		};
		let (anchor, focus) = field.selection;
		let (a, b) = (to_utf16(&field.text, anchor), to_utf16(&field.text, focus));
		(a.min(b), a.max(b))
	}

	/// The marked text's range (UTF-16), while composing.
	pub fn marked_range(&self) -> Option<(usize, usize)> {
		let base = self.marked_start();
		self
			.is_composing()
			.then(|| (base, base + utf16_len(&self.marked)))
	}

	/// Moves the selection to UTF-16 `start..end`: inside the marked text
	/// while composing (returns `None`), else the field's, returned as the
	/// `(anchor, focus)` byte offsets the app moves its own to. `None`
	/// without a field.
	pub fn select(&mut self, start: usize, end: usize) -> Option<(usize, usize)> {
		if self.is_composing() {
			let (base, len) = (self.marked_start(), utf16_len(&self.marked));
			let clamp = |at: usize| at.saturating_sub(base).min(len);
			self.marked_selection = (clamp(start), clamp(end));
			return None;
		}
		let field = self.input.as_mut()?.field.as_mut()?;
		let bytes = (utf16_to_byte(&field.text, start), utf16_to_byte(&field.text, end));
		field.selection = bytes;
		Some(bytes)
	}

	/// Replaces UTF-16 `start..end` of the field's value with `text`,
	/// returning the byte range the app replaces; the caret lands after the
	/// text and the geometry waits for the app's next report. `None` while
	/// composing or without a field.
	pub fn replace(&mut self, start: usize, end: usize, text: &str) -> Option<(usize, usize)> {
		if self.is_composing() {
			return None;
		}
		let field = self.input.as_mut()?.field.as_mut()?;
		let (from, to) = (utf16_to_byte(&field.text, start), utf16_to_byte(&field.text, end));
		let (from, to) = (from.min(to), from.max(to));
		field.text.replace_range(from..to, text);
		field.selection = (from + text.len(), from + text.len());
		field.lines.clear();
		Some((from, to))
	}

	/// The caret's rect at UTF-16 position `at`.
	pub fn caret_rect(&self, at: usize) -> DRect {
		let caret = self.caret();
		let Some((field, lines)) = self.geometry() else {
			return caret;
		};
		let byte = utf16_to_byte(&field.text, at);
		let line = line_of(lines, byte);
		let rect = line.rect.as_drect();
		// UIKit can still ask about an interior position after the program
		// turns typed text into an indivisible label. Match the editor's
		// nearest edge in UTF-16 units, not bytes.
		// The lines may still be of longer text the app expected, so a stop
		// need not be a boundary in this one.
		let units = |from: usize, to: usize| utf16_len(field.text.get(from..to).unwrap_or_default());
		let i = line.stops.partition_point(|&(b, _)| b <= byte);
		let at = match (line.stops[..i].last(), line.stops.get(i)) {
			(Some(&(left, _)), Some(&(right, x)))
				if left < byte && units(left, byte) > units(byte, right) =>
			{
				x
			},
			(Some(&(_, x)), _) | (None, Some(&(_, x))) => x,
			(None, None) => inline_at(line, byte),
		};
		if line.vertical {
			DRect { x: rect.x, y: at, w: rect.w, h: caret.h.min(caret.w) }
		} else {
			DRect { x: at, y: rect.y, w: caret.w, h: rect.h }
		}
	}

	/// The rect of UTF-16 `start..end` on the line where it starts.
	pub fn first_rect(&self, start: usize, end: usize) -> DRect {
		let Some((field, lines)) = self.geometry() else {
			return self.caret();
		};
		let (from, to) = (utf16_to_byte(&field.text, start), utf16_to_byte(&field.text, end));
		if from >= to {
			return self.caret_rect(start);
		}
		let line = line_of(lines, from);
		span(line, from, to.min(end_of(line)))
	}

	/// The highlight of UTF-16 `start..end`: one rect per line it covers.
	pub fn highlights(&self, start: usize, end: usize) -> Vec<Highlight> {
		let Some((field, lines)) = self.geometry() else {
			let rect = self.caret();
			return vec![Highlight { rect, vertical: rect.w > rect.h, start: true, end: true }];
		};
		let (from, to) = (utf16_to_byte(&field.text, start), utf16_to_byte(&field.text, end));
		if from >= to {
			let vertical = line_of(lines, from).vertical;
			return vec![Highlight { rect: self.caret_rect(start), vertical, start: true, end: true }];
		}
		let mut rects: Vec<Highlight> = lines
			.iter()
			.filter(|line| start_of(line) < to && end_of(line) > from)
			.map(|line| Highlight {
				rect:     span(line, from.max(start_of(line)), to.min(end_of(line))),
				vertical: line.vertical,
				start:    false,
				end:      false,
			})
			.collect();
		if let Some(first) = rects.first_mut() {
			first.start = true;
		}
		if let Some(last) = rects.last_mut() {
			last.end = true;
		}
		rects
	}

	/// The UTF-16 position nearest `at`: the character edge nearest it on
	/// the line nearest it (the selection's end without geometry). While
	/// the floating cursor drags the caret ([`Self::set_floating`]) the
	/// point stays inside the field's box, so a drag past its edge reaches
	/// the lines scrolled out of view only as the field scrolls to the
	/// caret, never all of them at once.
	pub fn closest(&self, at: DVec2) -> usize {
		let Some((field, lines)) = self.geometry() else {
			return self.selection().1;
		};
		let at = if self.floating {
			let frame = field.frame.as_drect();
			at.clamp(frame.origin(), DVec2 { x: frame.right(), y: frame.bottom() })
		} else {
			at
		};
		let line = nearest_line(lines, at);
		let at = if line.vertical { at.y } else { at.x };
		let (byte, _) = line
			.stops
			.iter()
			.min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs()))
			.copied()
			.unwrap_or_default();
		to_utf16(&field.text, byte)
	}

	/// The UTF-16 range of the character under `at` on the line nearest it
	/// (the nearest character beside the line's ends; the selection without
	/// geometry).
	pub fn character_at(&self, at: DVec2) -> (usize, usize) {
		let Some((field, lines)) = self.geometry() else {
			return self.selection();
		};
		let line = nearest_line(lines, at);
		let at = if line.vertical { at.y } else { at.x };
		let stops = &line.stops;
		let index = stops
			.windows(2)
			.position(|pair| {
				let (a, b) = (pair[0].1, pair[1].1);
				a.min(b) <= at && at < a.max(b)
			})
			.or_else(|| {
				(!stops.is_empty() && (at - stops[0].1).abs() > (at - stops[stops.len() - 1].1).abs())
					.then(|| stops.len().saturating_sub(2))
			})
			.unwrap_or(0)
			.min(stops.len().saturating_sub(2));
		let start = stops.get(index).map_or_default(|stop| stop.0);
		let end = stops.get(index + 1).map_or(start, |stop| stop.0);
		(to_utf16(&field.text, start), to_utf16(&field.text, end))
	}

	/// The document's text: the field's value with the marked text over its
	/// selection while composing.
	fn text(&self) -> Cow<'_, str> {
		match self.parts() {
			["", before, "", ""] => Cow::Borrowed(before),
			parts => Cow::Owned(parts.concat()),
		}
	}

	/// The document in order: the field's text before the marked text, the
	/// marked text and the field's text after it, without a field
	/// [`APP_TEXT`], the typed text and the marked text.
	fn parts(&self) -> [&str; 4] {
		let marked = self.marked.as_str();
		let Some(field) = self.field() else {
			return [APP_TEXT, &self.typed, marked, ""];
		};
		if marked.is_empty() {
			return ["", &field.text, "", ""];
		}
		let (start, end) = ordered(field);
		["", &field.text[..start], marked, &field.text[end..]]
	}

	/// Where the marked text starts (UTF-16): the field's selection start,
	/// else the typed text's end.
	fn marked_start(&self) -> usize {
		self
			.field()
			.map_or_else(|| self.typed_end(), |field| to_utf16(&field.text, ordered(field).0))
	}

	/// Without a field, where the typed text ends (UTF-16): after
	/// [`APP_TEXT`] and the typed text, the caret unless composing.
	fn typed_end(&self) -> usize {
		utf16_len(APP_TEXT) + utf16_len(&self.typed)
	}

	/// The field and its lines, when positions have geometry: a field laid
	/// out and not composing.
	fn geometry(&self) -> Option<(&TextField, &[TextLine])> {
		let field = self.field().filter(|_| !self.is_composing())?;
		(!field.lines.is_empty()).then_some((field, field.lines.as_slice()))
	}
}

/// Whether the app's report `new` of field `old` keeps `old`'s lines: the
/// same field and value, reported without lines while the app has yet to
/// lay out what it redrew ([`Document::set_input`]).
fn keeps_lines(old: &TextField, new: &TextField) -> bool {
	new.lines.is_empty() && old.id == new.id && old.text == new.text
}

/// The field's selection, ordered and clamped to its value's character
/// boundaries.
fn ordered(field: &TextField) -> (usize, usize) {
	let (a, b) = field.selection;
	let floor = |at: usize| field.text.floor_char_boundary(at);
	(floor(a.min(b)), floor(a.max(b)))
}

/// Whether `rect` contains `at`.
fn contains(rect: DRect, at: DVec2) -> bool {
	at.x >= rect.x && at.y >= rect.y && at.x < rect.x + rect.w && at.y < rect.y + rect.h
}

/// The byte offset a line starts at.
fn start_of(line: &TextLine) -> usize {
	line.stops.first().map_or_default(|stop| stop.0)
}

/// The byte offset a line ends at.
fn end_of(line: &TextLine) -> usize {
	line.stops.last().map_or_default(|stop| stop.0)
}

/// The line byte `at` is on: the last starting at or before it (the end of
/// a soft-wrapped line is the next one's start). `lines` is not empty.
fn line_of(lines: &[TextLine], at: usize) -> &TextLine {
	lines
		.iter()
		.rev()
		.find(|line| start_of(line) <= at)
		.unwrap_or(&lines[0])
}

/// The line nearest the point along its block axis. `lines` is not empty.
fn nearest_line(lines: &[TextLine], at: DVec2) -> &TextLine {
	let distance = |line: &TextLine| {
		let rect = line.rect.as_drect();
		let (p, min, max) = if line.vertical {
			(at.x, rect.x, rect.right())
		} else {
			(at.y, rect.y, rect.bottom())
		};
		(min - p).max(p - max).max(0.0)
	};
	lines
		.iter()
		.min_by(|a, b| distance(a).total_cmp(&distance(b)))
		.unwrap_or(&lines[0])
}

/// The inline coordinate before the character at byte `at` on `line`.
fn inline_at(line: &TextLine, at: usize) -> f64 {
	line
		.stops
		.iter()
		.take_while(|stop| stop.0 <= at)
		.last()
		.or_else(|| line.stops.first())
		.map_or_else(
			|| {
				f64::from(if line.vertical {
					line.rect.y
				} else {
					line.rect.x
				})
			},
			|stop| stop.1,
		)
}

/// The box of bytes `from..to` on `line`.
fn span(line: &TextLine, from: usize, to: usize) -> DRect {
	let (a, b) = (inline_at(line, from), inline_at(line, to));
	let rect = line.rect.as_drect();
	if line.vertical {
		DRect { x: rect.x, y: a.min(b), w: rect.w, h: (b - a).abs() }
	} else {
		DRect { x: a.min(b), y: rect.y, w: (b - a).abs(), h: rect.h }
	}
}

/// `text`'s length in UTF-16 units.
pub fn utf16_len(text: &str) -> usize {
	text.chars().map(char::len_utf16).sum()
}

/// The UTF-16 offset of byte `at` of `text` (clamped to its length and
/// floored to a character boundary).
fn to_utf16(text: &str, at: usize) -> usize {
	utf16_len(&text[..text.floor_char_boundary(at)])
}

/// The part of `text` between UTF-16 offsets `start` and `end`.
fn utf16_slice(text: &str, start: usize, end: usize) -> &str {
	let from = utf16_to_byte(text, start);
	let to = utf16_to_byte(text, end.max(start));
	&text[from..to]
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A field showing `text` with selection `selection`, `lines` laid out
	/// as monospace 10 pt cells from x 100, each line 20 pt tall from y 50.
	fn field(text: &str, selection: (usize, usize), lines: &[(usize, usize)]) -> TextInput {
		let lines = lines
			.iter()
			.enumerate()
			.map(|(row, &(start, end))| {
				let x = |at: usize| 100.0 + 10.0 * text[start..at].chars().count() as f64;
				let mut stops: Vec<(usize, f64)> = text[start..end]
					.char_indices()
					.map(|(i, _)| (start + i, x(start + i)))
					.collect();
				stops.push((end, x(end)));
				let y = 50.0 + 20.0 * row as f64;
				TextLine {
					rect: DRect { x: 100.0, y, w: x(end) - 100.0, h: 20.0 }.as_rect(),
					vertical: false,
					stops,
				}
			})
			.collect();
		TextInput {
			caret:       DRect { x: 1.0, y: 2.0, w: 0.5, h: 18.0 }.as_rect(),
			element:     7,
			autocorrect: true,
			secret:      false,
			field:       Some(TextField {
				id: 7,
				live: false,
				frame: DRect { x: 90.0, y: 40.0, w: 300.0, h: 60.0 }.as_rect(),
				text: text.to_owned(),
				selection,
				lines,
			}),
		}
	}

	fn doc(input: TextInput) -> Document {
		let mut doc = Document::default();
		doc.set_input(Some(input));
		doc
	}

	#[test]
	fn positions_are_utf16_units_of_the_value() {
		let doc = doc(field("a😀b", (5, 6), &[(0, 6)]));
		assert_eq!(doc.end(), 4, "the emoji is a surrogate pair");
		assert_eq!(doc.selection(), (3, 4));
		assert_eq!(doc.text_in(1, 3), "😀");
	}

	#[test]
	fn marked_text_splices_in_over_the_selection() {
		let mut doc = doc(field("abcd", (3, 1), &[(0, 4)]));
		assert_eq!(doc.set_marked("かな".into(), 1, 1), (3, 6), "byte cursor inside the marked text");
		assert_eq!(doc.text_in(0, doc.end()), "aかなd");
		assert_eq!(doc.marked_range(), Some((1, 3)));
		assert_eq!(doc.selection(), (2, 3), "the IME's selection, after the field's text before it");
		assert_eq!(doc.select(0, 9), None, "selecting while composing stays in the marked text");
		assert_eq!(doc.selection(), (1, 3));
		assert_eq!(doc.replace(0, 1, "x"), None, "no range edits while composing");
		assert_eq!(doc.caret_rect(0), doc.caret(), "no geometry while composing");
		assert_eq!(doc.take_marked(), "かな");
		assert_eq!(doc.text_in(0, doc.end()), "abcd");
	}

	#[test]
	fn without_a_field_the_document_is_the_composition_at_the_caret() {
		let mut doc = Document::default();
		doc.set_input(Some(TextInput::default()));
		assert_eq!((doc.text_in(0, doc.end()).as_str(), doc.select(0, 0)), (APP_TEXT, None));
		assert_eq!(doc.selection(), (1, 1), "off the start, where UIKit stops a held delete");
		doc.set_marked("ni".into(), 2, 0);
		assert_eq!((doc.text_in(1, 3).as_str(), doc.marked_range()), ("ni", Some((1, 3))));
		assert_eq!(doc.closest(DVec2 { x: 500.0, y: 500.0 }), 3, "the selection's end");
		assert_eq!(doc.caret().w, 1.0, "a caret is at least a point wide");
	}

	/// Text input in element `element` without a field (a terminal's
	/// composer when `prose`, its cells otherwise).
	fn fieldless(element: u64, prose: bool) -> TextInput {
		TextInput { element, autocorrect: prose, ..TextInput::default() }
	}

	#[test]
	fn without_a_field_prose_shows_what_the_input_system_typed() {
		let mut doc = doc(fieldless(3, true));
		doc.typed("I sa");
		doc.delete_typed();
		doc.typed("aw teh");
		assert_eq!(doc.text_in(0, doc.end()), " I saw teh", "after the app's text");
		assert_eq!(doc.selection(), (10, 10), "the caret after it");
		assert_eq!(doc.retype(7, 10, "the"), Some((2, "he".into())), "autocorrection keeps the t");
		assert_eq!(doc.text_in(1, doc.end()), "I saw the");
		assert_eq!(doc.retype(10, 10, " cat"), Some((0, " cat".into())), "dictation at the caret");
		assert_eq!(doc.retype(7, 10, "teh"), Some((6, "eh cat".into())), "undoing the correction");
		assert_eq!(doc.text_in(1, doc.end()), "I saw teh cat");
		assert_eq!(doc.selection(), (14, 14), "the caret stays at the end");
		assert_eq!(doc.retype(3, 6, "saw"), Some((0, String::new())), "no change, nothing sent");
		assert_eq!(doc.retype(13, 15, "x"), None, "a range past the caret");
		assert_eq!(doc.retype(0, 2, "x"), None, "a range into the app's own text");
		assert_eq!(doc.retype(7, 10, "the"), Some((6, "he cat".into())));
		doc.set_marked("ca".into(), 2, 0);
		assert_eq!(doc.text_in(1, doc.end()), "I saw the catca", "the composition after it");
		assert_eq!(doc.marked_range(), Some((14, 16)));
		assert_eq!(doc.retype(11, 14, "dog"), None, "no range edits while composing");
		doc.take_marked();
		assert!(!doc.changes(Some(&fieldless(3, true))).text, "the same composer keeps it");
		assert!(doc.changes(Some(&fieldless(4, true))).text, "focus moving drops it");
		doc.set_input(Some(fieldless(3, false)));
		assert_eq!(doc.end(), 1, "the composer gave way to the cells");
		doc.typed("ls");
		assert_eq!(doc.end(), 1, "a terminal's commands are not kept");
		assert_eq!(doc.retype(1, 1, "ls"), None);
		doc.delete_typed();
		assert_eq!(doc.selection(), (1, 1), "a held delete never reaches the start");
	}

	#[test]
	fn forgetting_the_typed_text_leaves_the_caret_alone() {
		let mut composer = doc(fieldless(3, true));
		composer.typed("hello");
		assert!(composer.has_typed());
		composer.forget_typed();
		assert_eq!((composer.end(), composer.selection()), (1, (1, 1)));
		let mut with_field = doc(field("ab", (2, 2), &[]));
		with_field.typed("c");
		assert_eq!(with_field.text_in(0, with_field.end()), "ab", "a field's value is the app's");
	}

	#[test]
	fn positions_past_a_forgotten_text_move_inside_the_document() {
		let mut composer = doc(fieldless(3, true));
		composer.typed("teh cat sat");
		let underlined = (9, 12);
		let held = composer.revision();
		assert_eq!(composer.moved(11, 1, held), Some(12), "inside: moves");
		assert_eq!(composer.moved(12, 1, held), None, "past the end");
		assert_eq!(composer.moved(1, -2, held), None, "before the start");
		composer.forget_typed();
		composer.typed("ok");
		assert_eq!(composer.end(), 3);
		for offset in [-1, 0, 2] {
			let start = composer.moved(underlined.0, offset, held);
			let end = composer.moved(underlined.1, offset, held);
			assert!(
				start.zip(end).is_some_and(|(s, e)| s <= e && e <= 3),
				"an underline over the forgotten text moved by {offset}: {start:?}..{end:?}"
			);
		}
		assert_eq!(composer.moved(3, 1, composer.revision()), None, "the end is still the end");
	}

	#[test]
	fn positions_kept_across_a_text_change_move_inside_the_document() {
		// The keyboard underlined "switch" in a composer's "/switch"; then
		// the app took the command (a picker opened) and left "/sw".
		let mut composer = doc(field("/switch", (7, 7), &[]));
		let held = composer.revision();
		let underlined = (1, 7);
		composer.set_input(Some(field("/sw", (3, 3), &[])));
		assert_ne!(composer.revision(), held, "the app changed the text");
		assert_eq!(composer.end(), 3);
		// Dictation put two words before it: the underline moves by their
		// length, past the end of the text the app shows.
		for offset in [-4, 0, 4, 9] {
			let start = composer.moved(underlined.0, offset, held);
			let end = composer.moved(underlined.1, offset, held);
			assert!(
				start.zip(end).is_some_and(|(s, e)| s <= e && e <= 3),
				"the underline moved by {offset}: {start:?}..{end:?}"
			);
		}
		// Positions of the text as it is keep the document's ends.
		let now = composer.revision();
		assert_eq!(composer.moved(2, 1, now), Some(3));
		assert_eq!(composer.moved(3, 1, now), None, "past the end");
		assert_eq!(composer.moved(0, -1, now), None, "before the start");
		// A report of the same text changes no revision.
		composer.set_input(Some(field("/sw", (1, 1), &[])));
		assert_eq!(composer.revision(), now, "a caret move is no text change");
	}

	#[test]
	fn turning_text_input_off_ends_the_composition() {
		let mut doc = doc(field("ab", (2, 2), &[]));
		doc.set_marked("x".into(), 1, 0);
		assert_eq!(doc.changes(None), Changes { text: true, selection: true, geometry: false });
		doc.set_input(None);
		assert!(!doc.is_composing() && !doc.is_on());
	}

	#[test]
	fn reports_tell_text_changes_from_selection_moves() {
		let doc = doc(field("ab", (0, 0), &[]));
		assert_eq!(doc.changes(Some(&field("ab", (1, 1), &[]))), Changes {
			selection: true,
			..Changes::default()
		});
		assert_eq!(doc.changes(Some(&field("abc", (0, 0), &[]))), Changes {
			text: true,
			..Changes::default()
		});
		let mut other = field("ab", (0, 0), &[]);
		other.field.as_mut().unwrap().id = 8;
		assert!(doc.changes(Some(&other)).text, "another field is another document");
	}

	#[test]
	fn the_fields_geometry_moving_is_no_selection_change() {
		let doc = doc(field("ab", (1, 1), &[(0, 2)]));
		let relaid = Changes { geometry: true, ..Changes::default() };
		let wrapped = field("ab", (1, 1), &[(0, 1), (1, 2)]);
		assert_eq!(doc.changes(Some(&wrapped)), relaid);
		let mut moved = field("ab", (1, 1), &[(0, 2)]);
		moved.field.as_mut().unwrap().frame.y += 30.0;
		assert_eq!(doc.changes(Some(&moved)), relaid);
		let mut caret = field("ab", (1, 1), &[(0, 2)]);
		caret.caret.y += 20.0;
		assert_eq!(doc.changes(Some(&caret)), relaid, "the caret stands in for missing lines");
		// What typing a letter ends in a frame later: the lines and the caret
		// of the text the input system already has.
		let mut typed = Document::default();
		typed.set_input(Some(field("abc", (3, 3), &[])));
		let mut laid = field("abc", (3, 3), &[(0, 3)]);
		laid.caret.x += 8.0;
		assert_eq!(typed.changes(Some(&laid)), relaid, "nothing the keyboard did not do itself");
		let same = field("ab", (1, 1), &[(0, 2)]);
		assert_eq!(doc.changes(Some(&same)), Changes::default());
		let mut composer = Document::default();
		composer.set_input(Some(fieldless(3, true)));
		let mut moved = fieldless(3, true);
		moved.caret.x += 10.0;
		assert_eq!(composer.changes(Some(&moved)), Changes::default(), "no field, no geometry");
	}

	#[test]
	fn only_a_tap_or_long_press_may_move_the_caret() {
		let mut doc = Document::default();
		doc.set_touch_slop(10.0);
		let at = |x: f64, y: f64| DVec2 { x, y };
		doc.pressed(at(100.0, 100.0));
		doc.dragged(at(106.0, 107.0));
		assert_eq!(doc.lifted(false), Lift::Tap, "a finger's jitter is still a tap");
		doc.pressed(at(100.0, 100.0));
		doc.dragged(at(100.0, 140.0));
		doc.dragged(at(100.0, 100.0));
		assert_eq!(doc.lifted(false), Lift::Moved, "a pan, even one that came back");
		doc.pressed(at(100.0, 100.0));
		doc.pressed(at(200.0, 100.0));
		assert_eq!(doc.lifted(false), Lift::Down);
		assert_eq!(doc.lifted(false), Lift::Moved, "a pinch");
		doc.pressed(at(10.0, 20.0));
		assert_eq!(doc.press_start(), at(10.0, 20.0));
		assert_eq!(doc.lifted(true), Lift::Taken, "a recognizer took the tap");
		doc.pressed(at(10.0, 20.0));
		doc.dragged(at(10.0, 90.0));
		assert_eq!(doc.lifted(true), Lift::Moved);
		assert_eq!(doc.lifted(false), Lift::Moved, "a lift without a contact down");
	}

	#[test]
	fn range_edits_answer_the_bytes_the_app_replaces() {
		let mut doc = doc(field("hé wörld", (0, 0), &[(0, 10)]));
		assert_eq!(doc.select(3, 8), Some((4, 10)));
		assert_eq!(doc.selection(), (3, 8));
		assert_eq!(doc.replace(1, 2, ""), Some((1, 3)), "scratching é out");
		assert_eq!(doc.text_in(0, doc.end()), "h wörld");
		assert_eq!(doc.selection(), (1, 1), "the caret lands where the text went");
		assert_eq!(doc.caret_rect(1), doc.caret(), "geometry waits for the app");
	}

	#[test]
	fn geometry_follows_the_character_stops() {
		// "hello world" soft-wrapped after "hello ", then a hard break.
		let text = "hello world\nok";
		let doc = doc(field(text, (0, 0), &[(0, 6), (6, 11), (12, 14)]));
		let caret = doc.caret_rect(6);
		assert_eq!((caret.x, caret.y), (100.0, 70.0), "a wrap's edge belongs to the next line");
		assert_eq!(doc.caret_rect(11).x, 150.0, "the end of a line before its break");
		assert_eq!(doc.first_rect(4, 9), DRect { x: 140.0, y: 50.0, w: 20.0, h: 20.0 });
		let rects = doc.highlights(4, 13);
		assert_eq!(rects.len(), 3);
		assert_eq!(rects[0], Highlight {
			rect:     DRect { x: 140.0, y: 50.0, w: 20.0, h: 20.0 },
			vertical: false,
			start:    true,
			end:      false,
		});
		assert_eq!(rects[1].rect, DRect { x: 100.0, y: 70.0, w: 50.0, h: 20.0 });
		assert_eq!((rects[2].rect.w, rects[2].end), (10.0, true));
	}

	#[test]
	fn a_caret_inside_a_reference_uses_the_nearer_edge_in_utf16() {
		let query = "\u{f41b} #200\nsee #200";
		let mut doc = doc(field(query, (query.len(), query.len()), &[]));
		let (old_caret, _) = doc.selection();
		let text = "\u{f41b} #200\nsee \u{f41b} #200";
		let start = text.rfind('\u{f41b}').unwrap();
		let nl = text.find('\n').unwrap();
		let mut input = field(text, (text.len(), text.len()), &[(0, nl), (nl + 1, text.len())]);
		let line = &mut input.field.as_mut().unwrap().lines[1];
		line.stops.retain(|&(b, _)| b <= start || b == text.len());
		doc.set_input(Some(input));
		let end = doc.end();
		assert_eq!(doc.selection(), (end, end));
		assert_eq!(doc.caret_rect(old_caret), doc.caret_rect(end), "position held across Tab");
		assert_eq!(doc.caret_rect(end - 3), doc.caret_rect(end - 6), "tie before 2");
		assert_eq!(doc.closest(DVec2 { x: 180.0, y: 75.0 }), end);
	}

	#[test]
	fn a_caret_moved_ahead_of_the_apps_layout_keeps_its_lines() {
		// The keyboard's trackpad drags the caret of a program's composer
		// from the end of "hello world": each step selects the position
		// nearest the floating cursor (`closestPositionToPoint:`), and the
		// app answers with the caret there and no lines (the composer
		// redraws, its suggestion gone, and lays out on its next frame) and
		// its caret box where the program last drew it (`field` puts it at
		// x 1).
		let mut doc = doc(field("hello world", (11, 11), &[(0, 11)]));
		let step = |doc: &mut Document, x: f64| {
			let at = doc.closest(DVec2 { x, y: 60.0 });
			doc.select(at, at);
			doc.set_input(Some(field("hello world", (at, at), &[])));
			at
		};
		assert_eq!(step(&mut doc, 160.0), 6);
		assert_eq!(step(&mut doc, 130.0), 3, "the next step still finds its place");
		assert_eq!(doc.caret_rect(3).x, 130.0, "the caret shows there, not at the app's box");
		// The drag ends; the app's next frame lays the text out again.
		doc.set_input(Some(field("hello world", (3, 3), &[(0, 11)])));
		assert_eq!((doc.selection(), doc.caret_rect(3).x), ((3, 3), 130.0));
		// Other text has other lines: none until the app lays it out.
		doc.set_input(Some(field("hello", (3, 3), &[])));
		assert_eq!(doc.caret_rect(3).x, 1.0);
	}

	#[test]
	fn the_floating_cursor_stops_at_the_fields_edge() {
		// Five lines from y 50, the field's box (y 40 to 100) showing the
		// first three: a long drag down lands on the last one it shows.
		let mut doc = doc(field("a\nb\nc\nd\ne", (0, 0), &[(0, 1), (2, 3), (4, 5), (6, 7), (8, 9)]));
		doc.set_floating(true);
		assert_eq!(doc.closest(DVec2 { x: 104.0, y: 260.0 }), 4);
		assert_eq!(doc.closest(DVec2 { x: 104.0, y: -140.0 }), 0);
		doc.set_floating(false);
		assert_eq!(doc.closest(DVec2 { x: 104.0, y: 260.0 }), 8);
	}

	#[test]
	fn points_find_the_nearest_edge_and_the_character_under_them() {
		let doc = doc(field("hello world\nok", (0, 0), &[(0, 6), (6, 11), (12, 14)]));
		assert_eq!(doc.closest(DVec2 { x: 114.0, y: 55.0 }), 1, "nearer the edge after h");
		assert_eq!(doc.closest(DVec2 { x: 116.0, y: 55.0 }), 2);
		assert_eq!(doc.closest(DVec2 { x: 0.0, y: 75.0 }), 6, "left of the second line");
		assert_eq!(doc.closest(DVec2 { x: 999.0, y: 999.0 }), 14, "below the last line's end");
		assert_eq!(doc.character_at(DVec2 { x: 125.0, y: 75.0 }), (8, 9), "the r");
		assert_eq!(doc.character_at(DVec2 { x: 999.0, y: 95.0 }), (13, 14), "the last character");
		assert_eq!(doc.character_at(DVec2 { x: 0.0, y: 55.0 }), (0, 1));
	}

	#[test]
	fn writing_goes_to_the_field_only_inside_its_frame() {
		let doc = doc(field("ab", (0, 0), &[]));
		assert!(doc.writes_at(DVec2 { x: 90.0, y: 40.0 }));
		assert!(!doc.writes_at(DVec2 { x: 390.0, y: 60.0 }), "the right edge is outside");
		assert!(!Document::default().writes_at(DVec2 { x: 95.0, y: 45.0 }), "no field");
	}
}

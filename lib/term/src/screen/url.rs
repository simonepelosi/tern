//! URLs under a cell: OSC 8 hyperlinks and plain-text URLs spanning wrapped
//! rows.
//!
//! A URL is one of the configured schemes followed by `://` and URL
//! characters. The
//! scan may continue onto the following rows — wrapped rows always, hard line
//! breaks unless `url_excluded_characters` contains a newline, which is how
//! mail clients' hard-wrapped URLs stay clickable — and the line breaks are
//! not part of the returned text. Trailing punctuation that cannot be part of
//! a URL is trimmed (`http://moo.com.` gives `http://moo.com`), and a URL
//! wrapped in brackets stops at the matching closing one.
//!
//! Beyond kitty, two shapes written without a scheme are URLs too, opened as
//! `http://`: a `www.` host at a word start (as chat markdown links it) and
//! `localhost` or `127.0.0.1` followed by a port.

use std::borrow::Cow;

use super::{
	Screen,
	selection::{Point, Selection, SelectionMode},
};
use crate::cell::{Cell, Width};

/// The shortest run of characters a URL needs, and the shortest row that can
/// hold one.
const MIN_URL_LEN: usize = 5;

/// How many rows a URL may be continued onto.
const MAX_WRAPPED_ROWS: usize = 20;

/// The scheme a URL written without one opens with.
const BARE_SCHEME: &str = "http://";

/// What a URL written without a scheme starts with, at a word start: a
/// `www.` host, or a local host and the `:` of its port.
const BARE_PREFIXES: [&str; 3] = ["www.", "localhost:", "127.0.0.1:"];

/// The URL under a cell ([`Screen::url_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellUrl {
	/// The URL.
	pub url:       String,
	/// It came from an OSC 8 hyperlink, whose text need not show where it
	/// goes (kitty's `allow_hyperlinks ask` confirms these); else it was
	/// detected in the cells' text.
	pub hyperlink: bool,
}

/// One row a URL scan reads: the stored cells (a history row keeps no trailing
/// blanks) plus the grid width, so a column past the stored cells reads as an
/// erased cell, as kitty's fixed-width lines do.
#[derive(Clone, Copy)]
struct Row<'a> {
	/// The row's cells.
	cells:   &'a [Cell],
	/// Grid columns.
	cols:    usize,
	/// Whether the row's text continues on the next one.
	wrapped: bool,
}

impl Row<'_> {
	/// The character at `col`; an erased cell past the stored ones.
	fn ch(&self, col: usize) -> char {
		self.cells.get(col).map_or_default(|cell| cell.ch())
	}

	/// Whether `col` is the second column of a wide character.
	fn is_spacer(&self, col: usize) -> bool {
		self
			.cells
			.get(col)
			.is_some_and(|cell| cell.width() == Width::Spacer)
	}

	/// The column after the character at `col` (a wide character's second
	/// column is not a character of its own).
	fn next(&self, col: usize) -> usize {
		if self
			.cells
			.get(col)
			.is_some_and(|cell| cell.width() == Width::Wide)
			&& self.is_spacer(col + 1)
		{
			col + 2
		} else {
			col + 1
		}
	}

	/// The column of the character before `col`, or `cols` when there is none.
	fn prev(&self, col: usize) -> usize {
		if col == 0 {
			return self.cols;
		}
		let mut col = col - 1;
		if col > 0 && self.is_spacer(col) {
			col -= 1;
		}
		col
	}

	/// The column of the `n`-th character before `col`, or `cols` past the
	/// row's start.
	fn prev_nth(&self, col: usize, n: usize) -> usize {
		let mut col = col;
		for _ in 0..n {
			col = self.prev(col);
			if col >= self.cols {
				return self.cols;
			}
		}
		col
	}

	/// The column of the first character at or after `from` equal to `ch`, or
	/// `cols` when there is none.
	fn find(&self, from: usize, ch: char) -> usize {
		let mut col = from;
		while col < self.cols {
			if self.ch(col) == ch {
				return col;
			}
			col = self.next(col);
		}
		self.cols
	}
}

/// Where a URL scan ended: its first and last column and the last row it
/// reaches.
struct UrlSpan {
	/// Column the URL starts at on the first row.
	start:  usize,
	/// Column the URL ends at (inclusive) on the last row.
	end:    usize,
	/// Range row the URL ends on.
	last_y: i64,
}

impl Screen {
	/// The URL under the visible cell (row, column): the URL of the OSC 8
	/// hyperlink the cell carries, else the plain-text URL detected around it.
	/// `None` when the cell holds no URL.
	///
	/// URLs are detected whether or not `detect_urls` is set — kitty keeps
	/// them clickable — so an embedder that only wants to highlight them when
	/// configured checks [`detect_urls`](Self::detect_urls).
	#[must_use]
	pub fn url_at(&self, row: u16, col: u16) -> Option<CellUrl> {
		if usize::from(row) >= self.rows {
			return None;
		}
		self.url_at_range(self.range_row(usize::from(row)), col)
	}

	/// Range-row counterpart of [`Screen::url_at`].
	#[must_use]
	pub fn url_at_range(&self, row: i64, col: u16) -> Option<CellUrl> {
		let mut x = usize::from(col);
		let min = if self.alt_screen() {
			0
		} else {
			-(self.scroll.history.len() as i64)
		};
		let max = (self.rows as i64).saturating_sub(1);
		if row < min || row > max || x >= self.cols {
			return None;
		}
		let cells = &self.line_at_range(row)?.cells();
		if x > 0
			&& cells
				.get(x)
				.is_some_and(|cell| cell.width() == Width::Spacer)
		{
			x -= 1;
		}
		let link = cells.get(x).map_or_default(|cell| cell.link());
		if link != 0
			&& let Some(url) = self.hyperlink(link)
		{
			return Some(CellUrl { url: url.to_owned(), hyperlink: true });
		}
		let (selection, bare) = self.url_selection_at(row, x)?;
		let text = self.text_for_range(selection, false, false).concat();
		let url = if bare {
			format!("{BARE_SCHEME}{text}")
		} else {
			text
		};
		Some(CellUrl { url, hyperlink: false })
	}

	/// The URL the selection is, when its text is exactly one: whitespace
	/// around it and the trailing punctuation a detected URL loses aside, a
	/// configured scheme, `://` and URL characters, or a URL written without
	/// a scheme (given `http://`). Rows count as one URL only where the
	/// terminal wrapped them; a rectangle selection is never one.
	#[must_use]
	pub fn selection_url(&self) -> Option<String> {
		let selection = self.selection.range().filter(|s| !s.rectangle)?;
		self.url_of(&self.text_for_range(selection, true, false).concat())
	}

	/// The URL `text` is, by the rules of
	/// [`selection_url`](Self::selection_url): for text selected outside the
	/// cells.
	#[must_use]
	pub fn url_of(&self, text: &str) -> Option<String> {
		let text = text.trim().trim_end_matches(Self::can_strip_from_url_end);
		if text.is_empty()
			|| !text
				.chars()
				.all(|ch| !ch.is_whitespace() && self.hostname_char(ch))
		{
			return None;
		}
		if let Some((scheme, rest)) = text.split_once("://") {
			return (!rest.is_empty() && self.config.url_prefixes.iter().any(|p| p == scheme))
				.then(|| text.to_owned());
		}
		is_bare_url(text).then(|| format!("{BARE_SCHEME}{text}"))
	}

	/// The first and last cell of the plain-text URL containing `p`, for a
	/// word selection to take whole; `None` off a URL or outside the
	/// kept lines.
	pub(super) fn url_range_at(&self, p: Point) -> Option<(Point, Point)> {
		let y = p.line.wrapping_sub(self.scroll.pushed).cast_signed();
		let min = if self.alt_screen() {
			0
		} else {
			-(self.scroll.history.len() as i64)
		};
		let max = (self.rows as i64).saturating_sub(1);
		if y < min || y > max {
			return None;
		}
		let (selection, _) = self.url_selection_at(y, p.col)?;
		Some((selection.start, selection.end))
	}

	/// The cells of the plain-text URL containing range cell (`y`, `x`),
	/// and whether it is written without a scheme.
	fn url_selection_at(&self, y: i64, x: usize) -> Option<(Selection, bool)> {
		let x = if x > 0 && self.row(y)?.is_spacer(x) {
			x - 1
		} else {
			x
		};
		let select = |span: UrlSpan| {
			let start = Point { line: self.abs_of_range(y), col: span.start };
			Selection {
				start,
				end: Point { line: self.abs_of_range(span.last_y), col: span.end },
				anchor: start,
				mode: SelectionMode::Char,
				rectangle: false,
			}
		};
		if let Some(span) = self.detect_url(y, x) {
			return Some((select(span), false));
		}
		let selection = select(self.detect_bare_url(y, x)?);
		is_bare_url(&self.text_for_range(selection, false, false).concat())
			.then_some((selection, true))
	}

	/// Whether URLs are detected under the mouse (`detect_urls`).
	#[must_use]
	pub const fn detect_urls(&self) -> bool {
		self.config.detect_urls
	}

	/// One range row of the scan (see [`Row`]).
	fn row(&self, y: i64) -> Option<Row<'_>> {
		if self.alt_screen() && y < 0 {
			return None;
		}
		let line = self.line_at_range(y)?;
		Some(Row { cells: line.cells(), cols: self.cols, wrapped: line.wrapped })
	}

	/// Whether `ch` may not appear in a URL (`url_excluded_characters`).
	fn url_excluded(&self, ch: char) -> bool {
		self.config.url_excluded_characters.contains(ch)
	}

	/// Whether `ch` is legal in a URL, whatwg's URL code points.
	fn url_legal(ch: char) -> bool {
		if (ch as u32) < 0xa0 {
			return matches!(
				ch,
				'!' | '$'
					| '&'
					| '\''
					| '/'
					| ':'
					| ';'
					| '@'
					| '_'
					| '~'
					| '('
					| ')'
					| '*'
					| '+'
					| ','
					| '-'
					| '.'
					| '='
					| '?'
					| '%'
					| '#'
			) || ch.is_ascii_alphanumeric();
		}
		let cp = ch as u32;
		// Surrogates, code points outside Unicode and noncharacters are
		// rejected; everything else is legal.
		!(cp > 0x10_fffd
			|| (0xd800..=0xdfff).contains(&cp)
			|| (0xfdd0..=0xfdef).contains(&cp)
			|| cp & 0xffff >= 0xfffe)
	}

	/// Whether `ch` may appear in a URL.
	fn url_char(&self, ch: char) -> bool {
		Self::url_legal(ch) && !self.url_excluded(ch)
	}

	/// Whether `ch` may appear in the hostname part of a URL (IPv6 literals
	/// keep their brackets).
	fn hostname_char(&self, ch: char) -> bool {
		ch == '[' || ch == ']' || self.url_char(ch)
	}

	/// Whether trailing `ch` is punctuation to trim from a detected URL.
	/// Unicode punctuation is approximated by the ASCII punctuation class
	/// plus the punctuation blocks; the characters that are meaningful at the
	/// end of a URL are kept.
	const fn can_strip_from_url_end(ch: char) -> bool {
		is_punctuation(ch) && !matches!(ch, '/' | '&' | '-' | ')' | ']' | '}' | '*')
	}

	/// The URL containing the cell at (`y`, `x`), scanned row by row.
	fn detect_url(&self, y: i64, x: usize) -> Option<UrlSpan> {
		let row = self.row(y)?;
		let start = self.url_start_at(&row, x);
		if start >= row.cols {
			return None;
		}
		let next_starts = self
			.row(y + 1)
			.is_some_and(|next| self.row_starts_with_url_chars(&next, true));
		let sentinel = Self::url_sentinel(&row, start);
		let last_hostname = Self::last_hostname_char_pos(&row, start);
		let end =
			self.url_end_at(&row, x, true, sentinel, next_starts, x <= last_hostname, last_hostname);
		if end <= start {
			return None;
		}
		Some(self.extend_url(y, &row, start, end, sentinel, last_hostname))
	}

	/// The run of URL characters containing the cell at (`y`, `x`) from where
	/// it starts like a URL written without a scheme ([`BARE_PREFIXES`]); the
	/// caller checks what it holds ([`is_bare_url`]).
	fn detect_bare_url(&self, y: i64, x: usize) -> Option<UrlSpan> {
		let row = self.row(y)?;
		if x >= row.cols || row.cols <= MIN_URL_LEN + 3 {
			return None;
		}
		let start = self.bare_url_start_at(y, &row, x)?;
		let sentinel = Self::url_sentinel(&row, start);
		if sentinel != '\0' && (start..=x).any(|col| row.ch(col) == sentinel) {
			return None;
		}
		let next_starts = self
			.row(y + 1)
			.is_some_and(|next| self.row_starts_with_url_chars(&next, false));
		// No hostname column: an IPv6 literal's brackets need a scheme.
		let end = self.url_end_at(&row, x, true, sentinel, next_starts, false, 0);
		if end < x {
			return None;
		}
		Some(self.extend_url(y, &row, start, end, sentinel, 0))
	}

	/// The column a URL written without a scheme and containing `x` starts
	/// at: the first word start in the URL characters up to `x` that one of
	/// [`BARE_PREFIXES`] follows.
	fn bare_url_start_at(&self, y: i64, row: &Row<'_>, x: usize) -> Option<usize> {
		if !self.url_char(row.ch(x)) {
			return None;
		}
		let mut run = x;
		loop {
			let prev = row.prev(run);
			if prev >= row.cols || !self.url_char(row.ch(prev)) {
				break;
			}
			run = prev;
		}
		let mut col = run;
		while col <= x {
			let before = if col > 0 {
				row.ch(row.prev(col))
			} else {
				// The end of the row this one continues.
				self
					.row(y - 1)
					.filter(|above| above.wrapped)
					.map_or('\0', |above| above.ch(above.prev(above.cols)))
			};
			if starts_word(before)
				&& BARE_PREFIXES
					.iter()
					.any(|prefix| Self::row_has_text_at(row, col, prefix))
			{
				return Some(col);
			}
			col = row.next(col);
		}
		None
	}

	/// Whether the row's characters from `col` on spell `text`.
	fn row_has_text_at(row: &Row<'_>, col: usize, text: &str) -> bool {
		let mut col = col;
		text.chars().all(|expected| {
			let matched = col < row.cols && row.ch(col) == expected;
			col = row.next(col);
			matched
		})
	}

	/// The column a URL containing `x` starts at, or `cols` when `x` is not in
	/// one.
	fn url_start_at(&self, row: &Row<'_>, x: usize) -> usize {
		if x >= row.cols || row.cols <= MIN_URL_LEN + 3 {
			return row.cols;
		}
		let max_prefix_len = self
			.config
			.url_prefixes
			.iter()
			.map(|prefix| prefix.chars().count())
			.max()
			.unwrap_or(0);
		// First a "://" just after the cursor, then one anywhere before it.
		let ahead = self.find_colon_slash(row, x + max_prefix_len + 3, x.saturating_sub(2));
		if ahead != 0
			&& self.has_url_beyond_colon_slash(row, ahead)
			&& let Some(start) = self.url_prefix_at(row, ahead)
			&& start <= x
		{
			return start;
		}
		let colon = self.find_colon_slash(row, x, 0);
		if colon == 0
			|| row.cols < colon + MIN_URL_LEN + 3
			|| !self.has_url_beyond_colon_slash(row, colon)
		{
			return row.cols;
		}
		self.url_prefix_at(row, colon).unwrap_or(row.cols)
	}

	/// The column of the `:` of the `://` at or before `x`, or 0 when there is
	/// none; every character walked over must be a hostname character.
	fn find_colon_slash(&self, row: &Row<'_>, x: usize, limit: usize) -> usize {
		#[derive(Clone, Copy, PartialEq, Eq)]
		enum State {
			Any,
			FirstSlash,
			SecondSlash,
		}
		let limit = limit.max(2);
		let mut pos = x.min(row.cols.saturating_sub(1));
		if pos < limit {
			return 0;
		}
		let nth = |n: usize| (0..n).fold(pos, |at, _| row.next(at));
		let mut state = if row.ch(pos) == ':' && row.ch(nth(1)) == '/' && row.ch(nth(2)) == '/' {
			State::SecondSlash
		} else if row.ch(pos) == '/' && row.ch(nth(1)) == '/' {
			State::FirstSlash
		} else {
			State::Any
		};
		loop {
			if !self.hostname_char(row.ch(pos)) {
				return 0;
			}
			state = match state {
				State::Any if row.ch(pos) == '/' => State::FirstSlash,
				State::FirstSlash if row.ch(pos) == '/' => State::SecondSlash,
				State::SecondSlash if row.ch(pos) == ':' => return pos,
				State::SecondSlash if row.ch(pos) == '/' => State::SecondSlash,
				_ => State::Any,
			};
			let prev = row.prev(pos);
			if prev >= row.cols || prev < limit {
				return 0;
			}
			pos = prev;
		}
	}

	/// Whether enough URL follows the `:` at `pos` for the `://` to be one.
	fn has_url_beyond_colon_slash(&self, row: &Row<'_>, pos: usize) -> bool {
		let mut pos = pos;
		let mut slashes = 0;
		let mut count = 0;
		loop {
			pos = row.next(pos);
			if pos >= row.cols || count >= MIN_URL_LEN + 2 {
				return true;
			}
			count += 1;
			let ch = row.ch(pos);
			if slashes < 3 {
				if !self.hostname_char(ch) {
					return false;
				}
				if ch == '/' {
					slashes += 1;
				}
			} else if !self.url_char(ch) {
				return false;
			}
		}
	}

	/// The column a configured URL scheme starts at, ending just before `at`.
	fn url_prefix_at(&self, row: &Row<'_>, at: usize) -> Option<usize> {
		for prefix in &self.config.url_prefixes {
			let chars: Vec<char> = prefix.chars().collect();
			if at < chars.len() {
				continue;
			}
			let mut start = at;
			let mut matched = true;
			for &expected in chars.iter().rev() {
				start = row.prev(start);
				if start >= row.cols || row.ch(start) != expected {
					matched = false;
					break;
				}
			}
			if matched {
				return Some(start);
			}
		}
		None
	}

	/// The column just before the third `/` at or after `url_start` — the end
	/// of the hostname — or `cols` when the row holds no more.
	fn last_hostname_char_pos(row: &Row<'_>, url_start: usize) -> usize {
		let mut slashes = 0;
		let mut at = url_start;
		while at < row.cols {
			let pos = row.find(at, '/');
			if pos >= row.cols {
				return row.cols;
			}
			slashes += 1;
			if slashes > 2 {
				return row.prev(pos);
			}
			at = row.next(pos);
		}
		row.cols
	}

	/// The character just before the URL that opens a pair the URL must stop
	/// at, or `'\0'`.
	fn url_sentinel(row: &Row<'_>, url_start: usize) -> char {
		let before = if url_start > 0 && url_start < row.cols {
			row.ch(row.prev_nth(url_start, 1))
		} else {
			'\0'
		};
		match before {
			'"' | '\'' | '*' => before,
			'(' => ')',
			'[' => ']',
			'{' => '}',
			'<' => '>',
			_ => '\0',
		}
	}

	/// Whether the row starts with characters a URL could continue into.
	fn row_starts_with_url_chars(&self, row: &Row<'_>, in_hostname: bool) -> bool {
		let ch = row.ch(0);
		if in_hostname {
			self.hostname_char(ch)
		} else {
			self.url_char(ch)
		}
	}

	/// Whether the character at `col` belongs to the URL.
	fn url_pos_ok(
		&self,
		row: &Row<'_>,
		col: usize,
		in_hostname: bool,
		last_hostname_char_pos: usize,
	) -> bool {
		if col >= row.cols {
			return false;
		}
		let ch = row.ch(col);
		if in_hostname && col <= last_hostname_char_pos {
			self.hostname_char(ch)
		} else {
			self.url_char(ch)
		}
	}

	/// The column the URL containing `x` ends at, or 0 when `x` is not in one.
	fn url_end_at(
		&self,
		row: &Row<'_>,
		x: usize,
		check_short: bool,
		sentinel: char,
		next_row_starts_with_url_chars: bool,
		in_hostname: bool,
		last_hostname_char_pos: usize,
	) -> usize {
		let not_ok = |col: usize| {
			(sentinel != '\0' && row.ch(col) == sentinel)
				|| !self.url_pos_ok(row, col, in_hostname, last_hostname_char_pos)
		};
		if x >= row.cols || (check_short && row.cols <= MIN_URL_LEN + 3) || not_ok(x) {
			return 0;
		}
		let mut end = x;
		let mut next = row.next(end);
		while next < row.cols {
			if not_ok(next) {
				break;
			}
			end = next;
			next = row.next(end);
		}
		if row.next(end) < row.cols || !next_row_starts_with_url_chars {
			// Trailing punctuation is not part of the URL, unless the URL
			// continues on the next row.
			while end > x && Self::can_strip_from_url_end(row.ch(end)) {
				let prev = row.prev_nth(end, 1);
				if prev >= row.cols || prev < x {
					break;
				}
				end = prev;
			}
		}
		end
	}

	/// Follows the URL onto the rows below, returning where it ends. kitty
	/// looks two rows ahead when deciding whether to trim trailing punctuation;
	/// this uses the row the URL is actually continuing on, which only differs
	/// for a URL stopped by a blank row.
	fn extend_url(
		&self,
		y: i64,
		row: &Row<'_>,
		start: usize,
		end: usize,
		sentinel: char,
		last_hostname_char_pos: usize,
	) -> UrlSpan {
		let newlines_allowed = !self.url_excluded('\n');
		let (mut row, mut y, mut x) = (*row, y, end);
		let mut last_hostname = last_hostname_char_pos;
		let orig_y = y;
		for _ in 0..MAX_WRAPPED_ROWS {
			let in_hostname = last_hostname >= row.cols;
			if row.next(x) < row.cols || (!newlines_allowed && !row.wrapped) {
				break;
			}
			let Some(next) = self.row(y + 1) else {
				break;
			};
			let mut next_starts = self.row_starts_with_url_chars(&next, in_hostname);
			if next_starts && !next.wrapped && !newlines_allowed {
				next_starts = false;
			}
			if sentinel != '\0' && next_starts && next.ch(0) == sentinel {
				next_starts = false;
			}
			if in_hostname {
				let pos = next.find(0, '/');
				last_hostname = if pos < next.cols {
					next.prev_nth(pos, 1)
				} else {
					next.cols
				};
			}
			let next_in_hostname = last_hostname >= next.cols;
			let new_x = self.url_end_at(
				&next,
				0,
				false,
				sentinel,
				next_starts,
				next_in_hostname,
				last_hostname,
			);
			if new_x == 0 && !self.row_starts_with_url_chars(&next, next_in_hostname) {
				break;
			}
			y += 1;
			x = new_x;
			row = next;
		}
		if sentinel != '\0' && x == 0 && y > orig_y {
			// The URL reached the closing bracket at the start of a new row:
			// end it at the previous row instead.
			if let Some(row) = self.row(y)
				&& row.ch(0) == sentinel
			{
				y -= 1;
				x = row.cols - 1;
				if row.is_spacer(x) && x > 0 {
					x -= 1;
				}
			}
		}
		UrlSpan { start, end: x, last_y: y }
	}
}

/// Whether a URL written without a scheme may start after `before`: not
/// inside a word, a host name, an address or a path.
fn starts_word(before: char) -> bool {
	!before.is_alphanumeric()
		&& !matches!(
			before,
			'.' | '-' | '_' | '@' | '/' | ':' | '\\' | '%' | '#' | '?' | '&' | '+' | '~'
		)
}

/// The web address `text` is as a whole, for text outside a screen: an
/// `http://` or `https://` URL, or one written without a scheme (`www.` host,
/// `localhost:3000`), given `http://`. `None` for a URL among other words
/// (`curl http://x.io`) or with a placeholder in it (`http://<host>/`).
#[must_use]
pub fn web_url(text: &str) -> Option<Cow<'_, str>> {
	if !text
		.chars()
		.all(|ch| matches!(ch, '[' | ']') || Screen::url_legal(ch))
	{
		return None;
	}
	if let Some((scheme, rest)) = text.split_once("://") {
		return (matches!(scheme, "http" | "https")
			&& rest.starts_with(|ch: char| ch == '[' || ch.is_alphanumeric()))
		.then_some(Cow::Borrowed(text));
	}
	is_bare_url(text).then(|| Cow::Owned(format!("{BARE_SCHEME}{text}")))
}

/// Whether `text` is a URL written without its scheme: a `www.` host of at
/// least three labels (`www.conf` is a file), or `localhost` or `127.0.0.1`
/// with a port; a path, query or fragment may follow either.
fn is_bare_url(text: &str) -> bool {
	let authority = &text[..text.find(['/', '?', '#']).unwrap_or(text.len())];
	let is_port =
		|port: &str| (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit());
	let Some(rest) = authority.strip_prefix("www.") else {
		return BARE_PREFIXES
			.iter()
			.any(|prefix| authority.strip_prefix(prefix).is_some_and(is_port));
	};
	let (host, port) = match rest.split_once(':') {
		Some((host, port)) => (host, Some(port)),
		None => (rest, None),
	};
	host.contains('.')
		&& host.split('.').all(|label| {
			!label.is_empty() && label.chars().all(|ch| ch.is_alphanumeric() || ch == '-')
		})
		&& port.is_none_or(is_port)
}

/// Whether `ch` is punctuation, Unicode general category `P*`, which is
/// trimmed from the end of a detected URL.
///
/// The ASCII punctuation class is exact; for other scripts the common
/// punctuation blocks are covered, which is what appears in practice (CJK
/// quotes and commas, fullwidth punctuation, general punctuation).
const fn is_punctuation(ch: char) -> bool {
	let cp = ch as u32;
	if cp < 0x80 {
		return matches!(
			ch,
			'!' | '"'
				| '#'
				| '%'
				| '&'
				| '\''
				| '('
				| ')'
				| '*'
				| ','
				| '-'
				| '.'
				| '/'
				| ':'
				| ';'
				| '?'
				| '@'
				| '['
				| '\\'
				| ']'
				| '_'
				| '{'
				| '}'
		);
	}
	matches!(cp,
		0xa1 | 0xa7 | 0xab | 0xb6 | 0xb7 | 0xbb | 0xbf
		| 0x2010..=0x2027 | 0x2030..=0x205e
		| 0x2e00..=0x2e4f
		| 0x3001..=0x3003 | 0x3008..=0x3011 | 0x3014..=0x301f | 0x3030 | 0x303d
		| 0xfe10..=0xfe19 | 0xfe30..=0xfe52 | 0xfe54..=0xfe61 | 0xfe63 | 0xfe68 | 0xfe6a..=0xfe6b
		| 0xff01..=0xff03 | 0xff05..=0xff0a | 0xff0c..=0xff0f | 0xff1a..=0xff1b | 0xff1f..=0xff20
		| 0xff3b..=0xff3d | 0xff3f | 0xff5b | 0xff5d | 0xff5f..=0xff65)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::config::Config;

	/// A 30×3 screen holding `display` drawn at column `col`, and the URL found
	/// at column `at` of row 0.
	fn detect(display: &str, col: u16, at: u16) -> Option<String> {
		let mut screen = Screen::new(30, 3);
		screen.feed(format!("\x1b[1;{}H{display}", col + 1).as_bytes());
		screen.url_at(0, at).map(|found| found.url)
	}

	/// [`detect`] with the URL starting at the screen's left edge, checked one
	/// cell inside it.
	fn detect_here(display: &str, expected: &str) {
		assert_eq!(detect(display, 0, 1).as_deref(), Some(expected), "display: {display}");
	}

	#[test]
	fn detects_a_url_under_the_cursor() {
		detect_here("http://moo.com", "http://moo.com");
		detect_here("http://moo.com/something?else=+&what-", "http://moo.com/something?else=+&what-");
		detect_here("http://moo.com#fragme", "http://moo.com#fragme");
		detect_here("https://t.me/#1_*_*_*_*", "https://t.me/#1_*_*_*_*");
		// A URL after other text.
		assert_eq!(detect("see http://moo.com now", 0, 6).as_deref(), Some("http://moo.com"));
		// Nothing when there is no URL.
		assert_eq!(detect("just text", 0, 2), None);
	}

	#[test]
	fn www_hosts_and_local_ports_link_without_a_scheme() {
		detect_here("www.example.com.", "http://www.example.com");
		assert_eq!(
			detect("see www.example.com/a?b=1, ok", 0, 6).as_deref(),
			Some("http://www.example.com/a?b=1")
		);
		assert_eq!(detect("(www.example.com)", 0, 2).as_deref(), Some("http://www.example.com"));
		detect_here("localhost:3000/x", "http://localhost:3000/x");
		assert_eq!(detect("at 127.0.0.1:8080.", 0, 5).as_deref(), Some("http://127.0.0.1:8080"));
		// A scheme keeps the URL as written.
		detect_here("https://www.example.com", "https://www.example.com");
		// No port, no link; nor a file named like a host, nor inside a word.
		for display in [
			"localhost",
			"localhost: ok",
			"localhost:http",
			"127.0.0.1",
			"www.conf",
			"a.www.example.com",
			"me@localhost:22",
		] {
			let at = u16::try_from(display.len() - 1).expect("a short row");
			for col in [1, at] {
				assert_eq!(detect(display, 0, col), None, "display: {display} at {col}");
			}
		}
	}

	#[test]
	fn a_word_selection_takes_the_whole_url() {
		let mut screen = Screen::new(40, 2);
		screen.feed(b"open http://localhost:3000/a?b=1 now\r\nsrc/main.rs:12 localhost:8080");
		screen.select_word((0, 14));
		assert_eq!(screen.selection_text().as_deref(), Some("http://localhost:3000/a?b=1"));
		// On the port's colon too, which is no word character.
		screen.select_word((0, 21));
		assert_eq!(screen.selection_text().as_deref(), Some("http://localhost:3000/a?b=1"));
		screen.select_word((1, 16));
		assert_eq!(screen.selection_text().as_deref(), Some("localhost:8080"));
		// A path and its line stay two words.
		screen.select_word((1, 2));
		assert_eq!(screen.selection_text().as_deref(), Some("src/main.rs"));
		// A word drag from the URL keeps it whole.
		screen.select_word((0, 14));
		screen.extend_selection((0, 34), SelectionMode::Word);
		assert_eq!(screen.selection_text().as_deref(), Some("http://localhost:3000/a?b=1 now"));
	}

	#[test]
	fn a_selection_that_is_one_url_reads_as_it() {
		let mut screen = Screen::new(30, 3);
		screen.feed(b"see http://moo.com. ok\r\nwww.example.com localhost");
		// The space before it and the sentence's dot are not the URL's.
		screen.select((0, 3), (0, 18));
		assert_eq!(screen.selection_url().as_deref(), Some("http://moo.com"));
		screen.select((0, 0), (0, 18));
		assert_eq!(screen.selection_url(), None, "more than the URL");
		screen.select((1, 0), (1, 14));
		assert_eq!(screen.selection_url().as_deref(), Some("http://www.example.com"));
		screen.select((1, 16), (1, 24));
		assert_eq!(screen.selection_url(), None, "localhost without a port");
		screen.select((0, 4), (1, 14));
		assert_eq!(screen.selection_url(), None, "two rows the terminal did not wrap");
		screen.select_rectangle((0, 4), (0, 17));
		assert_eq!(screen.selection_url(), None, "a rectangle");
		screen.clear_selection();
		assert_eq!(screen.selection_url(), None);

		// A URL the terminal wrapped is one across its rows.
		let url = "https://wraps-by-one-char.com";
		let mut screen = Screen::new(30, 3);
		screen.feed(format!("\x1b[1;22H{url}").as_bytes());
		screen.select((0, 21), (1, 19));
		assert_eq!(screen.selection_url().as_deref(), Some(url));
		assert_eq!(screen.url_of(" file:///tmp/a.txt, "), Some("file:///tmp/a.txt".to_owned()));
		assert_eq!(screen.url_of("nope://moo.com"), None, "not a configured scheme");
	}

	#[test]
	fn brackets_around_a_url_stop_at_the_closing_one() {
		for (open, close) in [('(', ')'), ('{', '}'), ('[', ']'), ('<', '>')] {
			let display = format!("{open}http://moo.com{close}");
			// One cell inside the URL, after the opening bracket.
			assert_eq!(
				detect(&display, 0, 2).as_deref(),
				Some("http://moo.com"),
				"display: {display}"
			);
		}
	}

	#[test]
	fn trailing_punctuation_is_trimmed_unless_it_belongs_to_the_url() {
		for trailer in [')', '-', '='] {
			let display = format!("http://moo.com{trailer}");
			detect_here(&display, &display);
		}
		for trailer in ['{', '}', '(', '[', '<', '>'] {
			let display = format!("http://moo.com{trailer}");
			detect_here(&display, "http://moo.com");
		}
	}

	#[test]
	fn detects_urls_spanning_wrapped_rows() {
		// The URL starts nine columns before the right edge, so it wraps.
		let url = "https://wraps-by-one-char.com";
		assert_eq!(detect(url, 21, 22).as_deref(), Some(url));
		// An IPv6 literal keeps its brackets, which a plain URL may not have.
		detect_here("http://[::1]:8080", "http://[::1]:8080");
		detect_here("http://[::1]:8080/x", "http://[::1]:8080/x");
		detect_here("http://[::1]:8080/x]y34", "http://[::1]:8080/x");
	}

	#[test]
	fn only_configured_prefixes_are_detected() {
		let config = || Config { url_prefixes: vec!["http".to_owned()], ..Config::default() };
		let mut screen = Screen::with_config(30, 3, config());
		screen.feed(b"ftp://moo.com");
		assert_eq!(screen.url_at(0, 1), None);
		let mut screen = Screen::with_config(30, 3, config());
		screen.feed(b"http://moo.com");
		assert_eq!(screen.url_at(0, 1).map(|u| u.url).as_deref(), Some("http://moo.com"));
	}

	#[test]
	fn excluded_characters_end_a_url() {
		let config = Config { url_excluded_characters: ",".to_owned(), ..Config::default() };
		let mut screen = Screen::with_config(30, 3, config);
		screen.feed(b"http://moo.com,a");
		assert_eq!(screen.url_at(0, 1).map(|u| u.url).as_deref(), Some("http://moo.com"));
	}

	#[test]
	fn hyperlinks_win_over_detected_text() {
		let mut screen = Screen::new(30, 3);
		screen.feed(b"\x1b]8;id=x;http://link.example\x1b\\linked\x1b]8;;\x1b\\ http://moo.com");
		assert_eq!(
			screen.url_at(0, 0),
			Some(CellUrl { url: "http://link.example".to_owned(), hyperlink: true })
		);
		assert_eq!(
			screen.url_at(0, 7),
			Some(CellUrl { url: "http://moo.com".to_owned(), hyperlink: false })
		);
	}

	#[test]
	fn urls_stay_clickable_when_detection_is_off() {
		let config = Config { detect_urls: false, ..Config::default() };
		let mut screen = Screen::with_config(30, 3, config);
		screen.feed(b"http://moo.com");
		assert!(!screen.detect_urls());
		assert_eq!(screen.url_at(0, 1).map(|u| u.url).as_deref(), Some("http://moo.com"));
	}
}

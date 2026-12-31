//! Vim operators (`d`, `c`, `y`, `>`, `<`, `gu`, `gU`, `g~`, `gc`,
//! `ys`/`ds`/`cs`), register put (`p`/`P`), and line join (`J`/`gJ`).

use std::ops::Range;

use stencil_textbuf::{ChangeSet, Rope, Selection, Selections};

use crate::{
	mode::VimMode,
	motion::{
		MotionKind, byte_at_char_col, char_col, clamp_normal, first_non_blank, line_span_with_break,
		next_char_boundary,
	},
	registers::{RegisterBank, RegisterEntry, RegisterKind},
	textobj,
};

/// Grammar comment delimiters supplied by the host (`stencil-code`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommentTokens {
	/// Line comment prefix (e.g. `"//"` or `"#"`).
	pub line:  Option<String>,
	/// Block comment pair (e.g. `("/*", "*/")`).
	pub block: Option<(String, String)>,
}

/// Editing operator waiting for a motion, text object, or visual range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
	/// `d`: delete.
	Delete,
	/// `c`: change (delete + enter Insert mode).
	Change,
	/// `y`: yank.
	Yank,
	/// `>`: indent lines.
	Indent,
	/// `<`: outdent lines.
	Outdent,
	/// `gu`: lowercase.
	Lowercase,
	/// `gU`: uppercase.
	Uppercase,
	/// `g~`: swap case.
	SwapCase,
	/// `gc`: toggle comment.
	Comment,
	/// `ys`: add surrounding delimiters (waits for delimiter char after
	/// motion/textobj).
	SurroundAdd,
}

/// Output of applying an operator.
#[derive(Clone, Debug)]
pub struct OpResult {
	/// Document edits (`None` for pure yank or no-op).
	pub changes:   Option<ChangeSet>,
	/// Resulting selections (in post-edit coordinates).
	pub sels:      Selections,
	/// Resulting Vim mode.
	pub next_mode: VimMode,
	/// Optional text to copy to the system clipboard.
	pub clipboard: Option<String>,
	/// Brief status message (e.g. `"3 lines yanked"`).
	pub message:   Option<String>,
}

/// Opening and closing delimiter strings for a vim-surround character.
#[must_use]
pub const fn surround_delimiters(c: char) -> (&'static str, &'static str) {
	match c {
		'(' => ("( ", " )"),
		')' | 'b' => ("(", ")"),
		'[' => ("[ ", " ]"),
		']' => ("[", "]"),
		'{' => ("{ ", " }"),
		'}' | 'B' => ("{", "}"),
		'<' | '>' => ("<", ">"),
		'"' => ("\"", "\""),
		'\'' => ("'", "'"),
		'`' => ("`", "`"),
		_ => ("", ""),
	}
}

/// Returns `(open, close)` as owned strings for arbitrary surround characters.
#[must_use]
pub fn surround_pair(c: char) -> (String, String) {
	let (o, cl) = surround_delimiters(c);
	if !o.is_empty() {
		return (o.to_owned(), cl.to_owned());
	}
	let s = c.to_string();
	(s.clone(), s)
}

/// Applies `op` over a single byte `range` with `kind` (`Linewise` vs
/// charwise).
#[allow(clippy::too_many_arguments, reason = "operator context parameters")]
pub fn apply_range(
	rope: &Rope,
	op: Operator,
	range: Range<usize>,
	kind: MotionKind,
	reg: Option<char>,
	registers: &mut RegisterBank,
	indent_unit: &str,
	eol: &str,
	comments: &CommentTokens,
	surround_ch: Option<char>,
	repeat_indent: usize,
) -> OpResult {
	let mut clipboard = None;
	let range = clamp_range(rope, &range);

	match op {
		Operator::Yank => {
			let text = rope.text(range.clone()).into_owned();
			let rkind = if kind == MotionKind::Linewise {
				RegisterKind::Linewise
			} else {
				RegisterKind::Charwise
			};
			let line_count = text.lines().count().max(1);
			registers.write(reg, RegisterEntry::new(text, rkind), true, &mut clipboard);
			let msg = (kind == MotionKind::Linewise && line_count > 1)
				.then(|| format!("{line_count} lines yanked"));
			OpResult {
				changes: None,
				sels: Selections::caret(clamp_normal(rope, range.start)),
				next_mode: VimMode::Normal,
				clipboard,
				message: msg,
			}
		},
		Operator::Delete => {
			if range.is_empty() {
				return OpResult {
					changes:   None,
					sels:      Selections::caret(clamp_normal(rope, range.start)),
					next_mode: VimMode::Normal,
					clipboard: None,
					message:   None,
				};
			}
			let mut del = range;
			let rkind = if kind == MotionKind::Linewise {
				RegisterKind::Linewise
			} else {
				RegisterKind::Charwise
			};
			let yanked = rope.text(del.clone()).into_owned();
			// Deleting the final line(s) with no trailing newline: also remove the
			// preceding break.
			if kind == MotionKind::Linewise && del.end == rope.len() && del.start > 0 {
				let prev_line = rope.byte_to_line(del.start).saturating_sub(1);
				let prev_end = rope.line_range(prev_line).end;
				del.start = prev_end;
			}
			registers.write(reg, RegisterEntry::new(yanked, rkind), false, &mut clipboard);
			let changes = ChangeSet::delete(rope.len(), del.clone());
			let mut after = rope.clone();
			after.apply(&changes);
			let caret = if kind == MotionKind::Linewise {
				let line = after.byte_to_line(del.start.min(after.len()));
				first_non_blank(&after, line)
			} else {
				clamp_normal(&after, del.start)
			};
			OpResult {
				changes: Some(changes),
				sels: Selections::caret(caret),
				next_mode: VimMode::Normal,
				clipboard,
				message: None,
			}
		},
		Operator::Change => {
			let rkind = if kind == MotionKind::Linewise {
				RegisterKind::Linewise
			} else {
				RegisterKind::Charwise
			};
			let yanked = rope.text(range.clone()).into_owned();
			registers.write(reg, RegisterEntry::new(yanked, rkind), false, &mut clipboard);
			if kind == MotionKind::Linewise {
				let first_line = rope.byte_to_line(range.start);
				// Preserve leading indentation of the first changed line.
				let line_start = rope.line_to_byte(first_line);
				let indent_end = first_non_blank(rope, first_line);
				let indent = if rope.line_range(first_line).is_empty() {
					String::new()
				} else {
					rope.text(line_start..indent_end).into_owned()
				};
				// Keep the line's trailing newline if there was one.
				let had_break = range.end > range.start
					&& (rope.byte(range.end - 1) == b'\n' || rope.byte(range.end - 1) == b'\r');
				let mut replacement = indent.clone();
				if had_break {
					replacement.push_str(eol);
				}
				let changes = ChangeSet::replace(rope.len(), range.clone(), replacement);
				let caret = range.start + indent.len();
				OpResult {
					changes: Some(changes),
					sels: Selections::caret(caret),
					next_mode: VimMode::Insert,
					clipboard,
					message: None,
				}
			} else {
				let changes = if range.is_empty() {
					None
				} else {
					Some(ChangeSet::delete(rope.len(), range.clone()))
				};
				OpResult {
					changes,
					sels: Selections::caret(range.start),
					next_mode: VimMode::Insert,
					clipboard,
					message: None,
				}
			}
		},
		Operator::Indent | Operator::Outdent => {
			let (first, last) = line_bounds_for_range(rope, &range, kind);
			let indent = op == Operator::Indent;
			let times = repeat_indent.max(1);
			let changes = shift_lines(rope, first, last, indent, indent_unit, times);
			let mut after = rope.clone();
			if let Some(cs) = &changes {
				after.apply(cs);
			}
			let caret = first_non_blank(&after, first);
			OpResult {
				changes,
				sels: Selections::caret(caret),
				next_mode: VimMode::Normal,
				clipboard: None,
				message: None,
			}
		},
		Operator::Lowercase | Operator::Uppercase | Operator::SwapCase => {
			if range.is_empty() {
				return OpResult {
					changes:   None,
					sels:      Selections::caret(clamp_normal(rope, range.start)),
					next_mode: VimMode::Normal,
					clipboard: None,
					message:   None,
				};
			}
			let src = rope.text(range.clone());
			let transformed = transform_case(&src, op);
			let changes = ChangeSet::replace(rope.len(), range.clone(), transformed);
			OpResult {
				changes:   Some(changes),
				sels:      Selections::caret(range.start),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			}
		},
		Operator::Comment => {
			let (first, last) = line_bounds_for_range(rope, &range, kind);
			let changes = toggle_comment_lines(rope, first, last, comments);
			let mut after = rope.clone();
			if let Some(cs) = &changes {
				after.apply(cs);
			}
			let caret = first_non_blank(&after, first);
			OpResult {
				changes,
				sels: Selections::caret(caret),
				next_mode: VimMode::Normal,
				clipboard: None,
				message: None,
			}
		},
		Operator::SurroundAdd => {
			let Some(ch) = surround_ch else {
				return OpResult {
					changes:   None,
					sels:      Selections::caret(clamp_normal(rope, range.start)),
					next_mode: VimMode::Normal,
					clipboard: None,
					message:   None,
				};
			};
			let (open, close) = surround_pair(ch);
			let target = if kind == MotionKind::Linewise {
				// For linewise surround (`yss`), trim trailing break and leading
				// indent.
				let first = rope.byte_to_line(range.start);
				let s = first_non_blank(rope, first);
				let mut e = range.end;
				while e > s && matches!(rope.byte(e - 1), b'\n' | b'\r') {
					e -= 1;
				}
				s..e
			} else {
				range
			};
			let mut b = ChangeSet::builder(rope.len());
			b.insert(target.start, open.as_str());
			b.insert(target.end, close.as_str());
			let changes = b.finish();
			OpResult {
				changes:   Some(changes),
				sels:      Selections::caret(target.start),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			}
		},
	}
}

/// `range` cut to the text and moved back onto char boundaries.
fn clamp_range(rope: &Rope, range: &Range<usize>) -> Range<usize> {
	let start = rope.floor_char(range.start.min(rope.len()));
	let end = rope.floor_char(range.end.min(rope.len()));
	start..end.max(start)
}

/// A rectangular register has one row per range, including empty rows.
fn block_entry(rope: &Rope, ranges: &[Range<usize>]) -> RegisterEntry {
	let mut text = String::new();
	for (i, range) in ranges.iter().enumerate() {
		if i > 0 {
			text.push('\n');
		}
		text.push_str(&rope.text(range.clone()));
	}
	RegisterEntry::new(text, RegisterKind::Blockwise)
}

/// Applies `op` over blockwise ranges (`VisualBlock`).
#[allow(clippy::too_many_arguments, reason = "block operator context parameters")]
pub fn apply_block(
	rope: &Rope,
	op: Operator,
	ranges: &[Range<usize>],
	reg: Option<char>,
	registers: &mut RegisterBank,
	indent_unit: &str,
	comments: &CommentTokens,
	surround_ch: Option<char>,
) -> OpResult {
	let mut clipboard = None;
	if ranges.is_empty() {
		return OpResult {
			changes:   None,
			sels:      Selections::caret(0),
			next_mode: VimMode::Normal,
			clipboard: None,
			message:   None,
		};
	}
	let ranges: Vec<_> = ranges.iter().map(|r| clamp_range(rope, r)).collect();
	let ranges = ranges.as_slice();
	match op {
		Operator::Yank => {
			registers.write(reg, block_entry(rope, ranges), true, &mut clipboard);
			OpResult {
				changes: None,
				sels: Selections::caret(clamp_normal(rope, ranges[0].start)),
				next_mode: VimMode::Normal,
				clipboard,
				message: None,
			}
		},
		Operator::Delete | Operator::Change => {
			registers.write(reg, block_entry(rope, ranges), false, &mut clipboard);
			let mut b = ChangeSet::builder(rope.len());
			for r in ranges {
				if !r.is_empty() {
					b.delete(r.clone());
				}
			}
			let cs = b.finish();
			let mut after = rope.clone();
			after.apply(&cs);
			if op == Operator::Change {
				// Place a caret on every block line for simultaneous multi-cursor
				// insertion!
				let mut mapper = cs.mapper();
				let carets: Vec<Selection> = ranges
					.iter()
					.map(|r| Selection::caret(mapper.map(r.start, stencil_textbuf::Bias::Before)))
					.collect();
				OpResult {
					changes: (!cs.is_empty()).then_some(cs),
					sels: Selections::new(carets, 0),
					next_mode: VimMode::Insert,
					clipboard,
					message: None,
				}
			} else {
				let caret = clamp_normal(&after, ranges[0].start);
				OpResult {
					changes: (!cs.is_empty()).then_some(cs),
					sels: Selections::caret(caret),
					next_mode: VimMode::Normal,
					clipboard,
					message: None,
				}
			}
		},
		Operator::Lowercase | Operator::Uppercase | Operator::SwapCase => {
			let mut b = ChangeSet::builder(rope.len());
			for r in ranges {
				if !r.is_empty() {
					let src = rope.text(r.clone());
					b.replace(r.clone(), transform_case(&src, op));
				}
			}
			let cs = b.finish();
			OpResult {
				changes:   (!cs.is_empty()).then_some(cs),
				sels:      Selections::caret(ranges[0].start),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			}
		},
		Operator::Indent | Operator::Outdent | Operator::Comment => {
			let first = rope.byte_to_line(ranges.first().map_or(0, |r| r.start));
			let last = rope.byte_to_line(ranges.last().map_or(0, |r| r.start));
			let span = line_span_with_break(rope, first, last);
			apply_range(
				rope,
				op,
				span,
				MotionKind::Linewise,
				reg,
				registers,
				indent_unit,
				"\n",
				comments,
				surround_ch,
				1,
			)
		},
		Operator::SurroundAdd => {
			let Some(ch) = surround_ch else {
				return OpResult {
					changes:   None,
					sels:      Selections::caret(ranges[0].start),
					next_mode: VimMode::Normal,
					clipboard: None,
					message:   None,
				};
			};
			let (open, close) = surround_pair(ch);
			let mut b = ChangeSet::builder(rope.len());
			for r in ranges {
				b.insert(r.start, open.as_str());
				b.insert(r.end, close.as_str());
			}
			let cs = b.finish();
			OpResult {
				changes:   (!cs.is_empty()).then_some(cs),
				sels:      Selections::caret(ranges[0].start),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			}
		},
	}
}

/// `ds<target>`: deletes the enclosing surrounding delimiter pair around `at`.
#[must_use]
pub fn surround_delete(rope: &Rope, at: usize, target: char) -> Option<OpResult> {
	let (open, close) = textobj::enclosing_surround(rope, at, target)?;
	let mut b = ChangeSet::builder(rope.len());
	b.delete(open.clone());
	b.delete(close);
	let changes = b.finish();
	Some(OpResult {
		changes:   Some(changes),
		sels:      Selections::caret(open.start),
		next_mode: VimMode::Normal,
		clipboard: None,
		message:   None,
	})
}

/// `cs<old><new>`: replaces the enclosing surrounding delimiter pair around
/// `at`.
#[must_use]
pub fn surround_change(rope: &Rope, at: usize, old: char, new: char) -> Option<OpResult> {
	let (open, close) = textobj::enclosing_surround(rope, at, old)?;
	let (new_open, new_close) = surround_pair(new);
	let mut b = ChangeSet::builder(rope.len());
	b.replace(open.clone(), new_open);
	b.replace(close, new_close);
	let changes = b.finish();
	Some(OpResult {
		changes:   Some(changes),
		sels:      Selections::caret(open.start),
		next_mode: VimMode::Normal,
		clipboard: None,
		message:   None,
	})
}

/// `p` (`after = true`) / `P` (`after = false`): pastes register content
/// `count` times.
#[must_use]
pub fn put(
	rope: &Rope,
	at: usize,
	entry: &RegisterEntry,
	after: bool,
	count: usize,
	eol: &str,
) -> Option<OpResult> {
	if entry.text.is_empty() {
		return None;
	}
	let count = count.max(1);
	let at = rope.floor_char(at.min(rope.len()));
	match entry.kind {
		RegisterKind::Charwise => {
			let line_end = rope.line_range(rope.byte_to_line(at)).end;
			let insert_at = if after && at < line_end {
				next_char_boundary(rope, at)
			} else {
				at
			};
			let repeated = entry.text.repeat(count);
			let changes = ChangeSet::insert(rope.len(), insert_at, repeated.as_str());
			let mut next = rope.clone();
			next.apply(&changes);
			let end_byte = insert_at + repeated.len();
			let caret = if repeated.is_empty() {
				insert_at
			} else {
				clamp_normal(&next, end_byte.saturating_sub(1))
			};
			Some(OpResult {
				changes:   Some(changes),
				sels:      Selections::caret(caret),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			})
		},
		RegisterKind::Linewise => {
			let line = rope.byte_to_line(at);
			// Replace just the final line break; preceding blank lines are data.
			let body = entry
				.text
				.strip_suffix("\r\n")
				.or_else(|| entry.text.strip_suffix(['\r', '\n']))
				.unwrap_or(&entry.text);
			let repeated: String = std::iter::repeat_n(body, count)
				.collect::<Vec<_>>()
				.join(eol);
			let (insert_at, payload, target_line) = if after {
				let line_end = rope.line_range(line).end;
				let end_len = rope.line_end_len(line);
				if end_len > 0 {
					let pos = line_end + end_len;
					(pos, format!("{repeated}{eol}"), line + 1)
				} else {
					(line_end, format!("{eol}{repeated}"), line + 1)
				}
			} else {
				let pos = rope.line_to_byte(line);
				(pos, format!("{repeated}{eol}"), line)
			};
			let changes = ChangeSet::insert(rope.len(), insert_at, payload);
			let mut next = rope.clone();
			next.apply(&changes);
			let caret = first_non_blank(&next, target_line);
			Some(OpResult {
				changes:   Some(changes),
				sels:      Selections::caret(caret),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			})
		},
		RegisterKind::Blockwise => {
			let start_line = rope.byte_to_line(at);
			let col = char_col(rope, at);
			let col = if after && !rope.line_range(start_line).is_empty() {
				col + 1
			} else {
				col
			};
			let block_lines: Vec<&str> = entry.text.split('\n').collect();
			let mut b = ChangeSet::builder(rope.len());
			let mut extra_lines = String::new();
			let mut first_insert = at;
			for (i, piece) in block_lines.iter().enumerate() {
				let repeated = piece.repeat(count);
				let target_line = start_line + i;
				if target_line < rope.len_lines() {
					let line_range = rope.line_range(target_line);
					let pos = byte_at_char_col(rope, target_line, col, false).min(line_range.end);
					let cur_col = char_col(rope, pos);
					let pad = " ".repeat(col.saturating_sub(cur_col) as usize);
					if i == 0 {
						first_insert = pos + pad.len();
					}
					b.insert(pos, format!("{pad}{repeated}"));
				} else {
					let pad = " ".repeat(col as usize);
					extra_lines.push_str(eol);
					extra_lines.push_str(&pad);
					extra_lines.push_str(&repeated);
				}
			}
			if !extra_lines.is_empty() {
				b.insert(rope.len(), extra_lines);
			}
			let changes = b.finish();
			Some(OpResult {
				changes:   (!changes.is_empty()).then_some(changes),
				sels:      Selections::caret(first_insert),
				next_mode: VimMode::Normal,
				clipboard: None,
				message:   None,
			})
		},
	}
}

/// Both Visual puts save the displaced text in the unnamed register by
/// default. With clipboard sharing enabled, `P` preserves the clipboard.
pub(super) fn put_visual(
	rope: &Rope,
	mode: VimMode,
	ranges: &[Range<usize>],
	entry: RegisterEntry,
	save: Option<&mut RegisterBank>,
	eol: &str,
) -> Option<OpResult> {
	let first = ranges.first()?;
	if entry.text.is_empty() {
		return None;
	}
	let mut clipboard = None;
	if let Some(registers) = save {
		let replaced = if mode == VimMode::VisualBlock {
			block_entry(rope, ranges)
		} else {
			let kind = if mode == VimMode::VisualLine {
				RegisterKind::Linewise
			} else {
				RegisterKind::Charwise
			};
			RegisterEntry::new(rope.text(first.clone()).into_owned(), kind)
		};
		registers.write(None, replaced, false, &mut clipboard);
	}

	let mut builder = ChangeSet::builder(rope.len());
	let mut after = rope.clone();
	if entry.kind == RegisterKind::Blockwise && mode != VimMode::VisualLine {
		// A block may be taller or shorter than the selection. Reuse the
		// normal block put (including short-line padding) at its top left.
		for range in ranges {
			builder.delete(range.clone());
		}
		let deleted = builder.finish();
		after.apply(&deleted);
		let mut result = put(&after, first.start, &entry, false, 1, eol)?;
		result.changes = Some(match result.changes {
			Some(inserted) => deleted.compose(&inserted),
			None => deleted,
		});
		result.clipboard = clipboard;
		return Some(result);
	}

	let mut text = entry.text;
	if mode == VimMode::VisualLine && !text.ends_with(['\r', '\n']) && first.end < rope.len() {
		text.push_str(eol);
	}
	builder.replace(first.clone(), text.as_str());
	let repeat_row =
		ranges.len() > 1 && entry.kind == RegisterKind::Charwise && !text.contains(['\r', '\n']);
	for range in &ranges[1..] {
		if repeat_row {
			builder.replace(range.clone(), text.as_str());
		} else {
			builder.delete(range.clone());
		}
	}
	let changes = builder.finish();
	after.apply(&changes);
	let caret = clamp_normal(&after, first.start + text.len() - 1);
	Some(OpResult {
		changes: Some(changes),
		sels: Selections::caret(caret),
		next_mode: VimMode::Normal,
		clipboard,
		message: None,
	})
}

/// `J` (`add_space = true`) / `gJ` (`add_space = false`): joins lines
/// `first..=last`.
#[must_use]
pub fn join_lines(rope: &Rope, first: usize, last: usize, add_space: bool) -> Option<OpResult> {
	let max_line = rope.len_lines().saturating_sub(1);
	let first = first.min(max_line);
	let last = last.min(max_line);
	if first >= last {
		return None;
	}
	let mut b = ChangeSet::builder(rope.len());
	let mut last_join_byte = rope.line_range(first).end;
	let mut delta: isize = 0;
	for line in first..last {
		let cur_range = rope.line_range(line);
		let break_end = cur_range.end + rope.line_end_len(line);
		let next_range = rope.line_range(line + 1);
		if add_space {
			let next_first = first_non_blank(rope, line + 1);
			let del_end = if next_range.is_empty() {
				break_end
			} else {
				next_first
			};
			let cur_text = rope.text(cur_range.clone());
			let needs_space =
				!cur_text.is_empty() && !cur_text.ends_with([' ', '\t']) && !next_range.is_empty();
			let sep = if needs_space { " " } else { "" };
			last_join_byte = (cur_range.end as isize + delta) as usize;
			delta += sep.len() as isize - (del_end - cur_range.end) as isize;
			b.replace(cur_range.end..del_end, sep);
		} else {
			last_join_byte = (cur_range.end as isize + delta) as usize;
			delta -= (break_end - cur_range.end) as isize;
			b.delete(cur_range.end..break_end);
		}
	}
	let changes = b.finish();
	let mut after = rope.clone();
	after.apply(&changes);
	Some(OpResult {
		changes:   Some(changes),
		sels:      Selections::caret(clamp_normal(&after, last_join_byte)),
		next_mode: VimMode::Normal,
		clipboard: None,
		message:   None,
	})
}

fn line_bounds_for_range(rope: &Rope, range: &Range<usize>, kind: MotionKind) -> (usize, usize) {
	let first = rope.byte_to_line(range.start.min(rope.len()));
	let last_byte = if range.end > range.start
		&& (kind == MotionKind::Linewise || matches!(rope.byte(range.end - 1), b'\n' | b'\r'))
	{
		range.end - 1
	} else {
		range.end
	};
	let last = rope.byte_to_line(last_byte.min(rope.len()));
	(first, last.max(first))
}

fn shift_lines(
	rope: &Rope,
	first: usize,
	last: usize,
	indent: bool,
	unit: &str,
	times: usize,
) -> Option<ChangeSet> {
	let unit = if unit.is_empty() { "\t" } else { unit };
	let mut b = ChangeSet::builder(rope.len());
	let prefix = unit.repeat(times);
	for line in first..=last.min(rope.len_lines().saturating_sub(1)) {
		let range = rope.line_range(line);
		if indent {
			if !range.is_empty() {
				b.insert(range.start, prefix.as_str());
			}
		} else {
			let text = rope.text(range.clone());
			let mut removed = 0usize;
			for _ in 0..times {
				let rest = &text[removed..];
				if rest.starts_with(unit) {
					removed += unit.len();
				} else if rest.starts_with('\t') {
					removed += 1;
				} else {
					let spaces = rest
						.bytes()
						.take_while(|&b| b == b' ')
						.count()
						.min(unit.len().max(1));
					removed += spaces;
				}
			}
			if removed > 0 {
				b.delete(range.start..range.start + removed);
			}
		}
	}
	let cs = b.finish();
	(!cs.is_empty()).then_some(cs)
}

fn transform_case(src: &str, op: Operator) -> String {
	match op {
		Operator::Lowercase => src.to_lowercase(),
		Operator::Uppercase => src.to_uppercase(),
		Operator::SwapCase => {
			let mut out = String::with_capacity(src.len());
			for ch in src.chars() {
				if ch.is_lowercase() {
					for u in ch.to_uppercase() {
						out.push(u);
					}
				} else if ch.is_uppercase() {
					for l in ch.to_lowercase() {
						out.push(l);
					}
				} else {
					out.push(ch);
				}
			}
			out
		},
		_ => src.to_owned(),
	}
}

fn toggle_comment_lines(
	rope: &Rope,
	first: usize,
	last: usize,
	comments: &CommentTokens,
) -> Option<ChangeSet> {
	let max_line = rope.len_lines().saturating_sub(1);
	let first = first.min(max_line);
	let last = last.min(max_line);

	if let Some(tok) = &comments.line {
		let non_blank: Vec<usize> = (first..=last)
			.filter(|&l| !rope.line(l).trim().is_empty())
			.collect();
		if non_blank.is_empty() {
			return None;
		}
		let all_commented = non_blank.iter().all(|&l| {
			let start = first_non_blank(rope, l);
			let end = rope.line_range(l).end;
			rope.text(start..end).starts_with(tok.as_str())
		});
		let mut b = ChangeSet::builder(rope.len());
		if all_commented {
			for l in non_blank {
				let start = first_non_blank(rope, l);
				let end = rope.line_range(l).end;
				let rest = rope.text(start..end);
				let mut del = tok.len();
				if rest[del..].starts_with(' ') {
					del += 1;
				}
				b.delete(start..start + del);
			}
		} else {
			let min_indent = non_blank
				.iter()
				.map(|&l| first_non_blank(rope, l) - rope.line_to_byte(l))
				.min()
				.unwrap_or(0);
			let insert_str = format!("{tok} ");
			for l in non_blank {
				let at = rope.line_to_byte(l) + min_indent.min(rope.line_range(l).len());
				b.insert(at, insert_str.as_str());
			}
		}
		let cs = b.finish();
		return (!cs.is_empty()).then_some(cs);
	}

	if let Some((open, close)) = &comments.block {
		let start = first_non_blank(rope, first);
		let end = rope.line_range(last).end;
		let text = rope.text(start..end);
		let mut b = ChangeSet::builder(rope.len());
		if text.starts_with(open.as_str())
			&& text.ends_with(close.as_str())
			&& text.len() >= open.len() + close.len()
		{
			let open_del = open.len() + usize::from(text[open.len()..].starts_with(' '));
			let close_start = end - close.len();
			let close_del_start = close_start
				- usize::from(close_start > start + open_del && rope.byte(close_start - 1) == b' ');
			b.delete(start..start + open_del);
			b.delete(close_del_start..end);
		} else {
			b.insert(start, format!("{open} "));
			b.insert(end, format!(" {close}"));
		}
		let cs = b.finish();
		return (!cs.is_empty()).then_some(cs);
	}
	None
}

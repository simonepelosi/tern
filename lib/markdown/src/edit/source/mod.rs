//! Markdown text ↔ document tree.
//!
//! [`parse`] reads a file into a [`Node`] tree (with the span of every
//! top-level block), and [`write()`] writes a tree back, keeping each block's
//! markup and escaping only what would read back differently.
//!
//! The file stays the source of truth on disk: syncing a transaction
//! re-writes only the touched top-level blocks ([`write_blocks`]) and keeps
//! everything between blocks (blank lines, link reference definitions,
//! [`Parsed::blocks`]' gaps) byte for byte.
//!
//! # Sources
//!
//! Parsed nodes remember how they were written ([`Node::source`]); the
//! writer emits a node's source verbatim while the node is unchanged (any
//! edit makes new nodes, which have none), so untouched syntax keeps its
//! exact bytes:
//!
//! - a textblock: its inline Markdown as written (a paragraph's lines from its
//!   indentation, a table cell's trimmed text), with the heading markup its
//!   attributes cannot restore exactly: an ATX heading's line after its `#`s, a
//!   setext heading's lines with their underline;
//! - any other block but a list item: the block's whole Markdown;
//!
//! both without the prefixes of the containers around them (`> `, list
//! indentation) on continuation lines, which the writer adds back for the
//! node's current place. A list item has no source of its own (its marker
//! depends on its place in the list); its list's source keeps it.
//!
//! # Empty paragraphs
//!
//! Markdown has none; the old editor's conventions (`lib/editor`
//! `ops::is_gap`, `ops::empty_lines`) store them as empty lines:
//!
//! - top level: an empty line whose neighbor lines are blank (or the document's
//!   edges): `k` empty paragraphs between two blocks are `k + 2` empty lines;
//! - in a quote, callout or list item: an empty prefixed line (`>`) between
//!   empty prefixed lines or the container's edges; an empty paragraph ending a
//!   list item (before the next item) is a line indented to the item's content;
//! - a list item, quote or callout holding nothing (`- `, `> `, `> [!NOTE]`)
//!   holds one empty paragraph, and so does a list item's marker line when its
//!   first block starts on a later line (`-` above a nested list).
//!
//! A source is reused only where it reads back the same: a paragraph
//! starting with `[` is written fresh as a list item's or quote's first
//! block (it would read as a task box or callout marker), a list's source
//! when a list like it precedes it (they would join).
//!
//! # Soft breaks
//!
//! A line ending inside a paragraph is kept as a `\n` in its text (views
//! draw it as a space), so an edited paragraph keeps its line breaks.

mod decor;
mod parse;
mod plain;
mod style;
mod sync;
#[cfg(test)]
mod tests;
mod write;

pub use self::{
	decor::{WikiLink, code_swatch, code_swatch_of, severity, swatches, wikilinks},
	parse::{Heading, OPTIONS, Parsed, headings, parse},
	plain::write_slice_plain,
	style::Style,
	sync::{Source, TextEdit},
	write::{write, write_blocks, write_slice},
};
#[cfg(doc)]
use super::Node;

/// The start of the line holding `at`.
fn line_start(src: &str, at: usize) -> usize {
	src.as_bytes()[..at]
		.iter()
		.rposition(|&b| b == b'\n' || b == b'\r')
		.map_or_default(|k| k + 1)
}

/// The end of the line holding `at` (before its line ending).
fn line_end(src: &str, at: usize) -> usize {
	src.as_bytes()[at..]
		.iter()
		.position(|&b| b == b'\n' || b == b'\r')
		.map_or(src.len(), |k| at + k)
}

/// The start of the line after the one holding `at` (the source's end on
/// the last line).
fn next_line(src: &str, at: usize) -> usize {
	let end = line_end(src, at);
	match src.as_bytes().get(end) {
		Some(b'\r') if src.as_bytes().get(end + 1) == Some(&b'\n') => end + 2,
		Some(_) => end + 1,
		None => end,
	}
}

/// The start of the line before the one starting at `start`, if any.
fn prev_line(src: &str, start: usize) -> Option<usize> {
	let b = src.as_bytes();
	let mut end = start.checked_sub(1)?;
	if b[end] == b'\n' && end > 0 && b[end - 1] == b'\r' {
		end -= 1;
	}
	Some(line_start(src, end))
}

/// Whether the line starting at `start` is blank (whitespace only).
fn blank_line(src: &str, start: usize) -> bool {
	src[start..line_end(src, start)].trim().is_empty()
}

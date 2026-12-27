//! TOML 1.0, read losslessly and edited by splices.
//!
//! The reader (`parse`) builds the shared tree in one pass: dotted keys and
//! `[a.b]` headers nest `Map`s (a table written across `[a]`, `[a.b]` and
//! dotted keys is one node), `[[x]]` headers make a `List` of `Map`s.
//! Errors (bad syntax, duplicate keys, redefined tables) are recorded and
//! reading goes on at the next line. Values nest at most 128 deep: a deeper
//! array or inline table is skipped with an error, as is a key or header
//! naming a deeper table. Beside the tree it keeps what edits need: how each
//! table was defined, every key part naming it, and the header and
//! `key = value` lines that write it.
//!
//! Edits (`edit`) re-read the text for that and answer with splices that
//! copy the file's layout: `=` alignment and spacing, indentation, quote
//! style, inline versus block tables, blank lines between tables and line
//! endings. Setting a value it already holds keeps its literal as written.

mod edit;
mod parse;
#[cfg(test)]
mod tests;

use crate::{EditError, Op, Splice, Tree};

/// Parses `text` as TOML.
pub fn parse(text: &str) -> Tree {
	parse::Doc::parse(text).tree
}

/// The splices that carry out `op` (see [`crate::edit`]).
///
/// Integers are written in decimal and strings keep the quotes of the
/// value they replace (or their neighbours'); [`crate::New::Literal`]
/// writes hex, dates and the rest as typed. A new member whose value is a
/// table becomes a `[parent.key]` table placed after the parent's last
/// sub-table, unless the parent is inline, inside an array or its nearest
/// table member is an inline table (then `key = { … }`); a list of tables
/// in a standard table becomes `[[parent.key]]` blocks. Setting a value it
/// already holds keeps its literal as written (no splices).
///
/// # Errors
///
/// As [`crate::edit`]; [`EditError::Unsupported`] for `null`, comments on
/// inline members and implicit tables, and moves of dotted-key tables whose
/// lines are interleaved with other members'.
pub fn edit(tree: &Tree, text: &str, op: &Op<'_>) -> Result<Vec<Splice>, EditError> {
	edit::edit(tree, text, op)
}

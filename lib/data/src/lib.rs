//! Structured data files as lossless trees.
//!
//! [`parse`] reads JSON (with JSONC and JSON5 syntax), JSON Lines, TOML,
//! YAML, INI, Java properties and dotenv text into a [`Tree`] whose nodes
//! know the bytes they came from: keys, values and comments. [`edit`] turns
//! an [`Op`] (set a value, rename a key, insert, remove, reorder, comment)
//! into the few [`Splice`]s that make that change and nothing else, so
//! comments, key order, quoting, alignment and blank lines survive.
//! [`decode`] reads BSON, `MessagePack` and CBOR into read-only trees.
//! [`schema`] validates a tree against a JSON Schema and describes what may
//! go where; [`net`] fetches schemas and other documents through an on-disk
//! cache.
//!
//! ```ignore
//! use stencil_data::{Format, New, Op, Seg};
//!
//! let text = "[server]\nport = 8080 # behind nginx\n";
//! let tree = stencil_data::parse(Format::Toml, text);
//! let port = tree.find(&[Seg::key("server"), Seg::key("port")]).unwrap();
//! let splices = stencil_data::edit(&tree, text, &Op::Set { node: port, value: New::Int(9090) })?;
//! assert_eq!(stencil_data::apply(text, &splices), "[server]\nport = 9090 # behind nginx\n");
//! ```
//!
//! # Architecture
//!
//! Every format module (`json`, `toml`, `yaml`, `ini`, `binary`) exposes a
//! `parse` into the shared [`Tree`] and, for text formats, an `edit` that
//! answers [`Op`]s with splices computed from the tree's spans and the
//! text around them. New entries copy their neighbours' formatting
//! (indentation, quote style, separators, inline or block layout).

pub mod binary;
mod edit;
mod format;
pub mod ini;
pub mod json;
pub mod net;
pub mod rules;
pub mod schema;
pub mod toml;
mod tree;
pub mod workflow;
pub mod yaml;

pub use edit::{EditError, New, Op, Splice, apply};
pub use format::Format;
pub use tree::{Comment, Comments, Key, Node, NodeId, Seg, SyntaxError, Tree, Value};

/// The error a YAML or TOML collection nested past [`binary::MAX_DEPTH`]
/// gets. It is skipped, so the descent stays off the stack's end.
const TOO_DEEP: &str = "collections nest too deep";

/// Parses `text` as `format` into a lossless tree; syntax errors land in
/// [`Tree::errors`] with as much of the tree as could be read. Binary
/// formats decode the text's bytes ([`decode`]).
pub fn parse(format: Format, text: &str) -> Tree {
	match format {
		Format::Json | Format::Jsonc | Format::Json5 | Format::Jsonl => json::parse(text, format),
		Format::Toml => toml::parse(text),
		Format::Yaml => yaml::parse(text),
		Format::Ini | Format::Properties | Format::Env => ini::parse(text, format),
		Format::Bson | Format::MsgPack | Format::Cbor => binary::decode(text.as_bytes(), format),
	}
}

/// Decodes `bytes` as `format`: binary formats into a read-only tree whose
/// spans are byte offsets of the encoding; text formats parse the bytes as
/// UTF-8 (invalid sequences replaced).
pub fn decode(format: Format, bytes: &[u8]) -> Tree {
	if format.is_binary() {
		binary::decode(bytes, format)
	} else {
		parse(format, &String::from_utf8_lossy(bytes))
	}
}

/// The splices that carry out `op` on `text`, which `tree` was parsed from.
///
/// The splices are sorted and do not overlap; [`apply`]ing them yields text
/// that parses to the tree with `op` done, every other byte unchanged.
///
/// # Errors
///
/// [`EditError::Broken`] when `tree` has syntax errors,
/// [`EditError::ReadOnly`] for binary formats, [`EditError::Missing`] for a
/// node the tree lacks, [`EditError::Unsupported`] for an op the format
/// cannot express (a comment in strict JSON), [`EditError::Invalid`] for a
/// literal that does not parse or a key the map already has.
pub fn edit(tree: &Tree, text: &str, op: &Op<'_>) -> Result<Vec<Splice>, EditError> {
	if !tree.errors.is_empty() {
		return Err(EditError::Broken);
	}
	match tree.format {
		Format::Json | Format::Jsonc | Format::Json5 | Format::Jsonl => json::edit(tree, text, op),
		Format::Toml => toml::edit(tree, text, op),
		Format::Yaml => yaml::edit(tree, text, op),
		Format::Ini | Format::Properties | Format::Env => ini::edit(tree, text, op),
		Format::Bson | Format::MsgPack | Format::Cbor => Err(EditError::ReadOnly(tree.format.name())),
	}
}

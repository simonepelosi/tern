//! BSON, `MessagePack` and CBOR decoded into read-only trees.
//!
//! Spans are byte ranges of the encoding: a value's from its first byte
//! (type, header or tag) to its last; a map member's entry starts at its
//! key's encoding (BSON: the element's type byte). Several top-level values
//! (concatenated BSON documents as `mongodump` writes them, `MessagePack` or
//! CBOR sequences) make the root a list ([`Tree::stream`]). Lengths read
//! from the input are checked against what remains before anything is
//! taken or allocated, containers nest at most [`MAX_DEPTH`] deep, and
//! truncated or corrupt input ends decoding with an error in
//! [`Tree::errors`] and the values read so far in the tree.

mod bson;
mod cbor;
mod msgpack;
#[cfg(test)]
mod tests;

use std::fmt::{self, Write as _};

use crate::{Format, Node, NodeId, SyntaxError, Tree, Value};

/// How deep containers (and CBOR tags) may nest.
pub const MAX_DEPTH: usize = 128;

/// Decodes `bytes` as `format` ([`Format::Bson`], [`Format::MsgPack`] or
/// [`Format::Cbor`]); spans are offsets into `bytes`, and what cannot be
/// decoded lands in [`Tree::errors`].
pub fn decode(bytes: &[u8], format: Format) -> Tree {
	let mut out = Out::default();
	match format {
		Format::Bson => bson::decode(bytes, &mut out),
		Format::MsgPack => msgpack::decode(bytes, &mut out),
		_ => cbor::decode(bytes, &mut out),
	}
	out.finish(format, bytes.len())
}

/// Why decoding stopped, and where.
struct Fail {
	at:      usize,
	message: String,
}

impl Fail {
	fn new(at: usize, message: impl Into<String>) -> Self {
		Self { at, message: message.into() }
	}

	/// The input ends at `at` where more was expected.
	fn eof(at: usize) -> Self {
		Self::new(at, "the data ends too early")
	}
}

/// A container key can itself contain maps with container keys. Bound the
/// text while formatting, before another round of quoting doubles it again.
struct KeyText {
	text:  String,
	limit: usize,
}

impl fmt::Write for KeyText {
	fn write_str(&mut self, s: &str) -> fmt::Result {
		if s.len() > self.limit - self.text.len() {
			return Err(fmt::Error);
		}
		self.text.push_str(s);
		Ok(())
	}
}

/// Decoded nodes before they become a tree (the root is chosen once the
/// number of top-level values is known).
#[derive(Default)]
struct Out {
	nodes:   Vec<Node>,
	parents: Vec<Option<usize>>,
	errors:  Vec<SyntaxError>,
}

impl Out {
	/// Adds `node` under `parent` (`None`: a top-level value).
	fn push(&mut self, parent: Option<usize>, node: Node) -> usize {
		self.nodes.push(node);
		self.parents.push(parent);
		self.nodes.len() - 1
	}

	/// Ends container `idx` at `end`.
	fn close(&mut self, idx: usize, end: usize) {
		let node = &mut self.nodes[idx];
		node.span.end = end;
		node.entry.end = end;
	}

	/// Drops the nodes from `len` on (a map key once read as text).
	fn truncate(&mut self, len: usize) {
		self.nodes.truncate(len);
		self.parents.truncate(len);
	}

	/// Records a recoverable problem (bad UTF-8) and goes on.
	fn warn(&mut self, span: std::ops::Range<usize>, message: &str) {
		self
			.errors
			.push(SyntaxError { span, message: message.to_owned() });
	}

	fn fail(&mut self, fail: Fail, len: usize) {
		let at = fail.at.min(len);
		self
			.errors
			.push(SyntaxError { span: at..(at + 1).min(len), message: fail.message });
	}

	/// A scalar key as text, a container key in JSON-like notation.
	fn key_text(&self, idx: usize, encoded: &[u8]) -> String {
		let value = &self.nodes[idx].value;
		if !value.is_container() {
			let mut key = scalar_text(value);
			// Keep the encoded-key namespace disjoint from ordinary map keys.
			if key.starts_with("~key:") {
				key.insert_str(0, "~key:");
			}
			return key;
		}
		// Leave room for ordinary expansions (even a one-byte `undefined`)
		// and for wide keys. If quoting outgrows that budget, use the full
		// encoding in hex rather than merging distinct keys by truncation.
		let mut out =
			KeyText { text: String::new(), limit: encoded.len().saturating_mul(16).max(1024) };
		if self.render(idx, &mut out).is_err() {
			return format!("~key:{}", hex(encoded));
		}
		out.text
	}

	/// Renders one subtree, returning the index immediately after it. Both
	/// decoders append nodes in preorder, so the next sibling follows the
	/// last descendant without a search.
	fn render(&self, idx: usize, out: &mut KeyText) -> Result<usize, fmt::Error> {
		let (open, close) = match &self.nodes[idx].value {
			Value::Map => ('{', '}'),
			Value::List => ('[', ']'),
			Value::Str(s) => {
				write!(out, "{s:?}")?;
				return Ok(idx + 1);
			},
			other => {
				out.write_str(&scalar_text(other))?;
				return Ok(idx + 1);
			},
		};
		out.write_char(open)?;
		let mut next = idx + 1;
		while self.parents.get(next) == Some(&Some(idx)) {
			if next != idx + 1 {
				out.write_str(", ")?;
			}
			if let Some(name) = self.nodes[next].name() {
				write!(out, "{name:?}: ")?;
			}
			next = self.render(next, out)?;
		}
		out.write_char(close)?;
		Ok(next)
	}

	fn finish(self, format: Format, len: usize) -> Tree {
		let Self { nodes, parents, errors } = self;
		let tops = parents.iter().filter(|p| p.is_none()).count();
		let mut ids: Vec<NodeId> = Vec::with_capacity(nodes.len());
		let mut nodes = nodes.into_iter();
		let mut tree = if tops == 1
			&& let Some(first) = nodes.next()
		{
			ids.push(NodeId::ROOT);
			Tree::new(format, first)
		} else {
			let mut tree = Tree::new(format, Node::new(Value::List, 0..len));
			tree.stream = true;
			tree
		};
		for node in nodes {
			let parent = parents[ids.len()].map_or(NodeId::ROOT, |p| ids[p]);
			ids.push(tree.add(parent, node));
		}
		tree.errors = errors;
		tree
	}
}

/// A scalar as text (the text of tagged CBOR values and non-string keys).
fn scalar_text(value: &Value) -> String {
	match value {
		Value::Str(s) | Value::Number(s) | Value::Date(s) => s.clone(),
		Value::Int(i) => i.to_string(),
		Value::Float(f) => float_text(*f),
		Value::Bool(b) => b.to_string(),
		Value::Null => "null".to_owned(),
		Value::Bytes(b) => format!("h'{}'", hex(b)),
		Value::Other { text, .. } => text.clone(),
		Value::Map => "{}".to_owned(),
		Value::List => "[]".to_owned(),
	}
}

fn float_text(f: f64) -> String {
	if f.is_nan() {
		"NaN".to_owned()
	} else if f.is_infinite() {
		if f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
	} else {
		format!("{f:?}")
	}
}

/// Lowercase hex.
fn hex(bytes: &[u8]) -> String {
	let mut out = String::with_capacity(bytes.len() * 2);
	for b in bytes {
		let _ = write!(out, "{b:02x}");
	}
	out
}

/// A UUID's canonical text (`8-4-4-4-12` hex digits).
fn uuid(bytes: &[u8]) -> String {
	let h = hex(bytes);
	format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// RFC 3339 UTC text for `secs` since the Unix epoch plus `nanos`
/// (fraction digits only as many as needed).
fn rfc3339(secs: i64, nanos: u32) -> String {
	let days = secs.div_euclid(86_400);
	let sod = secs.rem_euclid(86_400);
	// Howard Hinnant's civil_from_days.
	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z.rem_euclid(146_097);
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let day = doy - (153 * mp + 2) / 5 + 1;
	let month = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = yoe + era * 400 + i64::from(month <= 2);
	let mut out = format!(
		"{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
		sod / 3600,
		sod / 60 % 60,
		sod % 60
	);
	if nanos > 0 {
		let frac = format!("{nanos:09}");
		out.push('.');
		out.push_str(frac.trim_end_matches('0'));
	}
	out.push('Z');
	out
}

/// RFC 3339 text for fractional epoch seconds (`None`: not finite or out
/// of range).
fn rfc3339_float(secs: f64) -> Option<String> {
	if !secs.is_finite() || secs.abs() > 1e17 {
		return None;
	}
	let whole = secs.floor();
	let mut nanos = ((secs - whole) * 1e9).round() as u32;
	let mut whole = whole as i64;
	if nanos >= 1_000_000_000 {
		nanos -= 1_000_000_000;
		whole += 1;
	}
	Some(rfc3339(whole, nanos))
}

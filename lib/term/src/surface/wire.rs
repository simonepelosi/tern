//! TSP framing: splitting an APC body into verb, parameters and body,
//! reassembling chunked messages, and encoding terminal → program messages.
//!
//! ```text
//! ESC _ tsp ; <verb> [; <key>=<value>]* ; <body> ESC \
//! ```
//!
//! A segment after the verb is a parameter only when it looks like one
//! (`[A-Za-z0-9_-]+=` followed by printable ASCII other than `;`) and another
//! `;` follows it; the body is the rest, exactly as omp's `splitTspMessage`.
//! A body larger than the sender's limit arrives in chunks tagged `c=<id>`,
//! with `m=1` on every chunk but the last; the bodies join byte-wise. Every
//! chunk is split like a whole message, so a sender must not cut a body where
//! the next piece would start with a parameter-shaped segment
//! ([`tsp_chunks`]).

use std::{borrow::Cow, io};

use serde_json::Value;

use crate::{graphics::MAX_DATA_SZ, pb::term as pb};

/// The APC prefix of every TSP message (after `ESC _`).
pub(crate) const PREFIX: &[u8] = b"tsp;";
/// The largest body the terminal asks senders to emit before chunking.
pub(crate) const APC_LIMIT: usize = 65_536;
/// The largest joined message other than a frame: a 16 MiB blob in base64,
/// with room to spare.
pub(crate) const MAX_MESSAGE: usize = 24 << 20;
/// The largest joined frame (`f`). A frame is as large as the document it
/// builds, and a snapshot replays each surface's whole document as one frame,
/// so this has to admit every document a pane keeps; a frame building more
/// than the retention budget applies and retention trims it. The bound only
/// stops a runaway sequence, at what one kitty graphics command may already
/// accumulate ([`MAX_DATA_SZ`]).
pub(crate) const MAX_FRAME: usize = MAX_DATA_SZ;

/// A native producer's frame, in the same operation representation the
/// terminal document consumes after decoding external TSP.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Frame {
	/// The program's surface id (not the screen-local handle).
	pub sf:  Cow<'static, str>,
	/// Sequence number for acknowledgements and errors.
	pub s:   u64,
	/// Ordered operations. A malformed op is rejected individually, exactly
	/// as in an external frame.
	pub ops: Vec<Value>,
}

impl Frame {
	/// Writes the canonical external form for a recording or remote mirror.
	/// Local delivery consumes the frame itself, never these bytes.
	pub fn write_tsp(&self, out: &mut Vec<u8>) {
		let start = out.len();
		out.extend_from_slice(b"\x1b_tsp;f;");
		let body_at = out.len();
		serde_json::to_writer(&mut *out, self).expect("frame contains only JSON values");
		if out.len() - body_at <= APC_LIMIT {
			out.extend_from_slice(b"\x1b\\");
		} else {
			let body = out.split_off(body_at);
			out.truncate(start);
			chunked(out, "f", &format!("c=f{}", self.s), &body, APC_LIMIT);
		}
	}

	/// Keep the same size and JSON nesting limits as an external producer.
	/// The upper bound avoids measuring escaped text unless the frame could
	/// actually exceed the wire limit.
	pub(crate) fn check_body(&self, limit: usize) -> Result<(), String> {
		fn string_bound(s: &str) -> usize {
			s.len().saturating_mul(6).saturating_add(2)
		}
		fn visit(value: &Value, depth: u8, upper: &mut usize) -> bool {
			match value {
				Value::Object(map) => {
					if depth >= 127 {
						return false;
					}
					for (k, v) in map {
						*upper = upper.saturating_add(string_bound(k)).saturating_add(2);
						if !visit(v, depth + 1, upper) {
							return false;
						}
					}
				},
				Value::Array(arr) => {
					if depth >= 127 {
						return false;
					}
					for v in arr {
						if !visit(v, depth + 1, upper) {
							return false;
						}
					}
				},
				Value::String(s) => *upper = upper.saturating_add(string_bound(s)),
				_ => *upper = upper.saturating_add(32),
			}
			// Container delimiters and the comma in the parent, if any.
			*upper = upper.saturating_add(3);
			true
		}
		let mut upper = 48usize.saturating_add(string_bound(&self.sf));
		if !self.ops.iter().all(|op| visit(op, 2, &mut upper)) {
			return Err("malformed f body: recursion limit exceeded".into());
		}
		if upper > limit {
			struct Remaining(usize);
			impl io::Write for Remaining {
				fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
					self.0 = self
						.0
						.checked_sub(buf.len())
						.ok_or(io::ErrorKind::FileTooLarge)?;
					Ok(buf.len())
				}

				fn flush(&mut self) -> io::Result<()> {
					Ok(())
				}
			}
			if serde_json::to_writer(Remaining(limit), self).is_err() {
				return Err(format!("chunked f message c=f{} dropped: over {limit} bytes", self.s));
			}
		}
		Ok(())
	}
}

/// One complete TSP message, chunked at `limit` on safe boundaries. `chunk`
/// is the `c=...` parameter used only if multiple pieces are needed.
pub(crate) fn chunked(out: &mut Vec<u8>, verb: &str, chunk: &str, body: &[u8], limit: usize) {
	let mut pieces = tsp_chunks(body, limit).peekable();
	let mut split = false;
	while let Some(piece) = pieces.next() {
		out.extend_from_slice(b"\x1b_tsp;");
		out.extend_from_slice(verb.as_bytes());
		let more = pieces.peek().is_some();
		if split || more {
			split = true;
			out.push(b';');
			out.extend_from_slice(chunk.as_bytes());
			if more {
				out.extend_from_slice(b";m=1");
			}
		}
		out.push(b';');
		out.extend_from_slice(piece);
		out.extend_from_slice(b"\x1b\\");
	}
}

/// One TSP message: verb, parameters and body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
	/// The one-letter verb (longer ones are carried and ignored).
	pub(crate) verb:   String,
	/// `key=value` parameters, in order.
	pub(crate) params: Vec<(String, String)>,
	/// The raw body.
	pub(crate) body:   Vec<u8>,
}

impl Message {
	/// A parameter's value.
	#[cfg(test)]
	pub(crate) fn param(&self, key: &str) -> Option<&str> {
		self
			.params
			.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	}

	/// Borrows this message as a [`MessageRef`].
	pub(crate) fn as_ref(&self) -> MessageRef<'_> {
		let mut params = ParamsRef::new();
		for (k, v) in &self.params {
			params.push((k.as_str(), v.as_str()));
		}
		MessageRef { verb: Cow::Borrowed(self.verb.as_str()), params, body: self.body.as_slice() }
	}
}

/// Borrowed `key=value` parameters, kept inline for the common small counts
/// (`c=...;m=1`, `mime=...`, snapshot `key=...;buf=...`) so chunked frames
/// allocate nothing per chunk.
#[derive(Clone, Debug)]
pub(crate) enum ParamsRef<'a> {
	Inline { items: [(&'a str, &'a str); 4], len: u8 },
	Spill(Vec<(&'a str, &'a str)>),
}

impl<'a> ParamsRef<'a> {
	const fn new() -> Self {
		Self::Inline { items: [("", ""); 4], len: 0 }
	}

	pub(crate) fn as_slice(&self) -> &[(&'a str, &'a str)] {
		match self {
			Self::Inline { items, len } => &items[..usize::from(*len)],
			Self::Spill(vec) => vec.as_slice(),
		}
	}

	pub(crate) const fn is_empty(&self) -> bool {
		match self {
			Self::Inline { len, .. } => *len == 0,
			Self::Spill(vec) => vec.is_empty(),
		}
	}

	fn push(&mut self, pair: (&'a str, &'a str)) {
		match self {
			Self::Inline { items, len } => {
				let at = usize::from(*len);
				if at < items.len() {
					items[at] = pair;
					*len += 1;
				} else {
					let mut vec = Vec::with_capacity(8);
					vec.extend_from_slice(items);
					vec.push(pair);
					*self = Self::Spill(vec);
				}
			},
			Self::Spill(vec) => vec.push(pair),
		}
	}
}

impl PartialEq for ParamsRef<'_> {
	fn eq(&self, other: &Self) -> bool {
		self.as_slice() == other.as_slice()
	}
}

impl Eq for ParamsRef<'_> {}

/// One borrowed TSP message: verb, parameters and body slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MessageRef<'a> {
	/// The one-letter verb (longer ones are carried and ignored).
	pub(crate) verb:   Cow<'a, str>,
	/// `key=value` parameters, in order.
	pub(crate) params: ParamsRef<'a>,
	/// The raw body.
	pub(crate) body:   &'a [u8],
}

impl MessageRef<'_> {
	/// A parameter's value.
	pub(crate) fn param(&self, key: &str) -> Option<&str> {
		self
			.params
			.as_slice()
			.iter()
			.find(|(k, _)| *k == key)
			.map(|(_, v)| *v)
	}

	/// Clones into an owned [`Message`].
	#[cfg(any(native, test))]
	pub(crate) fn to_owned(&self) -> Message {
		Message {
			verb:   self.verb.as_ref().to_owned(),
			params: self
				.params
				.as_slice()
				.iter()
				.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
				.collect(),
			body:   self.body.to_vec(),
		}
	}
}

/// Splits the APC data after `tsp;` into a borrowed message, `None` when it
/// has no verb. Stops on byte 0 of a JSON payload (`{`, `[`, `"`) without
/// scanning the body for `;`.
pub(crate) fn split_ref(inner: &[u8]) -> Option<MessageRef<'_>> {
	let Some(semi) = memchr::memchr(b';', inner) else {
		return (!inner.is_empty()).then(|| MessageRef {
			verb:   String::from_utf8_lossy(inner),
			params: ParamsRef::new(),
			body:   &[],
		});
	};
	if semi == 0 {
		return None;
	}
	let verb = String::from_utf8_lossy(&inner[..semi]);
	let mut params = ParamsRef::new();
	let mut pos = semi + 1;
	while let Some((key, value, consumed)) = next_parameter(&inner[pos..]) {
		params.push((key, value));
		pos += consumed;
	}
	Some(MessageRef { verb, params, body: &inner[pos..] })
}

/// Splits the APC data after `tsp;` into an owned message, `None` when it has
/// no verb.
#[cfg(test)]
pub(crate) fn split(inner: &[u8]) -> Option<Message> {
	split_ref(inner).map(|message| message.to_owned())
}

/// Parses one leading `key=value;` parameter segment
/// (`^[A-Za-z0-9_-]+=[\x21-\x3a\x3c-\x7e]*;`), returning `(key, value, len)`
/// including the trailing `;`. Stops immediately on any byte that cannot
/// start a key (such as `{`, `"`, `[`).
fn next_parameter(rest: &[u8]) -> Option<(&str, &str, usize)> {
	let key_len = rest.iter().take_while(|&&b| key_byte(b)).count();
	if key_len == 0 || rest.get(key_len) != Some(&b'=') {
		return None;
	}
	let val_start = key_len + 1;
	let val_len = rest[val_start..]
		.iter()
		.take_while(|&&b| value_byte(b))
		.count();
	let end = val_start + val_len;
	if rest.get(end) != Some(&b';') {
		return None;
	}
	// Both slices matched ASCII-only predicates above.
	let key = std::str::from_utf8(&rest[..key_len]).ok()?;
	let value = std::str::from_utf8(&rest[val_start..end]).ok()?;
	Some((key, value, end + 1))
}

/// A byte of a parameter key.
const fn key_byte(b: u8) -> bool {
	b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// A byte of a parameter value: printable ASCII other than `;`.
const fn value_byte(b: u8) -> bool {
	b >= 0x21 && b <= 0x7e && b != b';'
}

/// Where the run of bytes matching `member` that starts at or before `at`
/// ends, remembering the last run so nearby positions do not scan it again.
struct RunEnds<'a, F> {
	bytes:  &'a [u8],
	member: F,
	from:   usize,
	end:    usize,
}

impl<'a, F: FnMut(u8) -> bool> RunEnds<'a, F> {
	const fn new(bytes: &'a [u8], member: F) -> Self {
		Self { bytes, member, from: usize::MAX, end: 0 }
	}

	fn end(&mut self, at: usize) -> usize {
		if at >= self.from && at <= self.end {
			return self.end;
		}
		let mut i = at;
		while i != self.from && i < self.bytes.len() {
			let byte = self.bytes[i];
			if !(self.member)(byte) {
				break;
			}
			i += 1;
		}
		if i != self.from {
			self.end = i;
		}
		self.from = at;
		self.end
	}
}

/// The last key and value runs in a body, so a cut does not rescan runs that
/// earlier cuts already looked at.
struct Lookahead<'a, K, V> {
	bytes: &'a [u8],
	key:   RunEnds<'a, K>,
	value: RunEnds<'a, V>,
}

impl<'a, K: FnMut(u8) -> bool, V: FnMut(u8) -> bool> Lookahead<'a, K, V> {
	const fn new(bytes: &'a [u8], key: K, value: V) -> Self {
		Self { bytes, key: RunEnds::new(bytes, key), value: RunEnds::new(bytes, value) }
	}

	fn leads_with_parameter(&mut self, at: usize) -> bool {
		let eq = self.key.end(at);
		if eq == at || self.bytes.get(eq) != Some(&b'=') {
			return false;
		}
		let end = self.value.end(eq + 1);
		self.bytes.get(end) == Some(&b';')
	}

	fn key_byte(&mut self, byte: u8) -> bool {
		(self.key.member)(byte)
	}
}

/// Splits a TSP message body into chunk bodies that a receiver's parser reads
/// back whole.
///
/// A sender writes them as `c=<id>` messages with `m=1` on all but the last.
/// Each chunk is `limit` bytes or shorter, cut at the nearest point before
/// (when there is none before, after) where a cut is safe: on a UTF-8
/// character boundary, and where the next piece doesn't lead with a
/// parameter-shaped segment (`key=value;`), which the parser would read as a
/// parameter of that chunk and drop from its body. The cut before a `;` is
/// always safe, so a body with a `;` in every `limit` bytes chunks within
/// `limit`. A body of at most `limit` bytes is one chunk; an empty one has
/// none.
pub fn tsp_chunks(body: &[u8], limit: usize) -> impl Iterator<Item = &[u8]> {
	tsp_chunks_with(body, limit, key_byte, value_byte)
}

fn tsp_chunks_with(
	body: &[u8],
	limit: usize,
	key: impl FnMut(u8) -> bool,
	value: impl FnMut(u8) -> bool,
) -> impl Iterator<Item = &[u8]> {
	Chunks::new(body, limit, key, value)
}

struct Chunks<'a, K, V> {
	body:      &'a [u8],
	limit:     usize,
	start:     usize,
	lookahead: Lookahead<'a, K, V>,
}

impl<'a, K: FnMut(u8) -> bool, V: FnMut(u8) -> bool> Chunks<'a, K, V> {
	const fn new(body: &'a [u8], limit: usize, key: K, value: V) -> Self {
		Self { body, limit, start: 0, lookahead: Lookahead::new(body, key, value) }
	}
}

impl<'a, K: FnMut(u8) -> bool, V: FnMut(u8) -> bool> Iterator for Chunks<'a, K, V> {
	type Item = &'a [u8];

	fn next(&mut self) -> Option<Self::Item> {
		if self.start >= self.body.len() {
			return None;
		}
		let end = chunk_end(self.body, &mut self.lookahead, self.start, self.limit);
		let piece = &self.body[self.start..end];
		self.start = end;
		Some(piece)
	}
}

/// Where the chunk of `body` starting at `start` ends ([`tsp_chunks`]).
fn chunk_end<K: FnMut(u8) -> bool, V: FnMut(u8) -> bool>(
	body: &[u8],
	lookahead: &mut Lookahead<'_, K, V>,
	start: usize,
	limit: usize,
) -> usize {
	let target = start.saturating_add(limit.max(1));
	if target >= body.len() {
		return body.len();
	}
	// Every byte of a parameter's key leads with that parameter, and the byte
	// on either side of the key does not, so one look decides a whole key.
	let mut at = target;
	if lookahead.leads_with_parameter(at) {
		while at > start && lookahead.key_byte(body[at]) {
			at -= 1;
		}
	}
	while at > start && body[at] & 0xc0 == 0x80 {
		at -= 1;
	}
	if at > start {
		return at;
	}
	at = target + 1;
	while at < body.len() && body[at] & 0xc0 == 0x80 {
		at += 1;
	}
	if at < body.len() && lookahead.leads_with_parameter(at) {
		while at < body.len() && lookahead.key_byte(body[at]) {
			at += 1;
		}
	}
	at
}

/// A chunk sequence being joined.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
	/// The verb every chunk carries.
	verb:   String,
	/// The sender's chunk id (`c=`).
	chunk:  String,
	/// The first chunk's parameters (bar `c` and `m`).
	params: Vec<(String, String)>,
	/// The bodies so far; `None` once the sequence passed its limit, its
	/// remaining chunks then being skipped up to its last.
	body:   Option<Vec<u8>>,
}

/// What feeding one message to the reassembler gave.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Joined<'a> {
	/// A whole non-chunked message, borrowed straight from the APC input.
	Borrowed(MessageRef<'a>),
	/// A whole reassembled chunked message.
	Owned(Message),
	/// A chunk was stored; nothing to handle yet.
	Partial,
}

/// Reassembles chunked messages. One sequence is joined at a time: senders
/// write a chunked message's chunks back to back, so any other TSP message
/// in between interrupts (and drops) it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Reassembler {
	/// The sequence in progress.
	pending: Option<Pending>,
}

impl Reassembler {
	/// An independent message interrupts any outstanding chunk sequence.
	pub(crate) fn interrupt(&mut self) -> Option<String> {
		let pending = self.pending.take()?;
		pending.body.map(|_| {
			format!("chunked {} message c={} dropped: interrupted", pending.verb, pending.chunk)
		})
	}

	/// Feeds one borrowed message directly into the reassembler, copying its
	/// body once into the joined buffer for chunked messages and never for
	/// unchunked ones. Returns what to handle, plus the error message of a
	/// sequence it dropped on the way.
	pub(crate) fn feed<'a>(
		&mut self,
		message: MessageRef<'a>,
	) -> (Option<Joined<'a>>, Option<String>) {
		let mut dropped = None;
		let chunk = message.param("c");
		let more = message.param("m") == Some("1");
		if self.pending.as_ref().is_some_and(|pending| {
			chunk != Some(pending.chunk.as_str()) || message.verb.as_ref() != pending.verb
		}) {
			dropped = self.interrupt();
		}
		let Some(chunk) = chunk else {
			return (Some(Joined::Borrowed(message)), dropped);
		};
		let pending = self.pending.get_or_insert_with(|| Pending {
			verb:   message.verb.as_ref().to_owned(),
			chunk:  chunk.to_owned(),
			params: message
				.params
				.as_slice()
				.iter()
				.filter(|(k, _)| *k != "c" && *k != "m")
				.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
				.collect(),
			body:   Some(Vec::new()),
		});
		let Some(body) = pending.body.as_mut() else {
			// The rest of a sequence dropped for its size: no message of its own.
			if !more {
				self.pending = None;
			}
			return (None, dropped);
		};
		let limit = if pending.verb == "f" {
			MAX_FRAME
		} else {
			MAX_MESSAGE
		};
		if body.len() + message.body.len() > limit {
			pending.body = None;
			if !more {
				self.pending = None;
			}
			return (
				None,
				Some(format!("chunked {} message c={chunk} dropped: over {limit} bytes", message.verb)),
			);
		}
		body.extend_from_slice(message.body);
		if more {
			return (Some(Joined::Partial), dropped);
		}
		let Pending { verb, params, body, .. } = self.pending.take().expect("just stored");
		let body = body.expect("still joining");
		(Some(Joined::Owned(Message { verb, params, body })), dropped)
	}

	/// Forgets the sequence in progress, silently (RIS, or the program went
	/// away).
	pub(crate) fn reset(&mut self) {
		self.pending = None;
	}

	/// Drops a sequence of what a screen's outline passes over; one that opens
	/// or closes a surface, or asks, goes on.
	pub(crate) fn outline(&mut self) {
		self
			.pending
			.take_if(|pending| !matches!(pending.verb.as_str(), "q" | "o" | "x"));
	}

	/// The sequence in progress, for a mirror that gets the rest of it
	/// ([`Self::restore`]).
	pub(crate) fn save(&self) -> Option<pb::SurfaceChunks> {
		self.pending.as_ref().map(|pending| pb::SurfaceChunks {
			verb:   pending.verb.clone(),
			chunk:  pending.chunk.clone(),
			params: pending
				.params
				.iter()
				.map(|(name, value)| pb::SurfaceParam { name: name.clone(), value: value.clone() })
				.collect(),
			body:   pending.body.clone(),
		})
	}

	/// Goes on with the sequence another reassembler had in progress
	/// ([`Self::save`]).
	pub(crate) fn restore(&mut self, saved: pb::SurfaceChunks) {
		self.pending = Some(Pending {
			verb:   saved.verb,
			chunk:  saved.chunk,
			params: saved
				.params
				.into_iter()
				.map(|p| (p.name, p.value))
				.collect(),
			body:   saved.body,
		});
	}
}

/// `ESC _ tsp;<verb>;<json> ESC \`.
pub(crate) fn encode(verb: &str, value: &Value) -> Vec<u8> {
	let body = value.to_string();
	let mut out = Vec::with_capacity(body.len() + verb.len() + 8);
	out.extend_from_slice(b"\x1b_tsp;");
	out.extend_from_slice(verb.as_bytes());
	out.push(b';');
	out.extend_from_slice(body.as_bytes());
	out.extend_from_slice(b"\x1b\\");
	out
}

/// `ESC _ tsp;<verb>;<params>;<json> ESC \` with `params` already joined
/// (`k=v;k=v`).
pub(crate) fn encode_with(verb: &str, params: &str, value: &Value) -> Vec<u8> {
	let body = value.to_string();
	let mut out = Vec::with_capacity(body.len() + verb.len() + params.len() + 9);
	out.extend_from_slice(b"\x1b_tsp;");
	out.extend_from_slice(verb.as_bytes());
	out.push(b';');
	out.extend_from_slice(params.as_bytes());
	out.push(b';');
	out.extend_from_slice(body.as_bytes());
	out.extend_from_slice(b"\x1b\\");
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn msg(s: &str) -> Message {
		split(s.as_bytes()).expect("a message")
	}

	fn msg_ref(s: &str) -> MessageRef<'_> {
		split_ref(s.as_bytes()).expect("a message")
	}

	#[test]
	fn native_frame_limits_match_encoded_external_frames() {
		let mut frame = Frame {
			sf:  "p".into(),
			s:   u64::MAX,
			ops: vec![serde_json::json!(["text", "n", "replace", "\0\"\\界"])],
		};
		let len = serde_json::to_vec(&frame).unwrap().len();
		assert!(frame.check_body(len).is_ok());
		assert!(frame.check_body(len - 1).is_err());

		let mut value = Value::Null;
		for _ in 0..124 {
			value = Value::Array(vec![value]);
		}
		frame.ops = vec![value];
		for _ in 0..4 {
			let body = serde_json::to_vec(&frame).unwrap();
			assert_eq!(
				frame.check_body(MAX_FRAME).is_ok(),
				serde_json::from_slice::<Value>(&body).is_ok()
			);
			let value = std::mem::take(&mut frame.ops[0]);
			frame.ops[0] = Value::Array(vec![value]);
		}
	}

	#[test]
	fn parameters_stop_at_the_first_segment_that_is_not_one() {
		let m = msg("b;c=ab;mime=image/png;QUJD");
		assert_eq!(m.verb, "b");
		assert_eq!(m.param("c"), Some("ab"));
		assert_eq!(m.param("mime"), Some("image/png"));
		assert_eq!(m.body, b"QUJD");
		// A JSON body with `;` and `=` inside stays whole.
		let m = msg(r#"f;{"a":"x=1;y"}"#);
		assert!(m.params.is_empty());
		assert_eq!(m.body, br#"{"a":"x=1;y"}"#);
		assert_eq!(msg("q").body, b"");
		assert!(split(b";x").is_none());
	}

	#[test]
	fn tsp_chunks_never_leave_a_parameter_shaped_piece() {
		let body = r#"{"t":"...abc=def;ghi é"}"#.as_bytes();
		let pieces: Vec<&[u8]> = tsp_chunks(body, 9).collect();
		// The naive cut at 9 would start the next piece with `abc=def;`.
		assert_eq!(pieces[0].len(), 8);
		for piece in &pieces {
			assert!(!piece.is_empty());
			assert!(std::str::from_utf8(piece).is_ok(), "{piece:?}");
			let m = split(&[b"f;c=1;m=1;".as_slice(), piece].concat()).expect("a message");
			assert_eq!(&m.body, piece);
		}
		assert_eq!(pieces.concat(), body);
	}

	#[test]
	fn tsp_chunks_cut_around_long_parameters() {
		const LIMIT: usize = 1 << 12;
		let mut body = vec![b'a'; LIMIT + 10];
		body.push(b'=');
		body.extend(std::iter::repeat_n(b'b', LIMIT));
		body.push(b';');
		let pieces: Vec<&[u8]> = tsp_chunks(&body, LIMIT).collect();
		let lengths: Vec<usize> = pieces.iter().map(|piece| piece.len()).collect();
		assert_eq!(lengths, [LIMIT + 10, LIMIT, 2]);
		assert_eq!(pieces.concat(), body);

		let mut prefixed = b"{\"\xc3\xa9".to_vec();
		prefixed.extend_from_slice(&body);
		let lengths: Vec<usize> = tsp_chunks(&prefixed, LIMIT).map(<[u8]>::len).collect();
		assert_eq!(lengths, [2, LIMIT + 12, LIMIT, 2]);
	}

	#[test]
	fn tsp_chunks_scan_long_runs_once_across_cuts() {
		let cases =
			[format!("{}=b;", "a".repeat(4000)), "a".repeat(4000), format!("{};", "a=".repeat(2000))];
		for body in cases {
			let body = body.into_bytes();
			let reads = std::cell::Cell::new(0usize);
			let mut pieces = tsp_chunks_with(
				&body,
				16,
				|byte| {
					reads.set(reads.get() + 1);
					key_byte(byte)
				},
				|byte| {
					reads.set(reads.get() + 1);
					value_byte(byte)
				},
			);
			let total: usize = pieces.by_ref().map(<[u8]>::len).sum();
			assert_eq!(total, body.len());
			assert!(reads.get() < body.len() * 10, "{} reads for {} bytes", reads.get(), body.len());
		}
	}

	#[test]
	fn chunks_join_and_interruptions_drop_them() {
		let mut r = Reassembler::default();
		assert_eq!(r.feed(msg_ref("f;c=1;m=1;ab")), (Some(Joined::Partial), None));
		let (whole, dropped) = r.feed(msg_ref("f;c=1;cd"));
		assert_eq!(
			whole,
			Some(Joined::Owned(Message {
				verb:   "f".into(),
				params: vec![],
				body:   b"abcd".to_vec(),
			}))
		);
		assert!(dropped.is_none());
		r.feed(msg_ref("f;c=2;m=1;ab"));
		let (whole, dropped) = r.feed(msg_ref("o;{}"));
		assert!(matches!(whole, Some(Joined::Borrowed(m)) if m.verb == "o"));
		assert!(dropped.is_some_and(|d| d.contains("interrupted")));
	}

	#[test]
	fn a_sequence_over_its_limit_drops_whole_and_its_tail_is_no_message() {
		let mut r = Reassembler::default();
		let body = vec![b'A'; MAX_MESSAGE / 3];
		let more_buf = [b"b;c=1;m=1;".as_slice(), &body].concat();
		let last_buf = [b"b;c=1;".as_slice(), &body].concat();
		let chunk =
			|more: bool| split_ref(if more { &more_buf } else { &last_buf }).expect("a message");
		let overflow = |r: &mut Reassembler| {
			for _ in 0..3 {
				assert_eq!(r.feed(chunk(true)), (Some(Joined::Partial), None));
			}
			r.feed(chunk(true))
		};
		let over = format!("chunked b message c=1 dropped: over {MAX_MESSAGE} bytes");
		assert_eq!(overflow(&mut r), (None, Some(over)));
		// Its remaining chunks join nothing and report nothing.
		assert_eq!(r.feed(chunk(true)), (None, None));
		assert_eq!(r.feed(chunk(false)), (None, None));
		assert!(
			matches!(r.feed(msg_ref("o;{}")), (Some(Joined::Borrowed(m)), None) if m.verb == "o")
		);
		// Cut short by another message, it isn't reported again.
		overflow(&mut r);
		assert!(matches!(r.feed(msg_ref("o;{}")), (Some(Joined::Borrowed(_)), None)));
	}
}

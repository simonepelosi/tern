//! CBOR (RFC 8949): one item or a sequence of them (RFC 8742).

use std::fmt::Write as _;

use super::{Fail, MAX_DEPTH, Out, rfc3339, rfc3339_float, scalar_text, uuid};
use crate::{Key, Node, Value};

/// Bignums longer than this many bytes are shown in hex rather than
/// converted to decimal (quadratic in the length).
const MAX_BIGNUM: usize = 1024;

pub(super) fn decode(bytes: &[u8], out: &mut Out) {
	let mut dec = Dec { b: bytes, pos: 0, out };
	while dec.pos < bytes.len() {
		if let Err(fail) = dec.item(None, None, 0) {
			dec.out.fail(fail, bytes.len());
			break;
		}
	}
}

/// An item's head: major type, additional information and its argument
/// (`None`: indefinite length).
struct Head {
	major: u8,
	info:  u8,
	arg:   Option<u64>,
}

struct Dec<'a, 'o> {
	b:   &'a [u8],
	pos: usize,
	out: &'o mut Out,
}

impl<'a> Dec<'a, '_> {
	fn take(&mut self, n: u64) -> Result<&'a [u8], Fail> {
		let rest = self.b.len() - self.pos;
		if n > rest as u64 {
			return Err(Fail::eof(self.b.len()));
		}
		let bytes = &self.b[self.pos..self.pos + n as usize];
		self.pos += n as usize;
		Ok(bytes)
	}

	fn head(&mut self) -> Result<Head, Fail> {
		let start = self.pos;
		let ib = self.take(1)?[0];
		let (major, info) = (ib >> 5, ib & 0x1f);
		let arg = match info {
			0..=23 => Some(info.into()),
			24 => Some(self.take(1)?[0].into()),
			25 => Some(u16::from_be_bytes(self.take(2)?.try_into().unwrap_or_default()).into()),
			26 => Some(u32::from_be_bytes(self.take(4)?.try_into().unwrap_or_default()).into()),
			27 => Some(u64::from_be_bytes(self.take(8)?.try_into().unwrap_or_default())),
			28..=30 => {
				return Err(Fail::new(start, format!("reserved additional information {info}")));
			},
			_ => None,
		};
		if arg.is_none() && matches!(major, 0 | 1 | 6) {
			return Err(Fail::new(start, "an indefinite length is not allowed here"));
		}
		Ok(Head { major, info, arg })
	}

	/// Whether a break (`0xff`) is next; consumes it.
	fn at_break(&mut self) -> Result<bool, Fail> {
		match self.b.get(self.pos) {
			None => Err(Fail::eof(self.b.len())),
			Some(0xff) => {
				self.pos += 1;
				Ok(true)
			},
			Some(_) => Ok(false),
		}
	}

	/// A byte or text string's bytes (indefinite: its definite chunks
	/// joined).
	fn chunks(&mut self, head: &Head, start: usize) -> Result<Vec<u8>, Fail> {
		if let Some(n) = head.arg {
			return Ok(self.take(n)?.to_vec());
		}
		let mut out = Vec::new();
		while !self.at_break()? {
			let at = self.pos;
			let chunk = self.head()?;
			let Some(n) = chunk.arg.filter(|_| chunk.major == head.major) else {
				return Err(Fail::new(
					at,
					format!("a chunk of the string at {start} has the wrong type"),
				));
			};
			out.extend_from_slice(self.take(n)?);
		}
		Ok(out)
	}

	/// One item, a member of `parent` under `key` (whose encoding starts
	/// the entry); returns its node.
	fn item(
		&mut self,
		parent: Option<usize>,
		key: Option<Key>,
		depth: usize,
	) -> Result<usize, Fail> {
		if depth >= MAX_DEPTH {
			return Err(Fail::new(self.pos, "items nest too deep"));
		}
		let start = self.pos;
		let head = self.head()?;
		let value = match head.major {
			0 => {
				let n = head.arg.unwrap_or_default();
				i64::try_from(n).map_or_else(|_| Value::Number(n.to_string()), Value::Int)
			},
			1 => {
				let n = head.arg.unwrap_or_default();
				i64::try_from(n).map_or_else(
					|_| Value::Number(format!("-{}", u128::from(n) + 1)),
					|n| Value::Int(-1 - n),
				)
			},
			2 => Value::Bytes(self.chunks(&head, start)?),
			3 => {
				let bytes = self.chunks(&head, start)?;
				Value::Str(String::from_utf8(bytes).unwrap_or_else(|e| {
					self.out.warn(start..self.pos, "invalid UTF-8");
					String::from_utf8_lossy(e.as_bytes()).into_owned()
				}))
			},
			4 | 5 => return self.container(start, parent, key, head, depth),
			6 => return self.tagged(start, parent, key, head.arg.unwrap_or_default(), depth),
			_ => simple(&head, start)?,
		};
		let end = self.pos;
		let entry = key.as_ref().map_or(start, |k| k.span.start)..end;
		Ok(self
			.out
			.push(parent, Node { key, entry, ..Node::new(value, start..end) }))
	}

	fn container(
		&mut self,
		start: usize,
		parent: Option<usize>,
		key: Option<Key>,
		head: Head,
		depth: usize,
	) -> Result<usize, Fail> {
		let map = head.major == 5;
		let value = if map { Value::Map } else { Value::List };
		let entry = key.as_ref().map_or(start, |k| k.span.start)..start;
		let idx = self
			.out
			.push(parent, Node { key, entry, ..Node::new(value, start..start) });
		let mut read = || -> Result<(), Fail> {
			match head.arg {
				Some(n) => {
					for _ in 0..n {
						self.member(idx, map, depth)?;
					}
				},
				None => {
					while !self.at_break()? {
						self.member(idx, map, depth)?;
					}
				},
			}
			Ok(())
		};
		if let Err(fail) = read() {
			self.out.close(idx, fail.at.min(self.b.len()));
			return Err(fail);
		}
		self.out.close(idx, self.pos);
		Ok(idx)
	}

	fn member(&mut self, idx: usize, map: bool, depth: usize) -> Result<(), Fail> {
		let key = if map {
			let start = self.pos;
			let mark = self.out.nodes.len();
			let read = self.item(Some(idx), None, depth + 1);
			let name = read.map(|k| self.out.key_text(k, &self.b[start..self.pos]));
			self.out.truncate(mark);
			Some(Key { name: name?, span: start..self.pos })
		} else {
			None
		};
		self.item(Some(idx), key, depth + 1).map(drop)
	}

	/// Tag `tag` (its head at `start`) over the next item: dates, bignums
	/// and UUIDs become their values, the self-describe tag is dropped,
	/// other tags over scalars are noted as `tag N`.
	fn tagged(
		&mut self,
		start: usize,
		parent: Option<usize>,
		key: Option<Key>,
		tag: u64,
		depth: usize,
	) -> Result<usize, Fail> {
		let keyed = key.is_some();
		let idx = self.item(parent, key, depth + 1)?;
		let node = &mut self.out.nodes[idx];
		node.span.start = start;
		if !keyed {
			node.entry.start = start;
		}
		let value = match (tag, &node.value) {
			(55799, _) => None,
			(0, Value::Str(s)) => Some(Value::Date(s.clone())),
			(1, Value::Int(secs)) => Some(Value::Date(rfc3339(*secs, 0))),
			(1, Value::Float(secs)) => rfc3339_float(*secs).map(Value::Date),
			(2 | 3, Value::Bytes(bytes)) => Some(Value::Number(bignum(bytes, tag == 3))),
			(37, Value::Bytes(bytes)) if bytes.len() == 16 => {
				Some(Value::Other { tag: "UUID".to_owned(), text: uuid(bytes) })
			},
			(_, v) if v.is_container() => None,
			(_, v) => Some(Value::Other { tag: format!("tag {tag}"), text: scalar_text(v) }),
		};
		if let Some(value) = value {
			node.value = value;
		}
		Ok(idx)
	}
}

/// A major type 7 item: simple values and floats.
fn simple(head: &Head, start: usize) -> Result<Value, Fail> {
	let arg = head
		.arg
		.ok_or_else(|| Fail::new(start, "a break outside an indefinite-length item"))?;
	Ok(match head.info {
		20 => Value::Bool(false),
		21 => Value::Bool(true),
		22 => Value::Null,
		23 => Value::Other { tag: "undefined".to_owned(), text: "undefined".to_owned() },
		24 if arg < 32 => {
			return Err(Fail::new(start, format!("simple value {arg} must be one byte")));
		},
		25 => Value::Float(half(arg as u16)),
		26 => Value::Float(f32::from_bits(arg as u32).into()),
		27 => Value::Float(f64::from_bits(arg)),
		_ => Value::Other { tag: "simple".to_owned(), text: format!("simple({arg})") },
	})
}

/// An IEEE 754 half-precision float (RFC 8949 Appendix D).
fn half(h: u16) -> f64 {
	let exp = i32::from((h >> 10) & 0x1f);
	let mant = f64::from(h & 0x3ff);
	let v = match exp {
		0 => mant * 2f64.powi(-24),
		31 if mant == 0.0 => f64::INFINITY,
		31 => f64::NAN,
		_ => (mant + 1024.0) * 2f64.powi(exp - 25),
	};
	if h & 0x8000 == 0 { v } else { -v }
}

/// A big-endian unsigned bignum as decimal text; `negative`: `-1 - n`
/// (tag 3). Past [`MAX_BIGNUM`] bytes, hex.
fn bignum(bytes: &[u8], negative: bool) -> String {
	let bytes = &bytes[bytes.iter().take_while(|&&b| b == 0).count()..];
	let sign = if negative { "-" } else { "" };
	if bytes.len() > MAX_BIGNUM {
		return format!("{sign}0x{}", super::hex(bytes));
	}
	// Little-endian limbs of 10⁹.
	const BASE: u64 = 1_000_000_000;
	let mut limbs: Vec<u64> = vec![0];
	for &b in bytes {
		let mut carry = u64::from(b);
		for limb in &mut limbs {
			let v = *limb * 256 + carry;
			*limb = v % BASE;
			carry = v / BASE;
		}
		while carry > 0 {
			limbs.push(carry % BASE);
			carry /= BASE;
		}
	}
	if negative {
		let mut carry = 1;
		for limb in &mut limbs {
			let v = *limb + carry;
			*limb = v % BASE;
			carry = v / BASE;
		}
		if carry > 0 {
			limbs.push(carry);
		}
	}
	let mut out = String::from(sign);
	let mut rev = limbs.iter().rev();
	out.push_str(&rev.next().copied().unwrap_or_default().to_string());
	for limb in rev {
		let _ = write!(out, "{limb:09}");
	}
	out
}

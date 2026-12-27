//! BSON (bsonspec.org 1.1): documents, possibly concatenated.

use std::fmt::Write as _;

use super::{Fail, MAX_DEPTH, Out, hex, rfc3339, uuid};
use crate::{Key, Node, Value};

pub(super) fn decode(bytes: &[u8], out: &mut Out) {
	let mut dec = Dec { b: bytes, out };
	let mut pos = 0;
	while pos < bytes.len() {
		let idx = dec.out.push(None, Node::new(Value::Map, pos..pos));
		match dec.document(pos, bytes.len(), idx, 0) {
			Ok(end) => pos = end,
			Err(fail) => {
				dec.out.close(idx, fail.at.min(bytes.len()));
				dec.out.fail(fail, bytes.len());
				break;
			},
		}
	}
}

struct Dec<'a, 'o> {
	b:   &'a [u8],
	out: &'o mut Out,
}

impl Dec<'_, '_> {
	/// `n` bytes at `at`, all before `limit`.
	fn take(&self, at: usize, n: usize, limit: usize) -> Result<&[u8], Fail> {
		if at > limit || n > limit - at {
			return Err(Fail::eof(limit));
		}
		Ok(&self.b[at..at + n])
	}

	fn array<const N: usize>(&self, at: usize, limit: usize) -> Result<[u8; N], Fail> {
		let mut a = [0; N];
		a.copy_from_slice(self.take(at, N, limit)?);
		Ok(a)
	}

	fn i32(&self, at: usize, limit: usize) -> Result<i32, Fail> {
		Ok(i32::from_le_bytes(self.array(at, limit)?))
	}

	/// A length prefix at `at` that must be at least `min` and fit before
	/// `limit` once `skip` more bytes are past it.
	fn len(&self, at: usize, limit: usize, min: i32, skip: usize) -> Result<usize, Fail> {
		let n = self.i32(at, limit)?;
		if n < min {
			return Err(Fail::new(at, format!("a length of {n} is too short")));
		}
		let n = n as usize;
		let Some(room) = limit.checked_sub(at + skip) else {
			return Err(Fail::eof(limit));
		};
		if n > room {
			return Err(Fail::new(at, format!("a length of {n} runs past the end")));
		}
		Ok(n)
	}

	/// A NUL-terminated string at `at`; its text and the byte after the NUL.
	fn cstring(&mut self, at: usize, limit: usize) -> Result<(String, usize), Fail> {
		let rest = self.take(at, limit.saturating_sub(at), limit)?;
		let nul = rest
			.iter()
			.position(|&b| b == 0)
			.ok_or_else(|| Fail::new(at, "a name is never terminated"))?;
		Ok((self.text(at, at + nul), at + nul + 1))
	}

	/// A length-prefixed string at `at`; its text and end.
	fn string(&mut self, at: usize, limit: usize) -> Result<(String, usize), Fail> {
		let n = self.len(at, limit, 1, 4)?;
		let end = at + 4 + n;
		if self.b[end - 1] != 0 {
			return Err(Fail::new(end - 1, "a string must end with a zero byte"));
		}
		Ok((self.text(at + 4, end - 1), end))
	}

	fn text(&mut self, start: usize, end: usize) -> String {
		let bytes = &self.b[start..end];
		if let Ok(s) = std::str::from_utf8(bytes) {
			return s.to_owned();
		}
		self.out.warn(start..end, "invalid UTF-8");
		String::from_utf8_lossy(bytes).into_owned()
	}

	/// The elements of document (or array) node `idx` at `at`, which ends
	/// before `limit`; returns its end.
	fn document(
		&mut self,
		at: usize,
		limit: usize,
		idx: usize,
		depth: usize,
	) -> Result<usize, Fail> {
		if depth > MAX_DEPTH {
			return Err(Fail::new(at, "documents nest too deep"));
		}
		let n = self.i32(at, limit)?;
		if n < 5 {
			return Err(Fail::new(at, format!("a document length of {n} is too short")));
		}
		// A document cut short is read as far as it goes.
		let full = at.saturating_add(n as usize);
		let end = full.min(limit);
		let inner = if full > limit { end } else { end - 1 };
		let array = matches!(self.out.nodes[idx].value, Value::List);
		let mut pos = at + 4;
		loop {
			if pos >= end {
				return Err(if full > limit {
					Fail::eof(limit)
				} else {
					Fail::new(end, "the document ends without its zero byte")
				});
			}
			let ty = self.b[pos];
			if ty == 0 {
				if pos + 1 != end {
					return Err(Fail::new(pos, "the document ends before its length says"));
				}
				break;
			}
			let (name, value) = self.cstring(pos + 1, end)?;
			let key = (!array).then(|| Key { name, span: pos + 1..value - 1 });
			pos = self.element(ty, pos, value, inner, idx, key, depth)?;
		}
		self.out.close(idx, end);
		Ok(end)
	}

	/// The element of type `ty` starting at `start` (its type byte) whose
	/// value starts at `at`; returns its end.
	fn element(
		&mut self,
		ty: u8,
		start: usize,
		at: usize,
		limit: usize,
		parent: usize,
		key: Option<Key>,
		depth: usize,
	) -> Result<usize, Fail> {
		let other = |tag: &str, text: String| Value::Other { tag: tag.to_owned(), text };
		let (value, end) = match ty {
			0x01 => (Value::Float(f64::from_le_bytes(self.array(at, limit)?)), at + 8),
			0x02 => {
				let (s, end) = self.string(at, limit)?;
				(Value::Str(s), end)
			},
			0x03 | 0x04 => {
				let value = if ty == 0x03 { Value::Map } else { Value::List };
				let node = Node { key, entry: start..at, ..Node::new(value, at..at) };
				let idx = self.out.push(Some(parent), node);
				return self
					.document(at, limit, idx, depth + 1)
					.inspect_err(|fail| self.out.close(idx, fail.at));
			},
			0x05 => {
				let n = self.len(at, limit, 0, 5)?;
				let subtype = self.b[at + 4];
				let data = &self.b[at + 5..at + 5 + n];
				let value = if subtype == 4 && n == 16 {
					other("UUID", uuid(data))
				} else {
					Value::Bytes(data.to_vec())
				};
				(value, at + 5 + n)
			},
			0x06 => (other("undefined", "undefined".to_owned()), at),
			0x07 => (other("ObjectId", hex(self.take(at, 12, limit)?)), at + 12),
			0x08 => match self.take(at, 1, limit)?[0] {
				0 => (Value::Bool(false), at + 1),
				1 => (Value::Bool(true), at + 1),
				_ => return Err(Fail::new(at, "a boolean must be 0 or 1")),
			},
			0x09 => {
				let ms = i64::from_le_bytes(self.array(at, limit)?);
				let nanos = ms.rem_euclid(1000) as u32 * 1_000_000;
				(Value::Date(rfc3339(ms.div_euclid(1000), nanos)), at + 8)
			},
			0x0a => (Value::Null, at),
			0x0b => {
				let (pattern, at2) = self.cstring(at, limit)?;
				let (options, end) = self.cstring(at2, limit)?;
				(other("Regex", format!("/{pattern}/{options}")), end)
			},
			0x0c => {
				let (ns, at2) = self.string(at, limit)?;
				let id = hex(self.take(at2, 12, limit)?);
				(other("DBPointer", format!("{ns} {id}")), at2 + 12)
			},
			0x0d => {
				let (code, end) = self.string(at, limit)?;
				(other("JavaScript", code), end)
			},
			0x0e => {
				let (symbol, end) = self.string(at, limit)?;
				(other("Symbol", symbol), end)
			},
			0x0f => {
				let total = self.len(at, limit, 14, 0)?;
				let end = at + total;
				let (code, scope) = self.string(at + 4, end)?;
				if scope + self.len(scope, end, 5, 0)? != end {
					return Err(Fail::new(at, "the code's scope does not fill the element"));
				}
				(other("JavaScript with scope", code), end)
			},
			0x10 => (Value::Int(self.i32(at, limit)?.into()), at + 4),
			0x11 => {
				let v = u64::from_le_bytes(self.array(at, limit)?);
				(other("Timestamp", format!("Timestamp({}, {})", v >> 32, v & 0xffff_ffff)), at + 8)
			},
			0x12 => (Value::Int(i64::from_le_bytes(self.array(at, limit)?)), at + 8),
			0x13 => (Value::Number(decimal128(u128::from_le_bytes(self.array(at, limit)?))), at + 16),
			0x7f => (other("MaxKey", "MaxKey".to_owned()), at),
			0xff => (other("MinKey", "MinKey".to_owned()), at),
			_ => return Err(Fail::new(start, format!("unknown element type 0x{ty:02x}"))),
		};
		self
			.out
			.push(Some(parent), Node { key, entry: start..end, ..Node::new(value, at..end) });
		Ok(end)
	}
}

/// An IEEE 754-2008 decimal128 (BID) as the BSON spec's canonical string.
pub(super) fn decimal128(v: u128) -> String {
	const MAX: u128 = 9_999_999_999_999_999_999_999_999_999_999_999;
	let sign = if v >> 127 == 1 { "-" } else { "" };
	match (v >> 122) & 0x1f {
		0x1f => return "NaN".to_owned(),
		0x1e => return format!("{sign}Infinity"),
		_ => {},
	}
	let (exp, coef) = if (v >> 125) & 3 == 3 {
		// The significand's implied `100` prefix puts it past 10³⁴: zero.
		((v >> 111) & 0x3fff, 0)
	} else {
		((v >> 113) & 0x3fff, v & ((1 << 113) - 1))
	};
	let coef = if coef > MAX { 0 } else { coef };
	let exp = exp as i64 - 6176;
	let digits = coef.to_string();
	let n = digits.len() as i64;
	let adjusted = exp + n - 1;
	if exp <= 0 && adjusted >= -6 {
		if exp == 0 {
			return format!("{sign}{digits}");
		}
		let point = n + exp;
		if point > 0 {
			let point = point as usize;
			return format!("{sign}{}.{}", &digits[..point], &digits[point..]);
		}
		return format!("{sign}0.{}{digits}", "0".repeat((-point) as usize));
	}
	let mut out = format!("{sign}{}", &digits[..1]);
	if n > 1 {
		out.push('.');
		out.push_str(&digits[1..]);
	}
	let _ = write!(out, "E{}{adjusted}", if adjusted >= 0 { "+" } else { "" });
	out
}

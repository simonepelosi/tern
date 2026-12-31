//! `MessagePack`: one value or a sequence of them.

use super::{Fail, MAX_DEPTH, Out, hex, rfc3339};
use crate::{Key, Node, Value};

pub(super) fn decode(bytes: &[u8], out: &mut Out) {
	let mut dec = Dec { b: bytes, pos: 0, out };
	while dec.pos < bytes.len() {
		if let Err(fail) = dec.item(None, None, 0) {
			dec.out.fail(fail, bytes.len());
			break;
		}
	}
}

struct Dec<'a, 'o> {
	b:   &'a [u8],
	pos: usize,
	out: &'o mut Out,
}

impl<'a> Dec<'a, '_> {
	fn take(&mut self, n: usize) -> Result<&'a [u8], Fail> {
		if n > self.b.len() - self.pos {
			return Err(Fail::eof(self.b.len()));
		}
		let bytes = &self.b[self.pos..self.pos + n];
		self.pos += n;
		Ok(bytes)
	}

	fn array<const N: usize>(&mut self) -> Result<[u8; N], Fail> {
		let mut a = [0; N];
		a.copy_from_slice(self.take(N)?);
		Ok(a)
	}

	fn u8(&mut self) -> Result<u8, Fail> {
		Ok(self.take(1)?[0])
	}

	/// A big-endian unsigned length of `n` bytes.
	fn len(&mut self, n: usize) -> Result<usize, Fail> {
		Ok(match n {
			1 => self.u8()?.into(),
			2 => u16::from_be_bytes(self.array()?).into(),
			_ => u32::from_be_bytes(self.array()?) as usize,
		})
	}

	/// One value, a member of `parent` under `key` (whose encoding starts
	/// the entry); returns its node.
	fn item(
		&mut self,
		parent: Option<usize>,
		key: Option<Key>,
		depth: usize,
	) -> Result<usize, Fail> {
		let start = self.pos;
		let t = self.u8()?;
		let value = match t {
			0x00..=0x7f => Value::Int(t.into()),
			0xe0..=0xff => Value::Int((t as i8).into()),
			0x80..=0x8f => {
				return self.container(start, parent, key, Value::Map, (t & 0x0f).into(), depth);
			},
			0x90..=0x9f => {
				return self.container(start, parent, key, Value::List, (t & 0x0f).into(), depth);
			},
			0xa0..=0xbf => self.str((t & 0x1f).into())?,
			0xc0 => Value::Null,
			0xc1 => return Err(Fail::new(start, "0xc1 is never used")),
			0xc2 => Value::Bool(false),
			0xc3 => Value::Bool(true),
			0xc4..=0xc6 => {
				let n = self.len(1 << (t - 0xc4))?;
				Value::Bytes(self.take(n)?.to_vec())
			},
			0xc7..=0xc9 => {
				let n = self.len(1 << (t - 0xc7))?;
				self.ext(n)?
			},
			0xca => Value::Float(f32::from_be_bytes(self.array()?).into()),
			0xcb => Value::Float(f64::from_be_bytes(self.array()?)),
			0xcc => Value::Int(self.u8()?.into()),
			0xcd => Value::Int(u16::from_be_bytes(self.array()?).into()),
			0xce => Value::Int(u32::from_be_bytes(self.array()?).into()),
			0xcf => {
				let v = u64::from_be_bytes(self.array()?);
				i64::try_from(v).map_or_else(|_| Value::Number(v.to_string()), Value::Int)
			},
			0xd0 => Value::Int(i8::from_be_bytes(self.array()?).into()),
			0xd1 => Value::Int(i16::from_be_bytes(self.array()?).into()),
			0xd2 => Value::Int(i32::from_be_bytes(self.array()?).into()),
			0xd3 => Value::Int(i64::from_be_bytes(self.array()?)),
			0xd4..=0xd8 => self.ext(1 << (t - 0xd4))?,
			0xd9..=0xdb => {
				let n = self.len(1 << (t - 0xd9))?;
				self.str(n)?
			},
			0xdc | 0xdd => {
				let n = self.len(if t == 0xdc { 2 } else { 4 })?;
				return self.container(start, parent, key, Value::List, n, depth);
			},
			0xde | 0xdf => {
				let n = self.len(if t == 0xde { 2 } else { 4 })?;
				return self.container(start, parent, key, Value::Map, n, depth);
			},
		};
		let end = self.pos;
		let entry = key.as_ref().map_or(start, |k| k.span.start)..end;
		Ok(self
			.out
			.push(parent, Node { key, entry, ..Node::new(value, start..end) }))
	}

	fn str(&mut self, n: usize) -> Result<Value, Fail> {
		let start = self.pos;
		let bytes = self.take(n)?;
		if let Ok(s) = std::str::from_utf8(bytes) {
			return Ok(Value::Str(s.to_owned()));
		}
		self.out.warn(start..start + n, "invalid UTF-8");
		Ok(Value::Str(String::from_utf8_lossy(bytes).into_owned()))
	}

	/// An extension of `n` data bytes (its type byte next).
	fn ext(&mut self, n: usize) -> Result<Value, Fail> {
		let ty = self.u8()? as i8;
		let data = self.take(n)?;
		if ty == -1
			&& let Some(date) = timestamp(data)
		{
			return Ok(Value::Date(date));
		}
		Ok(Value::Other { tag: format!("ext {ty}"), text: hex(data) })
	}

	/// A map or array of `n` members or items, its header at `start`.
	fn container(
		&mut self,
		start: usize,
		parent: Option<usize>,
		key: Option<Key>,
		value: Value,
		n: usize,
		depth: usize,
	) -> Result<usize, Fail> {
		if depth >= MAX_DEPTH {
			return Err(Fail::new(start, "containers nest too deep"));
		}
		let map = matches!(value, Value::Map);
		let entry = key.as_ref().map_or(start, |k| k.span.start)..start;
		let idx = self
			.out
			.push(parent, Node { key, entry, ..Node::new(value, start..start) });
		for _ in 0..n {
			if let Err(fail) = self.member(idx, map, depth) {
				self.out.close(idx, fail.at.min(self.b.len()));
				return Err(fail);
			}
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
}

/// The timestamp extension (type -1) as RFC 3339 (`None`: not one of its
/// three layouts).
fn timestamp(data: &[u8]) -> Option<String> {
	let (secs, nanos) = match data.len() {
		4 => (i64::from(u32::from_be_bytes(data.try_into().ok()?)), 0),
		8 => {
			let v = u64::from_be_bytes(data.try_into().ok()?);
			((v & 0x3_ffff_ffff) as i64, (v >> 34) as u32)
		},
		12 => {
			let nanos = u32::from_be_bytes(data[..4].try_into().ok()?);
			(i64::from_be_bytes(data[4..].try_into().ok()?), nanos)
		},
		_ => return None,
	};
	(nanos < 1_000_000_000).then(|| rfc3339(secs, nanos))
}

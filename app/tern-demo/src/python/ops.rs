//! What operators do: arithmetic, comparison, hashing, subscripts, and how
//! values read.

use std::{cell::RefCell, cmp::Ordering, rc::Rc};

use num_bigint::{BigInt, Sign};
use num_traits::{FromPrimitive, Signed, ToPrimitive, Zero};

use super::{
	ast::{Binary, Compare, Unary},
	types::{self, key_error, raise, type_error},
	value::{Class, Dict, Iter, Part, R, Range, Sym, Ty, Value, sym},
	vm::Vm,
};

/// The most bits a power may take.
const MAX_BITS: u64 = 1 << 24;

/// The hash of a string, also as a dict's key.
pub(super) fn hash_str(value: &Value) -> u64 {
	match value {
		Value::Str(text) => stencil_hash::hash(&***text),
		_ => 0,
	}
}

fn hash_int(n: i64) -> u64 {
	stencil_hash::hash(n)
}

/// A number both sides of an operator can be.
enum Pair {
	Ints(i64, i64),
	Bigs(BigInt, BigInt),
	Floats(f64, f64),
}

/// `a` and `b` as numbers of one kind.
fn numbers(a: &Value, b: &Value) -> Option<Pair> {
	let small = |value: &Value| match value {
		Value::Int(n) => Some(*n),
		Value::Bool(b) => Some(i64::from(*b)),
		_ => None,
	};
	if let (Some(a), Some(b)) = (small(a), small(b)) {
		return Some(Pair::Ints(a, b));
	}
	if matches!(a, Value::Float(_)) || matches!(b, Value::Float(_)) {
		return Some(Pair::Floats(number(a)?, number(b)?));
	}
	Some(Pair::Bigs(a.as_big()?, b.as_big()?))
}

/// The float a plain number is.
fn number(value: &Value) -> Option<f64> {
	if matches!(value, Value::Instance(_)) {
		None
	} else {
		value.as_f64()
	}
}

fn zero_division() -> super::value::Exc {
	raise("ZeroDivisionError", "division by zero")
}

/// `a // b` and `a % b`.
fn div_mod(a: i64, b: i64) -> Option<(i64, i64)> {
	let (q, r) = (a.checked_div(b)?, a.checked_rem(b)?);
	Some(if r != 0 && (r < 0) != (b < 0) {
		(q - 1, r + b)
	} else {
		(q, r)
	})
}

fn big_div_mod(a: &BigInt, b: &BigInt) -> (BigInt, BigInt) {
	let (q, r) = (a / b, a % b);
	if !r.is_zero() && r.is_negative() != b.is_negative() {
		(q - 1, r + b)
	} else {
		(q, r)
	}
}

/// `a % b` of floats.
pub(super) fn float_mod(a: f64, b: f64) -> f64 {
	let r = a % b;
	if r != 0.0 && (r < 0.0) != (b < 0.0) {
		r + b
	} else {
		r
	}
}

/// `a ** b` of integers, `b` not negative.
pub(super) fn int_pow(a: &BigInt, b: &BigInt) -> R<Value> {
	let Some(exponent) = b
		.to_u32()
		.filter(|&e| a.magnitude().bits() <= 1 || a.bits().saturating_mul(u64::from(e)) <= MAX_BITS)
	else {
		if a.is_zero() || a == &BigInt::from(1) {
			return Ok(Value::int(a.clone()));
		}
		return Err(raise("OverflowError", "the result has too many digits for the demo computer"));
	};
	Ok(Value::int(a.pow(exponent)))
}

/// What a slice selects of `len` items: the first, the step, how many.
pub(super) fn slice(parts: &[Value; 3], len: usize) -> R<(i64, i64, usize)> {
	let number = |value: &Value| match value {
		Value::None => Ok(None),
		Value::Int(n) => Ok(Some(*n)),
		Value::Bool(b) => Ok(Some(i64::from(*b))),
		Value::Big(n) => Ok(Some(if n.is_negative() { i64::MIN } else { i64::MAX })),
		_ => Err(type_error("slice indices must be integers or None or have an __index__ method")),
	};
	let step = number(&parts[2])?.unwrap_or(1);
	if step == 0 {
		return Err(raise("ValueError", "slice step cannot be zero"));
	}
	let len = len as i64;
	let (low, high) = if step > 0 { (0, len) } else { (-1, len - 1) };
	let clamp = |n: i64| (if n < 0 { n.saturating_add(len) } else { n }).clamp(low, high);
	let start = number(&parts[0])?.map_or(if step > 0 { low } else { high }, clamp);
	let stop = number(&parts[1])?.map_or(if step > 0 { high } else { low }, clamp);
	let range = Range { start, stop, step };
	Ok((start, step, range.len()))
}

/// `items` so many times over.
fn repeated(items: &[Value], times: usize) -> Vec<Value> {
	std::iter::repeat_n(items, times)
		.flatten()
		.cloned()
		.collect()
}

/// The items a slice selects.
fn sliced<T: Clone>(items: &[T], parts: &[Value; 3]) -> R<Vec<T>> {
	let (start, step, count) = slice(parts, items.len())?;
	if step == 1 {
		return Ok(items[start as usize..start as usize + count].to_vec());
	}
	Ok((0..count as i64)
		.map(|at| items[(start + at * step) as usize].clone())
		.collect())
}

/// How a float reads.
pub(super) fn float_repr(n: f64) -> String {
	if n.is_nan() {
		return String::from("nan");
	}
	if n.is_infinite() {
		return String::from(if n > 0.0 { "inf" } else { "-inf" });
	}
	let text = format!("{n:e}");
	let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
	let exponent: i32 = exponent.parse().unwrap_or(0);
	if (-4..16).contains(&exponent) {
		let text = format!("{n}");
		return if text.contains('.') {
			text
		} else {
			text + ".0"
		};
	}
	let sign = if exponent < 0 { '-' } else { '+' };
	format!("{digits}e{sign}{:02}", exponent.abs())
}

/// How a string reads in source.
pub(super) fn str_repr(text: &str) -> String {
	let quote = if text.contains('\'') && !text.contains('"') {
		'"'
	} else {
		'\''
	};
	let mut out = String::with_capacity(text.len() + 2);
	out.push(quote);
	for c in text.chars() {
		match c {
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c == quote => {
				out.push('\\');
				out.push(c);
			},
			c if c < ' ' || ('\u{7f}'..'\u{a1}').contains(&c) => {
				out.push_str(&format!("\\x{:02x}", c as u32));
			},
			c => out.push(c),
		}
	}
	out.push(quote);
	out
}

/// How bytes read in source.
fn bytes_repr(bytes: &[u8]) -> String {
	let mut out = String::from("b'");
	for &b in bytes {
		match b {
			b'\\' => out.push_str("\\\\"),
			b'\'' => out.push_str("\\'"),
			b'\n' => out.push_str("\\n"),
			b'\r' => out.push_str("\\r"),
			b'\t' => out.push_str("\\t"),
			b' '..=b'~' => out.push(b as char),
			_ => out.push_str(&format!("\\x{b:02x}")),
		}
	}
	out.push('\'');
	out
}

/// Whether two values are equal, `None` when their own code has to say.
fn quick_eq(a: &Value, b: &Value) -> Option<bool> {
	if matches!(a, Value::Instance(_)) || matches!(b, Value::Instance(_)) {
		return if a.same(b) { Some(true) } else { None };
	}
	match (a, b) {
		(Value::Str(a), Value::Str(b)) => return Some(Rc::ptr_eq(a, b) || ***a == ***b),
		(Value::Bytes(a), Value::Bytes(b)) => return Some(a == b),
		(Value::Range(a), Value::Range(b)) => return Some(a == b),
		(Value::Method(a), Value::Method(b)) => return Some(a.0.same(&b.0) && a.1.same(&b.1)),
		(Value::List(_), Value::List(_))
		| (Value::Tuple(_), Value::Tuple(_))
		| (Value::Slice(_), Value::Slice(_))
		| (Value::Dict(_), Value::Dict(_))
		| (
			Value::Set(_) | Value::Frozen(_) | Value::View(..),
			Value::Set(_) | Value::Frozen(_) | Value::View(..),
		) => return if a.same(b) { Some(true) } else { None },
		_ => {},
	}
	Some(match numbers(a, b) {
		Some(Pair::Ints(a, b)) => a == b,
		Some(Pair::Bigs(a, b)) => a == b,
		Some(Pair::Floats(x, y)) => {
			// Past 2^53 the float of an integer is another number.
			if x.abs() < 9e15 {
				x == y
			} else {
				exact(a) == exact(b) && !x.is_nan()
			}
		},
		None => a.same(b),
	})
}

/// A whole number exactly.
fn exact(value: &Value) -> Option<BigInt> {
	match value {
		Value::Float(n) if n.fract() == 0.0 => BigInt::from_f64(*n),
		_ => value.as_big(),
	}
}

impl Vm<'_> {
	// Arithmetic.

	pub(super) fn unary(&mut self, op: Unary, value: &Value) -> R<Value> {
		if op == Unary::Not {
			return self.truth(value).map(|truth| Value::Bool(!truth));
		}
		let (name, sign) = match op {
			Unary::Neg => (sym::NEG, "-"),
			Unary::Pos => (sym::POS, "+"),
			_ => (sym::INVERT, "~"),
		};
		if let Some(value) = self.custom(value, name, Vec::new())? {
			return Ok(value);
		}
		let plain = value.plain();
		Ok(match (op, &plain) {
			(Unary::Neg, Value::Float(n)) => Value::Float(-n),
			(Unary::Pos, Value::Float(n)) => Value::Float(*n),
			(op, plain) => {
				let Some(n) = plain.as_big() else {
					return Err(type_error(format!(
						"bad operand type for unary {sign}: '{}'",
						types::name_of(value)
					)));
				};
				Value::int(match op {
					Unary::Neg => -n,
					Unary::Pos => n,
					_ => -n - 1,
				})
			},
		})
	}

	pub(super) fn binary(&mut self, op: Binary, left: &Value, right: &Value) -> R<Value> {
		match (op, left, right) {
			(Binary::Add, Value::Int(a), Value::Int(b)) => {
				if let Some(n) = a.checked_add(*b) {
					return Ok(Value::Int(n));
				}
			},
			(Binary::Sub, Value::Int(a), Value::Int(b)) => {
				if let Some(n) = a.checked_sub(*b) {
					return Ok(Value::Int(n));
				}
			},
			(Binary::Mul, Value::Int(a), Value::Int(b)) => {
				if let Some(n) = a.checked_mul(*b) {
					return Ok(Value::Int(n));
				}
			},
			_ => {},
		}
		if matches!(left, Value::Instance(_)) || matches!(right, Value::Instance(_)) {
			let method = op.method();
			// A subclass on the right goes first, as in Python.
			let first_right = matches!((left, right), (Value::Instance(a), Value::Instance(b))
				if !Rc::ptr_eq(&a.class, &b.class) && b.class.is(&a.class));
			let forward = Sym::new(&format!("__{method}__"));
			let backward = Sym::new(&format!("__r{method}__"));
			let tries = if first_right {
				[(right, backward, left), (left, forward, right)]
			} else {
				[(left, forward, right), (right, backward, left)]
			};
			for (object, name, other) in tries {
				if let Some(value) = self.custom(object, name, vec![other.clone()])?
					&& !matches!(value, Value::NotImplemented)
				{
					return Ok(value);
				}
			}
		}
		let (a, b) = (left.plain(), right.plain());
		if let Some(value) = self.plain_binary(op, &a, &b)? {
			return Ok(value);
		}
		let (a, b) = (types::name_of(left), types::name_of(right));
		Err(type_error(match (op, left) {
			(Binary::Add, Value::Str(_)) => {
				format!("can only concatenate str (not \"{b}\") to str")
			},
			(Binary::Add, Value::List(_)) => {
				format!("can only concatenate list (not \"{b}\") to list")
			},
			(Binary::Add, Value::Tuple(_)) => {
				format!("can only concatenate tuple (not \"{b}\") to tuple")
			},
			(Binary::Mul, Value::Str(_) | Value::List(_) | Value::Tuple(_)) => {
				format!("can't multiply sequence by non-int of type '{b}'")
			},
			(Binary::Pow, _) => {
				format!("unsupported operand type(s) for ** or pow(): '{a}' and '{b}'")
			},
			_ => format!("unsupported operand type(s) for {}: '{a}' and '{b}'", op.sign()),
		}))
	}

	fn plain_binary(&mut self, op: Binary, a: &Value, b: &Value) -> R<Option<Value>> {
		if let Some(pair) = numbers(a, b) {
			return arithmetic(op, pair);
		}
		Ok(Some(match (op, a, b) {
			(Binary::Add, Value::Str(a), Value::Str(b)) => {
				Self::room(a.len() + b.len())?;
				let mut text = String::with_capacity(a.len() + b.len());
				text.push_str(a);
				text.push_str(b);
				Value::from(text)
			},
			(Binary::Add, Value::Bytes(a), Value::Bytes(b)) => {
				Value::Bytes(Rc::new([a.as_slice(), b.as_slice()].concat()))
			},
			(Binary::Add, Value::List(a), Value::List(b)) => {
				let (a, b) = (a.borrow(), b.borrow());
				Self::room(a.len() + b.len())?;
				Value::list(a.iter().chain(b.iter()).cloned().collect())
			},
			(Binary::Add, Value::Tuple(a), Value::Tuple(b)) => {
				Self::room(a.len() + b.len())?;
				Value::tuple(a.iter().chain(b.iter()).cloned().collect())
			},
			(Binary::Mod, Value::Str(text), _) => Value::from(self.percent(text, b)?),
			(
				Binary::Mul,
				Value::Int(_) | Value::Bool(_),
				Value::Str(_) | Value::List(_) | Value::Tuple(_) | Value::Bytes(_),
			) => {
				return self.plain_binary(op, b, a);
			},
			(Binary::Mul, _, Value::Int(_) | Value::Bool(_)) => {
				let times = b.as_big().and_then(|n| n.to_usize()).unwrap_or(0);
				let many = |len: usize| Self::room(len.saturating_mul(times));
				match a {
					Value::Str(text) => {
						many(text.len())?;
						Value::from(text.repeat(times))
					},
					Value::Bytes(bytes) => {
						many(bytes.len())?;
						Value::Bytes(Rc::new(bytes.repeat(times)))
					},
					Value::List(items) => {
						many(items.borrow().len())?;
						Value::list(repeated(&items.borrow(), times))
					},
					Value::Tuple(items) => {
						many(items.len())?;
						Value::tuple(repeated(items, times))
					},
					_ => return Ok(None),
				}
			},
			(Binary::Or, Value::Dict(a), Value::Dict(b)) => {
				let out = RefCell::new(a.borrow().clone());
				let more: Vec<_> = b.borrow().iter().cloned().collect();
				for entry in more {
					self.dict_set(&out, entry.key, entry.value)?;
				}
				Value::dict(out.into_inner())
			},
			// `int | None`: what `isinstance` takes.
			(Binary::Or, Value::Class(_) | Value::Tuple(_), Value::Class(_) | Value::None)
			| (Binary::Or, Value::None, Value::Class(_)) => {
				let mut all = match a {
					Value::Tuple(all) => all.to_vec(),
					_ => vec![a.clone()],
				};
				all.push(b.clone());
				for each in &mut all {
					if each.is_none() {
						*each = Value::Class(types::class(Ty::NoneType));
					}
				}
				Value::tuple(all)
			},
			(
				Binary::Or | Binary::And | Binary::Sub | Binary::Xor,
				Value::Set(_) | Value::Frozen(_) | Value::View(..),
				Value::Set(_) | Value::Frozen(_) | Value::View(..),
			) => {
				let (left, right) = (self.as_set(a)?, self.as_set(b)?);
				let set = self.set_op(op, &left, &right)?;
				if matches!(a, Value::Frozen(_)) {
					Value::Frozen(Rc::new(RefCell::new(set)))
				} else {
					Value::set(set)
				}
			},
			_ => return Ok(None),
		}))
	}

	/// The set of an iterable's values.
	pub(super) fn as_set(&mut self, value: &Value) -> R<Rc<RefCell<Dict>>> {
		match value {
			Value::Set(set) | Value::Frozen(set) | Value::View(set, Part::Keys) => Ok(Rc::clone(set)),
			_ => {
				let items = self.collect(value)?;
				Ok(Rc::new(RefCell::new(self.set_of(items)?)))
			},
		}
	}

	/// `left op right` of sets.
	pub(super) fn set_op(
		&mut self,
		op: Binary,
		left: &Rc<RefCell<Dict>>,
		right: &Rc<RefCell<Dict>>,
	) -> R<Dict> {
		let out = RefCell::new(Dict::default());
		let lefts: Vec<_> = left.borrow().iter().cloned().collect();
		for entry in lefts {
			let keep = match op {
				Binary::Or => true,
				Binary::And => self.dict_find(right, &entry.key, entry.hash)?.is_some(),
				_ => self.dict_find(right, &entry.key, entry.hash)?.is_none(),
			};
			if keep {
				out.borrow_mut().push(entry.hash, entry.key, Value::None);
			}
		}
		if matches!(op, Binary::Or | Binary::Xor) {
			let rights: Vec<_> = right.borrow().iter().cloned().collect();
			for entry in rights {
				if self.dict_find(left, &entry.key, entry.hash)?.is_none() {
					out.borrow_mut().push(entry.hash, entry.key, Value::None);
				}
			}
		}
		Ok(out.into_inner())
	}

	pub(super) fn in_place(&mut self, op: Binary, left: &Value, right: &Value) -> R<Value> {
		match (op, left, right) {
			(Binary::Add, Value::List(list), _) => {
				let items = self.collect(right)?;
				Self::room(list.borrow().len() + items.len())?;
				list.borrow_mut().extend(items);
				return Ok(left.clone());
			},
			(
				Binary::Or | Binary::And | Binary::Sub | Binary::Xor,
				Value::Set(set),
				Value::Set(_) | Value::Frozen(_),
			) => {
				let other = self.as_set(right)?;
				let made = self.set_op(op, set, &other)?;
				*set.borrow_mut() = made;
				return Ok(left.clone());
			},
			(Binary::Or, Value::Dict(dict), Value::Dict(_)) => {
				for (key, value) in self.pairs(right)? {
					self.dict_set(dict, key, value)?;
				}
				return Ok(left.clone());
			},
			(_, Value::Instance(_), _) => {
				let name = Sym::new(&format!("__i{}__", op.method()));
				if let Some(value) = self.custom(left, name, vec![right.clone()])?
					&& !matches!(value, Value::NotImplemented)
				{
					return Ok(value);
				}
			},
			_ => {},
		}
		self.binary(op, left, right)
	}

	// Comparison.

	pub(super) fn compare(&mut self, op: Compare, left: &Value, right: &Value) -> R<Value> {
		let (name, mirror, sign) = match op {
			Compare::Is => return Ok(Value::Bool(left.same(right))),
			Compare::IsNot => return Ok(Value::Bool(!left.same(right))),
			Compare::In => return self.contains(right, left).map(Value::Bool),
			Compare::NotIn => return self.contains(right, left).map(|is| Value::Bool(!is)),
			Compare::Eq => return self.equal(left, right),
			Compare::Ne => {
				if let Some(value) = self.custom(left, sym::NE, vec![right.clone()])?
					&& !matches!(value, Value::NotImplemented)
				{
					return Ok(value);
				}
				return self.eq(left, right).map(|is| Value::Bool(!is));
			},
			Compare::Lt => (sym::LT, sym::GT, "<"),
			Compare::Le => (sym::LE, sym::GE, "<="),
			Compare::Gt => (sym::GT, sym::LT, ">"),
			Compare::Ge => (sym::GE, sym::LE, ">="),
		};
		if matches!(left, Value::Instance(_)) || matches!(right, Value::Instance(_)) {
			for (object, name, other) in [(left, name, right), (right, mirror, left)] {
				if let Some(value) = self.custom(object, name, vec![other.clone()])?
					&& !matches!(value, Value::NotImplemented)
				{
					return Ok(value);
				}
			}
		}
		let (a, b) = (left.plain(), right.plain());
		let is = |ordering: Ordering| match op {
			Compare::Lt => ordering.is_lt(),
			Compare::Le => ordering.is_le(),
			Compare::Gt => ordering.is_gt(),
			_ => ordering.is_ge(),
		};
		if let Some(pair) = numbers(&a, &b) {
			return Ok(Value::Bool(match pair {
				Pair::Ints(a, b) => is(a.cmp(&b)),
				Pair::Bigs(a, b) => is(a.cmp(&b)),
				Pair::Floats(a, b) => a.partial_cmp(&b).is_some_and(is),
			}));
		}
		match (&a, &b) {
			(Value::Str(a), Value::Str(b)) => return Ok(Value::Bool(is((***a).cmp(&***b)))),
			(Value::Bytes(a), Value::Bytes(b)) => return Ok(Value::Bool(is(a.cmp(b)))),
			(Value::List(_), Value::List(_)) | (Value::Tuple(_), Value::Tuple(_)) => {
				let (a, b) = (self.collect(&a)?, self.collect(&b)?);
				for (a, b) in a.iter().zip(&b) {
					if !self.eq(a, b)? {
						return self.deeper(|vm| vm.compare(op, a, b));
					}
				}
				return Ok(Value::Bool(is(a.len().cmp(&b.len()))));
			},
			(
				Value::Set(_) | Value::Frozen(_) | Value::View(..),
				Value::Set(_) | Value::Frozen(_) | Value::View(..),
			) => {
				let (a, b) = (self.as_set(&a)?, self.as_set(&b)?);
				let (small, large) = if matches!(op, Compare::Lt | Compare::Le) {
					(&a, &b)
				} else {
					(&b, &a)
				};
				let strict = matches!(op, Compare::Lt | Compare::Gt);
				let fits = small.borrow().len() < large.borrow().len()
					|| (!strict && small.borrow().len() == large.borrow().len());
				return Ok(Value::Bool(fits && self.subset(small, large)?));
			},
			_ => {},
		}
		Err(type_error(format!(
			"'{sign}' not supported between instances of '{}' and '{}'",
			types::name_of(left),
			types::name_of(right)
		)))
	}

	/// Whether every key of `small` is in `large`.
	pub(super) fn subset(
		&mut self,
		small: &Rc<RefCell<Dict>>,
		large: &Rc<RefCell<Dict>>,
	) -> R<bool> {
		let keys: Vec<_> = small.borrow().iter().cloned().collect();
		for entry in keys {
			if self.dict_find(large, &entry.key, entry.hash)?.is_none() {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// `left == right`, as an own `__eq__` answers it.
	fn equal(&mut self, left: &Value, right: &Value) -> R<Value> {
		if let Some(is) = quick_eq(left, right)
			&& !matches!((left, is), (Value::Instance(_), true))
		{
			return Ok(Value::Bool(is));
		}
		for (object, other) in [(left, right), (right, left)] {
			if let Some(value) = self.custom(object, sym::EQ, vec![other.clone()])?
				&& !matches!(value, Value::NotImplemented)
			{
				return Ok(value);
			}
		}
		let (a, b) = (left.plain(), right.plain());
		if matches!(a, Value::Instance(_)) || matches!(b, Value::Instance(_)) {
			return Ok(Value::Bool(a.same(&b)));
		}
		self.deeper(|vm| vm.plain_eq(&a, &b)).map(Value::Bool)
	}

	fn plain_eq(&mut self, a: &Value, b: &Value) -> R<bool> {
		if let Some(is) = quick_eq(a, b) {
			return Ok(is);
		}
		match (a, b) {
			(Value::Dict(a), Value::Dict(b)) => {
				if a.borrow().len() != b.borrow().len() {
					return Ok(false);
				}
				let entries: Vec<_> = a.borrow().iter().cloned().collect();
				for entry in entries {
					let Some(at) = self.dict_find(b, &entry.key, entry.hash)? else {
						return Ok(false);
					};
					let other = b.borrow().at(at).map(|entry| entry.value.clone());
					if !self.eq(&entry.value, &other.unwrap_or(Value::None))? {
						return Ok(false);
					}
				}
				Ok(true)
			},
			(Value::List(_) | Value::Tuple(_), _) => {
				let (a, b) = (self.collect(a)?, self.collect(b)?);
				if a.len() != b.len() {
					return Ok(false);
				}
				for (a, b) in a.iter().zip(&b) {
					if !self.eq(a, b)? {
						return Ok(false);
					}
				}
				Ok(true)
			},
			(Value::Slice(a), Value::Slice(b)) => {
				for (a, b) in a.iter().zip(b.iter()) {
					if !self.eq(a, b)? {
						return Ok(false);
					}
				}
				Ok(true)
			},
			_ => {
				let (a, b) = (self.as_set(a)?, self.as_set(b)?);
				let same = a.borrow().len() == b.borrow().len();
				Ok(same && self.subset(&a, &b)?)
			},
		}
	}

	/// Whether `left == right`.
	pub(super) fn eq(&mut self, left: &Value, right: &Value) -> R<bool> {
		// A container finds an object in itself whatever its `__eq__` says.
		if let Some(is) = quick_eq(left, right) {
			return Ok(is);
		}
		let value = self.equal(left, right)?;
		self.truth(&value)
	}

	/// Whether `item in container`.
	pub(super) fn contains(&mut self, container: &Value, item: &Value) -> R<bool> {
		if let Some(value) = self.custom(container, sym::CONTAINS, vec![item.clone()])? {
			return self.truth(&value);
		}
		match (&container.plain(), item) {
			(Value::Str(text), Value::Str(part)) => return Ok(text.contains(&***part)),
			(Value::Str(_), _) => {
				return Err(type_error(format!(
					"'in <string>' requires string as left operand, not {}",
					types::name_of(item)
				)));
			},
			(Value::Bytes(bytes), Value::Bytes(part)) => {
				return Ok(part.is_empty() || bytes.windows(part.len()).any(|w| w == part.as_slice()));
			},
			(
				Value::Dict(dict)
				| Value::Set(dict)
				| Value::Frozen(dict)
				| Value::View(dict, Part::Keys),
				_,
			) => {
				return Ok(self.dict_get(dict, item)?.is_some());
			},
			(Value::Range(range), Value::Int(n)) => {
				let (n, step) = (i128::from(*n), i128::from(range.step));
				let (start, stop) = (i128::from(range.start), i128::from(range.stop));
				let inside = if step > 0 {
					n >= start && n < stop
				} else {
					n <= start && n > stop
				};
				return Ok(inside && (n - start) % step == 0);
			},
			_ => {},
		}
		let iter = self.iter(container).map_err(|error| {
			if error.is("TypeError") {
				type_error(format!("argument of type '{}' is not iterable", types::name_of(container)))
			} else {
				error
			}
		})?;
		while let Some(value) = self.next(&iter)? {
			if self.eq(&value, item)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Whether a value counts as true.
	pub(super) fn truth(&mut self, value: &Value) -> R<bool> {
		Ok(match value {
			Value::None => false,
			Value::Bool(b) => *b,
			Value::Int(n) => *n != 0,
			Value::Float(n) => *n != 0.0,
			Value::Str(text) => !text.is_empty(),
			Value::Bytes(bytes) => !bytes.is_empty(),
			Value::List(list) => !list.borrow().is_empty(),
			Value::Tuple(items) => !items.is_empty(),
			Value::Dict(dict) | Value::Set(dict) | Value::Frozen(dict) | Value::View(dict, _) => {
				dict.borrow().len() > 0
			},
			Value::Range(range) => range.len() > 0,
			Value::Instance(_) => {
				if let Some(answer) = self.custom(value, sym::BOOL, Vec::new())? {
					return match answer {
						Value::Bool(answer) => Ok(answer),
						other => Err(type_error(format!(
							"__bool__ should return bool, returned {}",
							types::name_of(&other)
						))),
					};
				}
				if let Some(len) = self.custom(value, sym::LEN, Vec::new())? {
					return self.truth(&len);
				}
				let plain = value.plain();
				if matches!(plain, Value::Instance(_)) {
					return Ok(true);
				}
				return self.truth(&plain);
			},
			_ => true,
		})
	}

	/// Runs `f` where the values may hold themselves.
	fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
		const MOST: usize = 100;
		// The same stack `repr` keeps: neither goes deeper than it.
		if self.shown.len() > MOST {
			return Err(raise("RecursionError", "maximum recursion depth exceeded in comparison"));
		}
		self.shown.push(0);
		let out = f(self);
		self.shown.pop();
		out
	}

	// Hash tables.

	/// `hash(value)`.
	pub(super) fn hash(&mut self, value: &Value) -> R<u64> {
		Ok(match value {
			Value::Int(n) => hash_int(*n),
			Value::Bool(b) => hash_int(i64::from(*b)),
			Value::Str(_) => hash_str(value),
			Value::Float(n) => match n.to_i64() {
				Some(whole) if whole as f64 == *n => hash_int(whole),
				_ => match exact(value) {
					Some(big) => stencil_hash::hash(big.to_signed_bytes_le()),
					None => stencil_hash::hash(n.to_bits()),
				},
			},
			Value::Big(n) => stencil_hash::hash(n.to_signed_bytes_le()),
			Value::Bytes(bytes) => stencil_hash::hash(bytes.as_slice()),
			Value::Tuple(items) => {
				let mut hashes = Vec::with_capacity(items.len());
				for item in items.iter() {
					hashes.push(self.deeper(|vm| vm.hash(item))?);
				}
				stencil_hash::hash(hashes)
			},
			Value::Frozen(set) => set
				.borrow()
				.iter()
				.fold(0x5e7, |all, entry| all ^ stencil_hash::hash(entry.hash)),
			Value::List(_) | Value::Dict(_) | Value::Set(_) | Value::Slice(_) => {
				return Err(type_error(format!("unhashable type: '{}'", types::name_of(value))));
			},
			Value::Instance(instance) => {
				if let Some(hash) = instance.class.custom(sym::HASH) {
					if hash.is_none() {
						return Err(type_error(format!("unhashable type: '{}'", instance.class.name)));
					}
					let hash = self.call_with(&hash, vec![value.clone()])?;
					return match hash.as_big() {
						Some(_) => self.hash(&hash),
						None => Err(type_error("__hash__ method should return an integer")),
					};
				}
				if instance.class.custom(sym::EQ).is_some() {
					return Err(type_error(format!("unhashable type: '{}'", instance.class.name)));
				}
				let plain = value.plain();
				if matches!(plain, Value::Instance(_)) {
					return Ok(stencil_hash::hash(value.address()));
				}
				return self.hash(&plain);
			},
			Value::Range(range) => stencil_hash::hash((range.start, range.stop, range.step)),
			Value::Method(method) => stencil_hash::hash((method.0.address(), method.1.address())),
			_ => stencil_hash::hash((value.address(), value.ty())),
		})
	}

	/// The slot of `key`, hashed `hash`.
	pub(super) fn dict_find(
		&mut self,
		dict: &RefCell<Dict>,
		key: &Value,
		hash: u64,
	) -> R<Option<usize>> {
		let mut ask = Vec::new();
		let found = dict.borrow().find(hash, |at, other| {
			quick_eq(other, key).unwrap_or_else(|| {
				ask.push((at, other.clone()));
				false
			})
		});
		if found.is_some() {
			return Ok(found);
		}
		for (at, other) in ask {
			if self.eq(&other, key)? {
				return Ok(Some(at));
			}
		}
		Ok(None)
	}

	/// The value under `key`.
	pub(super) fn dict_get(&mut self, dict: &RefCell<Dict>, key: &Value) -> R<Option<Value>> {
		let hash = self.hash(key)?;
		let at = self.dict_find(dict, key, hash)?;
		Ok(at.and_then(|at| dict.borrow().at(at).map(|entry| entry.value.clone())))
	}

	/// Puts `value` under `key`; what was there.
	pub(super) fn dict_set(
		&mut self,
		dict: &RefCell<Dict>,
		key: Value,
		value: Value,
	) -> R<Option<Value>> {
		let hash = self.hash(&key)?;
		if let Some(at) = self.dict_find(dict, &key, hash)? {
			return Ok(dict.borrow_mut().replace(at, value));
		}
		dict.borrow_mut().push(hash, key, value);
		Ok(None)
	}

	/// Takes `key` out; its value.
	pub(super) fn dict_take(&mut self, dict: &RefCell<Dict>, key: &Value) -> R<Option<Value>> {
		let hash = self.hash(key)?;
		let at = self.dict_find(dict, key, hash)?;
		Ok(at
			.and_then(|at| dict.borrow_mut().remove(at))
			.map(|entry| entry.value))
	}

	/// A set of `items`.
	pub(super) fn set_of(&mut self, items: Vec<Value>) -> R<Dict> {
		let set = RefCell::new(Dict::default());
		for item in items {
			let hash = self.hash(&item)?;
			if self.dict_find(&set, &item, hash)?.is_none() {
				set.borrow_mut().push(hash, item, Value::None);
			}
		}
		Ok(set.into_inner())
	}

	/// A dict of `pairs`.
	pub(super) fn dict_of(&mut self, pairs: Vec<(Value, Value)>) -> R<Dict> {
		let dict = RefCell::new(Dict::default());
		for (key, value) in pairs {
			self.dict_set(&dict, key, value)?;
		}
		Ok(dict.into_inner())
	}

	/// The pairs of a mapping.
	pub(super) fn pairs(&mut self, value: &Value) -> R<Vec<(Value, Value)>> {
		if let Value::Dict(dict) = value.plain() {
			let dict = dict.borrow();
			return Ok(dict
				.iter()
				.map(|entry| (entry.key.clone(), entry.value.clone()))
				.collect());
		}
		let Some(keys) = self.find_attr(value, sym::KEYS)? else {
			return Err(type_error(format!("'{}' object is not a mapping", types::name_of(value))));
		};
		let keys = self.call_with(&keys, Vec::new())?;
		let mut out = Vec::new();
		for key in self.collect(&keys)? {
			let item = self.index(value, &key)?;
			out.push((key, item));
		}
		Ok(out)
	}

	// Subscripts.

	/// The place `index` names among `len` items of a `what`.
	fn place(&mut self, index: &Value, len: usize, what: &str, of: &str) -> R<usize> {
		let number = match index {
			Value::Int(n) => *n,
			_ => match self.whole(index)? {
				Some(n) => n.to_i64().unwrap_or(i64::MAX),
				None => {
					return Err(type_error(match what {
						"string" => {
							format!("string indices must be integers, not '{}'", types::name_of(index))
						},
						_ => format!(
							"{what} indices must be integers or slices, not {}",
							types::name_of(index)
						),
					}));
				},
			},
		};
		let at = if number < 0 {
			number + len as i64
		} else {
			number
		};
		usize::try_from(at)
			.ok()
			.filter(|&at| at < len)
			.ok_or_else(|| raise("IndexError", format!("{what} {of} out of range")))
	}

	/// The integer a value stands for as an index.
	pub(super) fn whole(&mut self, value: &Value) -> R<Option<BigInt>> {
		if let Some(value) = self.custom(value, sym::INDEX, Vec::new())? {
			return Ok(value.as_big());
		}
		Ok(value.plain().as_big())
	}

	/// `object[index]`.
	pub(super) fn index(&mut self, object: &Value, index: &Value) -> R<Value> {
		let missing = |vm: &mut Self, dict: &Rc<RefCell<Dict>>| -> R<Value> {
			if let Some(value) = vm.dict_get(dict, index)? {
				return Ok(value);
			}
			if let Some(value) = vm.custom(object, sym::MISSING, vec![index.clone()])? {
				return Ok(value);
			}
			Err(key_error(index))
		};
		match object {
			Value::Instance(_) => {
				if let Some(value) = self.custom(object, sym::GETITEM, vec![index.clone()])? {
					return Ok(value);
				}
				match object.plain() {
					Value::Instance(_) => Err(type_error(format!(
						"'{}' object is not subscriptable",
						types::name_of(object)
					))),
					Value::Dict(dict) => missing(self, &dict),
					plain => self.index(&plain, index),
				}
			},
			Value::Dict(dict) => missing(self, dict),
			Value::List(list) => {
				if let Value::Slice(parts) = index {
					return Ok(Value::list(sliced(&list.borrow(), parts)?));
				}
				let len = list.borrow().len();
				let at = self.place(index, len, "list", "index")?;
				let item = list.borrow().get(at).cloned();
				item.ok_or_else(|| raise("IndexError", "list index out of range"))
			},
			Value::Tuple(items) => {
				if let Value::Slice(parts) = index {
					return Ok(Value::tuple(sliced(items, parts)?));
				}
				let at = self.place(index, items.len(), "tuple", "index")?;
				Ok(items[at].clone())
			},
			Value::Str(text) => {
				if let Value::Slice(parts) = index {
					let (start, step, count) = slice(parts, text.chars())?;
					if step == 1 {
						let from = text.offset(start as usize);
						let to = text.offset(start as usize + count);
						return Ok(Value::from(&text[from..to]));
					}
					let chars: Vec<char> = str::chars(text).collect();
					return Ok(Value::from(
						(0..count as i64)
							.map(|at| chars[(start + at * step) as usize])
							.collect::<String>(),
					));
				}
				let at = self.place(index, text.chars(), "string", "index")?;
				let from = text.offset(at);
				let c = text[from..].chars().next().unwrap_or_default();
				Ok(Value::from(&*c.encode_utf8(&mut [0; 4])))
			},
			Value::Bytes(bytes) => {
				if let Value::Slice(parts) = index {
					return Ok(Value::Bytes(Rc::new(sliced(bytes, parts)?)));
				}
				let at = self.place(index, bytes.len(), "byte", "index")?;
				Ok(Value::Int(bytes[at].into()))
			},
			Value::Range(range) => {
				if let Value::Slice(parts) = index {
					let (start, step, count) = slice(parts, range.len())?;
					let first = range.start + start * range.step;
					let step = step * range.step;
					return Ok(Value::Range(Rc::new(Range {
						start: first,
						stop: first + step * count as i64,
						step,
					})));
				}
				let at = self.place(index, range.len(), "range object", "index")?;
				Ok(Value::Int(range.at(at)))
			},
			Value::Class(class) => {
				if let Some(hook) = class.lookup(sym::CLASS_GETITEM) {
					let hook = match hook {
						Value::ClassMethod(inner) => (*inner).clone(),
						other => other,
					};
					return self.call_with(&hook, vec![object.clone(), index.clone()]);
				}
				// `list[int]` says nothing at run time.
				Ok(object.clone())
			},
			_ => Err(type_error(format!("'{}' object is not subscriptable", types::name_of(object)))),
		}
	}

	/// `object[index] = value`.
	pub(super) fn set_index(&mut self, object: &Value, index: Value, value: Value) -> R<()> {
		match object {
			Value::Instance(_) => {
				if self
					.custom(object, sym::SETITEM, vec![index.clone(), value.clone()])?
					.is_some()
				{
					return Ok(());
				}
				match object.plain() {
					Value::Instance(_) => {},
					plain => return self.set_index(&plain, index, value),
				}
			},
			Value::Dict(dict) => return self.dict_set(dict, index, value).map(drop),
			Value::List(list) => {
				if let Value::Slice(parts) = &index {
					let items = self.collect(&value)?;
					let len = list.borrow().len();
					let (start, step, count) = slice(parts, len)?;
					let mut list = list.borrow_mut();
					if step == 1 {
						let start = start as usize;
						list.splice(start..start + count, items);
						return Ok(());
					}
					if items.len() != count {
						return Err(raise(
							"ValueError",
							format!(
								"attempt to assign sequence of size {} to extended slice of size {count}",
								items.len()
							),
						));
					}
					for (at, item) in items.into_iter().enumerate() {
						list[(start + at as i64 * step) as usize] = item;
					}
					return Ok(());
				}
				let len = list.borrow().len();
				let at = self.place(&index, len, "list", "assignment index")?;
				if let Some(slot) = list.borrow_mut().get_mut(at) {
					*slot = value;
				}
				return Ok(());
			},
			_ => {},
		}
		Err(type_error(format!(
			"'{}' object does not support item assignment",
			types::name_of(object)
		)))
	}

	/// `del object[index]`.
	pub(super) fn del_index(&mut self, object: &Value, index: &Value) -> R<()> {
		match object {
			Value::Instance(_) => {
				if self
					.custom(object, sym::DELITEM, vec![index.clone()])?
					.is_some()
				{
					return Ok(());
				}
				match object.plain() {
					Value::Instance(_) => {},
					plain => return self.del_index(&plain, index),
				}
			},
			Value::Dict(dict) => {
				return match self.dict_take(dict, index)? {
					Some(_) => Ok(()),
					None => Err(key_error(index)),
				};
			},
			Value::List(list) => {
				let len = list.borrow().len();
				if let Value::Slice(parts) = index {
					let (start, step, count) = slice(parts, len)?;
					let gone: Vec<usize> = (0..count as i64)
						.map(|at| (start + at * step) as usize)
						.collect();
					let mut at = 0;
					list.borrow_mut().retain(|_| {
						at += 1;
						!gone.contains(&(at - 1))
					});
					return Ok(());
				}
				let at = self.place(index, len, "list", "assignment index")?;
				list.borrow_mut().remove(at);
				return Ok(());
			},
			_ => {},
		}
		Err(type_error(format!("'{}' object doesn't support item deletion", types::name_of(object))))
	}

	/// `len(value)`.
	pub(super) fn len(&mut self, value: &Value) -> R<usize> {
		Ok(match value {
			Value::Str(text) => text.chars(),
			Value::Bytes(bytes) => bytes.len(),
			Value::List(list) => list.borrow().len(),
			Value::Tuple(items) => items.len(),
			Value::Dict(dict) | Value::Set(dict) | Value::Frozen(dict) | Value::View(dict, _) => {
				dict.borrow().len()
			},
			Value::Range(range) => range.len(),
			Value::Instance(_) => {
				if let Some(len) = self.custom(value, sym::LEN, Vec::new())? {
					return len
						.as_big()
						.ok_or_else(|| {
							type_error(format!(
								"'{}' object cannot be interpreted as an integer",
								types::name_of(&len)
							))
						})?
						.to_usize()
						.ok_or_else(|| raise("ValueError", "__len__() should return >= 0"));
				}
				match value.plain() {
					Value::Instance(_) => return Err(no_len(value)),
					plain => return self.len(&plain),
				}
			},
			Value::Class(class) => match class.custom(sym::CLASS_LEN) {
				Some(hook) => {
					let len = self.call_with(&hook, vec![value.clone()])?;
					len.as_big().and_then(|n| n.to_usize()).unwrap_or(0)
				},
				None => return Err(no_len(value)),
			},
			_ => return Err(no_len(value)),
		})
	}

	// How values read.

	/// `str(value)`.
	pub(super) fn str(&mut self, value: &Value) -> R<String> {
		match value {
			Value::Str(text) => return Ok((***text).to_owned()),
			Value::Instance(instance) => {
				if let Some(text) = self.custom(value, sym::STR, Vec::new())? {
					return text_of(&text, "__str__");
				}
				if instance.class.ty == Ty::Exception && instance.class.custom(sym::REPR).is_none() {
					return self.exception_text(value);
				}
				if instance.class.custom(sym::REPR).is_none()
					&& let plain @ Value::Str(_) = value.plain()
				{
					return self.str(&plain);
				}
			},
			_ => {},
		}
		self.repr(value)
	}

	/// What an exception says.
	pub(super) fn exception_text(&mut self, value: &Value) -> R<String> {
		let Value::Instance(instance) = value else {
			return Ok(String::new());
		};
		let args = instance.attrs.borrow().get(&sym::ARGS).cloned();
		let Some(Value::Tuple(args)) = args else {
			return Ok(String::new());
		};
		match args.as_slice() {
			[] => Ok(String::new()),
			[one] if instance.class.is(&types::exception("KeyError")) => self.repr(one),
			[one] => self.str(one),
			[number, text, rest @ ..] if instance.class.is(&types::exception("OSError")) => {
				let (number, text) = (self.str(number)?, self.str(text)?);
				Ok(match rest.first() {
					Some(file) => format!("[Errno {number}] {text}: {}", self.repr(file)?),
					None => format!("[Errno {number}] {text}"),
				})
			},
			_ => self.repr(&Value::Tuple(args)),
		}
	}

	/// `repr(value)`.
	pub(super) fn repr(&mut self, value: &Value) -> R<String> {
		Ok(match value {
			Value::None => String::from("None"),
			Value::Ellipsis => String::from("Ellipsis"),
			Value::NotImplemented => String::from("NotImplemented"),
			Value::Bool(b) => String::from(if *b { "True" } else { "False" }),
			Value::Int(n) => n.to_string(),
			Value::Big(n) => {
				if n.bits() > 14_300 {
					return Err(raise(
						"ValueError",
						"Exceeds the limit (4300 digits) for integer string conversion; use \
						 sys.set_int_max_str_digits() to increase the limit",
					));
				}
				n.to_string()
			},
			Value::Float(n) => float_repr(*n),
			Value::Str(text) => str_repr(text),
			Value::Bytes(bytes) => bytes_repr(bytes),
			Value::List(_)
			| Value::Tuple(_)
			| Value::Dict(_)
			| Value::Set(_)
			| Value::Frozen(_)
			| Value::View(..) => {
				return self.container_repr(value);
			},
			Value::Range(range) => {
				if range.step == 1 {
					format!("range({}, {})", range.start, range.stop)
				} else {
					format!("range({}, {}, {})", range.start, range.stop, range.step)
				}
			},
			Value::Slice(parts) => {
				format!(
					"slice({}, {}, {})",
					self.repr(&parts[0])?,
					self.repr(&parts[1])?,
					self.repr(&parts[2])?
				)
			},
			Value::Func(function) => {
				let name = match function.attrs.borrow().get(&sym::QUALNAME) {
					Some(Value::Str(name)) => name.to_string(),
					_ => function.name().to_string(),
				};
				format!("<function {name} at {}>", address(value))
			},
			Value::Code(code) => format!("<code object {} at {}>", code.name, address(value)),
			Value::Native(native) => format!("<built-in function {}>", native.name),
			Value::Method(method) => match &method.1 {
				Value::Native(native) => format!(
					"<built-in method {} of {} object at {}>",
					native.name,
					types::name_of(&method.0),
					address(&method.0)
				),
				function => {
					let name = match function {
						Value::Func(function) => match function.attrs.borrow().get(&sym::QUALNAME) {
							Some(Value::Str(name)) => name.to_string(),
							_ => function.name().to_string(),
						},
						_ => String::from("?"),
					};
					format!("<bound method {name} of {}>", self.repr(&method.0)?)
				},
			},
			Value::Class(class) => {
				if class.builtin {
					format!("<class '{}'>", class.name)
				} else {
					format!("<class '{}.{}'>", class.module, class.name)
				}
			},
			Value::Module(module) => {
				let file = module.names.borrow().get(&sym::FILE).cloned();
				match file {
					Some(file) => format!("<module '{}' from {}>", module.name, self.repr(&file)?),
					None => format!("<module '{}' (built-in)>", module.name),
				}
			},
			Value::Instance(instance) => {
				if let Some(text) = self.custom(value, sym::REPR, Vec::new())? {
					return text_of(&text, "__repr__");
				}
				if instance.class.ty == Ty::Exception {
					let args = instance.attrs.borrow().get(&sym::ARGS).cloned();
					let args = match args {
						Some(Value::Tuple(args)) if args.len() == 1 => {
							format!("({})", self.repr(&args[0])?)
						},
						Some(args) => self.repr(&args)?,
						None => String::from("()"),
					};
					return Ok(format!("{}{args}", instance.class.name));
				}
				let plain = value.plain();
				if matches!(plain, Value::Instance(_)) {
					return Ok(object_repr(value, &instance.class));
				}
				return self.repr(&plain);
			},
			Value::Gen(generator) => {
				format!("<generator object {} at {}>", generator.name, address(value))
			},
			Value::Iter(iter) => {
				let name = match &*iter.borrow() {
					Iter::List(..) => "list_iterator",
					Iter::Tuple(..) => "tuple_iterator",
					Iter::Str(..) => "str_iterator",
					Iter::Bytes(..) => "bytes_iterator",
					Iter::Range { .. } => "range_iterator",
					Iter::Dict { .. } => "dict_iterator",
					Iter::Enumerate(..) => "enumerate",
					Iter::Zip { .. } => "zip",
					Iter::Map(..) => "map",
					Iter::Filter(..) => "filter",
					Iter::Reversed(..) => "reversed",
					Iter::Items(..) | Iter::Done => "iterator",
					Iter::Until(..) => "callable_iterator",
				};
				format!("<{name} object at {}>", address(value))
			},
			Value::Super(of) => format!("<super: {}>", self.repr(&Value::Class(Rc::clone(&of.0)))?),
			Value::Property(_) | Value::ClassMethod(_) | Value::StaticMethod(_) => {
				format!("<{} object at {}>", types::name_of(value), address(value))
			},
		})
	}

	fn container_repr(&mut self, value: &Value) -> R<String> {
		const MOST: usize = 100;
		let at = value.address().unwrap_or(0);
		if self.shown.contains(&at) {
			return Ok(String::from(match value {
				Value::List(_) => "[...]",
				Value::Tuple(_) => "(...)",
				_ => "{...}",
			}));
		}
		if self.shown.len() > MOST {
			return Err(raise("RecursionError", "maximum recursion depth exceeded"));
		}
		self.shown.push(at);
		let out = self.items_repr(value);
		self.shown.pop();
		out
	}

	fn items_repr(&mut self, value: &Value) -> R<String> {
		let all = |vm: &mut Self, items: &[Value]| -> R<String> {
			let mut out = String::new();
			for (at, item) in items.iter().enumerate() {
				vm.tick()?;
				if at > 0 {
					out.push_str(", ");
				}
				out.push_str(&vm.repr(item)?);
				Self::room(out.len())?;
			}
			Ok(out)
		};
		Ok(match value {
			Value::List(list) => {
				let items = list.borrow().clone();
				format!("[{}]", all(self, &items)?)
			},
			Value::Tuple(items) if items.len() == 1 => format!("({},)", self.repr(&items[0])?),
			Value::Tuple(items) => format!("({})", all(self, items)?),
			Value::Dict(dict) => {
				let entries: Vec<_> = dict.borrow().iter().cloned().collect();
				let mut out = String::from("{");
				for (at, entry) in entries.iter().enumerate() {
					self.tick()?;
					if at > 0 {
						out.push_str(", ");
					}
					out.push_str(&self.repr(&entry.key)?);
					out.push_str(": ");
					out.push_str(&self.repr(&entry.value)?);
					Self::room(out.len())?;
				}
				out + "}"
			},
			Value::Set(set) | Value::Frozen(set) => {
				let keys: Vec<Value> = set.borrow().iter().map(|entry| entry.key.clone()).collect();
				let inner = all(self, &keys)?;
				match (value, keys.is_empty()) {
					(Value::Set(_), true) => String::from("set()"),
					(Value::Set(_), false) => format!("{{{inner}}}"),
					(_, true) => String::from("frozenset()"),
					(_, false) => format!("frozenset({{{inner}}})"),
				}
			},
			_ => {
				let items = self.collect(value)?;
				format!("{}([{}])", types::name_of(value), all(self, &items)?)
			},
		})
	}
}

/// Arithmetic on two numbers; `None` for what numbers do not do.
fn arithmetic(op: Binary, pair: Pair) -> R<Option<Value>> {
	Ok(Some(match pair {
		Pair::Ints(a, b) => {
			let small = match op {
				Binary::Add => a.checked_add(b),
				Binary::Sub => a.checked_sub(b),
				Binary::Mul => a.checked_mul(b),
				Binary::Floor | Binary::Mod if b == 0 => return Err(zero_division()),
				Binary::Floor => div_mod(a, b).map(|(q, _)| q),
				Binary::Mod => div_mod(a, b).map(|(_, r)| r),
				Binary::And => Some(a & b),
				Binary::Or => Some(a | b),
				Binary::Xor => Some(a ^ b),
				Binary::Shr if b >= 0 => Some(a >> b.min(63)),
				Binary::Div => {
					if b == 0 {
						return Err(zero_division());
					}
					return Ok(Some(Value::Float(a as f64 / b as f64)));
				},
				_ => None,
			};
			match small {
				Some(n) => Value::Int(n),
				None => return arithmetic(op, Pair::Bigs(BigInt::from(a), BigInt::from(b))),
			}
		},
		Pair::Bigs(a, b) => match op {
			Binary::Add => Value::int(a + b),
			Binary::Sub => Value::int(a - b),
			Binary::Mul => {
				if a.bits() + b.bits() > MAX_BITS {
					return Err(raise(
						"OverflowError",
						"the result has too many digits for the demo computer",
					));
				}
				Value::int(a * b)
			},
			Binary::Div | Binary::Floor | Binary::Mod if b.is_zero() => return Err(zero_division()),
			Binary::Div => {
				let (Some(x), Some(y)) = (a.to_f64(), b.to_f64()) else {
					return Err(raise("OverflowError", "integer division result too large for a float"));
				};
				if x.is_finite() && y.is_finite() {
					Value::Float(x / y)
				} else {
					// Both past a float's range: scale them down together.
					let shift = a.bits().max(b.bits()) - 1000;
					let scaled = |n: &BigInt| (n >> shift).to_f64().unwrap_or(0.0);
					let value = scaled(&a) / scaled(&b);
					if !value.is_finite() {
						return Err(raise(
							"OverflowError",
							"integer division result too large for a float",
						));
					}
					Value::Float(value)
				}
			},
			Binary::Floor => Value::int(big_div_mod(&a, &b).0),
			Binary::Mod => Value::int(big_div_mod(&a, &b).1),
			Binary::Pow if b.sign() == Sign::Minus => {
				let (x, y) = (a.to_f64().unwrap_or(f64::NAN), b.to_f64().unwrap_or(f64::NAN));
				return arithmetic(op, Pair::Floats(x, y));
			},
			Binary::Pow => int_pow(&a, &b)?,
			Binary::And => Value::int(a & b),
			Binary::Or => Value::int(a | b),
			Binary::Xor => Value::int(a ^ b),
			Binary::Shl | Binary::Shr => {
				if b.is_negative() {
					return Err(raise("ValueError", "negative shift count"));
				}
				let by = b.to_u64().unwrap_or(u64::MAX);
				if op == Binary::Shr {
					Value::int(a >> by.min(MAX_BITS * 2))
				} else if a.is_zero() {
					Value::Int(0)
				} else if a.bits().saturating_add(by) > MAX_BITS {
					return Err(raise(
						"OverflowError",
						"the result has too many digits for the demo computer",
					));
				} else {
					Value::int(a << by)
				}
			},
			Binary::MatMul => return Ok(None),
		},
		Pair::Floats(a, b) => Value::Float(match op {
			Binary::Add => a + b,
			Binary::Sub => a - b,
			Binary::Mul => a * b,
			Binary::Div | Binary::Floor | Binary::Mod if b == 0.0 => return Err(zero_division()),
			Binary::Div => a / b,
			Binary::Floor => ((a - float_mod(a, b)) / b).round(),
			Binary::Mod => float_mod(a, b),
			Binary::Pow => {
				if a == 0.0 && b < 0.0 {
					return Err(raise("ZeroDivisionError", "zero to a negative power"));
				}
				if a < 0.0 && b.fract() != 0.0 && b.is_finite() {
					return Err(raise(
						"ValueError",
						"the result is a complex number, which the demo computer does not have",
					));
				}
				let value = a.powf(b);
				if value.is_infinite() && a.is_finite() && b.is_finite() {
					return Err(raise("OverflowError", "(34, 'Numerical result out of range')"));
				}
				value
			},
			_ => return Ok(None),
		}),
	}))
}

/// The string a `__str__` or `__repr__` returned.
fn text_of(value: &Value, method: &str) -> R<String> {
	match value.plain() {
		Value::Str(text) => Ok((**text).to_owned()),
		_ => {
			Err(type_error(format!("{method} returned non-string (type {})", types::name_of(value))))
		},
	}
}

/// `<__main__.Thing object at 0x…>`.
pub(super) fn object_repr(value: &Value, class: &Class) -> String {
	format!("<{}.{} object at {}>", class.module, class.name, address(value))
}

fn address(value: &Value) -> String {
	format!("0x{:012x}", value.address().unwrap_or(0))
}

fn no_len(value: &Value) -> super::value::Exc {
	type_error(format!("object of type '{}' has no len()", types::name_of(value)))
}

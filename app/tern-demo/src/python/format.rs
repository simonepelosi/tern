//! Format specs, `str.format` and `%` formatting.

use num_traits::{Signed, ToPrimitive};

use super::{
	ops::float_repr,
	types::{self, raise, type_error},
	value::{R, Sym, Value, sym},
	vm::Vm,
};

/// A parsed `[[fill]align][sign][#][0][width][grouping][.precision][type]`.
#[derive(Default)]
struct Spec {
	fill:      Option<char>,
	align:     Option<char>,
	sign:      Option<char>,
	alternate: bool,
	width:     usize,
	grouping:  Option<char>,
	precision: Option<usize>,
	kind:      Option<char>,
}

impl Spec {
	fn parse(text: &str, of: &Value) -> R<Self> {
		let invalid = || {
			raise(
				"ValueError",
				format!(
					"Invalid format specifier '{text}' for object of type '{}'",
					types::name_of(of)
				),
			)
		};
		let chars: Vec<char> = text.chars().collect();
		let mut at = 0;
		let mut spec = Self::default();
		if chars.get(1).is_some_and(|c| "<>^=".contains(*c)) {
			spec.fill = Some(chars[0]);
			spec.align = Some(chars[1]);
			at = 2;
		} else if chars.first().is_some_and(|c| "<>^=".contains(*c)) {
			spec.align = Some(chars[0]);
			at = 1;
		}
		let mut take = |set: &str| {
			let c = chars.get(at).copied().filter(|c| set.contains(*c));
			at += usize::from(c.is_some());
			c
		};
		spec.sign = take("+- ");
		take("z");
		spec.alternate = take("#").is_some();
		if take("0").is_some() && spec.align.is_none() {
			spec.fill = Some('0');
			spec.align = Some('=');
		}
		let mut number = || {
			let mut out = None;
			while let Some(digit) = take("0123456789") {
				out = Some(out.unwrap_or(0usize) * 10 + digit as usize - '0' as usize);
				if out > Some(1_000_000) {
					break;
				}
			}
			out
		};
		spec.width = number().unwrap_or(0);
		let rest: String = chars[at..].iter().collect();
		let mut rest = rest.as_str();
		if let Some(c) = rest.chars().next().filter(|c| ",_".contains(*c)) {
			spec.grouping = Some(c);
			rest = &rest[1..];
		}
		if let Some(after) = rest.strip_prefix('.') {
			let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
			spec.precision = Some(
				after[..digits]
					.parse()
					.map_err(|_| raise("ValueError", "Format specifier missing precision"))?,
			);
			rest = &after[digits..];
		}
		let mut kinds = rest.chars();
		spec.kind = kinds.next();
		if kinds.next().is_some() || spec.width > 1_000_000 || spec.precision > Some(1_000_000) {
			return Err(invalid());
		}
		Ok(spec)
	}

	/// `body` padded to the width; `sign` stays in front of `=` padding.
	fn pad(&self, sign: &str, body: &str, default: char) -> String {
		let len = sign.chars().count() + body.chars().count();
		let missing = self.width.saturating_sub(len);
		let fill = |count: usize| self.fill.unwrap_or(' ').to_string().repeat(count);
		match self.align.unwrap_or(default) {
			'<' => format!("{sign}{body}{}", fill(missing)),
			'^' => format!("{}{sign}{body}{}", fill(missing / 2), fill(missing - missing / 2)),
			'=' => format!("{sign}{}{body}", fill(missing)),
			_ => format!("{}{sign}{body}", fill(missing)),
		}
	}

	fn sign(&self, negative: bool) -> &'static str {
		match (negative, self.sign) {
			(true, _) => "-",
			(false, Some('+')) => "+",
			(false, Some(' ')) => " ",
			_ => "",
		}
	}
}

/// `digits` with `mark` between each `every` of them.
fn grouped(digits: &str, mark: char, every: usize) -> String {
	let mut out = String::with_capacity(digits.len() + digits.len() / every);
	for (at, c) in digits.chars().enumerate() {
		if at > 0 && (digits.len() - at).is_multiple_of(every) {
			out.push(mark);
		}
		out.push(c);
	}
	out
}

/// `n`, not negative, with `precision` significant digits as C's `%g`.
fn general(n: f64, precision: usize, keep_zeros: bool) -> String {
	let precision = precision.max(1);
	let text = format!("{n:.*e}", precision - 1);
	let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
	let exponent: i32 = exponent.parse().unwrap_or(0);
	let trim = |text: String| {
		if keep_zeros || !text.contains('.') {
			text
		} else {
			text.trim_end_matches('0').trim_end_matches('.').to_owned()
		}
	};
	if exponent < -4 || exponent >= precision as i32 {
		let sign = if exponent < 0 { '-' } else { '+' };
		return format!("{}e{sign}{:02}", trim(digits.to_owned()), exponent.abs());
	}
	trim(format!("{n:.*}", (precision as i32 - 1 - exponent).max(0) as usize))
}

/// The magnitude of a float as format type `kind` writes it.
fn float_body(n: f64, kind: Option<char>, precision: Option<usize>, alternate: bool) -> String {
	let n = n.abs();
	if n.is_nan() {
		return String::from("nan");
	}
	if n.is_infinite() {
		return String::from("inf");
	}
	match kind {
		Some('f' | 'F') => format!("{n:.*}", precision.unwrap_or(6)),
		Some('%') => format!("{:.*}%", precision.unwrap_or(6), n * 100.0),
		Some('e' | 'E') => {
			let text = format!("{n:.*e}", precision.unwrap_or(6));
			let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
			let exponent: i32 = exponent.parse().unwrap_or(0);
			let sign = if exponent < 0 { '-' } else { '+' };
			let text = format!("{digits}e{sign}{:02}", exponent.abs());
			if kind == Some('E') {
				text.to_uppercase()
			} else {
				text
			}
		},
		Some(c) => {
			let text = general(n, precision.unwrap_or(6), alternate);
			if c == 'G' { text.to_uppercase() } else { text }
		},
		None => match precision {
			Some(precision) => {
				let text = general(n, precision, false);
				if text.contains(['.', 'e']) {
					text
				} else {
					text + ".0"
				}
			},
			None => float_repr(n),
		},
	}
}

impl Vm<'_> {
	/// `format(value, spec)`.
	pub(super) fn format(&mut self, value: &Value, spec: &str) -> R<String> {
		if let Some(text) = self.custom(value, sym::FORMAT, vec![Value::from(spec)])? {
			return self.str(&text);
		}
		if spec.is_empty() {
			return self.str(value);
		}
		let plain = value.plain();
		let unknown = |kind: char| {
			raise(
				"ValueError",
				format!("Unknown format code '{kind}' for object of type '{}'", types::name_of(value)),
			)
		};
		match &plain {
			Value::Str(text) => {
				let spec = Spec::parse(spec, value)?;
				if let Some(kind) = spec.kind.filter(|kind| *kind != 's') {
					return Err(unknown(kind));
				}
				if spec.align == Some('=') && spec.fill != Some('0') {
					return Err(raise(
						"ValueError",
						"'=' alignment not allowed in string format specifier",
					));
				}
				let text: String = match spec.precision {
					Some(most) => str::chars(text).take(most).collect(),
					None => (***text).to_owned(),
				};
				Ok(spec.pad("", &text, '<'))
			},
			Value::Float(n) => {
				let spec = Spec::parse(spec, value)?;
				if let Some(kind) = spec.kind.filter(|kind| !"eEfFgGn%".contains(*kind)) {
					return Err(unknown(kind));
				}
				Ok(Self::float(*n, &spec))
			},
			Value::Int(_) | Value::Bool(_) | Value::Big(_) => {
				let spec = Spec::parse(spec, value)?;
				let number = plain.as_big().unwrap_or_default();
				let magnitude = number.magnitude();
				let (digits, prefix, every) = match spec.kind {
					None | Some('d' | 'n') => (self.repr(&Value::int(number.abs()))?, "", 3),
					Some('x') => (magnitude.to_str_radix(16), "0x", 4),
					Some('X') => (magnitude.to_str_radix(16).to_uppercase(), "0X", 4),
					Some('o') => (magnitude.to_str_radix(8), "0o", 4),
					Some('b') => (magnitude.to_str_radix(2), "0b", 4),
					Some('c') => {
						let c = number
							.to_u32()
							.and_then(char::from_u32)
							.ok_or_else(|| raise("OverflowError", "%c arg not in range(0x110000)"))?;
						return Ok(spec.pad("", &c.to_string(), '<'));
					},
					Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | '%') => {
						return Ok(Self::float(plain.as_f64().unwrap_or(f64::NAN), &spec));
					},
					Some(kind) => return Err(unknown(kind)),
				};
				if spec.precision.is_some() {
					return Err(raise(
						"ValueError",
						"Precision not allowed in integer format specifier",
					));
				}
				let digits = match spec.grouping {
					Some(mark) => grouped(&digits, mark, every),
					None => digits,
				};
				let prefix = if spec.alternate { prefix } else { "" };
				let sign = format!("{}{prefix}", spec.sign(number.is_negative()));
				Ok(spec.pad(&sign, &digits, '>'))
			},
			_ => Err(type_error(format!(
				"unsupported format string passed to {}.__format__",
				types::name_of(value)
			))),
		}
	}

	fn float(n: f64, spec: &Spec) -> String {
		let body = float_body(n, spec.kind, spec.precision, spec.alternate);
		let body = match spec.grouping {
			Some(mark) => {
				let end = body
					.find(|c: char| !c.is_ascii_digit())
					.unwrap_or(body.len());
				grouped(&body[..end], mark, 3) + &body[end..]
			},
			None => body,
		};
		spec.pad(spec.sign(n.is_sign_negative() && !n.is_nan()), &body, '>')
	}

	/// `text.format(*pos, **named)`.
	pub(super) fn str_format(
		&mut self,
		text: &str,
		pos: &[Value],
		named: &[(Sym, Value)],
		next: &mut usize,
	) -> R<String> {
		let mut out = String::new();
		let mut rest = text;
		while let Some(at) = rest.find(['{', '}']) {
			out.push_str(&rest[..at]);
			let c = &rest[at..=at];
			rest = &rest[at + 1..];
			if rest.starts_with(c) {
				out.push_str(c);
				rest = &rest[1..];
				continue;
			}
			if c == "}" {
				return Err(raise("ValueError", "Single '}' encountered in format string"));
			}
			let mut depth = 1;
			let end = rest
				.find(|c| {
					depth += i32::from(c == '{') - i32::from(c == '}');
					depth == 0
				})
				.ok_or_else(|| raise("ValueError", "expected '}' before end of string"))?;
			let field = &rest[..end];
			rest = &rest[end + 1..];
			let (field, spec) = field.split_once(':').unwrap_or((field, ""));
			let (name, conversion) = match field.split_once('!') {
				Some((name, conversion)) => (name, Some(conversion)),
				None => (field, None),
			};
			let value = self.field(name, pos, named, next)?;
			let spec = self.str_format(spec, pos, named, next)?;
			let value = match conversion {
				Some("r" | "a") => Value::from(self.repr(&value)?),
				Some("s") => Value::from(self.str(&value)?),
				Some(_) => {
					return Err(raise("ValueError", "Unknown conversion specifier"));
				},
				None => value,
			};
			out.push_str(&self.format(&value, &spec)?);
		}
		out.push_str(rest);
		Ok(out)
	}

	/// What `name` (`0.attr[key]`) means in a format string.
	fn field(
		&mut self,
		name: &str,
		pos: &[Value],
		named: &[(Sym, Value)],
		next: &mut usize,
	) -> R<Value> {
		let end = name.find(['.', '[']).unwrap_or(name.len());
		let (first, mut rest) = name.split_at(end);
		let at = if first.is_empty() {
			*next += 1;
			Some(*next - 1)
		} else {
			first.parse().ok()
		};
		let mut value = match at {
			Some(at) => pos.get(at).cloned().ok_or_else(|| {
				raise(
					"IndexError",
					format!("Replacement index {at} out of range for positional args tuple"),
				)
			})?,
			None => {
				let key = Sym::new(first);
				named
					.iter()
					.find(|(name, _)| *name == key)
					.map(|(_, value)| value.clone())
					.ok_or_else(|| types::key_error(&Value::from(first)))?
			},
		};
		while !rest.is_empty() {
			if let Some(after) = rest.strip_prefix('.') {
				let end = after.find(['.', '[']).unwrap_or(after.len());
				value = self.attr(&value, Sym::new(&after[..end]))?;
				rest = &after[end..];
			} else {
				let end = rest
					.find(']')
					.ok_or_else(|| raise("ValueError", "Missing ']' in format string"))?;
				let key = &rest[1..end];
				let key = key.parse().map_or_else(|_| Value::from(key), Value::Int);
				value = self.index(&value, &key)?;
				rest = &rest[end + 1..];
			}
		}
		Ok(value)
	}

	/// `text % values`.
	pub(super) fn percent(&mut self, text: &str, values: &Value) -> R<String> {
		let all = match values {
			Value::Tuple(all) => all.to_vec(),
			_ => vec![values.clone()],
		};
		let mut given = all.into_iter();
		let mut out = String::new();
		let mut chars = text.chars().peekable();
		let mut mapped = false;
		while let Some(c) = chars.next() {
			if c != '%' {
				out.push(c);
				continue;
			}
			if chars.next_if_eq(&'%').is_some() {
				out.push('%');
				continue;
			}
			let mut own = None;
			if chars.next_if_eq(&'(').is_some() {
				let mut key = String::new();
				for c in chars.by_ref().take_while(|c| *c != ')') {
					key.push(c);
				}
				mapped = true;
				own = Some(self.index(values, &Value::from(key))?);
			}
			let few = || type_error("not enough arguments for format string");
			let mut spec = Spec { align: Some('>'), ..Spec::default() };
			while let Some(flag) = chars.next_if(|c| "-+ #0".contains(*c)) {
				match flag {
					'-' => {
						spec.align = Some('<');
						spec.fill = None;
					},
					'0' if spec.align != Some('<') => {
						spec.align = Some('=');
						spec.fill = Some('0');
					},
					'#' => spec.alternate = true,
					'0' => {},
					sign => spec.sign = Some(sign),
				}
			}
			while let Some(digit) = chars.next_if(char::is_ascii_digit) {
				spec.width = (spec.width * 10 + digit as usize - '0' as usize).min(1_000_000);
			}
			if chars.next_if_eq(&'.').is_some() {
				let mut precision = 0;
				while let Some(digit) = chars.next_if(char::is_ascii_digit) {
					precision = (precision * 10 + digit as usize - '0' as usize).min(1_000_000);
				}
				spec.precision = Some(precision);
			}
			let kind = chars
				.next()
				.ok_or_else(|| raise("ValueError", "incomplete format"))?;
			let value = match own {
				Some(value) => value,
				None => given.next().ok_or_else(few)?,
			};
			out.push_str(&match kind {
				's' | 'r' | 'a' => {
					let text = if kind == 's' {
						self.str(&value)?
					} else {
						self.repr(&value)?
					};
					let text: String = match spec.precision {
						Some(most) => text.chars().take(most).collect(),
						None => text,
					};
					if spec.align == Some('=') {
						spec.align = Some('>');
						spec.fill = None;
					}
					spec.pad("", &text, '>')
				},
				'c' => match &value {
					Value::Str(c) => spec.pad("", c, '>'),
					_ => self.format(&value, "c")?,
				},
				'd' | 'i' | 'u' | 'x' | 'X' | 'o' => {
					let number = match (&value.plain(), kind) {
						(Value::Float(n), 'd' | 'i' | 'u') if n.is_finite() => {
							num_traits::FromPrimitive::from_f64(n.trunc())
						},
						(plain, _) => plain.as_big(),
					};
					let Some(number) = number else {
						return Err(type_error(format!(
							"%{kind} format: a {} number is required, not {}",
							if "xXo".contains(kind) {
								"n integer"
							} else {
								"real"
							},
							types::name_of(&value)
						)));
					};
					let radix = match kind {
						'x' | 'X' => 16,
						'o' => 8,
						_ => 10,
					};
					let digits = number.magnitude().to_str_radix(radix);
					let digits = if kind == 'X' {
						digits.to_uppercase()
					} else {
						digits
					};
					let digits = format!("{digits:0>width$}", width = spec.precision.unwrap_or(0));
					spec.pad(spec.sign(number.is_negative()), &digits, '>')
				},
				'e' | 'E' | 'f' | 'F' | 'g' | 'G' => {
					let Some(number) = value.as_f64() else {
						return Err(type_error(format!(
							"must be real number, not {}",
							types::name_of(&value)
						)));
					};
					spec.kind = Some(kind);
					Self::float(number, &spec)
				},
				_ => {
					return Err(raise(
						"ValueError",
						format!("unsupported format character '{kind}' (0x{:x})", kind as u32),
					));
				},
			});
		}
		if !mapped && given.next().is_some() && !matches!(values, Value::Dict(_)) {
			return Err(type_error("not all arguments converted during string formatting"));
		}
		Ok(out)
	}
}

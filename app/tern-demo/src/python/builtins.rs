//! The built-in functions.

use std::rc::Rc;

use num_traits::{Signed, ToPrimitive};

use super::{
	ast::{Binary, Compare},
	types::{self, int, is_class, is_instance, natives, raise, text, type_error},
	value::{Globals, Iter, Names, Native, R, Sym, Ty, Value, sym},
	vm::{Args, Vm},
};

/// Everything a program knows without importing.
pub(super) fn all() -> Names {
	let mut names = types::all();
	names.extend(
		FUNCTIONS
			.iter()
			.map(|native| (Sym::new(native.name), Value::Native(native))),
	);
	names.insert(Sym::new("NotImplemented"), Value::NotImplemented);
	names.insert(Sym::new("Ellipsis"), Value::Ellipsis);
	names.insert(Sym::new("__debug__"), Value::Bool(true));
	names
}

/// `min` (or `max`).
fn extreme(vm: &mut Vm<'_>, mut a: Args, most: bool) -> R<Value> {
	let name = a.name;
	let mut named = |name: &str| {
		let at = a.kw.iter().position(|(key, _)| &*key.text() == name)?;
		Some(a.kw.remove(at).1)
	};
	let (key, default) = (named("key").filter(|key| !key.is_none()), named("default"));
	if let Some((key, _)) = a.kw.first() {
		return Err(type_error(format!("{name}() got an unexpected keyword argument '{key}'")));
	}
	let items = match a.pos.len() {
		0 => {
			return Err(type_error(format!("{name} expected at least 1 argument, got 0")));
		},
		1 => vm.collect(&a.pos[0])?,
		_ => a.pos,
	};
	let mut best: Option<(Value, Value)> = None;
	for item in items {
		let by = match &key {
			Some(key) => vm.call_with(key, vec![item.clone()])?,
			None => item.clone(),
		};
		let better = match &best {
			None => true,
			Some((than, _)) => {
				let compare = if most { Compare::Gt } else { Compare::Lt };
				let better = vm.compare(compare, &by, than)?;
				vm.truth(&better)?
			},
		};
		if better {
			best = Some((by, item));
		}
	}
	best
		.map(|(_, item)| item)
		.or(default)
		.ok_or_else(|| raise("ValueError", format!("{name}() iterable argument is empty")))
}

fn sum(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [items, start] = a.bind(["iterable", "start"], 1)?;
	let mut total = start.unwrap_or(Value::Int(0));
	if matches!(total, Value::Str(_)) {
		return Err(type_error("sum() can't sum strings [use ''.join(seq) instead]"));
	}
	let iter = vm.iter(&items.unwrap_or(Value::None))?;
	// What rounding lost so far: floats add up as in Python 3.12 and later.
	let mut lost = 0.0f64;
	while let Some(item) = vm.next(&iter)? {
		let small = matches!(item, Value::Float(_) | Value::Int(_));
		if let (Value::Float(sum), Some(x), true) = (&total, item.as_f64(), small) {
			let next = sum + x;
			lost += if sum.abs() >= x.abs() {
				(sum - next) + x
			} else {
				(x - next) + sum
			};
			total = Value::Float(next);
		} else {
			total = vm.binary(Binary::Add, &total, &item)?;
		}
	}
	Ok(match total {
		Value::Float(sum) if lost.is_finite() => Value::Float(sum + lost),
		other => other,
	})
}

fn round(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [number, digits] = a.bind(["number", "ndigits"], 1)?;
	let number = number.unwrap_or(Value::None);
	let digits = digits.filter(|digits| !digits.is_none());
	if let Some(value) = vm.custom(&number, sym::ROUND, digits.iter().cloned().collect())? {
		return Ok(value);
	}
	let digits = match &digits {
		Some(digits) => Some(int(vm, digits)?),
		None => None,
	};
	match (number.plain(), digits) {
		(Value::Float(n), None) => {
			let class = Value::Class(types::class(Ty::Int));
			vm.call_with(&class, vec![Value::Float(n.round_ties_even())])
		},
		(Value::Float(n), Some(digits)) if n.is_finite() => Ok(Value::Float(if digits >= 0 {
			format!("{n:.*}", digits.min(330) as usize)
				.parse()
				.unwrap_or(n)
		} else {
			let scale = 10f64.powi(-digits.max(-400) as i32);
			(n / scale).round_ties_even() * scale
		})),
		(plain @ Value::Float(_), _) => Ok(plain),
		(plain, digits) => {
			let Some(n) = plain.as_big() else {
				return Err(type_error(format!(
					"type {} doesn't define __round__ method",
					types::name_of(&number)
				)));
			};
			let Some(digits @ ..0) = digits else {
				return Ok(plain);
			};
			let scale = num_bigint::BigInt::from(10).pow((-digits).min(5000) as u32);
			let below = ((&n % &scale) + &scale) % &scale;
			let low = &n - &below;
			let twice: num_bigint::BigInt = &below * 2;
			let up = twice > scale || (twice == scale && ((&low / &scale) % 2i32) != 0.into());
			Ok(Value::int(if up { low + scale } else { low }))
		},
	}
}

fn print(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let (mut sep, mut end, mut file) = (String::from(" "), String::from("\n"), None);
	for (key, value) in &a.kw {
		match &*key.text() {
			_ if value.is_none() => {},
			"sep" => sep = (**text(value)?).to_owned(),
			"end" => end = (**text(value)?).to_owned(),
			"file" => file = Some(value.clone()),
			"flush" => {},
			_ => {
				return Err(type_error(format!("print() got an unexpected keyword argument '{key}'")));
			},
		}
	}
	let mut out = String::new();
	for (at, value) in a.pos.iter().enumerate() {
		if at > 0 {
			out.push_str(&sep);
		}
		out.push_str(&vm.str(value)?);
	}
	out.push_str(&end);
	match file {
		Some(file) => {
			let write = vm.attr(&file, Sym::new("write"))?;
			vm.call_with(&write, vec![Value::from(out)])?;
		},
		None => vm.host.write(&out),
	}
	Ok(Value::None)
}

fn name(value: &Value) -> R<Sym> {
	match value {
		Value::Str(name) => Ok(Sym::new(name)),
		_ => Err(type_error("attribute name must be string")),
	}
}

fn radix(vm: &mut Vm<'_>, a: Args, radix: u32, prefix: &str) -> R<Value> {
	let [value] = a.exactly()?;
	let number = vm.whole(&value)?.ok_or_else(|| {
		type_error(format!("'{}' object cannot be interpreted as an integer", types::name_of(&value)))
	})?;
	let sign = if number.is_negative() { "-" } else { "" };
	Ok(Value::from(format!("{sign}{prefix}{}", number.magnitude().to_str_radix(radix))))
}

/// The variables `exec` and `eval` run with.
fn scope(vm: &mut Vm<'_>, given: Option<Value>) -> R<(Globals, Option<Value>)> {
	let Some(given) = given.filter(|given| !given.is_none()) else {
		return Ok((Rc::clone(&vm.state.globals), None));
	};
	let names = Globals::default();
	for (key, value) in vm.pairs(&given)? {
		names.borrow_mut().insert(name(&key)?, value);
	}
	Ok((names, Some(given)))
}

fn execute(vm: &mut Vm<'_>, a: Args, value: bool) -> R<Value> {
	let [source, globals, locals] = a.bind(["source", "globals", "locals"], 1)?;
	let source = text(&source.unwrap_or(Value::None))?;
	let source = if value { source.trim() } else { &**source };
	let (names, given) = scope(vm, globals.or(locals))?;
	let code = vm.compiled(source, "<string>")?;
	let result = vm.module(code, Rc::clone(&names))?;
	if let Some(Value::Dict(dict)) = given {
		let all: Vec<_> = names
			.borrow()
			.iter()
			.map(|(name, value)| (Value::from(&*name.text()), value.clone()))
			.collect();
		for (name, value) in all {
			vm.dict_set(&dict, name, value)?;
		}
	}
	Ok(if value { result } else { Value::None })
}

/// The parameters of a function as its `def` lists them.
pub(super) fn signature(vm: &mut Vm<'_>, value: &Value) -> R<Option<String>> {
	let (function, bound) = match value {
		Value::Func(function) => (Rc::clone(function), false),
		Value::Method(method) => match &method.1 {
			Value::Func(function) => (Rc::clone(function), true),
			_ => return Ok(None),
		},
		Value::Class(class) => match class.custom(sym::INIT) {
			Some(Value::Func(function)) => (function, true),
			_ => return Ok(None),
		},
		_ => return Ok(None),
	};
	let code = &function.code;
	let mut parts = Vec::new();
	let first_default = code.plain - function.defaults.len();
	for (at, name) in code.locals[..code.plain]
		.iter()
		.enumerate()
		.skip(usize::from(bound))
	{
		parts.push(match at.checked_sub(first_default) {
			Some(at) => format!("{name}={}", vm.repr(&function.defaults[at])?),
			None => name.to_string(),
		});
		if code.only_pos == at + 1 {
			parts.push(String::from("/"));
		}
	}
	let after = code.plain + code.named;
	if code.star {
		parts.push(format!("*{}", code.locals[after]));
	} else if code.named > 0 {
		parts.push(String::from("*"));
	}
	for name in &code.locals[code.plain..after] {
		let default = function.kw_defaults.iter().find(|(key, _)| key == name);
		parts.push(match default {
			Some((_, value)) => format!("{name}={}", vm.repr(value)?),
			None => name.to_string(),
		});
	}
	if code.stars {
		parts.push(format!("**{}", code.locals[after + usize::from(code.star)]));
	}
	Ok(Some(format!("({})", parts.join(", "))))
}

fn help(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [value] = a.bind(["object"], 0)?;
	let Some(value) = value else {
		vm.host
			.write("Type help(thing) for help on a function, class or module.\n");
		return Ok(Value::None);
	};
	let mut out = String::new();
	let title = match types::own_attr(&value, sym::NAME) {
		Some(name) => vm.str(&name)?,
		None => vm.repr(&value)?,
	};
	out.push_str(&title);
	if let Some(signature) = signature(vm, &value)? {
		out.push_str(&signature);
	}
	out.push('\n');
	if let Some(doc) = vm.find_attr(&value, sym::DOC)?
		&& !doc.is_none()
	{
		for line in vm.str(&doc)?.trim().lines() {
			out.push_str(&format!("    {}\n", line.trim()));
		}
	}
	if matches!(value, Value::Module(_) | Value::Class(_)) {
		let names: Vec<String> = vm
			.dir(&value)
			.iter()
			.map(|name| name.to_string())
			.filter(|name| !name.starts_with('_'))
			.collect();
		out.push_str(&format!("    {}\n", names.join(", ")));
	}
	vm.host.write(&out);
	Ok(Value::None)
}

/// The items a sequence pattern splits `value` into: those before the
/// starred name, its list, those after.
fn match_sequence(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [value, before, after, star] = a.exactly()?;
	let value = value.plain();
	if !matches!(value, Value::List(_) | Value::Tuple(_)) {
		return Ok(Value::None);
	}
	let (before, after) = (int(vm, &before)? as usize, int(vm, &after)? as usize);
	let mut items = vm.collect(&value)?;
	let star = matches!(star, Value::Bool(true));
	if items.len() < before + after || (!star && items.len() != before + after) {
		return Ok(Value::None);
	}
	if star {
		let tail = items.split_off(items.len() - after);
		let middle = items.split_off(before);
		items.push(Value::list(middle));
		items.extend(tail);
	}
	Ok(Value::tuple(items))
}

/// The values a mapping pattern takes from `value`, the rest last.
fn match_mapping(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [value, keys, rest] = a.exactly()?;
	let Value::Dict(dict) = value.plain() else {
		return Ok(Value::None);
	};
	let keys = vm.collect(&keys)?;
	let mut out = Vec::new();
	for key in &keys {
		match vm.dict_get(&dict, key)? {
			Some(value) => out.push(value),
			None => return Ok(Value::None),
		}
	}
	if matches!(rest, Value::Bool(true)) {
		let left = std::cell::RefCell::new(dict.borrow().clone());
		for key in &keys {
			vm.dict_take(&left, key)?;
		}
		out.push(Value::dict(left.into_inner()));
	}
	Ok(Value::tuple(out))
}

/// The attributes a class pattern takes from `value`.
fn match_class(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [value, class, plain, names] = a.exactly()?;
	if !is_instance(&value, &class)? {
		return Ok(Value::None);
	}
	let plain = int(vm, &plain)? as usize;
	let mut out = Vec::new();
	if plain > 0 {
		match vm.find_attr(&class, sym::MATCH_ARGS)? {
			Some(args) => {
				for name in vm.collect(&args)?.iter().take(plain) {
					match vm.find_attr(&value, self::name(name)?)? {
						Some(value) => out.push(value),
						None => return Ok(Value::None),
					}
				}
			},
			// `int(n)` captures the number itself.
			None => out.push(value.clone()),
		}
	}
	if out.len() < plain {
		return Err(type_error(format!(
			"{}() accepts {} positional sub-patterns ({plain} given)",
			vm.repr(&class)?,
			out.len()
		)));
	}
	for name in vm.collect(&names)? {
		match vm.find_attr(&value, self::name(&name)?)? {
			Some(value) => out.push(value),
			None => return Ok(Value::None),
		}
	}
	Ok(Value::tuple(out))
}

fn all_or_any(vm: &mut Vm<'_>, a: Args, any: bool) -> R<Value> {
	let [items] = a.exactly()?;
	let iter = vm.iter(&items)?;
	while let Some(item) = vm.next(&iter)? {
		if vm.truth(&item)? == any {
			return Ok(Value::Bool(any));
		}
	}
	Ok(Value::Bool(!any))
}

const FUNCTIONS: &[Native] = natives! {
	"print" => print,
	"len" => |vm, a| {
		let [value] = a.exactly()?;
		vm.len(&value).map(Value::from)
	},
	"abs" => |vm, a| {
		let [value] = a.exactly()?;
		if let Some(value) = vm.custom(&value, sym::ABS, Vec::new())? {
			return Ok(value);
		}
		match value.plain() {
			Value::Float(n) => Ok(Value::Float(n.abs())),
			plain => match plain.as_big() {
				Some(n) => Ok(Value::int(n.abs())),
				None => Err(type_error(format!(
					"bad operand type for abs(): '{}'",
					types::name_of(&value)
				))),
			},
		}
	},
	"min" => |vm, a| extreme(vm, a, false),
	"max" => |vm, a| extreme(vm, a, true),
	"sum" => sum,
	"round" => round,
	"divmod" => |vm, a| {
		let [left, right] = a.exactly()?;
		let quotient = vm.binary(Binary::Floor, &left, &right)?;
		Ok(Value::tuple(vec![quotient, vm.binary(Binary::Mod, &left, &right)?]))
	},
	"pow" => |vm, a| {
		let [base, exponent, modulus] = a.bind(["base", "exp", "mod"], 2)?;
		let (base, exponent) = (base.unwrap_or(Value::None), exponent.unwrap_or(Value::None));
		let Some(modulus) = modulus.filter(|modulus| !modulus.is_none()) else {
			return vm.binary(Binary::Pow, &base, &exponent);
		};
		let (Some(b), Some(e), Some(m)) = (base.as_big(), exponent.as_big(), modulus.as_big()) else {
			return Err(type_error(
				"pow() 3rd argument not allowed unless all arguments are integers",
			));
		};
		if m == 0.into() {
			return Err(raise("ValueError", "pow() 3rd argument cannot be 0"));
		}
		if e.is_negative() {
			let inverse = b
				.modinv(&m)
				.ok_or_else(|| raise("ValueError", "base is not invertible for the given modulus"))?;
			return Ok(Value::int(inverse.modpow(&-e, &m)));
		}
		Ok(Value::int(b.modpow(&e, &m)))
	},
	"sorted" => |vm, mut a| {
		let items = a.this()?;
		let [key, reverse] = a.bind(["key", "reverse"], 0)?;
		let items = vm.collect(&items)?;
		vm.sorted(items, key, reverse).map(Value::list)
	},
	"reversed" => |vm, a| {
		let [value] = a.exactly()?;
		vm.reversed(&value)
	},
	"enumerate" => |vm, a| {
		let [items, start] = a.bind(["iterable", "start"], 1)?;
		let start = match start {
			Some(start) => int(vm, &start)?,
			None => 0,
		};
		let iter = vm.iter(&items.unwrap_or(Value::None))?;
		Ok(Value::iter(Iter::Enumerate(iter, start)))
	},
	"zip" => |vm, a| {
		let mut strict = false;
		for (key, value) in &a.kw {
			if &*key.text() != "strict" {
				return Err(type_error(format!("zip() got an unexpected keyword argument '{key}'")));
			}
			strict = vm.truth(value)?;
		}
		let mut of = Vec::new();
		for items in &a.pos {
			of.push(vm.iter(items)?);
		}
		Ok(Value::iter(Iter::Zip { of, strict }))
	},
	"map" => |vm, mut a| {
		let function = a.this()?;
		if a.pos.is_empty() {
			return Err(type_error("map() must have at least two arguments."));
		}
		let mut of = Vec::new();
		for items in &a.pos {
			of.push(vm.iter(items)?);
		}
		Ok(Value::iter(Iter::Map(function, of)))
	},
	"filter" => |vm, a| {
		let [function, items] = a.exactly()?;
		let iter = vm.iter(&items)?;
		Ok(Value::iter(Iter::Filter(function, iter)))
	},
	"any" => |vm, a| all_or_any(vm, a, true),
	"all" => |vm, a| all_or_any(vm, a, false),
	"iter" => |vm, a| {
		let [value, last] = a.bind(["object", "sentinel"], 1)?;
		let value = value.unwrap_or(Value::None);
		match last {
			Some(last) => Ok(Value::iter(Iter::Until(value, last))),
			None => vm.iter(&value),
		}
	},
	"next" => |vm, a| {
		let [iter, default] = a.bind(["iterator", "default"], 1)?;
		let iter = iter.unwrap_or(Value::None);
		if let Some(default) = default {
			return Ok(vm.next(&iter)?.unwrap_or(default));
		}
		types::advance(vm, &iter)
	},
	"chr" => |vm, a| {
		let [value] = a.exactly()?;
		let code = int(vm, &value)?;
		u32::try_from(code)
			.ok()
			.and_then(char::from_u32)
			.map(|c| Value::from(c.to_string()))
			.ok_or_else(|| raise("ValueError", "chr() arg not in range(0x110000)"))
	},
	"ord" => |_, a| {
		let [value] = a.exactly()?;
		let c = text(&value).map_err(|_| {
			type_error(format!(
				"ord() expected string of length 1, but {} found",
				types::name_of(&value)
			))
		})?;
		let mut chars = str::chars(&c);
		match (chars.next(), chars.next()) {
			(Some(c), None) => Ok(Value::Int(c as i64)),
			_ => Err(type_error(format!(
				"ord() expected a character, but string of length {} found",
				c.chars()
			))),
		}
	},
	"hex" => |vm, a| radix(vm, a, 16, "0x"),
	"oct" => |vm, a| radix(vm, a, 8, "0o"),
	"bin" => |vm, a| radix(vm, a, 2, "0b"),
	"repr" => |vm, a| {
		let [value] = a.exactly()?;
		vm.repr(&value).map(Value::from)
	},
	"ascii" => |vm, a| {
		let [value] = a.exactly()?;
		let text: String = vm
			.repr(&value)?
			.chars()
			.map(|c| match c as u32 {
				0..=0x7f => c.to_string(),
				code @ ..=0xff => format!("\\x{code:02x}"),
				code @ ..=0xffff => format!("\\u{code:04x}"),
				code => format!("\\U{code:08x}"),
			})
			.collect();
		Ok(Value::from(text))
	},
	"format" => |vm, a| {
		let [value, spec] = a.bind(["value", "format_spec"], 1)?;
		let spec = match spec {
			Some(spec) => text(&spec)?.to_string(),
			None => String::new(),
		};
		vm.format(&value.unwrap_or(Value::None), &spec).map(Value::from)
	},
	"hash" => |vm, a| {
		let [value] = a.exactly()?;
		let hash = vm.hash(&value)?;
		Ok(Value::Int(match value.plain() {
			Value::Int(n) => n,
			Value::Bool(b) => b.into(),
			_ => hash as i64,
		}))
	},
	"id" => |vm, a| {
		let [value] = a.exactly()?;
		Ok(Value::Int(match value.address() {
			Some(address) => address as i64,
			None => (vm.hash(&value)? >> 2) as i64,
		}))
	},
	"isinstance" => |_, a| {
		let [value, of] = a.exactly()?;
		is_instance(&value, &of).map(Value::Bool)
	},
	"issubclass" => |_, a| {
		let [class, of] = a.exactly()?;
		match &class {
			Value::Class(class) => is_class(
				class,
				&of,
				"issubclass() arg 2 must be a class, a tuple of classes, or a union",
			)
			.map(Value::Bool),
			_ => Err(type_error("issubclass() arg 1 must be a class")),
		}
	},
	"callable" => |_, a| {
		let [value] = a.exactly()?;
		Ok(Value::Bool(match &value {
			Value::Func(_) | Value::Native(_) | Value::Method(_) | Value::Class(_) => true,
			Value::Instance(instance) => instance.class.custom(sym::CALL).is_some(),
			_ => false,
		}))
	},
	"getattr" => |vm, a| {
		let [object, key, default] = a.bind(["object", "name", "default"], 2)?;
		let object = object.unwrap_or(Value::None);
		let key = name(&key.unwrap_or(Value::None))?;
		match (vm.find_attr(&object, key), default) {
			(Ok(Some(value)), _) => Ok(value),
			(Ok(None), Some(default)) => Ok(default),
			(Err(error), Some(default)) if error.is("AttributeError") => Ok(default),
			(Ok(None), None) => vm.attr(&object, key),
			(Err(error), _) => Err(error),
		}
	},
	"hasattr" => |vm, a| {
		let [object, key] = a.exactly()?;
		match vm.find_attr(&object, name(&key)?) {
			Ok(value) => Ok(Value::Bool(value.is_some())),
			Err(error) if error.is("AttributeError") => Ok(Value::Bool(false)),
			Err(error) => Err(error),
		}
	},
	"setattr" => |vm, a| {
		let [object, key, value] = a.exactly()?;
		vm.set_attr(&object, name(&key)?, value)?;
		Ok(Value::None)
	},
	"delattr" => |vm, a| {
		let [object, key] = a.exactly()?;
		vm.del_attr(&object, name(&key)?)?;
		Ok(Value::None)
	},
	"vars" => |vm, a| {
		let [object] = a.bind(["object"], 0)?;
		match object {
			Some(Value::Module(module)) => {
				let names: Vec<_> = module
					.names
					.borrow()
					.iter()
					.map(|(name, value)| (Value::from(&*name.text()), value.clone()))
					.collect();
				vm.dict_of(names).map(Value::dict)
			},
			Some(object @ (Value::Instance(_) | Value::Class(_))) => vm.attr(&object, sym::DICT),
			_ => Err(type_error("vars() argument must have __dict__ attribute")),
		}
	},
	"globals" => |vm, _| {
		let names: Vec<_> = vm
			.state
			.globals
			.borrow()
			.iter()
			.map(|(name, value)| (Value::from(&*name.text()), value.clone()))
			.collect();
		vm.dict_of(names).map(Value::dict)
	},
	"dir" => |vm, a| {
		let [object] = a.bind(["object"], 0)?;
		let mut names = match &object {
			Some(object) => vm.dir(object),
			None => vm.state.globals.borrow().keys().copied().collect(),
		};
		names.sort_by_key(|name| name.text());
		Ok(Value::list(names.iter().map(|name| Value::from(&*name.text())).collect()))
	},
	"input" => |vm, a| {
		let [prompt] = a.bind(["prompt"], 0)?;
		let prompt = match prompt {
			Some(prompt) => vm.str(&prompt)?,
			None => String::new(),
		};
		match vm.host.input(&prompt) {
			Some(line) => Ok(Value::from(line)),
			None => Err(raise(
				"EOFError",
				"input() has nobody to ask here: Python on the demo computer reads no typing. Set \
				 the value in the code instead.",
			)),
		}
	},
	"open" => |vm, mut a| {
		let io = vm.import("io", &super::own_source())?;
		let open = vm.attr(&io, Sym::new("open"))?;
		a.name = "";
		vm.call(&open, a)
	},
	"exec" => |vm, a| execute(vm, a, false),
	"eval" => |vm, a| execute(vm, a, true),
	"__import__" => |vm, a| {
		let [path] = a.exactly()?;
		vm.import(&*text(&path)?, &super::own_source())
	},
	"exit" => |vm, a| {
		let class = Value::Class(types::exception("SystemExit"));
		let error = vm.call(&class, Args::of(a.pos))?;
		Err(vm.exception(&error)?)
	},
	"quit" => |vm, a| {
		let class = Value::Class(types::exception("SystemExit"));
		let error = vm.call(&class, Args::of(a.pos))?;
		Err(vm.exception(&error)?)
	},
	"help" => help,
	"display" => |vm, a| {
		for value in &a.pos {
			let rich = vm.rich(value)?;
			vm.host.display(rich);
		}
		Ok(Value::None)
	},
	"#sequence" => match_sequence,
	"#mapping" => match_mapping,
	"#class" => match_class,
};

/// The exit code of a `SystemExit`, and what it says when that is no code.
pub(super) fn exit_code(vm: &mut Vm<'_>, error: &super::value::Exc) -> (i32, Option<String>) {
	let args = error.0.attrs.borrow().get(&sym::ARGS).cloned();
	let code = match args {
		Some(Value::Tuple(args)) => args.first().cloned().unwrap_or(Value::None),
		_ => Value::None,
	};
	match &code {
		Value::None => (0, None),
		Value::Int(_) | Value::Bool(_) => {
			(code.as_big().and_then(|n| n.to_i32()).unwrap_or(1) & 0xff, None)
		},
		other => (1, vm.str(other).ok()),
	}
}

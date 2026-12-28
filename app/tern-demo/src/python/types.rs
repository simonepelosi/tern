//! The built-in types: their classes, constructors and methods.

use std::{cell::RefCell, cmp::Ordering, rc::Rc};

use num_bigint::BigInt;
use num_traits::{FromPrimitive, Num, ToPrimitive};
use stencil_hash::HashMap;

use super::{
	ast::{Binary, Compare},
	ops::object_repr,
	value::{
		Class, Dict, Exc, Instance, Iter, Names, Native, Part, Property, R, Range, Str, Sym, Ty,
		Value, sym,
	},
	vm::{Args, Vm},
};

/// The functions of a type or module, by name.
macro_rules! natives {
	($($name:literal => $run:expr),* $(,)?) => {
		&[$($crate::python::value::Native { name: $name, run: $run }),*]
	};
}
pub(super) use natives;

/// The classes of a thread's interpreters.
struct Types {
	types:      HashMap<Ty, Rc<Class>>,
	exceptions: HashMap<&'static str, Rc<Class>>,
}

thread_local! {
	static TYPES: Types = Types::new();
}

/// The exceptions, each after the one it extends.
const EXCEPTIONS: &[(&str, &str)] = &[
	("BaseException", ""),
	("KeyboardInterrupt", "BaseException"),
	("SystemExit", "BaseException"),
	("GeneratorExit", "BaseException"),
	("Exception", "BaseException"),
	("StopIteration", "Exception"),
	("ArithmeticError", "Exception"),
	("ZeroDivisionError", "ArithmeticError"),
	("OverflowError", "ArithmeticError"),
	("FloatingPointError", "ArithmeticError"),
	("AssertionError", "Exception"),
	("AttributeError", "Exception"),
	("EOFError", "Exception"),
	("ImportError", "Exception"),
	("ModuleNotFoundError", "ImportError"),
	("LookupError", "Exception"),
	("IndexError", "LookupError"),
	("KeyError", "LookupError"),
	("MemoryError", "Exception"),
	("NameError", "Exception"),
	("UnboundLocalError", "NameError"),
	("OSError", "Exception"),
	("FileNotFoundError", "OSError"),
	("FileExistsError", "OSError"),
	("PermissionError", "OSError"),
	("NotADirectoryError", "OSError"),
	("IsADirectoryError", "OSError"),
	("ConnectionError", "OSError"),
	("TimeoutError", "OSError"),
	("RuntimeError", "Exception"),
	("RecursionError", "RuntimeError"),
	("NotImplementedError", "RuntimeError"),
	("SyntaxError", "Exception"),
	("IndentationError", "SyntaxError"),
	("TypeError", "Exception"),
	("ValueError", "Exception"),
	("UnicodeError", "ValueError"),
	("UnicodeDecodeError", "UnicodeError"),
	("UnicodeEncodeError", "UnicodeError"),
	("Warning", "Exception"),
	("UserWarning", "Warning"),
	("DeprecationWarning", "Warning"),
	("RuntimeWarning", "Warning"),
];

/// The types: name, the one it extends, whether programs can name it.
const TYPES_LIST: &[(Ty, &str, bool, &[Native])] = &[
	(Ty::Object, "object", true, OBJECT),
	(Ty::Type, "type", true, TYPE),
	(Ty::NoneType, "NoneType", false, &[]),
	(Ty::Ellipsis, "ellipsis", false, &[]),
	(Ty::NotImplemented, "NotImplementedType", false, &[]),
	(Ty::Int, "int", true, INT),
	(Ty::Bool, "bool", true, BOOL),
	(Ty::Float, "float", true, FLOAT),
	(Ty::Str, "str", true, STR),
	(Ty::Bytes, "bytes", true, BYTES),
	(Ty::List, "list", true, LIST),
	(Ty::Tuple, "tuple", true, TUPLE),
	(Ty::Dict, "dict", true, DICT),
	(Ty::Set, "set", true, SET),
	(Ty::Frozen, "frozenset", true, FROZEN),
	(Ty::Range, "range", true, RANGE),
	(Ty::Slice, "slice", true, SLICE),
	(Ty::Function, "function", false, &[]),
	(Ty::Native, "builtin_function_or_method", false, &[]),
	(Ty::Method, "method", false, &[]),
	(Ty::Module, "module", false, &[]),
	(Ty::Iter, "iterator", false, ITER),
	(Ty::Generator, "generator", false, GENERATOR),
	(Ty::Super, "super", true, SUPER),
	(Ty::Property, "property", true, PROPERTY),
	(Ty::ClassMethod, "classmethod", true, CLASS_METHOD),
	(Ty::StaticMethod, "staticmethod", true, STATIC_METHOD),
	(Ty::Keys, "dict_keys", false, &[]),
	(Ty::Values, "dict_values", false, &[]),
	(Ty::Items, "dict_items", false, &[]),
];

fn names_of(natives: &'static [Native]) -> Names {
	natives
		.iter()
		.map(|native| {
			let value = Value::Native(native);
			let value = match native.name {
				"fromkeys" | "from_bytes" | "fromhex" => Value::ClassMethod(Rc::new(value)),
				"maketrans" => Value::StaticMethod(Rc::new(value)),
				_ => value,
			};
			(Sym::new(native.name), value)
		})
		.collect()
}

impl Types {
	fn new() -> Self {
		let make = |name: &str, ty, base: Option<&Rc<Class>>, natives| {
			let above = base
				.map(|base| std::iter::once(base).chain(&base.above).cloned().collect())
				.unwrap_or_default();
			Rc::new(Class {
				name: Sym::new(name),
				module: Rc::from("builtins"),
				bases: base.into_iter().cloned().collect(),
				above,
				names: RefCell::new(names_of(natives)),
				ty,
				builtin: true,
			})
		};
		let mut types: HashMap<Ty, Rc<Class>> = HashMap::default();
		for (ty, name, _, natives) in TYPES_LIST {
			let base = types.get(if *ty == Ty::Bool {
				&Ty::Int
			} else {
				&Ty::Object
			});
			let class = make(name, *ty, base, natives);
			types.insert(*ty, class);
		}
		let object = Rc::clone(&types[&Ty::Object]);
		let mut exceptions: HashMap<&'static str, Rc<Class>> = HashMap::default();
		for (name, base) in EXCEPTIONS {
			let class = match exceptions.get(base) {
				Some(base) => make(name, Ty::Exception, Some(base), &[]),
				None => make(name, Ty::Exception, Some(&object), EXCEPTION),
			};
			exceptions.insert(name, class);
		}
		Self { types, exceptions }
	}
}

/// The names programs know types and exceptions by.
pub(super) fn all() -> Names {
	TYPES.with(|t| {
		let types = TYPES_LIST
			.iter()
			.filter(|(_, _, named, _)| *named)
			.map(|(ty, name, ..)| (Sym::new(name), Value::Class(Rc::clone(&t.types[ty]))));
		let exceptions = EXCEPTIONS
			.iter()
			.map(|(name, _)| (Sym::new(name), Value::Class(Rc::clone(&t.exceptions[name]))));
		let other = ("IOError", Value::Class(Rc::clone(&t.exceptions["OSError"])));
		types
			.chain(exceptions)
			.chain([(Sym::new(other.0), other.1)])
			.collect()
	})
}

/// The class of a built-in type.
pub(super) fn class(ty: Ty) -> Rc<Class> {
	if ty == Ty::Exception {
		return exception("BaseException");
	}
	TYPES.with(|t| Rc::clone(&t.types[&ty]))
}

/// The built-in exception class `name`.
pub(super) fn exception(name: &str) -> Rc<Class> {
	TYPES.with(|t| {
		Rc::clone(
			t.exceptions
				.get(name)
				.unwrap_or_else(|| &t.exceptions["Exception"]),
		)
	})
}

/// `type(value)`.
pub(super) fn class_of(value: &Value) -> Rc<Class> {
	match value {
		Value::Instance(instance) => Rc::clone(&instance.class),
		_ => class(value.ty()),
	}
}

/// The name of `type(value)`.
pub(super) fn name_of(value: &Value) -> String {
	class_of(value).name.to_string()
}

/// An exception of the built-in class `kind` with `args`.
pub(super) fn raise_with(kind: &str, args: Vec<Value>) -> Exc {
	Exc(exception_of(exception(kind), args))
}

/// An exception of the built-in class `kind` that says `message`.
pub(super) fn raise(kind: &str, message: impl Into<String>) -> Exc {
	let message = message.into();
	raise_with(
		kind,
		if message.is_empty() {
			Vec::new()
		} else {
			vec![Value::from(message)]
		},
	)
}

/// A `TypeError`.
pub(super) fn type_error(message: impl Into<String>) -> Exc {
	raise("TypeError", message)
}

/// The `KeyError` for `key`.
pub(super) fn key_error(key: &Value) -> Exc {
	raise_with("KeyError", vec![key.clone()])
}

fn value_error(message: impl Into<String>) -> Exc {
	raise("ValueError", message)
}

impl Exc {
	/// Whether it is of the built-in class `name`.
	pub(super) fn is(&self, name: &str) -> bool {
		self.0.class.is(&exception(name))
	}
}

fn exception_of(class: Rc<Class>, args: Vec<Value>) -> Rc<Instance> {
	let instance = Instance::new(class, Value::None);
	set_exception_args(&instance, args);
	instance
}

fn set_exception_args(instance: &Instance, args: Vec<Value>) {
	let mut attrs = instance.attrs.borrow_mut();
	if instance.class.is(&exception("OSError")) && args.len() > 1 {
		for (name, value) in ["errno", "strerror", "filename"].iter().zip(&args) {
			attrs.insert(Sym::new(name), value.clone());
		}
	}
	attrs.insert(sym::ARGS, Value::tuple(args));
}

/// Whether `value` is an instance of `of`, a class or a tuple of them.
pub(super) fn is_instance(value: &Value, of: &Value) -> R<bool> {
	is_class(&class_of(value), of, "isinstance() arg 2 must be a type, a tuple of types, or a union")
}

/// Whether `class` is `of` or below it.
pub(super) fn is_class(class: &Rc<Class>, of: &Value, wrong: &str) -> R<bool> {
	match of {
		Value::Class(of) => Ok(class.is(of)),
		Value::Tuple(all) => {
			for of in all.iter() {
				if is_class(class, of, wrong)? {
					return Ok(true);
				}
			}
			Ok(false)
		},
		Value::None => Ok(class.ty == Ty::NoneType),
		_ => Err(type_error(wrong)),
	}
}

/// What a value has besides its class's attributes.
pub(super) fn own_attr(object: &Value, name: Sym) -> Option<Value> {
	let text = name.text();
	match object {
		Value::Func(function) => {
			if let Some(value) = function.attrs.borrow().get(&name) {
				return Some(value.clone());
			}
			match name {
				sym::NAME | sym::QUALNAME => Some(Value::from(&*function.code.name)),
				sym::DOC => Some(function.code.doc.clone().unwrap_or(Value::None)),
				sym::MODULE => function.globals.borrow().get(&sym::NAME).cloned(),
				_ if &*text == "__defaults__" => Some(if function.defaults.is_empty() {
					Value::None
				} else {
					Value::tuple(function.defaults.clone())
				}),
				_ => None,
			}
		},
		Value::Native(native) => match name {
			sym::NAME | sym::QUALNAME => Some(Value::from(native.name)),
			sym::DOC => Some(Value::None),
			sym::MODULE => Some(Value::from("builtins")),
			_ => None,
		},
		Value::Method(method) => match name {
			sym::FUNC => Some(method.1.clone()),
			sym::SELF => Some(method.0.clone()),
			_ => own_attr(&method.1, name),
		},
		Value::Gen(generator) => (name == sym::NAME).then(|| Value::from(&*generator.name)),
		Value::Property(property) => (name == sym::FGET).then(|| property.get.clone()),
		Value::Slice(parts) => match &*text {
			"start" => Some(parts[0].clone()),
			"stop" => Some(parts[1].clone()),
			"step" => Some(parts[2].clone()),
			_ => None,
		},
		Value::Range(range) => match &*text {
			"start" => Some(Value::Int(range.start)),
			"stop" => Some(Value::Int(range.stop)),
			"step" => Some(Value::Int(range.step)),
			_ => None,
		},
		Value::Int(_) | Value::Bool(_) | Value::Big(_) => match &*text {
			"real" | "numerator" => Some(object.clone()),
			"imag" => Some(Value::Int(0)),
			"denominator" => Some(Value::Int(1)),
			_ => None,
		},
		Value::Float(_) => match &*text {
			"real" => Some(object.clone()),
			"imag" => Some(Value::Float(0.0)),
			_ => None,
		},
		_ => None,
	}
}

/// `value` as class `of` makes it: itself for the built-in type, an
/// instance for a class below it.
fn made(of: &Value, value: Value) -> Value {
	match of {
		Value::Class(class) if !class.builtin => {
			Value::Instance(Instance::new(Rc::clone(class), value))
		},
		_ => value,
	}
}

fn is_builtin(of: &Value) -> bool {
	matches!(of, Value::Class(class) if class.builtin)
}

/// The string `value` has to be.
pub(super) fn text(value: &Value) -> R<Rc<Str>> {
	match value.plain() {
		Value::Str(text) => Ok(text),
		_ => Err(type_error(format!("expected str instance, {} found", name_of(value)))),
	}
}

/// The integer `value` has to be.
pub(super) fn int(vm: &mut Vm<'_>, value: &Value) -> R<i64> {
	match vm.whole(value)? {
		Some(n) => n
			.to_i64()
			.ok_or_else(|| raise("OverflowError", "Python int too large to convert to C ssize_t")),
		None => {
			Err(type_error(format!("'{}' object cannot be interpreted as an integer", name_of(value))))
		},
	}
}

fn string(text: impl Into<Box<str>>) -> R<Value> {
	Ok(Value::str(text))
}

fn this_text(a: &mut Args) -> R<Rc<Str>> {
	text(&a.this()?)
}

fn this_list(a: &mut Args) -> R<Rc<RefCell<Vec<Value>>>> {
	match a.this()?.plain() {
		Value::List(list) => Ok(list),
		other => Err(type_error(format!(
			"descriptor '{}' for 'list' objects doesn't apply to a '{}' object",
			a.name,
			name_of(&other)
		))),
	}
}

fn this_dict(a: &mut Args) -> R<Rc<RefCell<Dict>>> {
	match a.this()?.plain() {
		Value::Dict(dict) | Value::Set(dict) | Value::Frozen(dict) => Ok(dict),
		other => Err(type_error(format!(
			"descriptor '{}' doesn't apply to a '{}' object",
			a.name,
			name_of(&other)
		))),
	}
}

const OBJECT: &[Native] = natives! {
	"__new__" => |_, mut a| {
		let class = a.this()?;
		match &class {
			Value::Class(of) => Ok(Value::Instance(Instance::new(Rc::clone(of), Value::None))),
			_ => Err(type_error("object.__new__(X): X is not a type object")),
		}
	},
	"__init__" => |_, _| Ok(Value::None),
	"__repr__" => |vm, mut a| {
		let this = a.this()?;
		let plain = this.plain();
		match &this {
			Value::Instance(instance) if matches!(plain, Value::Instance(_)) => {
				string(object_repr(&this, &instance.class))
			},
			_ => vm.repr(&plain).map(Value::from),
		}
	},
	"__str__" => |vm, mut a| {
		let this = a.this()?;
		vm.repr(&this).map(Value::from)
	},
	"__eq__" => |vm, mut a| {
		let this = a.this()?;
		let [other] = a.exactly()?;
		let (left, right) = (this.plain(), other.plain());
		if matches!(left, Value::Instance(_)) || matches!(right, Value::Instance(_)) {
			return Ok(if left.same(&right) { Value::Bool(true) } else { Value::NotImplemented });
		}
		vm.eq(&left, &right).map(Value::Bool)
	},
	"__ne__" => |vm, mut a| {
		let this = a.this()?;
		let [other] = a.exactly()?;
		vm.eq(&this, &other).map(|is| Value::Bool(!is))
	},
	"__hash__" => |vm, mut a| {
		let this = a.this()?;
		let plain = this.plain();
		if matches!(plain, Value::Instance(_)) {
			return Ok(Value::from(plain.address().unwrap_or(0) >> 4));
		}
		vm.hash(&plain).map(|hash| Value::Int(hash as i64))
	},
	"__setattr__" => |vm, a| {
		let [this, name, value] = a.exactly()?;
		vm.set_plain_attr(&this, Sym::new(&text(&name)?), value)?;
		Ok(Value::None)
	},
	"__getattribute__" => |vm, a| {
		let [this, name] = a.exactly()?;
		vm.attr(&this, Sym::new(&text(&name)?))
	},
	"__delattr__" => |vm, a| {
		let [this, name] = a.exactly()?;
		vm.del_attr(&this, Sym::new(&text(&name)?))?;
		Ok(Value::None)
	},
	"__format__" => |vm, a| {
		let [this, spec] = a.exactly()?;
		vm.format(&this.plain(), &text(&spec)?).map(Value::from)
	},
	"__dir__" => |vm, a| {
		let [this] = a.exactly()?;
		Ok(Value::list(vm.dir(&this).iter().map(|name| Value::from(&*name.text())).collect()))
	},
	"__init_subclass__" => |_, _| Ok(Value::None),
};

const TYPE: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		a.this()?;
		a.name = "type";
		if a.pos.len() == 1 {
			let [value] = a.exactly()?;
			return Ok(Value::Class(class_of(&value)));
		}
		let [name, bases, names] = a.exactly()?;
		let (name, bases) = (text(&name)?, vm.collect(&bases)?);
		let mut found = Names::default();
		for (key, value) in vm.pairs(&names)? {
			found.insert(Sym::new(&text(&key)?), value);
		}
		let class = vm.make_class(&name, Rc::from("__main__"), bases, found)?;
		vm.finish_class(&class, Vec::new())?;
		Ok(Value::Class(class))
	},
};

/// The integer `text` spells in `radix` (0: as a literal says).
fn parse_int(text: &str, radix: u32) -> Option<BigInt> {
	let clean = text.trim();
	let (negative, digits) = match clean.strip_prefix('-') {
		Some(rest) => (true, rest),
		None => (false, clean.strip_prefix('+').unwrap_or(clean)),
	};
	let lower = digits.to_ascii_lowercase();
	let prefix = match lower.get(..2) {
		Some("0x") => 16,
		Some("0o") => 8,
		Some("0b") => 2,
		_ => 0,
	};
	let (digits, radix) = if prefix != 0 && (radix == 0 || radix == prefix) {
		(digits[2..].trim_start_matches('_'), prefix)
	} else {
		(digits, if radix == 0 { 10 } else { radix })
	};
	let fine = digits.starts_with(|c: char| c.is_alphanumeric())
		&& !digits.ends_with('_')
		&& !digits.contains("__");
	if !fine || digits.len() > 4300 {
		return None;
	}
	let number = BigInt::from_str_radix(&digits.replace('_', ""), radix).ok()?;
	Some(if negative { -number } else { number })
}

const INT: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		a.name = "int";
		let [value, base] = a.bind(["x", "base"], 0)?;
		let Some(value) = value else { return Ok(made(&class, Value::Int(0))) };
		let radix = match &base {
			Some(base) => int(vm, base)?,
			None => 10,
		};
		if radix != 0 && !(2..=36).contains(&radix) {
			return Err(value_error("int() base must be >= 2 and <= 36, or 0"));
		}
		if let Some(value) = vm.custom(&value, sym::INT, Vec::new())? {
			return Ok(made(&class, value));
		}
		let number = match value.plain() {
			Value::Float(n) => {
				if n.is_nan() {
					return Err(value_error("cannot convert float NaN to integer"));
				}
				BigInt::from_f64(n.trunc())
					.ok_or_else(|| raise("OverflowError", "cannot convert float infinity to integer"))?
			},
			Value::Str(digits) => parse_int(&digits, radix as u32).ok_or_else(|| {
				value_error(format!(
					"invalid literal for int() with base {radix}: {}",
					super::ops::str_repr(&digits)
				))
			})?,
			plain if base.is_none() => match (plain.as_big(), vm.whole(&value)?) {
				(Some(n), _) | (None, Some(n)) => n,
				_ => {
					return Err(type_error(format!(
						"int() argument must be a string, a bytes-like object or a real number, not '{}'",
						name_of(&value)
					)));
				},
			},
			_ => return Err(type_error("int() can't convert non-string with explicit base")),
		};
		Ok(made(&class, Value::int(number)))
	},
	"bit_length" => |_, mut a| {
		Ok(Value::Int(a.this()?.plain().as_big().unwrap_or_default().bits() as i64))
	},
	"bit_count" => |_, mut a| {
		let number = a.this()?.plain().as_big().unwrap_or_default();
		Ok(Value::Int(number.magnitude().count_ones() as i64))
	},
	"is_integer" => |_, _| Ok(Value::Bool(true)),
	"conjugate" => |_, mut a| Ok(a.this()?.plain()),
	"as_integer_ratio" => |_, mut a| Ok(Value::tuple(vec![a.this()?.plain(), Value::Int(1)])),
	"to_bytes" => |vm, mut a| {
		let number = a.this()?.plain().as_big().unwrap_or_default();
		let [length, order, _signed] = a.bind(["length", "byteorder", "signed"], 0)?;
		let length = match length {
			Some(length) => int(vm, &length)? as usize,
			None => 1,
		};
		Vm::room(length)?;
		let mut bytes = number.magnitude().to_bytes_le();
		if bytes.len() > length && bytes[length..].iter().any(|b| *b != 0) {
			return Err(raise("OverflowError", "int too big to convert"));
		}
		bytes.resize(length, 0);
		if !matches!(order, Some(Value::Str(order)) if &**order == "little") {
			bytes.reverse();
		}
		Ok(Value::Bytes(Rc::new(bytes)))
	},
	"from_bytes" => |_, mut a| {
		a.this()?;
		let [bytes, order, _signed] = a.bind(["bytes", "byteorder", "signed"], 1)?;
		let Some(Value::Bytes(bytes)) = bytes else {
			return Err(type_error("cannot convert object to bytes"));
		};
		let little = matches!(order, Some(Value::Str(order)) if &**order == "little");
		let sign = num_bigint::Sign::Plus;
		Ok(Value::int(if little {
			BigInt::from_bytes_le(sign, &bytes)
		} else {
			BigInt::from_bytes_be(sign, &bytes)
		}))
	},
};

const BOOL: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		a.this()?;
		let [value] = a.bind(["x"], 0)?;
		match value {
			Some(value) => vm.truth(&value).map(Value::Bool),
			None => Ok(Value::Bool(false)),
		}
	},
};

const FLOAT: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		a.name = "float";
		let [value] = a.bind(["x"], 0)?;
		let Some(value) = value else { return Ok(made(&class, Value::Float(0.0))) };
		if let Some(value) = vm.custom(&value, sym::FLOAT, Vec::new())? {
			return Ok(made(&class, value));
		}
		let number = match value.plain() {
			Value::Str(digits) => {
				let clean = digits.trim().replace('_', "").to_ascii_lowercase();
				clean.parse::<f64>().map_err(|_| {
					value_error(format!(
						"could not convert string to float: {}",
						super::ops::str_repr(&digits)
					))
				})?
			},
			Value::Big(n) => n
				.to_f64()
				.filter(|n| n.is_finite())
				.ok_or_else(|| raise("OverflowError", "int too large to convert to float"))?,
			plain => match plain.as_f64() {
				Some(n) => n,
				None => {
					return Err(type_error(format!(
						"float() argument must be a string or a real number, not '{}'",
						name_of(&value)
					)));
				},
			},
		};
		Ok(made(&class, Value::Float(number)))
	},
	"is_integer" => |_, mut a| {
		let number = a.this()?.as_f64().unwrap_or(f64::NAN);
		Ok(Value::Bool(number.is_finite() && number.fract() == 0.0))
	},
	"as_integer_ratio" => |_, mut a| {
		let mut number = a.this()?.as_f64().unwrap_or(0.0);
		if !number.is_finite() {
			return Err(raise("OverflowError", "cannot convert Infinity to integer ratio"));
		}
		let mut below = BigInt::from(1);
		while number.fract() != 0.0 {
			number *= 2.0;
			below *= 2;
		}
		let above = BigInt::from_f64(number).unwrap_or_default();
		Ok(Value::tuple(vec![Value::int(above), Value::int(below)]))
	},
	"conjugate" => |_, mut a| Ok(a.this()?.plain()),
};

/// The characters `strip` takes off.
fn strip_set(a: Args) -> R<Option<Vec<char>>> {
	let [chars] = a.bind(["chars"], 0)?;
	match chars {
		None | Some(Value::None) => Ok(None),
		Some(chars) => Ok(Some(text(&chars)?.chars_vec())),
	}
}

impl Str {
	/// Its characters.
	fn chars_vec(&self) -> Vec<char> {
		str::chars(self).collect()
	}
}

/// The part of `this` a search's `start` and `end` leave, with the
/// characters before it.
fn window(
	vm: &mut Vm<'_>,
	this: &Rc<Str>,
	start: Option<Value>,
	end: Option<Value>,
) -> R<(usize, Rc<Str>)> {
	if start.is_none() && end.is_none() {
		return Ok((0, Rc::clone(this)));
	}
	let parts = [start.unwrap_or(Value::None), end.unwrap_or(Value::None), Value::None];
	let (from, ..) = super::ops::slice(&parts, this.chars())?;
	let part = vm.index(&Value::Str(Rc::clone(this)), &Value::Slice(Rc::new(parts)))?;
	Ok((from as usize, text(&part)?))
}

/// Where the needle first (or last) is, in characters.
fn find(vm: &mut Vm<'_>, mut a: Args, last: bool) -> R<Option<i64>> {
	let this = this_text(&mut a)?;
	let [needle, start, end] = a.bind(["sub", "start", "end"], 1)?;
	let needle = text(&needle.unwrap_or(Value::None))?;
	let (before, part) = window(vm, &this, start, end)?;
	let at = if last {
		part.rfind(&**needle)
	} else {
		part.find(&**needle)
	};
	Ok(at.map(|at| (before + part[..at].chars().count()) as i64))
}

/// Whether the text starts (or ends) with one of the given.
fn affixed(vm: &mut Vm<'_>, mut a: Args, ends: bool) -> R<Value> {
	let this = this_text(&mut a)?;
	let [affix, start, end] = a.bind(["prefix", "start", "end"], 1)?;
	let (_, part) = window(vm, &this, start, end)?;
	let any = match affix.unwrap_or(Value::None) {
		Value::Tuple(all) => all.to_vec(),
		one => vec![one],
	};
	for affix in &any {
		let affix = text(affix)?;
		if if ends {
			part.ends_with(&**affix)
		} else {
			part.starts_with(&**affix)
		} {
			return Ok(Value::Bool(true));
		}
	}
	Ok(Value::Bool(false))
}

fn justify(vm: &mut Vm<'_>, mut a: Args, align: char) -> R<Value> {
	let this = this_text(&mut a)?;
	let [width, fill] = a.bind(["width", "fillchar"], 1)?;
	let width = int(vm, &width.unwrap_or(Value::None))?.max(0) as usize;
	Vm::room(width)?;
	let fill = match fill {
		Some(fill) => text(&fill)?,
		None => Str::new(" "),
	};
	if fill.chars() != 1 {
		return Err(type_error("The fill character must be exactly one character long"));
	}
	let missing = width.saturating_sub(this.chars());
	let (left, right) = match align {
		'<' => (0, missing),
		'>' => (missing, 0),
		// Where an odd one goes depends on the width, as in CPython.
		_ => {
			let left = missing / 2 + (missing & width & 1);
			(left, missing - left)
		},
	};
	string(format!("{}{}{}", fill.repeat(left), &**this, fill.repeat(right)))
}

fn split(vm: &mut Vm<'_>, mut a: Args, right: bool) -> R<Value> {
	let this = this_text(&mut a)?;
	let [sep, most] = a.bind(["sep", "maxsplit"], 0)?;
	let most = match most {
		Some(most) => usize::try_from(int(vm, &most)?).unwrap_or(usize::MAX - 1),
		None => usize::MAX - 1,
	};
	let mut out: Vec<Value> = Vec::new();
	match sep {
		None | Some(Value::None) if right => {
			let mut rest = this.trim_end();
			while !rest.is_empty() {
				if out.len() == most {
					out.push(Value::from(rest));
					break;
				}
				let at = rest
					.char_indices()
					.rfind(|(_, c)| c.is_whitespace())
					.map_or(0, |(at, c)| at + c.len_utf8());
				out.push(Value::from(&rest[at..]));
				rest = rest[..at].trim_end();
			}
			out.reverse();
		},
		None | Some(Value::None) => {
			let mut rest = this.trim_start();
			while !rest.is_empty() {
				if out.len() == most {
					out.push(Value::from(rest));
					break;
				}
				let at = rest.find(char::is_whitespace).unwrap_or(rest.len());
				out.push(Value::from(&rest[..at]));
				rest = rest[at..].trim_start();
			}
		},
		Some(sep) => {
			let sep = text(&sep)?;
			if sep.is_empty() {
				return Err(value_error("empty separator"));
			}
			if right {
				out.extend(this.rsplitn(most + 1, &**sep).map(Value::from));
				out.reverse();
			} else {
				out.extend(this.splitn(most + 1, &**sep).map(Value::from));
			}
		},
	}
	Ok(Value::list(out))
}

fn partition(mut a: Args, last: bool) -> R<Value> {
	let this = this_text(&mut a)?;
	let [sep] = a.exactly()?;
	let sep = text(&sep)?;
	let at = if last {
		this.rfind(&**sep)
	} else {
		this.find(&**sep)
	};
	let empty = || Value::from("");
	let whole = Value::Str(Rc::clone(&this));
	Ok(Value::tuple(match at {
		Some(at) => {
			vec![
				Value::from(&this[..at]),
				Value::Str(Rc::clone(&sep)),
				Value::from(&this[at + sep.len()..]),
			]
		},
		None if last => vec![empty(), empty(), whole],
		None => vec![whole, empty(), empty()],
	}))
}

/// Whether the text has characters and all are `is`.
fn every(mut a: Args, is: fn(char) -> bool) -> R<Value> {
	let this = this_text(&mut a)?;
	Ok(Value::Bool(!this.is_empty() && str::chars(&this).all(is)))
}

/// Whether the text has cased characters and none of the `other` case.
fn cased(mut a: Args, own: fn(char) -> bool, other: fn(char) -> bool) -> R<Value> {
	let this = this_text(&mut a)?;
	Ok(Value::Bool(str::chars(&this).any(own) && !str::chars(&this).any(other)))
}

fn titled(this: &str) -> String {
	let mut inside = false;
	let mut out = String::with_capacity(this.len());
	for c in this.chars() {
		if inside {
			out.extend(c.to_lowercase());
		} else {
			out.extend(c.to_uppercase());
		}
		inside = c.is_alphabetic();
	}
	out
}

const STR: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		a.name = "str";
		let [value, encoding, _errors] = a.bind(["object", "encoding", "errors"], 0)?;
		let text = match (&value, encoding) {
			(Some(Value::Bytes(bytes)), Some(_)) => String::from_utf8_lossy(bytes).into_owned(),
			(Some(value), _) => vm.str(value)?,
			(None, _) => String::new(),
		};
		Ok(made(&class, Value::from(text)))
	},
	"upper" => |_, mut a| string(this_text(&mut a)?.to_uppercase()),
	"lower" => |_, mut a| string(this_text(&mut a)?.to_lowercase()),
	"casefold" => |_, mut a| string(this_text(&mut a)?.to_lowercase().replace('ß', "ss")),
	"capitalize" => |_, mut a| {
		let this = this_text(&mut a)?;
		let mut chars = str::chars(&this);
		let first: String = chars.next().into_iter().flat_map(char::to_uppercase).collect();
		string(first + &chars.as_str().to_lowercase())
	},
	"title" => |_, mut a| string(titled(&this_text(&mut a)?)),
	"swapcase" => |_, mut a| {
		let this = this_text(&mut a)?;
		let swap = |c: char| -> String {
			if c.is_uppercase() { c.to_lowercase().collect() } else { c.to_uppercase().collect() }
		};
		string(str::chars(&this).map(swap).collect::<String>())
	},
	"strip" => |_, mut a| {
		let this = this_text(&mut a)?;
		string(match strip_set(a)? {
			Some(set) => this.trim_matches(set.as_slice()),
			None => this.trim(),
		})
	},
	"lstrip" => |_, mut a| {
		let this = this_text(&mut a)?;
		string(match strip_set(a)? {
			Some(set) => this.trim_start_matches(set.as_slice()),
			None => this.trim_start(),
		})
	},
	"rstrip" => |_, mut a| {
		let this = this_text(&mut a)?;
		string(match strip_set(a)? {
			Some(set) => this.trim_end_matches(set.as_slice()),
			None => this.trim_end(),
		})
	},
	"split" => |vm, a| split(vm, a, false),
	"rsplit" => |vm, a| split(vm, a, true),
	"splitlines" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [keep] = a.bind(["keepends"], 0)?;
		let keep = match keep {
			Some(keep) => vm.truth(&keep)?,
			None => false,
		};
		let mut out = Vec::new();
		for line in this.split_inclusive('\n') {
			let bare = line.strip_suffix('\n').unwrap_or(line);
			let bare = bare.strip_suffix('\r').unwrap_or(bare);
			out.push(Value::from(if keep { line } else { bare }));
		}
		Ok(Value::list(out))
	},
	"join" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [items] = a.exactly()?;
		let mut out = String::new();
		for (at, item) in vm.collect(&items)?.iter().enumerate() {
			if at > 0 {
				out.push_str(&this);
			}
			match item.plain() {
				Value::Str(part) => out.push_str(&part),
				_ => {
					return Err(type_error(format!(
						"sequence item {at}: expected str instance, {} found",
						name_of(item)
					)));
				},
			}
			Vm::room(out.len())?;
		}
		string(out)
	},
	"replace" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [old, new, count] = a.bind(["old", "new", "count"], 2)?;
		let (old, new) = (text(&old.unwrap_or(Value::None))?, text(&new.unwrap_or(Value::None))?);
		let count = match count {
			Some(count) => int(vm, &count)?,
			None => -1,
		};
		Vm::room(this.len() / old.len().max(1) * new.len())?;
		string(match usize::try_from(count) {
			Ok(count) => this.replacen(&**old, &new, count),
			Err(_) => this.replace(&**old, &new),
		})
	},
	"startswith" => |vm, a| affixed(vm, a, false),
	"endswith" => |vm, a| affixed(vm, a, true),
	"find" => |vm, a| Ok(Value::Int(find(vm, a, false)?.unwrap_or(-1))),
	"rfind" => |vm, a| Ok(Value::Int(find(vm, a, true)?.unwrap_or(-1))),
	"index" => |vm, a| {
		find(vm, a, false)?.map(Value::Int).ok_or_else(|| value_error("substring not found"))
	},
	"rindex" => |vm, a| {
		find(vm, a, true)?.map(Value::Int).ok_or_else(|| value_error("substring not found"))
	},
	"count" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [needle, start, end] = a.bind(["sub", "start", "end"], 1)?;
		let needle = text(&needle.unwrap_or(Value::None))?;
		let (_, part) = window(vm, &this, start, end)?;
		Ok(Value::from(if needle.is_empty() {
			part.chars() + 1
		} else {
			part.matches(&**needle).count()
		}))
	},
	"isdigit" => |_, a| every(a, |c| c.is_ascii_digit() || (c.is_numeric() && !c.is_alphabetic())),
	"isdecimal" => |_, a| every(a, |c| c.is_ascii_digit()),
	"isnumeric" => |_, a| every(a, char::is_numeric),
	"isalpha" => |_, a| every(a, char::is_alphabetic),
	"isalnum" => |_, a| every(a, char::is_alphanumeric),
	"isspace" => |_, a| every(a, char::is_whitespace),
	"isupper" => |_, a| cased(a, char::is_uppercase, char::is_lowercase),
	"islower" => |_, a| cased(a, char::is_lowercase, char::is_uppercase),
	"istitle" => |_, mut a| {
		let this = this_text(&mut a)?;
		Ok(Value::Bool(str::chars(&this).any(char::is_alphabetic) && titled(&this) == **this))
	},
	"isascii" => |_, mut a| Ok(Value::Bool(this_text(&mut a)?.is_ascii())),
	"isprintable" => |_, mut a| {
		Ok(Value::Bool(!str::chars(&*this_text(&mut a)?).any(char::is_control)))
	},
	"isidentifier" => |_, mut a| {
		let this = this_text(&mut a)?;
		let first = str::chars(&this).next().is_some_and(|c| c == '_' || c.is_alphabetic());
		Ok(Value::Bool(first && str::chars(&this).all(|c| c == '_' || c.is_alphanumeric())))
	},
	"zfill" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [width] = a.exactly()?;
		let width = int(vm, &width)?.max(0) as usize;
		Vm::room(width)?;
		let (sign, digits) = match str::chars(&this).next() {
			Some('+' | '-') => this.split_at(1),
			_ => ("", &**this),
		};
		string(format!("{sign}{}{digits}", "0".repeat(width.saturating_sub(this.chars()))))
	},
	"center" => |vm, a| justify(vm, a, '^'),
	"ljust" => |vm, a| justify(vm, a, '<'),
	"rjust" => |vm, a| justify(vm, a, '>'),
	"format" => |vm, mut a| {
		let this = this_text(&mut a)?;
		vm.str_format(&this, &a.pos, &a.kw, &mut 0).map(Value::from)
	},
	"format_map" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [names] = a.exactly()?;
		let mut named = Vec::new();
		for (key, value) in vm.pairs(&names)? {
			named.push((Sym::new(&text(&key)?), value));
		}
		vm.str_format(&this, &[], &named, &mut 0).map(Value::from)
	},
	"encode" => |_, mut a| {
		Ok(Value::Bytes(Rc::new(this_text(&mut a)?.as_bytes().to_vec())))
	},
	"partition" => |_, a| partition(a, false),
	"rpartition" => |_, a| partition(a, true),
	"removeprefix" => |_, mut a| {
		let this = this_text(&mut a)?;
		let [prefix] = a.exactly()?;
		string(this.strip_prefix(&**text(&prefix)?).unwrap_or(&this))
	},
	"removesuffix" => |_, mut a| {
		let this = this_text(&mut a)?;
		let [suffix] = a.exactly()?;
		string(this.strip_suffix(&**text(&suffix)?).unwrap_or(&this))
	},
	"expandtabs" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [size] = a.bind(["tabsize"], 0)?;
		let size = match size {
			Some(size) => int(vm, &size)?.clamp(0, 1000) as usize,
			None => 8,
		};
		let mut out = String::new();
		let mut column = 0;
		for c in str::chars(&this) {
			if c == '\t' {
				let count = (column / size.max(1) + 1) * size - column;
				out.extend(std::iter::repeat_n(' ', count));
				column += count;
			} else {
				out.push(c);
				column = if c == '\n' { 0 } else { column + 1 };
			}
		}
		string(out)
	},
	"maketrans" => |vm, a| {
		let [from, to, gone] = a.bind(["x", "y", "z"], 1)?;
		let mut pairs = Vec::new();
		match (from.unwrap_or(Value::None), to) {
			(from, Some(to)) => {
				let (from, to) = (text(&from)?, text(&to)?);
				if from.chars() != to.chars() {
					return Err(value_error(
						"the first two maketrans arguments must have equal length",
					));
				}
				for (from, to) in str::chars(&from).zip(str::chars(&to)) {
					pairs.push((Value::Int(from as i64), Value::Int(to as i64)));
				}
			},
			(from, None) => {
				for (key, value) in vm.pairs(&from)? {
					let key = match &key {
						Value::Str(c) => Value::Int(str::chars(c).next().unwrap_or_default() as i64),
						_ => key,
					};
					pairs.push((key, value));
				}
			},
		}
		if let Some(gone) = gone {
			let gone = text(&gone)?;
			pairs.extend(str::chars(&gone).map(|c| (Value::Int(c as i64), Value::None)));
		}
		vm.dict_of(pairs).map(Value::dict)
	},
	"translate" => |vm, mut a| {
		let this = this_text(&mut a)?;
		let [table] = a.exactly()?;
		let mut out = String::new();
		for c in str::chars(&this) {
			let to = match table.plain() {
				Value::Dict(dict) => vm.dict_get(&dict, &Value::Int(c as i64))?,
				_ => None,
			};
			match to {
				None => out.push(c),
				Some(Value::None) => {},
				Some(Value::Int(n)) => out.push(char::from_u32(n as u32).unwrap_or(c)),
				Some(other) => out.push_str(&text(&other)?),
			}
		}
		string(out)
	},
};

const BYTES: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		a.this()?;
		a.name = "bytes";
		let [value, _encoding] = a.bind(["source", "encoding"], 0)?;
		Ok(Value::Bytes(Rc::new(match value.unwrap_or(Value::None) {
			Value::None => Vec::new(),
			Value::Bytes(bytes) => return Ok(Value::Bytes(bytes)),
			Value::Str(text) => text.as_bytes().to_vec(),
			Value::Int(count) => {
				let count = usize::try_from(count).map_err(|_| value_error("negative count"))?;
				Vm::room(count)?;
				vec![0; count]
			},
			items => {
				let mut out = Vec::new();
				for item in vm.collect(&items)? {
					out.push(u8::try_from(int(vm, &item)?)
						.map_err(|_| value_error("bytes must be in range(0, 256)"))?);
				}
				out
			},
		})))
	},
	"decode" => |_, mut a| match a.this()? {
		Value::Bytes(bytes) => match std::str::from_utf8(&bytes) {
			Ok(text) => string(text),
			Err(error) => Err(raise(
				"UnicodeDecodeError",
				format!(
					"'utf-8' codec can't decode byte 0x{:02x} in position {}: invalid start byte",
					bytes[error.valid_up_to()],
					error.valid_up_to()
				),
			)),
		},
		_ => Err(type_error("decode() needs bytes")),
	},
	"hex" => |_, mut a| match a.this()? {
		Value::Bytes(bytes) => string(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()),
		_ => Err(type_error("hex() needs bytes")),
	},
	"startswith" => |_, a| match a.exactly()? {
		[Value::Bytes(this), Value::Bytes(prefix)] => Ok(Value::Bool(this.starts_with(&prefix))),
		_ => Err(type_error("startswith first arg must be bytes")),
	},
	"endswith" => |_, a| match a.exactly()? {
		[Value::Bytes(this), Value::Bytes(suffix)] => Ok(Value::Bool(this.ends_with(&suffix))),
		_ => Err(type_error("endswith first arg must be bytes")),
	},
};

/// Where `value` first is in `items` between `start` and `end`.
fn position(vm: &mut Vm<'_>, items: &[Value], a: Args) -> R<Option<usize>> {
	let [value, start, end] = a.bind(["value", "start", "stop"], 1)?;
	let value = value.unwrap_or(Value::None);
	let parts = [start.unwrap_or(Value::None), end.unwrap_or(Value::None), Value::None];
	let (from, _, count) = super::ops::slice(&parts, items.len())?;
	for (at, item) in items.iter().enumerate().skip(from as usize).take(count) {
		if vm.eq(item, &value)? {
			return Ok(Some(at));
		}
	}
	Ok(None)
}

fn count_of(vm: &mut Vm<'_>, items: &[Value], a: Args) -> R<Value> {
	let [value] = a.exactly()?;
	let mut count = 0usize;
	for item in items {
		count += usize::from(vm.eq(item, &value)?);
	}
	Ok(Value::from(count))
}

const LIST: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		if !is_builtin(&class) {
			return Ok(made(&class, Value::list(Vec::new())));
		}
		a.name = "list";
		let [items] = a.bind(["iterable"], 0)?;
		Ok(Value::list(match items {
			Some(items) => vm.collect(&items)?,
			None => Vec::new(),
		}))
	},
	"__init__" => |vm, mut a| {
		let list = this_list(&mut a)?;
		let [items] = a.bind(["iterable"], 0)?;
		if let Some(items) = items {
			let items = vm.collect(&items)?;
			*list.borrow_mut() = items;
		}
		Ok(Value::None)
	},
	"__getitem__" => |vm, a| {
		let [this, index] = a.exactly()?;
		vm.index(&this.plain(), &index)
	},
	"__setitem__" => |vm, a| {
		let [this, index, value] = a.exactly()?;
		vm.set_index(&this.plain(), index, value)?;
		Ok(Value::None)
	},
	"__delitem__" => |vm, a| {
		let [this, index] = a.exactly()?;
		vm.del_index(&this.plain(), &index)?;
		Ok(Value::None)
	},
	"__len__" => |_, mut a| Ok(Value::from(this_list(&mut a)?.borrow().len())),
	"__iter__" => |vm, a| {
		let [this] = a.exactly()?;
		vm.iter(&this.plain())
	},
	"__contains__" => |vm, a| {
		let [this, item] = a.exactly()?;
		vm.contains(&this.plain(), &item).map(Value::Bool)
	},
	"append" => |_, mut a| {
		let list = this_list(&mut a)?;
		let [value] = a.exactly()?;
		let mut list = list.borrow_mut();
		Vm::room(list.len())?;
		list.push(value);
		Ok(Value::None)
	},
	"extend" => |vm, mut a| {
		let list = this_list(&mut a)?;
		let [items] = a.exactly()?;
		let items = vm.collect(&items)?;
		Vm::room(list.borrow().len() + items.len())?;
		list.borrow_mut().extend(items);
		Ok(Value::None)
	},
	"insert" => |vm, mut a| {
		let list = this_list(&mut a)?;
		let [at, value] = a.exactly()?;
		let at = int(vm, &at)?;
		let mut list = list.borrow_mut();
		let len = list.len() as i64;
		let at = (if at < 0 { at + len } else { at }).clamp(0, len) as usize;
		list.insert(at, value);
		Ok(Value::None)
	},
	"remove" => |vm, mut a| {
		let list = this_list(&mut a)?;
		let items = list.borrow().clone();
		let at = position(vm, &items, a)?
			.ok_or_else(|| value_error("list.remove(x): x not in list"))?;
		let mut list = list.borrow_mut();
		if at < list.len() {
			list.remove(at);
		}
		Ok(Value::None)
	},
	"pop" => |vm, mut a| {
		let list = this_list(&mut a)?;
		let [at] = a.bind(["index"], 0)?;
		let at = match at {
			Some(at) => int(vm, &at)?,
			None => -1,
		};
		let mut list = list.borrow_mut();
		if list.is_empty() {
			return Err(raise("IndexError", "pop from empty list"));
		}
		let at = if at < 0 { at + list.len() as i64 } else { at };
		match usize::try_from(at).ok().filter(|&at| at < list.len()) {
			Some(at) => Ok(list.remove(at)),
			None => Err(raise("IndexError", "pop index out of range")),
		}
	},
	"clear" => |_, mut a| {
		let gone = std::mem::take(&mut *this_list(&mut a)?.borrow_mut());
		drop(gone);
		Ok(Value::None)
	},
	"index" => |vm, mut a| {
		let items = this_list(&mut a)?.borrow().clone();
		let wanted = a.pos.first().cloned().unwrap_or(Value::None);
		match position(vm, &items, a)? {
			Some(at) => Ok(Value::from(at)),
			None => Err(value_error(format!("{} is not in list", vm.repr(&wanted)?))),
		}
	},
	"count" => |vm, mut a| {
		let items = this_list(&mut a)?.borrow().clone();
		count_of(vm, &items, a)
	},
	"sort" => |vm, mut a| {
		let list = this_list(&mut a)?;
		if !a.pos.is_empty() {
			return Err(type_error("sort() takes no positional arguments"));
		}
		let [key, reverse] = a.bind(["key", "reverse"], 0)?;
		let items = list.borrow().clone();
		let sorted = vm.sorted(items, key, reverse)?;
		*list.borrow_mut() = sorted;
		Ok(Value::None)
	},
	"reverse" => |_, mut a| {
		this_list(&mut a)?.borrow_mut().reverse();
		Ok(Value::None)
	},
	"copy" => |_, mut a| Ok(Value::list(this_list(&mut a)?.borrow().clone())),
};

const TUPLE: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		a.name = "tuple";
		let [items] = a.bind(["iterable"], 0)?;
		let items = match items {
			Some(items @ Value::Tuple(_)) => items,
			Some(items) => Value::tuple(vm.collect(&items)?),
			None => Value::tuple(Vec::new()),
		};
		Ok(made(&class, items))
	},
	"index" => |vm, mut a| {
		let this = a.this()?.plain();
		let items = vm.collect(&this)?;
		match position(vm, &items, a)? {
			Some(at) => Ok(Value::from(at)),
			None => Err(value_error("tuple.index(x): x not in tuple")),
		}
	},
	"count" => |vm, mut a| {
		let this = a.this()?.plain();
		let items = vm.collect(&this)?;
		count_of(vm, &items, a)
	},
};

/// Puts what `dict(…)` and `update` take into `dict`.
fn update(vm: &mut Vm<'_>, dict: &Rc<RefCell<Dict>>, a: Args) -> R<()> {
	let Args { name, pos, kw } = a;
	if pos.len() > 1 {
		return Err(type_error(format!("{name} expected at most 1 argument, got {}", pos.len())));
	}
	if let Some(from) = pos.first() {
		let mapping =
			matches!(from.plain(), Value::Dict(_)) || vm.find_attr(from, sym::KEYS)?.is_some();
		let pairs = if mapping {
			vm.pairs(from)?
		} else {
			let mut pairs = Vec::new();
			for (at, item) in vm.collect(from)?.iter().enumerate() {
				let pair = vm.collect(item).map_err(|_| {
					type_error(format!(
						"cannot convert dictionary update sequence element #{at} to a sequence"
					))
				})?;
				let len = pair.len();
				let Ok([key, value]) = <[Value; 2]>::try_from(pair) else {
					return Err(value_error(format!(
						"dictionary update sequence element #{at} has length {len}; 2 is required"
					)));
				};
				pairs.push((key, value));
			}
			pairs
		};
		for (key, value) in pairs {
			vm.dict_set(dict, key, value)?;
		}
	}
	for (key, value) in kw {
		vm.dict_set(dict, Value::from(&*key.text()), value)?;
	}
	Ok(())
}

const DICT: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		let dict = Rc::new(RefCell::new(Dict::default()));
		if is_builtin(&class) {
			a.name = "dict";
			update(vm, &dict, a)?;
		}
		Ok(made(&class, Value::Dict(dict)))
	},
	"__init__" => |vm, mut a| {
		let dict = this_dict(&mut a)?;
		update(vm, &dict, a)?;
		Ok(Value::None)
	},
	"__getitem__" => |vm, a| {
		let [this, key] = a.exactly()?;
		if let Value::Dict(dict) = this.plain()
			&& let Some(value) = vm.dict_get(&dict, &key)?
		{
			return Ok(value);
		}
		match vm.custom(&this, sym::MISSING, vec![key.clone()])? {
			Some(value) => Ok(value),
			None => Err(key_error(&key)),
		}
	},
	"__setitem__" => |vm, a| {
		let [this, index, value] = a.exactly()?;
		vm.set_index(&this.plain(), index, value)?;
		Ok(Value::None)
	},
	"__delitem__" => |vm, a| {
		let [this, index] = a.exactly()?;
		vm.del_index(&this.plain(), &index)?;
		Ok(Value::None)
	},
	"__len__" => |_, mut a| Ok(Value::from(this_dict(&mut a)?.borrow().len())),
	"__iter__" => |vm, a| {
		let [this] = a.exactly()?;
		vm.iter(&this.plain())
	},
	"__contains__" => |vm, a| {
		let [this, item] = a.exactly()?;
		vm.contains(&this.plain(), &item).map(Value::Bool)
	},
	"keys" => |_, mut a| Ok(Value::View(this_dict(&mut a)?, Part::Keys)),
	"values" => |_, mut a| Ok(Value::View(this_dict(&mut a)?, Part::Values)),
	"items" => |_, mut a| Ok(Value::View(this_dict(&mut a)?, Part::Items)),
	"get" => |vm, mut a| {
		let dict = this_dict(&mut a)?;
		let [key, default] = a.bind(["key", "default"], 1)?;
		let found = vm.dict_get(&dict, &key.unwrap_or(Value::None))?;
		Ok(found.or(default).unwrap_or(Value::None))
	},
	"pop" => |vm, mut a| {
		let dict = this_dict(&mut a)?;
		let [key, default] = a.bind(["key", "default"], 1)?;
		let key = key.unwrap_or(Value::None);
		vm.dict_take(&dict, &key)?.or(default).ok_or_else(|| key_error(&key))
	},
	"popitem" => |_, mut a| match this_dict(&mut a)?.borrow_mut().pop() {
		Some(entry) => Ok(Value::tuple(vec![entry.key, entry.value])),
		None => Err(raise("KeyError", "popitem(): dictionary is empty")),
	},
	"setdefault" => |vm, mut a| {
		let dict = this_dict(&mut a)?;
		let [key, default] = a.bind(["key", "default"], 1)?;
		let key = key.unwrap_or(Value::None);
		if let Some(value) = vm.dict_get(&dict, &key)? {
			return Ok(value);
		}
		let value = default.unwrap_or(Value::None);
		vm.dict_set(&dict, key, value.clone())?;
		Ok(value)
	},
	"update" => |vm, mut a| {
		let dict = this_dict(&mut a)?;
		update(vm, &dict, a)?;
		Ok(Value::None)
	},
	"clear" => |_, mut a| {
		this_dict(&mut a)?.borrow_mut().clear();
		Ok(Value::None)
	},
	"copy" => |_, mut a| {
		let this = a.this()?;
		let Value::Dict(dict) = this.plain() else { return Ok(this) };
		let copy = Value::dict(dict.borrow().clone());
		Ok(match &this {
			Value::Instance(instance) => {
				let made = Instance::new(Rc::clone(&instance.class), copy);
				made.attrs.borrow_mut().clone_from(&instance.attrs.borrow());
				Value::Instance(made)
			},
			_ => copy,
		})
	},
	"fromkeys" => |vm, mut a| {
		a.this()?;
		let [keys, value] = a.bind(["iterable", "value"], 1)?;
		let value = value.unwrap_or(Value::None);
		let keys = vm.collect(&keys.unwrap_or(Value::None))?;
		vm.dict_of(keys.into_iter().map(|key| (key, value.clone())).collect()).map(Value::dict)
	},
};

/// `this op each` of the arguments, as a new set of the same type.
fn combined(vm: &mut Vm<'_>, mut a: Args, op: Binary) -> R<Value> {
	let this = a.this()?.plain();
	let mut set = vm.as_set(&this)?.borrow().clone();
	for other in &a.pos {
		let other = vm.as_set(other)?;
		set = vm.set_op(op, &Rc::new(RefCell::new(set)), &other)?;
	}
	Ok(match this {
		Value::Frozen(_) => Value::Frozen(Rc::new(RefCell::new(set))),
		_ => Value::set(set),
	})
}

/// The same, kept in the set itself.
fn combine(vm: &mut Vm<'_>, a: Args, op: Binary) -> R<Value> {
	let this = a.pos.first().map(Value::plain);
	let made = combined(vm, a, op)?;
	if let (Some(Value::Set(set)), Value::Set(made)) = (this, made) {
		let made = made.borrow().clone();
		*set.borrow_mut() = made;
	}
	Ok(Value::None)
}

fn related(vm: &mut Vm<'_>, a: Args, above: bool) -> R<Value> {
	let [this, other] = a.exactly()?;
	let (this, other) = (vm.as_set(&this.plain())?, vm.as_set(&other)?);
	let (small, large) = if above {
		(&other, &this)
	} else {
		(&this, &other)
	};
	vm.subset(small, large).map(Value::Bool)
}

fn disjoint(vm: &mut Vm<'_>, a: Args) -> R<Value> {
	let [this, other] = a.exactly()?;
	let (this, other) = (vm.as_set(&this.plain())?, vm.as_set(&other)?);
	Ok(Value::Bool(vm.set_op(Binary::And, &this, &other)?.len() == 0))
}

const SET: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		if !is_builtin(&class) {
			return Ok(made(&class, Value::set(Dict::default())));
		}
		a.name = "set";
		let [items] = a.bind(["iterable"], 0)?;
		let items = match items {
			Some(items) => vm.collect(&items)?,
			None => Vec::new(),
		};
		vm.set_of(items).map(Value::set)
	},
	"__init__" => |vm, mut a| {
		let set = this_dict(&mut a)?;
		let [items] = a.bind(["iterable"], 0)?;
		if let Some(items) = items {
			let items = vm.collect(&items)?;
			let made = vm.set_of(items)?;
			*set.borrow_mut() = made;
		}
		Ok(Value::None)
	},
	"add" => |vm, mut a| {
		let set = this_dict(&mut a)?;
		let [value] = a.exactly()?;
		let hash = vm.hash(&value)?;
		if vm.dict_find(&set, &value, hash)?.is_none() {
			set.borrow_mut().push(hash, value, Value::None);
		}
		Ok(Value::None)
	},
	"remove" => |vm, mut a| {
		let set = this_dict(&mut a)?;
		let [value] = a.exactly()?;
		match vm.dict_take(&set, &value)? {
			Some(_) => Ok(Value::None),
			None => Err(key_error(&value)),
		}
	},
	"discard" => |vm, mut a| {
		let set = this_dict(&mut a)?;
		let [value] = a.exactly()?;
		vm.dict_take(&set, &value)?;
		Ok(Value::None)
	},
	"pop" => |_, mut a| {
		let set = this_dict(&mut a)?;
		let first = set.borrow().next_from(0).map(|(after, _)| after - 1);
		first
			.and_then(|at| set.borrow_mut().remove(at))
			.map(|entry| entry.key)
			.ok_or_else(|| raise("KeyError", "pop from an empty set"))
	},
	"clear" => |_, mut a| {
		this_dict(&mut a)?.borrow_mut().clear();
		Ok(Value::None)
	},
	"copy" => |_, mut a| Ok(Value::set(this_dict(&mut a)?.borrow().clone())),
	"update" => |vm, a| combine(vm, a, Binary::Or),
	"intersection_update" => |vm, a| combine(vm, a, Binary::And),
	"difference_update" => |vm, a| combine(vm, a, Binary::Sub),
	"symmetric_difference_update" => |vm, a| combine(vm, a, Binary::Xor),
	"union" => |vm, a| combined(vm, a, Binary::Or),
	"intersection" => |vm, a| combined(vm, a, Binary::And),
	"difference" => |vm, a| combined(vm, a, Binary::Sub),
	"symmetric_difference" => |vm, a| combined(vm, a, Binary::Xor),
	"issubset" => |vm, a| related(vm, a, false),
	"issuperset" => |vm, a| related(vm, a, true),
	"isdisjoint" => disjoint,
	"__contains__" => |vm, a| {
		let [this, item] = a.exactly()?;
		vm.contains(&this.plain(), &item).map(Value::Bool)
	},
	"__len__" => |_, mut a| Ok(Value::from(this_dict(&mut a)?.borrow().len())),
};

const FROZEN: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		let class = a.this()?;
		a.name = "frozenset";
		let [items] = a.bind(["iterable"], 0)?;
		let items = match items {
			Some(items) => vm.collect(&items)?,
			None => Vec::new(),
		};
		Ok(made(&class, Value::Frozen(Rc::new(RefCell::new(vm.set_of(items)?)))))
	},
	"copy" => |_, mut a| Ok(a.this()?.plain()),
	"union" => |vm, a| combined(vm, a, Binary::Or),
	"intersection" => |vm, a| combined(vm, a, Binary::And),
	"difference" => |vm, a| combined(vm, a, Binary::Sub),
	"symmetric_difference" => |vm, a| combined(vm, a, Binary::Xor),
	"issubset" => |vm, a| related(vm, a, false),
	"issuperset" => |vm, a| related(vm, a, true),
	"isdisjoint" => disjoint,
};

const RANGE: &[Native] = natives! {
	"__new__" => |vm, mut a| {
		a.this()?;
		a.name = "range";
		if a.pos.is_empty() || a.pos.len() > 3 || !a.kw.is_empty() {
			return Err(type_error(format!(
				"range expected 1 to 3 arguments, got {}",
				a.pos.len()
			)));
		}
		let mut numbers = Vec::new();
		for value in &a.pos {
			numbers.push(int(vm, value)?);
		}
		let range = match numbers[..] {
			[stop] => Range { start: 0, stop, step: 1 },
			[start, stop] => Range { start, stop, step: 1 },
			[start, stop, step] => Range { start, stop, step },
			_ => Range { start: 0, stop: 0, step: 1 },
		};
		if range.step == 0 {
			return Err(value_error("range() arg 3 must not be zero"));
		}
		Ok(Value::Range(Rc::new(range)))
	},
	"index" => |vm, a| {
		let [this, value] = a.exactly()?;
		match (&this, &value) {
			(Value::Range(range), Value::Int(n)) if vm.contains(&this, &value)? => {
				Ok(Value::Int((n - range.start) / range.step))
			},
			_ => Err(value_error(format!("{} is not in range", vm.repr(&value)?))),
		}
	},
	"count" => |vm, a| {
		let [this, value] = a.exactly()?;
		vm.contains(&this, &value).map(|is| Value::Int(is.into()))
	},
};

const SLICE: &[Native] = natives! {
	"__new__" => |_, mut a| {
		a.this()?;
		a.name = "slice";
		let [first, second, step] = a.bind(["start", "stop", "step"], 1)?;
		let first = first.unwrap_or(Value::None);
		let (start, stop) = match second {
			Some(stop) => (first, stop),
			None => (Value::None, first),
		};
		Ok(Value::Slice(Rc::new([start, stop, step.unwrap_or(Value::None)])))
	},
};

/// `next(iterator)`, its end as `StopIteration`.
pub(super) fn advance(vm: &mut Vm<'_>, iter: &Value) -> R<Value> {
	match vm.next(iter)? {
		Some(value) => Ok(value),
		None => Err(stopped(vm, iter)),
	}
}

/// The `StopIteration` of an iterator that just ended.
fn stopped(vm: &mut Vm<'_>, iter: &Value) -> Exc {
	let value = if matches!(iter, Value::Gen(_)) {
		vm.take_returned()
	} else {
		Value::None
	};
	raise_with(
		"StopIteration",
		if value.is_none() {
			Vec::new()
		} else {
			vec![value]
		},
	)
}

const ITER: &[Native] = natives! {
	"__next__" => |vm, a| {
		let [this] = a.exactly()?;
		advance(vm, &this)
	},
	"__iter__" => |_, mut a| a.this(),
};

const GENERATOR: &[Native] = natives! {
	"__next__" => |vm, a| {
		let [this] = a.exactly()?;
		advance(vm, &this)
	},
	"__iter__" => |_, mut a| a.this(),
	"send" => |vm, a| {
		let [this, value] = a.exactly()?;
		let Value::Gen(generator) = &this else { return Err(type_error("send() needs a generator")) };
		match vm.resume(generator, Ok(value))? {
			Some(value) => Ok(value),
			None => Err(stopped(vm, &this)),
		}
	},
	"throw" => |vm, a| {
		let [this, error, value] = a.bind(["self", "typ", "val"], 2)?;
		let (Some(this), Some(error)) = (this, error) else { return Ok(Value::None) };
		let Value::Gen(generator) = &this else { return Err(type_error("throw() needs a generator")) };
		let error = match value {
			Some(value) if matches!(error, Value::Class(_)) => vm.call_with(&error, vec![value])?,
			_ => error,
		};
		let error = vm.exception(&error)?;
		match vm.resume(generator, Err(error))? {
			Some(value) => Ok(value),
			None => Err(stopped(vm, &this)),
		}
	},
	"close" => |vm, a| {
		let [this] = a.exactly()?;
		let Value::Gen(generator) = &this else { return Err(type_error("close() needs a generator")) };
		match vm.resume(generator, Err(raise("GeneratorExit", ""))) {
			Ok(None) => Ok(Value::None),
			Ok(Some(_)) => Err(raise("RuntimeError", "generator ignored GeneratorExit")),
			Err(error) if error.is("GeneratorExit") || error.is("StopIteration") => Ok(Value::None),
			Err(error) => Err(error),
		}
	},
};

const SUPER: &[Native] = natives! {
	"__new__" => |_, mut a| {
		a.this()?;
		a.name = "super";
		match a.exactly()? {
			[Value::Class(class), object] => Ok(Value::Super(Rc::new((class, object)))),
			_ => Err(type_error("super() argument 1 must be a type")),
		}
	},
};

/// `property` with one of its functions changed.
fn property_with(a: Args, change: fn(&mut Property, Value)) -> R<Value> {
	match a.exactly()? {
		[Value::Property(old), function] => {
			let mut new =
				Property { get: old.get.clone(), set: old.set.clone(), del: old.del.clone() };
			change(&mut new, function);
			Ok(Value::Property(Rc::new(new)))
		},
		_ => Err(type_error("a property is needed")),
	}
}

const PROPERTY: &[Native] = natives! {
	"__new__" => |_, mut a| {
		a.this()?;
		a.name = "property";
		let [get, set, del, _doc] = a.bind(["fget", "fset", "fdel", "doc"], 0)?;
		Ok(Value::Property(Rc::new(Property {
			get: get.unwrap_or(Value::None),
			set: set.unwrap_or(Value::None),
			del: del.unwrap_or(Value::None),
		})))
	},
	"getter" => |_, a| property_with(a, |property, function| property.get = function),
	"setter" => |_, a| property_with(a, |property, function| property.set = function),
	"deleter" => |_, a| property_with(a, |property, function| property.del = function),
};

const CLASS_METHOD: &[Native] = natives! {
	"__new__" => |_, mut a| {
		a.this()?;
		let [function] = a.exactly()?;
		Ok(Value::ClassMethod(Rc::new(function)))
	},
};

const STATIC_METHOD: &[Native] = natives! {
	"__new__" => |_, mut a| {
		a.this()?;
		let [function] = a.exactly()?;
		Ok(Value::StaticMethod(Rc::new(function)))
	},
};

const EXCEPTION: &[Native] = natives! {
	"__new__" => |_, mut a| match a.this()? {
		Value::Class(class) => Ok(Value::Instance(exception_of(class, a.pos))),
		_ => Err(type_error("an exception class is needed")),
	},
	"__init__" => |_, mut a| {
		if let Value::Instance(instance) = a.this()? {
			set_exception_args(&instance, a.pos);
		}
		Ok(Value::None)
	},
	"__str__" => |vm, a| {
		let [this] = a.exactly()?;
		vm.exception_text(&this).map(Value::from)
	},
	"with_traceback" => |_, mut a| a.this(),
	"add_note" => |vm, a| {
		let [this, note] = a.exactly()?;
		text(&note)?;
		match vm.find_attr(&this, sym::NOTES)? {
			Some(Value::List(notes)) => notes.borrow_mut().push(note),
			_ => vm.set_plain_attr(&this, sym::NOTES, Value::list(vec![note]))?,
		}
		Ok(Value::None)
	},
};

impl Vm<'_> {
	/// `sorted(items, key, reverse)`.
	pub(super) fn sorted(
		&mut self,
		items: Vec<Value>,
		key: Option<Value>,
		reverse: Option<Value>,
	) -> R<Vec<Value>> {
		let reverse = match reverse {
			Some(reverse) => self.truth(&reverse)?,
			None => false,
		};
		let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(items.len());
		let key = key.filter(|key| !key.is_none());
		for item in items {
			let by = match &key {
				Some(key) => self.call_with(key, vec![item.clone()])?,
				None => item.clone(),
			};
			pairs.push((by, item));
		}
		// Equal items keep their order both ways.
		if reverse {
			pairs.reverse();
		}
		let numbers = pairs.iter().all(|(by, _)| {
			matches!(by, Value::Int(_)) || matches!(by, Value::Float(n) if !n.is_nan())
		});
		if numbers {
			pairs.sort_by(|(a, _), (b, _)| match (a, b) {
				(Value::Int(a), Value::Int(b)) => a.cmp(b),
				_ => a
					.as_f64()
					.partial_cmp(&b.as_f64())
					.unwrap_or(Ordering::Equal),
			});
		} else if pairs.iter().all(|(by, _)| matches!(by, Value::Str(_))) {
			pairs.sort_by(|(a, _), (b, _)| match (a, b) {
				(Value::Str(a), Value::Str(b)) => (***a).cmp(&***b),
				_ => Ordering::Equal,
			});
		} else {
			pairs = self.merge_sorted(pairs)?;
		}
		if reverse {
			pairs.reverse();
		}
		Ok(pairs.into_iter().map(|(_, item)| item).collect())
	}

	/// Merge sort: comparing may run code that fails, which `sort_by`
	/// cannot stop for.
	fn merge_sorted(&mut self, mut pairs: Vec<(Value, Value)>) -> R<Vec<(Value, Value)>> {
		if pairs.len() < 2 {
			return Ok(pairs);
		}
		let right = pairs.split_off(pairs.len() / 2);
		let left = self.merge_sorted(pairs)?;
		let right = self.merge_sorted(right)?;
		let mut out = Vec::with_capacity(left.len() + right.len());
		let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
		while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
			let less = self.compare(Compare::Lt, &b.0, &a.0)?;
			let next = if self.truth(&less)? {
				right.next()
			} else {
				left.next()
			};
			out.extend(next);
		}
		out.extend(left);
		out.extend(right);
		Ok(out)
	}

	/// An iterator over a sequence from its end.
	pub(super) fn reversed(&mut self, value: &Value) -> R<Value> {
		if let Some(value) = self.custom(value, sym::REVERSED, Vec::new())? {
			return Ok(value);
		}
		let of = match value.plain() {
			plain @ (Value::Dict(_) | Value::View(..)) => Value::list(self.collect(&plain)?),
			plain @ (Value::List(_)
			| Value::Tuple(_)
			| Value::Str(_)
			| Value::Range(_)
			| Value::Bytes(_)) => plain,
			plain @ Value::Instance(_) if self.find_attr(&plain, sym::GETITEM)?.is_some() => plain,
			_ => return Err(type_error(format!("'{}' object is not reversible", name_of(value)))),
		};
		let len = self.len(&of)?;
		Ok(Value::iter(Iter::Reversed(of, len)))
	}
}

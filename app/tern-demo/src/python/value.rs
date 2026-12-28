//! Python values.

use std::{
	cell::{Cell, RefCell},
	rc::Rc,
};

use hashbrown::HashTable;
use indexmap::IndexMap;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use stencil_hash::{FixedState, HashMap};

use super::{
	compile::Code,
	vm::{Args, Frame, Vm},
};

/// A result whose error is a raised exception.
pub(super) type R<T> = Result<T, Exc>;

/// A raised exception: an instance of an exception class.
#[derive(Clone)]
pub(super) struct Exc(pub(super) Rc<Instance>);

/// An interned name.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub(super) struct Sym(u32);

/// Names in the order they were first set.
pub(super) type Names = IndexMap<Sym, Value, FixedState>;

/// A module's or a session's variables.
pub(super) type Globals = Rc<RefCell<Names>>;

/// A variable nested functions share.
pub(super) type Shared = Rc<RefCell<Option<Value>>>;

/// The interner.
struct Interner {
	ids:   HashMap<Rc<str>, u32>,
	names: Vec<Rc<str>>,
}

macro_rules! known {
	($($id:ident $text:literal),* $(,)?) => {
		/// Names the interpreter itself looks up.
		pub(super) mod sym {
			#[expect(non_camel_case_types, clippy::upper_case_acronyms, reason = "numbers the names")]
			enum N { $($id),* }
			$(pub(in crate::python) const $id: super::Sym = super::Sym(N::$id as u32);)*
			pub(super) const ALL: &[&str] = &[$($text),*];
		}
	};
}

known! {
	NAME "__name__", QUALNAME "__qualname__", MODULE "__module__", DOC "__doc__", DICT "__dict__",
	CLASS "__class__", BASES "__bases__", MRO "__mro__", FILE "__file__", INIT "__init__",
	NEW "__new__", REPR "__repr__", STR "__str__", FORMAT "__format__", BOOL "__bool__",
	LEN "__len__", ITER "__iter__", NEXT "__next__", CONTAINS "__contains__", CALL "__call__",
	GETITEM "__getitem__", SETITEM "__setitem__", DELITEM "__delitem__", MISSING "__missing__",
	GETATTR "__getattr__", SETATTR "__setattr__", DELATTR "__delattr__", ENTER "__enter__",
	EXIT "__exit__", EQ "__eq__", NE "__ne__", LT "__lt__", LE "__le__", GT "__gt__", GE "__ge__",
	HASH "__hash__", NEG "__neg__", POS "__pos__", INVERT "__invert__", ABS "__abs__",
	ROUND "__round__", INT "__int__", FLOAT "__float__", INDEX "__index__", REVERSED "__reversed__",
	INIT_SUBCLASS "__init_subclass__", CLASS_GETITEM "__class_getitem__", SET_NAME "__set_name__",
	GET "__get__", SET "__set__", ANNOTATIONS "__annotations__",
	MATCH_ARGS "__match_args__", ARGS "args", VALUE "value", CODE "code",
	CLASS_ITER "__class_iter__", CLASS_LEN "__class_len__", CAUSE "__cause__",
	CONTEXT "__context__", NOTES "__notes__", ALL_ "__all__",
	REPR_HTML "_repr_html_", REPR_SVG "_repr_svg_", REPR_PNG "_repr_png_",
	REPR_MARKDOWN "_repr_markdown_", UNDERSCORE "_", SLOTS "__slots__",
	KEYS "keys", FSPATH "__fspath__", FUNC "__func__", SELF "__self__", FGET "fget",
	TRACEBACK "__traceback__",
}

thread_local! {
	static INTERNER: RefCell<Interner> = RefCell::new({
		let names: Vec<Rc<str>> = sym::ALL.iter().map(|&name| Rc::from(name)).collect();
		Interner {
			ids: names.iter().cloned().zip(0..).collect(),
			names,
		}
	});
}

impl Sym {
	/// The name `text`.
	pub(super) fn new(text: &str) -> Self {
		INTERNER.with_borrow_mut(|interner| {
			if let Some(&id) = interner.ids.get(text) {
				return Self(id);
			}
			let id = interner.names.len() as u32;
			let name: Rc<str> = Rc::from(text);
			interner.names.push(Rc::clone(&name));
			interner.ids.insert(name, id);
			Self(id)
		})
	}

	/// Its text.
	pub(super) fn text(self) -> Rc<str> {
		INTERNER.with_borrow(|interner| Rc::clone(&interner.names[self.0 as usize]))
	}
}

impl std::fmt::Display for Sym {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.text())
	}
}

/// A string and its length in characters.
pub(super) struct Str {
	text:  Box<str>,
	chars: usize,
}

impl Str {
	/// `text` as a value's string.
	pub(super) fn new(text: impl Into<Box<str>>) -> Rc<Self> {
		let text = text.into();
		let chars = if text.is_ascii() {
			text.len()
		} else {
			text.chars().count()
		};
		Rc::new(Self { text, chars })
	}

	/// Its length in characters.
	pub(super) const fn chars(&self) -> usize {
		self.chars
	}

	/// The byte offset of character `at`.
	pub(super) fn offset(&self, at: usize) -> usize {
		if self.chars == self.text.len() {
			at.min(self.chars)
		} else {
			self
				.text
				.char_indices()
				.nth(at)
				.map_or(self.text.len(), |(offset, _)| offset)
		}
	}
}

impl std::ops::Deref for Str {
	type Target = str;

	fn deref(&self) -> &str {
		&self.text
	}
}

/// A Python value.
#[derive(Clone)]
pub(super) enum Value {
	None,
	Ellipsis,
	NotImplemented,
	Bool(bool),
	Int(i64),
	/// An integer that does not fit [`Value::Int`].
	Big(Rc<BigInt>),
	Float(f64),
	Str(Rc<Str>),
	Bytes(Rc<Vec<u8>>),
	List(Rc<RefCell<Vec<Self>>>),
	Tuple(Rc<Vec<Self>>),
	Dict(Rc<RefCell<Dict>>),
	Set(Rc<RefCell<Dict>>),
	Frozen(Rc<RefCell<Dict>>),
	Range(Rc<Range>),
	Slice(Rc<[Self; 3]>),
	Func(Rc<Function>),
	Native(&'static Native),
	/// A function with its first argument: receiver, function.
	Method(Rc<(Self, Self)>),
	Class(Rc<Class>),
	Instance(Rc<Instance>),
	Module(Rc<Module>),
	Iter(Rc<RefCell<Iter>>),
	Gen(Rc<Generator>),
	/// `super()`: the class to look above and the receiver.
	Super(Rc<(Rc<Class>, Self)>),
	Property(Rc<Property>),
	ClassMethod(Rc<Self>),
	StaticMethod(Rc<Self>),
	/// A dict's keys, values or items.
	View(Rc<RefCell<Dict>>, Part),
	/// A function's body, a constant of the code that makes the function.
	Code(Rc<Code>),
}

/// Which part of its entries a dict view shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Part {
	Keys,
	Values,
	Items,
}

/// `range(start, stop, step)`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Range {
	pub(super) start: i64,
	pub(super) stop:  i64,
	pub(super) step:  i64,
}

impl Range {
	/// How many numbers it has.
	pub(super) const fn len(&self) -> usize {
		let (low, high, step) = if self.step > 0 {
			(self.start, self.stop, self.step as i128)
		} else {
			(self.stop, self.start, -(self.step as i128))
		};
		if low >= high {
			0
		} else {
			((high as i128 - low as i128 - 1) / step + 1) as usize
		}
	}

	/// Number `at` of it.
	pub(super) const fn at(&self, at: usize) -> i64 {
		self.start.wrapping_add((at as i64).wrapping_mul(self.step))
	}
}

/// A function written in Rust.
pub(super) struct Native {
	pub(super) name: &'static str,
	pub(super) run:  fn(&mut Vm<'_>, Args) -> R<Value>,
}

/// A function written in Python.
pub(super) struct Function {
	pub(super) code:        Rc<Code>,
	pub(super) defaults:    Vec<Value>,
	pub(super) kw_defaults: Vec<(Sym, Value)>,
	pub(super) closure:     Vec<Shared>,
	pub(super) globals:     Globals,
	pub(super) attrs:       RefCell<Names>,
}

impl Function {
	/// Its name, as `functools.wraps` may have changed it.
	pub(super) fn name(&self) -> Rc<str> {
		match self.attrs.borrow().get(&sym::NAME) {
			Some(Value::Str(name)) => Rc::from(&***name),
			_ => Rc::clone(&self.code.name),
		}
	}
}

/// `@property`.
pub(super) struct Property {
	pub(super) get: Value,
	pub(super) set: Value,
	pub(super) del: Value,
}

/// What a class's instances carry of a built-in type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Ty {
	Object,
	Type,
	NoneType,
	Ellipsis,
	NotImplemented,
	Bool,
	Int,
	Float,
	Str,
	Bytes,
	List,
	Tuple,
	Dict,
	Set,
	Frozen,
	Range,
	Slice,
	Function,
	Native,
	Method,
	Module,
	Iter,
	Generator,
	Super,
	Property,
	ClassMethod,
	StaticMethod,
	Keys,
	Values,
	Items,
	Exception,
}

/// A class.
pub(super) struct Class {
	pub(super) name:    Sym,
	/// The module it was made in.
	pub(super) module:  Rc<str>,
	pub(super) bases:   Vec<Rc<Self>>,
	/// The classes above it, nearest first.
	pub(super) above:   Vec<Rc<Self>>,
	pub(super) names:   RefCell<Names>,
	/// The built-in type its instances extend.
	pub(super) ty:      Ty,
	/// It is that built-in type (or exception) itself.
	pub(super) builtin: bool,
}

impl Class {
	/// Attribute `name` of it or a class above.
	pub(super) fn lookup(&self, name: Sym) -> Option<Value> {
		if let Some(value) = self.names.borrow().get(&name) {
			return Some(value.clone());
		}
		self
			.above
			.iter()
			.find_map(|class| class.names.borrow().get(&name).cloned())
	}

	/// Attribute `name` where a class written in Python defines it.
	pub(super) fn custom(&self, name: Sym) -> Option<Value> {
		if self.builtin {
			return None;
		}
		if let Some(value) = self.names.borrow().get(&name) {
			return Some(value.clone());
		}
		self
			.above
			.iter()
			.filter(|class| !class.builtin)
			.find_map(|class| class.names.borrow().get(&name).cloned())
	}

	/// Whether it is `other` or below it.
	pub(super) fn is(self: &Rc<Self>, other: &Rc<Self>) -> bool {
		Rc::ptr_eq(self, other) || self.above.iter().any(|class| Rc::ptr_eq(class, other))
	}

	/// Its name with the module it is from, as tracebacks show it.
	pub(super) fn full_name(&self) -> String {
		if self.builtin || &*self.module == "__main__" || &*self.module == "builtins" {
			self.name.to_string()
		} else {
			format!("{}.{}", self.module, self.name)
		}
	}
}

/// An object of a class written in Python, or an exception.
pub(super) struct Instance {
	pub(super) class:  Rc<Class>,
	pub(super) attrs:  RefCell<Names>,
	/// The built-in value it extends (a `dict` subclass's dict).
	pub(super) data:   RefCell<Value>,
	/// What an exception carries besides its attributes.
	pub(super) raised: RefCell<Raised>,
}

/// Where an exception was raised and what led to it.
#[derive(Default)]
pub(super) struct Raised {
	/// The code and line of each call it passed, innermost first.
	pub(super) trace:   Vec<(Rc<Code>, u32)>,
	pub(super) cause:   Option<Exc>,
	pub(super) context: Option<Exc>,
	/// `raise … from None`.
	pub(super) quiet:   bool,
}

impl Instance {
	/// An instance of `class` with nothing set.
	pub(super) fn new(class: Rc<Class>, data: Value) -> Rc<Self> {
		Rc::new(Self {
			class,
			attrs: RefCell::default(),
			data: RefCell::new(data),
			raised: RefCell::default(),
		})
	}
}

/// A module.
pub(super) struct Module {
	pub(super) name:  Rc<str>,
	pub(super) names: Globals,
}

/// A generator: its frame while it is not running.
pub(super) struct Generator {
	pub(super) frame:   RefCell<Option<Box<Frame>>>,
	pub(super) name:    Rc<str>,
	pub(super) running: Cell<bool>,
}

/// Where a built-in iterator is.
pub(super) enum Iter {
	List(Rc<RefCell<Vec<Value>>>, usize),
	Tuple(Rc<Vec<Value>>, usize),
	/// The string and the byte offset of the next character.
	Str(Rc<Str>, usize),
	Bytes(Rc<Vec<u8>>, usize),
	/// The next number and how many are left.
	Range {
		next: i64,
		left: usize,
		step: i64,
	},
	/// A dict's or set's entries: its length when the loop began.
	Dict {
		dict: Rc<RefCell<Dict>>,
		part: Part,
		at:   usize,
		len:  usize,
	},
	Enumerate(Value, i64),
	Zip {
		of:     Vec<Value>,
		strict: bool,
	},
	Map(Value, Vec<Value>),
	Filter(Value, Value),
	/// A sequence read backwards: how many are left.
	Reversed(Value, usize),
	/// An object with `__getitem__` alone.
	Items(Value, i64),
	/// `iter(function, sentinel)`.
	Until(Value, Value),
	Done,
}

/// One entry of a [`Dict`].
#[derive(Clone)]
pub(super) struct Entry {
	pub(super) hash:  u64,
	pub(super) key:   Value,
	pub(super) value: Value,
}

/// A hash table that keeps insertion order; a set's entries have no values.
#[derive(Default, Clone)]
pub(super) struct Dict {
	table:   HashTable<u32>,
	entries: Vec<Option<Entry>>,
}

impl Dict {
	/// How many entries it has.
	pub(super) fn len(&self) -> usize {
		self.table.len()
	}

	/// Its entries in insertion order.
	pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &Entry> {
		self.entries.iter().flatten()
	}

	/// The first entry at or after slot `at`, with the slot after it.
	pub(super) fn next_from(&self, at: usize) -> Option<(usize, &Entry)> {
		self
			.entries
			.get(at..)?
			.iter()
			.enumerate()
			.find_map(|(i, entry)| Some((at + i + 1, entry.as_ref()?)))
	}

	/// The entry in slot `at`.
	pub(super) fn at(&self, at: usize) -> Option<&Entry> {
		self.entries.get(at)?.as_ref()
	}

	/// The slot whose key `is` it says, among those hashed `hash`.
	pub(super) fn find(
		&self,
		hash: u64,
		mut is: impl FnMut(usize, &Value) -> bool,
	) -> Option<usize> {
		self
			.table
			.find(hash, |&slot| {
				self.entries[slot as usize]
					.as_ref()
					.is_some_and(|entry| entry.hash == hash && is(slot as usize, &entry.key))
			})
			.map(|&slot| slot as usize)
	}

	/// Sets the value in slot `at`.
	pub(super) fn replace(&mut self, at: usize, value: Value) -> Option<Value> {
		let entry = self.entries.get_mut(at)?.as_mut()?;
		Some(std::mem::replace(&mut entry.value, value))
	}

	/// Appends an entry whose key is not there yet.
	pub(super) fn push(&mut self, hash: u64, key: Value, value: Value) {
		if self.entries.len() > 32 && self.entries.len() > self.table.len() * 2 {
			self.compact();
		}
		let slot = self.entries.len() as u32;
		self.entries.push(Some(Entry { hash, key, value }));
		let entries = &self.entries;
		self
			.table
			.insert_unique(hash, slot, |&slot| hash_in(entries, slot));
	}

	/// Takes the entry out of slot `at`.
	pub(super) fn remove(&mut self, at: usize) -> Option<Entry> {
		let entry = self.entries.get_mut(at)?.take()?;
		if let Ok(found) = self
			.table
			.find_entry(entry.hash, |&slot| slot as usize == at)
		{
			found.remove();
		}
		while self.entries.last().is_some_and(Option::is_none) {
			self.entries.pop();
		}
		Some(entry)
	}

	/// The last entry, taken out.
	pub(super) fn pop(&mut self) -> Option<Entry> {
		let last = self.entries.iter().rposition(Option::is_some)?;
		self.remove(last)
	}

	/// Removes every entry.
	pub(super) fn clear(&mut self) {
		self.table.clear();
		self.entries.clear();
	}

	/// Closes the gaps removed entries left.
	fn compact(&mut self) {
		self.entries.retain(Option::is_some);
		self.table.clear();
		let entries = &self.entries;
		for (slot, entry) in entries.iter().enumerate() {
			if let Some(entry) = entry {
				self
					.table
					.insert_unique(entry.hash, slot as u32, |&slot| hash_in(entries, slot));
			}
		}
	}
}

/// The hash of the entry in `slot`.
fn hash_in(entries: &[Option<Entry>], slot: u32) -> u64 {
	entries[slot as usize]
		.as_ref()
		.map_or(0, |entry| entry.hash)
}

impl Value {
	/// A string.
	pub(super) fn str(text: impl Into<Box<str>>) -> Self {
		Self::Str(Str::new(text))
	}

	/// A list.
	pub(super) fn list(items: Vec<Self>) -> Self {
		Self::List(Rc::new(RefCell::new(items)))
	}

	/// A tuple.
	pub(super) fn tuple(items: Vec<Self>) -> Self {
		Self::Tuple(Rc::new(items))
	}

	/// A dict.
	pub(super) fn dict(dict: Dict) -> Self {
		Self::Dict(Rc::new(RefCell::new(dict)))
	}

	/// A set.
	pub(super) fn set(dict: Dict) -> Self {
		Self::Set(Rc::new(RefCell::new(dict)))
	}

	/// An iterator.
	pub(super) fn iter(iter: Iter) -> Self {
		Self::Iter(Rc::new(RefCell::new(iter)))
	}

	/// An integer, in the small form when it fits.
	pub(super) fn int(n: BigInt) -> Self {
		n.to_i64().map_or_else(|| Self::Big(Rc::new(n)), Self::Int)
	}

	/// Whether it is `None`.
	pub(super) const fn is_none(&self) -> bool {
		matches!(self, Self::None)
	}

	/// The built-in value an instance extends, or itself.
	pub(super) fn plain(&self) -> Self {
		match self {
			Self::Instance(instance) => {
				let data = instance.data.borrow();
				if data.is_none() {
					self.clone()
				} else {
					data.clone()
				}
			},
			_ => self.clone(),
		}
	}

	/// The integer it is, also `True` and `False`.
	pub(super) fn as_big(&self) -> Option<BigInt> {
		match self {
			Self::Int(n) => Some(BigInt::from(*n)),
			Self::Bool(b) => Some(BigInt::from(i64::from(*b))),
			Self::Big(n) => Some((**n).clone()),
			_ => None,
		}
	}

	/// The number it is as a float.
	pub(super) fn as_f64(&self) -> Option<f64> {
		match self {
			Self::Float(n) => Some(*n),
			Self::Int(n) => Some(*n as f64),
			Self::Bool(b) => Some(f64::from(u8::from(*b))),
			Self::Big(n) => n.to_f64(),
			Self::Instance(i) if !i.data.borrow().is_none() => i.data.borrow().as_f64(),
			_ => None,
		}
	}

	/// Whether both are the same object.
	pub(super) fn same(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::None, Self::None)
			| (Self::Ellipsis, Self::Ellipsis)
			| (Self::NotImplemented, Self::NotImplemented) => true,
			(Self::Bool(a), Self::Bool(b)) => a == b,
			(Self::Int(a), Self::Int(b)) => a == b,
			(Self::Big(a), Self::Big(b)) => Rc::ptr_eq(a, b),
			(Self::Float(a), Self::Float(b)) => a.to_bits() == b.to_bits(),
			(Self::Str(a), Self::Str(b)) => Rc::ptr_eq(a, b) || (a.len() < 21 && ***a == ***b),
			_ => self.address().is_some_and(|a| other.address() == Some(a)),
		}
	}

	/// Where the object is, for `id()` and default reprs.
	pub(super) fn address(&self) -> Option<usize> {
		Some(match self {
			Self::Str(v) => Rc::as_ptr(v).addr(),
			Self::Big(v) => Rc::as_ptr(v).addr(),
			Self::Bytes(v) => Rc::as_ptr(v).addr(),
			Self::List(v) => Rc::as_ptr(v).addr(),
			Self::Tuple(v) => Rc::as_ptr(v).addr(),
			Self::Dict(v) | Self::Set(v) | Self::Frozen(v) => Rc::as_ptr(v).addr(),
			Self::Range(v) => Rc::as_ptr(v).addr(),
			Self::Slice(v) => Rc::as_ptr(v).addr(),
			Self::Func(v) => Rc::as_ptr(v).addr(),
			Self::Native(v) => std::ptr::from_ref::<Native>(v).addr(),
			Self::Method(v) => Rc::as_ptr(v).addr(),
			Self::Class(v) => Rc::as_ptr(v).addr(),
			Self::Instance(v) => Rc::as_ptr(v).addr(),
			Self::Module(v) => Rc::as_ptr(v).addr(),
			Self::Iter(v) => Rc::as_ptr(v).addr(),
			Self::Gen(v) => Rc::as_ptr(v).addr(),
			Self::Super(v) => Rc::as_ptr(v).addr(),
			Self::Property(v) => Rc::as_ptr(v).addr(),
			Self::ClassMethod(v) | Self::StaticMethod(v) => Rc::as_ptr(v).addr(),
			Self::Code(v) => Rc::as_ptr(v).addr(),
			Self::View(v, part) => Rc::as_ptr(v).addr() + *part as usize + 1,
			Self::None
			| Self::Ellipsis
			| Self::NotImplemented
			| Self::Bool(_)
			| Self::Int(_)
			| Self::Float(_) => return None,
		})
	}

	/// Which built-in type it is of.
	pub(super) fn ty(&self) -> Ty {
		match self {
			Self::None => Ty::NoneType,
			Self::Ellipsis => Ty::Ellipsis,
			Self::NotImplemented => Ty::NotImplemented,
			Self::Bool(_) => Ty::Bool,
			Self::Int(_) | Self::Big(_) => Ty::Int,
			Self::Float(_) => Ty::Float,
			Self::Str(_) => Ty::Str,
			Self::Bytes(_) => Ty::Bytes,
			Self::List(_) => Ty::List,
			Self::Tuple(_) => Ty::Tuple,
			Self::Dict(_) => Ty::Dict,
			Self::Set(_) => Ty::Set,
			Self::Frozen(_) => Ty::Frozen,
			Self::Range(_) => Ty::Range,
			Self::Slice(_) => Ty::Slice,
			Self::Func(_) | Self::Code(_) => Ty::Function,
			Self::Native(_) => Ty::Native,
			Self::Method(_) => Ty::Method,
			Self::Class(_) => Ty::Type,
			Self::Instance(i) => i.class.ty,
			Self::Module(_) => Ty::Module,
			Self::Iter(_) => Ty::Iter,
			Self::Gen(_) => Ty::Generator,
			Self::Super(_) => Ty::Super,
			Self::Property(_) => Ty::Property,
			Self::ClassMethod(_) => Ty::ClassMethod,
			Self::StaticMethod(_) => Ty::StaticMethod,
			Self::View(_, Part::Keys) => Ty::Keys,
			Self::View(_, Part::Values) => Ty::Values,
			Self::View(_, Part::Items) => Ty::Items,
		}
	}
}

impl From<bool> for Value {
	fn from(value: bool) -> Self {
		Self::Bool(value)
	}
}

impl From<i64> for Value {
	fn from(value: i64) -> Self {
		Self::Int(value)
	}
}

impl From<usize> for Value {
	fn from(value: usize) -> Self {
		Self::Int(value as i64)
	}
}

impl From<f64> for Value {
	fn from(value: f64) -> Self {
		Self::Float(value)
	}
}

impl From<&str> for Value {
	fn from(value: &str) -> Self {
		Self::str(value)
	}
}

impl From<String> for Value {
	fn from(value: String) -> Self {
		Self::str(value)
	}
}

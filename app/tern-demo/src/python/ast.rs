//! The syntax tree.

use std::rc::Rc;

use super::value::{Sym, Value};

/// An expression and its line.
#[derive(Clone)]
pub(super) struct Expr {
	pub(super) line: u32,
	pub(super) kind: Kind,
}

/// The kinds of expression.
#[derive(Clone)]
pub(super) enum Kind {
	Const(Value),
	Name(Sym),
	Tuple(Vec<Expr>),
	List(Vec<Expr>),
	Set(Vec<Expr>),
	/// Pairs; no key for `**mapping`.
	Dict(Vec<(Option<Expr>, Expr)>),
	Unary(Unary, Box<Expr>),
	Binary(Binary, Box<Expr>, Box<Expr>),
	/// `and` (or `or`) of several.
	Logic {
		and: bool,
		of:  Vec<Expr>,
	},
	Compare(Box<Expr>, Vec<(Compare, Expr)>),
	/// Test, then, else.
	If(Box<[Expr; 3]>),
	Lambda(Rc<Def>),
	Comp(Box<Comp>),
	Attr(Box<Expr>, Sym),
	Index(Box<Expr>, Box<Expr>),
	Slice(Box<[Option<Expr>; 3]>),
	Call(Box<Expr>, Vec<Arg>),
	Star(Box<Expr>),
	Format(Vec<Part>),
	/// `name := value`.
	Walrus(Sym, Box<Expr>),
	/// Sets the name to the value and is true (a pattern's capture).
	Capture(Sym, Box<Expr>),
	Yield(Option<Box<Expr>>),
	YieldFrom(Box<Expr>),
}

/// A piece of an f-string.
#[derive(Clone)]
pub(super) enum Part {
	Text(String),
	Field { value: Expr, conversion: Option<char>, spec: Vec<Self> },
}

/// An argument of a call.
#[derive(Clone)]
pub(super) enum Arg {
	One(Expr),
	Star(Expr),
	Named(Sym, Expr),
	Names(Expr),
}

/// A comprehension.
#[derive(Clone)]
pub(super) struct Comp {
	pub(super) make:  Make,
	/// The element, or a dict's key.
	pub(super) item:  Expr,
	/// A dict's value.
	pub(super) value: Option<Expr>,
	pub(super) loops: Vec<Loop>,
}

/// What a comprehension makes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Make {
	List,
	Set,
	Dict,
	Generator,
}

/// `for target in items if …`.
#[derive(Clone)]
pub(super) struct Loop {
	pub(super) target: Expr,
	pub(super) items:  Expr,
	pub(super) tests:  Vec<Expr>,
}

/// Unary operators.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Unary {
	Not,
	Neg,
	Pos,
	Invert,
}

/// Binary operators.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Binary {
	Add,
	Sub,
	Mul,
	Div,
	Floor,
	Mod,
	Pow,
	MatMul,
	Shl,
	Shr,
	And,
	Or,
	Xor,
}

impl Binary {
	/// Its sign.
	pub(super) const fn sign(self) -> &'static str {
		match self {
			Self::Add => "+",
			Self::Sub => "-",
			Self::Mul => "*",
			Self::Div => "/",
			Self::Floor => "//",
			Self::Mod => "%",
			Self::Pow => "**",
			Self::MatMul => "@",
			Self::Shl => "<<",
			Self::Shr => ">>",
			Self::And => "&",
			Self::Or => "|",
			Self::Xor => "^",
		}
	}

	/// The part of its method names after `__`, `__r` and `__i`.
	pub(super) const fn method(self) -> &'static str {
		match self {
			Self::Add => "add",
			Self::Sub => "sub",
			Self::Mul => "mul",
			Self::Div => "truediv",
			Self::Floor => "floordiv",
			Self::Mod => "mod",
			Self::Pow => "pow",
			Self::MatMul => "matmul",
			Self::Shl => "lshift",
			Self::Shr => "rshift",
			Self::And => "and",
			Self::Or => "or",
			Self::Xor => "xor",
		}
	}
}

/// Comparisons.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Compare {
	Eq,
	Ne,
	Lt,
	Le,
	Gt,
	Ge,
	In,
	NotIn,
	Is,
	IsNot,
}

/// A function's or lambda's definition.
pub(super) struct Def {
	pub(super) name:   Sym,
	pub(super) params: Params,
	pub(super) body:   Vec<Stmt>,
	pub(super) line:   u32,
}

/// A function's parameters.
#[derive(Default, Clone)]
pub(super) struct Params {
	/// Those before `*`, with their defaults.
	pub(super) plain:    Vec<(Sym, Option<Expr>)>,
	/// How many of them are before `/`.
	pub(super) only_pos: usize,
	pub(super) star:     Option<Sym>,
	/// Those after `*`.
	pub(super) named:    Vec<(Sym, Option<Expr>)>,
	pub(super) stars:    Option<Sym>,
}

/// A statement and its line.
#[derive(Clone)]
pub(super) struct Stmt {
	pub(super) line: u32,
	pub(super) kind: Do,
}

/// The kinds of statement.
#[derive(Clone)]
pub(super) enum Do {
	Expr(Expr),
	/// Targets, value.
	Assign(Vec<Expr>, Expr),
	Augment(Expr, Binary, Expr),
	/// Target, the annotation's source, value.
	Annotate(Expr, String, Option<Expr>),
	If(Expr, Vec<Stmt>, Vec<Stmt>),
	While(Expr, Vec<Stmt>, Vec<Stmt>),
	For(Expr, Expr, Vec<Stmt>, Vec<Stmt>),
	/// Decorators, definition.
	Def(Vec<Expr>, Rc<Def>),
	Class(Rc<ClassDef>),
	Return(Option<Expr>),
	Break,
	Continue,
	Pass,
	/// The dotted name and what it is called here.
	Import(Vec<(String, Option<Sym>)>),
	From {
		module: String,
		level:  usize,
		/// Each name and what it is called here; none for `*`.
		names:  Vec<(Sym, Sym)>,
	},
	Raise(Option<Expr>, Option<Expr>),
	Try {
		body:     Vec<Stmt>,
		handlers: Vec<Handler>,
		or_else:  Vec<Stmt>,
		finally:  Vec<Stmt>,
	},
	With(Vec<(Expr, Option<Expr>)>, Vec<Stmt>),
	Global(Vec<Sym>),
	Nonlocal(Vec<Sym>),
	Assert(Expr, Option<Expr>),
	Del(Vec<Expr>),
}

/// An `except` clause.
#[derive(Clone)]
pub(super) struct Handler {
	pub(super) line: u32,
	pub(super) of:   Option<Expr>,
	pub(super) name: Option<Sym>,
	pub(super) body: Vec<Stmt>,
}

/// A class's definition.
pub(super) struct ClassDef {
	pub(super) name:       Sym,
	pub(super) decorators: Vec<Expr>,
	pub(super) args:       Vec<Arg>,
	pub(super) body:       Vec<Stmt>,
	pub(super) line:       u32,
}

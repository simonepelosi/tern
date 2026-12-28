//! The syntax tree into code for the machine in [`super::vm`].

use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use stencil_hash::{FixedState, HashSet};

use super::{
	ast::{
		Arg, Binary, Comp, Compare, Def, Do, Expr, Handler, Kind, Make, Params, Part, Stmt, Unary,
	},
	lex::Syntax,
	value::{Sym, Value, sym},
};

/// An instruction. "Pops" and "pushes" are of the frame's value stack.
#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
	Const(u32),
	Pop,
	Dup,
	/// Repeats the top two.
	Dup2,
	Swap,
	/// Moves the top below the two under it.
	Sink,
	LoadFast(u32),
	StoreFast(u32),
	DelFast(u32),
	LoadCell(u32),
	StoreCell(u32),
	DelCell(u32),
	LoadGlobal(Sym),
	StoreGlobal(Sym),
	DelGlobal(Sym),
	/// A class body's own name, then a global.
	LoadName(Sym),
	/// A class body's own name, then the enclosing function's variable.
	LoadNameOrCell(u32),
	StoreName(Sym),
	DelName(Sym),
	LoadAttr(Sym),
	/// Pops the object, then the value.
	StoreAttr(Sym),
	DelAttr(Sym),
	LoadIndex,
	/// Pops the index, the object, then the value.
	StoreIndex,
	DelIndex,
	Unary(Unary),
	Binary(Binary),
	InPlace(Binary),
	Compare(Compare),
	Jump(u32),
	JumpIfFalse(u32),
	JumpIfTrue(u32),
	JumpIfFalseOrPop(u32),
	JumpIfTrueOrPop(u32),
	Tuple(u32),
	List(u32),
	Set(u32),
	Dict(u32),
	Slice,
	Join(u32),
	/// Appends the top to the list this many values below it.
	ListAdd(u32),
	SetAdd(u32),
	DictAdd(u32),
	/// Pops an iterable into the list below it.
	ListExtend,
	/// Pops a mapping into the dict below it.
	DictUpdate,
	/// The same for a call's `**`: a repeated name is an error.
	DictMerge,
	ListToTuple,
	ListToSet,
	/// Pops the spec, then the value.
	Format(Option<char>),
	Unpack(u32),
	/// Unpacks so many before and after a starred target.
	UnpackStar(u16, u16),
	Iter,
	/// Pushes the iterator's next value, or pops it and jumps.
	For(u32),
	Call(u32),
	/// Calls with this many positional arguments, the last ones named by the
	/// code's keyword list of this number.
	CallNamed(u16, u32),
	/// Calls with a list and a dict.
	CallSpread,
	CallMethod(Sym, u16),
	/// Makes a function of the constant; pops its keyword defaults and
	/// defaults.
	Function(u32),
	/// Runs the constant as a class's body; pops keywords and bases.
	Class(u32),
	Super,
	Return,
	Yield,
	YieldFrom,
	Try(u32),
	EndTry,
	/// Pushes the exception being handled.
	Caught,
	/// Pops a class: whether the exception being handled is one.
	Catches,
	EndCatch,
	Reraise,
	/// Raises the top, from the value above it when `true`.
	Raise(bool),
	/// Raises an `AssertionError`, of the top when `true`.
	Assert(bool),
	Enter,
	Exit,
	/// Tells the context manager of the exception; whether to go on.
	ExitRaised,
	Import(u32),
	/// Pushes a name of the module on top.
	ImportName(Sym),
	ImportAll,
	/// Pops an annotation of the class body's name.
	Annotate(Sym),
}

/// The file code came from.
pub(super) struct Source {
	/// Its path as tracebacks show it.
	pub(super) name: Rc<str>,
	pub(super) text: Rc<str>,
	/// Part of the interpreter's own library: left out of tracebacks.
	pub(super) own:  bool,
}

/// A function's, a class body's or a module's code.
pub(super) struct Code {
	pub(super) name:      Rc<str>,
	pub(super) source:    Rc<Source>,
	pub(super) line:      u32,
	pub(super) ops:       Vec<Op>,
	/// Each instruction's line.
	pub(super) lines:     Vec<u32>,
	pub(super) consts:    Vec<Value>,
	/// The keyword names of its calls.
	pub(super) keywords:  Vec<Vec<Sym>>,
	/// Its variables, the parameters first.
	pub(super) locals:    Vec<Sym>,
	/// The variables it shares with functions in it, then those it takes
	/// from around it.
	pub(super) cells:     Vec<Sym>,
	/// How many of `cells` are its own.
	pub(super) own_cells: usize,
	/// The enclosing code's cells the others are.
	pub(super) captures:  Vec<u32>,
	/// Parameters that live in cells: local, cell.
	pub(super) boxed:     Vec<(u32, u32)>,
	pub(super) plain:     usize,
	pub(super) only_pos:  usize,
	pub(super) named:     usize,
	/// The keyword-only parameters with a default, in order.
	pub(super) defaulted: Vec<Sym>,
	pub(super) star:      bool,
	pub(super) stars:     bool,
	pub(super) generator: bool,
	pub(super) doc:       Option<Value>,
	/// A comprehension's: tracebacks show the code around it instead.
	pub(super) hidden:    bool,
	/// Its `def`'s lines, for `??`.
	pub(super) last_line: u32,
}

type Set = IndexSet<Sym, FixedState>;

/// The names a scope uses.
#[derive(Default)]
struct Scan {
	assigned:  Set,
	used:      HashSet<Sym>,
	/// Names scopes inside use and do not have.
	nested:    HashSet<Sym>,
	globals:   HashSet<Sym>,
	nonlocals: HashSet<Sym>,
	yields:    bool,
}

impl Scan {
	fn def(params: &Params, body: &[Stmt]) -> Self {
		let mut scan = Self::default();
		let plain = params
			.plain
			.iter()
			.chain(&params.named)
			.map(|(name, _)| *name);
		scan
			.assigned
			.extend(plain.chain(params.star).chain(params.stars));
		scan.stmts(body);
		scan
	}

	/// The names it takes from around it.
	fn free(self) -> impl Iterator<Item = Sym> {
		let Self { assigned, used, nested, globals, nonlocals, .. } = self;
		let outside: HashSet<Sym> = nonlocals.clone();
		used
			.into_iter()
			.chain(nested)
			.chain(nonlocals)
			.filter(move |name| {
				!globals.contains(name) && (outside.contains(name) || !assigned.contains(name))
			})
	}

	fn stmts(&mut self, body: &[Stmt]) {
		for stmt in body {
			self.stmt(stmt);
		}
	}

	fn params(&mut self, params: &Params) {
		for default in params
			.plain
			.iter()
			.chain(&params.named)
			.filter_map(|(_, d)| d.as_ref())
		{
			self.expr(default);
		}
	}

	fn stmt(&mut self, stmt: &Stmt) {
		match &stmt.kind {
			Do::Expr(value) => self.expr(value),
			Do::Assign(targets, value) => {
				self.expr(value);
				targets.iter().for_each(|target| self.target(target));
			},
			Do::Augment(target, _, value) => {
				self.expr(value);
				self.expr(target);
				self.target(target);
			},
			Do::Annotate(target, _, value) => {
				if let Some(value) = value {
					self.expr(value);
				}
				self.target(target);
			},
			Do::If(test, body, rest) | Do::While(test, body, rest) => {
				self.expr(test);
				self.stmts(body);
				self.stmts(rest);
			},
			Do::For(target, items, body, rest) => {
				self.expr(items);
				self.target(target);
				self.stmts(body);
				self.stmts(rest);
			},
			Do::Def(decorators, def) => {
				decorators.iter().for_each(|expr| self.expr(expr));
				self.params(&def.params);
				self.assigned.insert(def.name);
				self.nested.extend(Self::def(&def.params, &def.body).free());
			},
			Do::Class(class) => {
				class.decorators.iter().for_each(|expr| self.expr(expr));
				self.args(&class.args);
				self.assigned.insert(class.name);
				let mut scan = Self::default();
				scan.stmts(&class.body);
				self.nested.extend(
					scan
						.used
						.into_iter()
						.chain(scan.nested)
						.chain(scan.nonlocals)
						.filter(|name| *name != sym::CLASS && !scan.globals.contains(name)),
				);
			},
			Do::Return(value) => value.iter().for_each(|value| self.expr(value)),
			Do::Break | Do::Continue | Do::Pass => {},
			Do::Import(names) => {
				for (module, name) in names {
					let name = name.unwrap_or_else(|| first_name(module));
					self.assigned.insert(name);
				}
			},
			Do::From { names, .. } => self.assigned.extend(names.iter().map(|(_, here)| *here)),
			Do::Raise(what, from) => what.iter().chain(from).for_each(|value| self.expr(value)),
			Do::Try { body, handlers, or_else, finally } => {
				self.stmts(body);
				for handler in handlers {
					handler.of.iter().for_each(|of| self.expr(of));
					self.assigned.extend(handler.name);
					self.stmts(&handler.body);
				}
				self.stmts(or_else);
				self.stmts(finally);
			},
			Do::With(items, body) => {
				for (value, target) in items {
					self.expr(value);
					target.iter().for_each(|target| self.target(target));
				}
				self.stmts(body);
			},
			Do::Global(names) => self.globals.extend(names),
			Do::Nonlocal(names) => self.nonlocals.extend(names),
			Do::Assert(test, message) => {
				self.expr(test);
				message.iter().for_each(|message| self.expr(message));
			},
			Do::Del(targets) => targets.iter().for_each(|target| self.target(target)),
		}
	}

	fn target(&mut self, target: &Expr) {
		match &target.kind {
			Kind::Name(name) => {
				self.assigned.insert(*name);
			},
			Kind::Tuple(all) | Kind::List(all) => all.iter().for_each(|item| self.target(item)),
			Kind::Star(inner) => self.target(inner),
			_ => self.expr(target),
		}
	}

	fn args(&mut self, args: &[Arg]) {
		for arg in args {
			match arg {
				Arg::One(value) | Arg::Star(value) | Arg::Named(_, value) | Arg::Names(value) => {
					self.expr(value);
				},
			}
		}
	}

	fn parts(&mut self, parts: &[Part]) {
		for part in parts {
			if let Part::Field { value, spec, .. } = part {
				self.expr(value);
				self.parts(spec);
			}
		}
	}

	fn expr(&mut self, expr: &Expr) {
		match &expr.kind {
			Kind::Const(_) => {},
			Kind::Name(name) => {
				if &*name.text() == "super" {
					self.used.insert(sym::CLASS);
				}
				self.used.insert(*name);
			},
			Kind::Tuple(all) | Kind::List(all) | Kind::Set(all) | Kind::Logic { of: all, .. } => {
				all.iter().for_each(|item| self.expr(item));
			},
			Kind::Dict(pairs) => {
				for (key, value) in pairs {
					key.iter().for_each(|key| self.expr(key));
					self.expr(value);
				}
			},
			Kind::Unary(_, value) | Kind::Attr(value, _) | Kind::Star(value) => self.expr(value),
			Kind::Binary(_, left, right) | Kind::Index(left, right) => {
				self.expr(left);
				self.expr(right);
			},
			Kind::Compare(first, rest) => {
				self.expr(first);
				rest.iter().for_each(|(_, value)| self.expr(value));
			},
			Kind::If(parts) => parts.iter().for_each(|part| self.expr(part)),
			Kind::Lambda(def) => {
				self.params(&def.params);
				self.nested.extend(Self::def(&def.params, &def.body).free());
			},
			Kind::Comp(comp) => {
				let mut scan = Self::default();
				for (at, each) in comp.loops.iter().enumerate() {
					if at == 0 {
						self.expr(&each.items);
					} else {
						scan.expr(&each.items);
					}
					scan.target(&each.target);
				}
				let targets = std::mem::take(&mut scan.assigned);
				for test in comp.loops.iter().flat_map(|each| &each.tests) {
					scan.expr(test);
				}
				scan.expr(&comp.item);
				comp.value.iter().for_each(|value| scan.expr(value));
				// What `:=` sets belongs to the function around it.
				let outer = std::mem::replace(&mut scan.assigned, targets);
				self.nested.extend(&outer);
				self.assigned.extend(outer);
				self.nested.extend(scan.free());
			},
			Kind::Slice(parts) => parts.iter().flatten().for_each(|part| self.expr(part)),
			Kind::Call(function, args) => {
				self.expr(function);
				self.args(args);
			},
			Kind::Format(parts) => self.parts(parts),
			Kind::Walrus(name, value) | Kind::Capture(name, value) => {
				self.expr(value);
				self.assigned.insert(*name);
			},
			Kind::Yield(value) => {
				self.yields = true;
				value.iter().for_each(|value| self.expr(value));
			},
			Kind::YieldFrom(value) => {
				self.yields = true;
				self.expr(value);
			},
		}
	}
}

/// `a` of `a.b.c`.
fn first_name(module: &str) -> Sym {
	Sym::new(module.split('.').next().unwrap_or(module))
}

/// What kind of code a unit is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
	Module,
	Class,
	Function,
}

/// What a jump out of nested statements has to undo.
#[derive(Clone)]
enum Block {
	Loop { start: u32, iterates: bool, breaks: Vec<usize> },
	Try,
	Finally(Rc<[Stmt]>),
	Catch,
	With,
}

/// The code being written.
struct Unit {
	scope:     Scope,
	code:      Code,
	locals:    IndexMap<Sym, u32, FixedState>,
	cells:     IndexMap<Sym, u32, FixedState>,
	globals:   HashSet<Sym>,
	nonlocals: HashSet<Sym>,
	blocks:    Vec<Block>,
}

/// Where a name lives.
enum Place {
	Fast(u32),
	Cell(u32),
	Global,
	Name,
	NameOrCell(u32),
}

type C<T = ()> = Result<T, Syntax>;

/// Writes code.
struct Compiler {
	source: Rc<Source>,
	units:  Vec<Unit>,
	line:   u32,
}

/// The code of a module; it returns the value of a last expression.
pub(super) fn module(body: &[Stmt], source: Rc<Source>) -> C<Rc<Code>> {
	let mut compiler = Compiler { source, units: Vec::new(), line: 1 };
	compiler.begin(Scope::Module, "<module>", Scan::default(), 1);
	let doc = doc(body);
	let (last, rest) = match body.split_last() {
		Some((Stmt { kind: Do::Expr(value), .. }, rest)) => (Some(value), rest),
		_ => (None, body),
	};
	compiler.stmts(rest)?;
	match last {
		Some(value) => compiler.expr(value)?,
		None => compiler.constant(Value::None),
	}
	compiler.emit(Op::Return);
	let mut code = compiler.end();
	code.doc = doc;
	Ok(Rc::new(code))
}

/// The string a body starts with.
fn doc(body: &[Stmt]) -> Option<Value> {
	match body.first() {
		Some(Stmt {
			kind: Do::Expr(Expr { kind: Kind::Const(text @ Value::Str(_)), .. }), ..
		}) => Some(text.clone()),
		_ => None,
	}
}

/// The last line statements reach.
fn last_line(body: &[Stmt]) -> u32 {
	let Some(last) = body.last() else { return 0 };
	let inner = match &last.kind {
		Do::If(_, a, b) | Do::While(_, a, b) | Do::For(_, _, a, b) => last_line(a).max(last_line(b)),
		Do::Def(_, def) => last_line(&def.body),
		Do::Class(class) => last_line(&class.body),
		Do::With(_, body) => last_line(body),
		Do::Try { body, handlers, or_else, finally } => handlers
			.iter()
			.map(|handler| last_line(&handler.body))
			.chain([last_line(body), last_line(or_else), last_line(finally)])
			.max()
			.unwrap_or(0),
		_ => 0,
	};
	inner.max(last.line)
}

impl Compiler {
	fn unit(&mut self) -> &mut Unit {
		self.units.last_mut().expect("code is being written")
	}

	fn begin(&mut self, scope: Scope, name: &str, scan: Scan, line: u32) {
		let mut unit = Unit {
			scope,
			code: Code {
				name: Rc::from(name),
				source: Rc::clone(&self.source),
				line,
				ops: Vec::new(),
				lines: Vec::new(),
				consts: Vec::new(),
				keywords: Vec::new(),
				locals: Vec::new(),
				cells: Vec::new(),
				own_cells: 0,
				captures: Vec::new(),
				boxed: Vec::new(),
				plain: 0,
				only_pos: 0,
				named: 0,
				defaulted: Vec::new(),
				star: false,
				stars: false,
				generator: scan.yields,
				doc: None,
				hidden: false,
				last_line: line,
			},
			locals: IndexMap::default(),
			cells: IndexMap::default(),
			globals: scan.globals,
			nonlocals: scan.nonlocals,
			blocks: Vec::new(),
		};
		match scope {
			Scope::Module => {},
			Scope::Class => {
				if scan.nested.contains(&sym::CLASS) {
					unit.cells.insert(sym::CLASS, 0);
				}
			},
			Scope::Function => {
				for name in scan.assigned {
					if unit.globals.contains(&name) || unit.nonlocals.contains(&name) {
						continue;
					}
					let at = unit.locals.len() as u32;
					unit.locals.insert(name, at);
					if scan.nested.contains(&name) {
						let cell = unit.cells.len() as u32;
						unit.cells.insert(name, cell);
						unit.code.boxed.push((at, cell));
					}
				}
			},
		}
		unit.code.own_cells = unit.cells.len();
		self.units.push(unit);
	}

	fn end(&mut self) -> Code {
		let mut unit = self.units.pop().expect("code is being written");
		unit.code.locals = unit.locals.into_keys().collect();
		unit.code.cells = unit.cells.into_keys().collect();
		// Only parameters have a value to move into their cell.
		let params = unit.code.plain
			+ unit.code.named
			+ usize::from(unit.code.star)
			+ usize::from(unit.code.stars);
		unit
			.code
			.boxed
			.retain(|(local, _)| (*local as usize) < params);
		unit.code
	}

	fn emit(&mut self, op: Op) -> usize {
		let line = self.line;
		let code = &mut self.unit().code;
		code.ops.push(op);
		code.lines.push(line);
		code.ops.len() - 1
	}

	fn here(&mut self) -> u32 {
		self.unit().code.ops.len() as u32
	}

	/// Points the jump at `at` here.
	fn land(&mut self, at: usize) {
		let here = self.here();
		let op = &mut self.unit().code.ops[at];
		*op = match *op {
			Op::Jump(_) => Op::Jump(here),
			Op::JumpIfFalse(_) => Op::JumpIfFalse(here),
			Op::JumpIfTrue(_) => Op::JumpIfTrue(here),
			Op::JumpIfFalseOrPop(_) => Op::JumpIfFalseOrPop(here),
			Op::JumpIfTrueOrPop(_) => Op::JumpIfTrueOrPop(here),
			Op::For(_) => Op::For(here),
			Op::Try(_) => Op::Try(here),
			other => other,
		};
	}

	fn add_const(&mut self, value: Value) -> u32 {
		let consts = &mut self.unit().code.consts;
		consts.push(value);
		consts.len() as u32 - 1
	}

	fn constant(&mut self, value: Value) {
		let at = self.add_const(value);
		self.emit(Op::Const(at));
	}

	fn error<T>(&self, message: impl Into<String>) -> C<T> {
		Err(Syntax {
			kind:    "SyntaxError",
			message: message.into(),
			line:    self.line,
			col:     0,
			open:    false,
		})
	}

	// Names.

	/// The cell of unit `at` that is the enclosing functions' variable
	/// `name`.
	fn captured(&mut self, at: usize, name: Sym) -> Option<u32> {
		let outer = at.checked_sub(1)?;
		let unit = &self.units[outer];
		let from = match unit.scope {
			Scope::Module => return None,
			_ if unit.globals.contains(&name) => return None,
			Scope::Class if name != sym::CLASS => self.captured(outer, name)?,
			_ => match unit.cells.get(&name) {
				Some(&cell) => cell,
				None => self.captured(outer, name)?,
			},
		};
		let unit = &mut self.units[at];
		if let Some(&cell) = unit.cells.get(&name) {
			return Some(cell);
		}
		let cell = unit.cells.len() as u32;
		unit.cells.insert(name, cell);
		unit.code.captures.push(from);
		Some(cell)
	}

	fn place(&mut self, name: Sym) -> C<Place> {
		let at = self.units.len() - 1;
		let unit = &self.units[at];
		if unit.scope == Scope::Module || unit.globals.contains(&name) {
			return Ok(Place::Global);
		}
		if unit.nonlocals.contains(&name) {
			return match self.captured(at, name) {
				Some(cell) => Ok(Place::Cell(cell)),
				None => self.error(format!("no binding for nonlocal '{name}' found")),
			};
		}
		if unit.scope == Scope::Class {
			return Ok(match self.captured(at, name) {
				Some(cell) => Place::NameOrCell(cell),
				None => Place::Name,
			});
		}
		if let Some(&cell) = unit.cells.get(&name) {
			return Ok(Place::Cell(cell));
		}
		if let Some(&local) = unit.locals.get(&name) {
			return Ok(Place::Fast(local));
		}
		Ok(self.captured(at, name).map_or(Place::Global, Place::Cell))
	}

	fn load(&mut self, name: Sym) -> C {
		let op = match self.place(name)? {
			Place::Fast(at) => Op::LoadFast(at),
			Place::Cell(at) => Op::LoadCell(at),
			Place::Global => Op::LoadGlobal(name),
			Place::Name => Op::LoadName(name),
			Place::NameOrCell(at) => Op::LoadNameOrCell(at),
		};
		self.emit(op);
		Ok(())
	}

	fn store_name(&mut self, name: Sym) -> C {
		let op = match self.place(name)? {
			Place::Fast(at) => Op::StoreFast(at),
			Place::Cell(at) => Op::StoreCell(at),
			Place::Global => Op::StoreGlobal(name),
			Place::Name | Place::NameOrCell(_) => Op::StoreName(name),
		};
		self.emit(op);
		Ok(())
	}

	fn delete_name(&mut self, name: Sym) -> C {
		let op = match self.place(name)? {
			Place::Fast(at) => Op::DelFast(at),
			Place::Cell(at) => Op::DelCell(at),
			Place::Global => Op::DelGlobal(name),
			Place::Name | Place::NameOrCell(_) => Op::DelName(name),
		};
		self.emit(op);
		Ok(())
	}

	/// Pops the value on top into `target`.
	fn store(&mut self, target: &Expr) -> C {
		self.line = target.line;
		match &target.kind {
			Kind::Name(name) => self.store_name(*name)?,
			Kind::Attr(object, name) => {
				self.expr(object)?;
				self.emit(Op::StoreAttr(*name));
			},
			Kind::Index(object, index) => {
				self.expr(object)?;
				self.expr(index)?;
				self.emit(Op::StoreIndex);
			},
			Kind::Tuple(all) | Kind::List(all) => {
				let star = all
					.iter()
					.position(|item| matches!(item.kind, Kind::Star(_)));
				self.emit(match star {
					Some(at) => Op::UnpackStar(at as u16, (all.len() - at - 1) as u16),
					None => Op::Unpack(all.len() as u32),
				});
				for item in all {
					match &item.kind {
						Kind::Star(inner) => self.store(inner)?,
						_ => self.store(item)?,
					}
				}
			},
			_ => return self.error("cannot assign to expression"),
		}
		Ok(())
	}

	// Statements.

	fn stmts(&mut self, body: &[Stmt]) -> C {
		body.iter().try_for_each(|stmt| self.stmt(stmt))
	}

	fn stmt(&mut self, stmt: &Stmt) -> C {
		self.line = stmt.line;
		match &stmt.kind {
			Do::Expr(value) => {
				if !matches!(value.kind, Kind::Const(_)) {
					self.expr(value)?;
					self.emit(Op::Pop);
				}
			},
			Do::Assign(targets, value) => {
				self.expr(value)?;
				for (at, target) in targets.iter().enumerate() {
					if at + 1 < targets.len() {
						self.emit(Op::Dup);
					}
					self.store(target)?;
				}
			},
			Do::Augment(target, op, value) => self.augment(target, *op, value)?,
			Do::Annotate(target, annotation, value) => {
				if let Some(value) = value {
					self.expr(value)?;
					self.store(target)?;
				}
				if self.unit().scope == Scope::Class
					&& let Kind::Name(name) = target.kind
				{
					self.constant(Value::from(annotation.as_str()));
					self.emit(Op::Annotate(name));
				}
			},
			Do::If(test, body, rest) => {
				self.expr(test)?;
				let skip = self.emit(Op::JumpIfFalse(0));
				self.stmts(body)?;
				if rest.is_empty() {
					self.land(skip);
				} else {
					let end = self.emit(Op::Jump(0));
					self.land(skip);
					self.stmts(rest)?;
					self.land(end);
				}
			},
			Do::While(test, body, rest) => {
				let start = self.here();
				self.expr(test)?;
				let out = self.emit(Op::JumpIfFalse(0));
				self.loop_body(start, false, body)?;
				self.finish_loop(out, rest)?;
			},
			Do::For(target, items, body, rest) => {
				self.expr(items)?;
				self.emit(Op::Iter);
				let start = self.here();
				self.line = stmt.line;
				let out = self.emit(Op::For(0));
				self.store(target)?;
				self.loop_body(start, true, body)?;
				self.finish_loop(out, rest)?;
			},
			Do::Def(decorators, def) => {
				for decorator in decorators {
					self.expr(decorator)?;
				}
				self.function(def)?;
				for _ in decorators {
					self.emit(Op::Call(1));
				}
				self.store_name(def.name)?;
			},
			Do::Class(class) => {
				for decorator in &class.decorators {
					self.expr(decorator)?;
				}
				self.emit(Op::List(0));
				self.emit(Op::Dict(0));
				for arg in &class.args {
					match arg {
						Arg::One(value) => {
							self.emit(Op::Swap);
							self.expr(value)?;
							self.emit(Op::ListAdd(0));
							self.emit(Op::Swap);
						},
						Arg::Star(value) => {
							self.emit(Op::Swap);
							self.expr(value)?;
							self.emit(Op::ListExtend);
							self.emit(Op::Swap);
						},
						Arg::Named(name, value) => {
							self.constant(Value::from(&*name.text()));
							self.expr(value)?;
							self.emit(Op::DictAdd(0));
						},
						Arg::Names(value) => {
							self.expr(value)?;
							self.emit(Op::DictMerge);
						},
					}
				}
				let mut scan = Scan::default();
				scan.stmts(&class.body);
				self.begin(Scope::Class, &class.name.text(), scan, class.line);
				if let Some(doc) = doc(&class.body) {
					self.constant(doc);
					self.emit(Op::StoreName(sym::DOC));
				}
				self.stmts(&class.body)?;
				self.constant(Value::None);
				self.emit(Op::Return);
				let code = self.end();
				let at = self.add_const(Value::Code(Rc::new(code)));
				self.line = class.line;
				self.emit(Op::Class(at));
				for _ in &class.decorators {
					self.emit(Op::Call(1));
				}
				self.store_name(class.name)?;
			},
			Do::Return(value) => {
				if self.unit().scope != Scope::Function {
					return self.error("'return' outside function");
				}
				match value {
					Some(value) => self.expr(value)?,
					None => self.constant(Value::None),
				}
				self.leave(0)?;
				self.emit(Op::Return);
			},
			Do::Break | Do::Continue => {
				let stop = matches!(stmt.kind, Do::Break);
				let Some(at) = self
					.unit()
					.blocks
					.iter()
					.rposition(|block| matches!(block, Block::Loop { .. }))
				else {
					return self.error(if stop {
						"'break' outside loop"
					} else {
						"'continue' not properly in loop"
					});
				};
				self.leave(at + 1)?;
				let Block::Loop { start, iterates, .. } = self.unit().blocks[at] else {
					return Ok(());
				};
				if stop {
					if iterates {
						self.emit(Op::Pop);
					}
					let jump = self.emit(Op::Jump(0));
					if let Block::Loop { breaks, .. } = &mut self.unit().blocks[at] {
						breaks.push(jump);
					}
				} else {
					self.emit(Op::Jump(start));
				}
			},
			Do::Pass => {},
			Do::Import(names) => {
				for (module, name) in names {
					let at = self.add_const(Value::from(module.as_str()));
					self.emit(Op::Import(at));
					// `import a.b as c` names the inner module, `import a.b` the
					// outer one.
					if name.is_some() {
						for part in module.split('.').skip(1) {
							self.emit(Op::LoadAttr(Sym::new(part)));
						}
					}
					self.store_name(name.unwrap_or_else(|| first_name(module)))?;
				}
			},
			Do::From { module, level, names } => {
				let path = format!("{}{module}", ".".repeat(*level));
				let at = self.add_const(Value::from(path));
				self.emit(Op::Import(at));
				for part in module.split('.').skip(1) {
					self.emit(Op::LoadAttr(Sym::new(part)));
				}
				if names.is_empty() {
					self.emit(Op::ImportAll);
				} else {
					for (name, here) in names {
						self.emit(Op::ImportName(*name));
						self.store_name(*here)?;
					}
					self.emit(Op::Pop);
				}
			},
			Do::Raise(what, from) => match what {
				None => {
					self.emit(Op::Reraise);
				},
				Some(what) => {
					self.expr(what)?;
					if let Some(from) = from {
						self.expr(from)?;
					}
					self.line = stmt.line;
					self.emit(Op::Raise(from.is_some()));
				},
			},
			Do::Try { body, handlers, or_else, finally } => {
				if finally.is_empty() {
					self.try_except(body, handlers, or_else)?;
				} else {
					let last: Rc<[Stmt]> = finally.clone().into();
					let handler = self.emit(Op::Try(0));
					self.unit().blocks.push(Block::Finally(Rc::clone(&last)));
					if handlers.is_empty() {
						self.stmts(body)?;
					} else {
						self.try_except(body, handlers, or_else)?;
					}
					self.unit().blocks.pop();
					self.emit(Op::EndTry);
					self.stmts(&last)?;
					let end = self.emit(Op::Jump(0));
					self.land(handler);
					self.unit().blocks.push(Block::Catch);
					self.stmts(&last)?;
					self.unit().blocks.pop();
					self.emit(Op::Reraise);
					self.land(end);
				}
			},
			Do::With(items, body) => self.with(items, body)?,
			Do::Global(names) => {
				if self.unit().scope == Scope::Function
					&& let Some(name) = names
						.iter()
						.find(|n| self.units.last().is_some_and(|u| u.locals.contains_key(*n)))
				{
					return self.error(format!("name '{name}' is parameter and global"));
				}
			},
			Do::Nonlocal(_) => {
				if self.unit().scope == Scope::Module {
					return self.error("nonlocal declaration not allowed at module level");
				}
			},
			Do::Assert(test, message) => {
				self.expr(test)?;
				let fine = self.emit(Op::JumpIfTrue(0));
				if let Some(message) = message {
					self.expr(message)?;
				}
				self.line = stmt.line;
				self.emit(Op::Assert(message.is_some()));
				self.land(fine);
			},
			Do::Del(targets) => {
				for target in targets {
					match &target.kind {
						Kind::Name(name) => self.delete_name(*name)?,
						Kind::Attr(object, name) => {
							self.expr(object)?;
							self.emit(Op::DelAttr(*name));
						},
						Kind::Index(object, index) => {
							self.expr(object)?;
							self.expr(index)?;
							self.emit(Op::DelIndex);
						},
						_ => return self.error("cannot delete expression"),
					}
				}
			},
		}
		Ok(())
	}

	fn augment(&mut self, target: &Expr, op: Binary, value: &Expr) -> C {
		match &target.kind {
			Kind::Name(name) => {
				self.load(*name)?;
				self.expr(value)?;
				self.emit(Op::InPlace(op));
				self.store_name(*name)?;
			},
			Kind::Attr(object, name) => {
				self.expr(object)?;
				self.emit(Op::Dup);
				self.emit(Op::LoadAttr(*name));
				self.expr(value)?;
				self.emit(Op::InPlace(op));
				self.emit(Op::Swap);
				self.emit(Op::StoreAttr(*name));
			},
			Kind::Index(object, index) => {
				self.expr(object)?;
				self.expr(index)?;
				self.emit(Op::Dup2);
				self.emit(Op::LoadIndex);
				self.expr(value)?;
				self.emit(Op::InPlace(op));
				self.emit(Op::Sink);
				self.emit(Op::StoreIndex);
			},
			_ => return self.error("illegal expression for augmented assignment"),
		}
		Ok(())
	}

	fn loop_body(&mut self, start: u32, iterates: bool, body: &[Stmt]) -> C {
		self
			.unit()
			.blocks
			.push(Block::Loop { start, iterates, breaks: Vec::new() });
		self.stmts(body)?;
		self.emit(Op::Jump(start));
		Ok(())
	}

	/// Ends the loop `out` jumps from, with its `else`.
	fn finish_loop(&mut self, out: usize, rest: &[Stmt]) -> C {
		let block = self.unit().blocks.pop();
		self.land(out);
		self.stmts(rest)?;
		if let Some(Block::Loop { breaks, .. }) = block {
			for at in breaks {
				self.land(at);
			}
		}
		Ok(())
	}

	/// Undoes the blocks from `keep` up, before a jump out of them.
	fn leave(&mut self, keep: usize) -> C {
		let blocks = self.unit().blocks.clone();
		for at in (keep..blocks.len()).rev() {
			match &blocks[at] {
				Block::Loop { .. } => {},
				Block::Try => {
					self.emit(Op::EndTry);
				},
				Block::Catch => {
					self.emit(Op::EndCatch);
				},
				Block::With => {
					self.emit(Op::EndTry);
					self.emit(Op::Exit);
				},
				Block::Finally(body) => {
					self.emit(Op::EndTry);
					self.unit().blocks.truncate(at);
					self.stmts(body)?;
				},
			}
		}
		// A loop inside a `finally` left its breaks where they were.
		self.unit().blocks = blocks;
		Ok(())
	}

	fn try_except(&mut self, body: &[Stmt], handlers: &[Handler], or_else: &[Stmt]) -> C {
		let handler = self.emit(Op::Try(0));
		self.unit().blocks.push(Block::Try);
		self.stmts(body)?;
		self.unit().blocks.pop();
		self.emit(Op::EndTry);
		self.stmts(or_else)?;
		let mut ends = vec![self.emit(Op::Jump(0))];
		self.land(handler);
		self.unit().blocks.push(Block::Catch);
		for handler in handlers {
			self.line = handler.line;
			let next = match &handler.of {
				Some(of) => {
					self.expr(of)?;
					self.emit(Op::Catches);
					Some(self.emit(Op::JumpIfFalse(0)))
				},
				None => None,
			};
			if let Some(name) = handler.name {
				self.emit(Op::Caught);
				self.store_name(name)?;
			}
			self.stmts(&handler.body)?;
			if let Some(name) = handler.name {
				self.constant(Value::None);
				self.store_name(name)?;
				self.delete_name(name)?;
			}
			self.emit(Op::EndCatch);
			ends.push(self.emit(Op::Jump(0)));
			if let Some(next) = next {
				self.land(next);
			}
		}
		self.unit().blocks.pop();
		self.emit(Op::Reraise);
		for end in ends {
			self.land(end);
		}
		Ok(())
	}

	fn with(&mut self, items: &[(Expr, Option<Expr>)], body: &[Stmt]) -> C {
		let Some(((value, target), rest)) = items.split_first() else {
			return self.stmts(body);
		};
		let line = value.line;
		self.expr(value)?;
		self.emit(Op::Enter);
		let handler = self.emit(Op::Try(0));
		self.unit().blocks.push(Block::With);
		match target {
			Some(target) => self.store(target)?,
			None => {
				self.emit(Op::Pop);
			},
		}
		self.with(rest, body)?;
		self.unit().blocks.pop();
		self.line = line;
		self.emit(Op::EndTry);
		self.emit(Op::Exit);
		let end = self.emit(Op::Jump(0));
		self.land(handler);
		self.emit(Op::ExitRaised);
		let go_on = self.emit(Op::JumpIfTrue(0));
		self.emit(Op::Reraise);
		self.land(go_on);
		self.emit(Op::EndCatch);
		self.land(end);
		Ok(())
	}

	/// Pushes the function `def` makes.
	fn function(&mut self, def: &Def) -> C {
		let params = &def.params;
		let line = self.line;
		let mut count = 0;
		for default in params
			.plain
			.iter()
			.filter_map(|(_, default)| default.as_ref())
		{
			self.expr(default)?;
			count += 1;
		}
		self.emit(Op::Tuple(count));
		let mut count = 0;
		for default in params
			.named
			.iter()
			.filter_map(|(_, default)| default.as_ref())
		{
			self.expr(default)?;
			count += 1;
		}
		self.emit(Op::Tuple(count));
		let scan = Scan::def(params, &def.body);
		self.begin(Scope::Function, &def.name.text(), scan, def.line);
		let code = &mut self.unit().code;
		code.plain = params.plain.len();
		code.only_pos = params.only_pos;
		code.named = params.named.len();
		code.defaulted = params
			.named
			.iter()
			.filter(|(_, default)| default.is_some())
			.map(|(name, _)| *name)
			.collect();
		code.star = params.star.is_some();
		code.stars = params.stars.is_some();
		code.doc = doc(&def.body);
		code.last_line = last_line(&def.body);
		self.stmts(&def.body)?;
		self.constant(Value::None);
		self.emit(Op::Return);
		self.line = line;
		let code = self.end();
		let at = self.add_const(Value::Code(Rc::new(code)));
		self.emit(Op::Function(at));
		Ok(())
	}

	// Expressions.

	fn exprs(&mut self, all: &[Expr]) -> C {
		all.iter().try_for_each(|item| self.expr(item))
	}

	/// Pushes a list of `all`, spreading the starred ones.
	fn spread(&mut self, all: &[Expr]) -> C {
		self.emit(Op::List(0));
		for item in all {
			if let Kind::Star(inner) = &item.kind {
				self.expr(inner)?;
				self.emit(Op::ListExtend);
			} else {
				self.expr(item)?;
				self.emit(Op::ListAdd(0));
			}
		}
		Ok(())
	}

	fn expr(&mut self, expr: &Expr) -> C {
		self.line = expr.line;
		match &expr.kind {
			Kind::Const(value) => self.constant(value.clone()),
			Kind::Name(name) => self.load(*name)?,
			Kind::Tuple(all) | Kind::List(all) | Kind::Set(all) => {
				let starred = all.iter().any(|item| matches!(item.kind, Kind::Star(_)));
				if starred {
					self.spread(all)?;
				} else {
					self.exprs(all)?;
				}
				let count = all.len() as u32;
				match (&expr.kind, starred) {
					(Kind::Tuple(_), true) => {
						self.emit(Op::ListToTuple);
					},
					(Kind::Set(_), true) => {
						self.emit(Op::ListToSet);
					},
					(_, true) => {},
					(Kind::Tuple(_), false) => {
						self.emit(Op::Tuple(count));
					},
					(Kind::Set(_), false) => {
						self.emit(Op::Set(count));
					},
					(_, false) => {
						self.emit(Op::List(count));
					},
				}
			},
			Kind::Dict(pairs) => {
				if pairs.iter().all(|(key, _)| key.is_some()) {
					for (key, value) in pairs {
						if let Some(key) = key {
							self.expr(key)?;
						}
						self.expr(value)?;
					}
					self.emit(Op::Dict(pairs.len() as u32));
				} else {
					self.emit(Op::Dict(0));
					for (key, value) in pairs {
						if let Some(key) = key {
							self.expr(key)?;
							self.expr(value)?;
							self.emit(Op::DictAdd(0));
						} else {
							self.expr(value)?;
							self.emit(Op::DictUpdate);
						}
					}
				}
			},
			Kind::Unary(op, value) => {
				self.expr(value)?;
				self.emit(Op::Unary(*op));
			},
			Kind::Binary(op, left, right) => {
				self.expr(left)?;
				self.expr(right)?;
				self.line = expr.line;
				self.emit(Op::Binary(*op));
			},
			Kind::Logic { and, of } => {
				let mut jumps = Vec::new();
				for (at, item) in of.iter().enumerate() {
					self.expr(item)?;
					if at + 1 < of.len() {
						jumps.push(self.emit(if *and {
							Op::JumpIfFalseOrPop(0)
						} else {
							Op::JumpIfTrueOrPop(0)
						}));
					}
				}
				for jump in jumps {
					self.land(jump);
				}
			},
			Kind::Compare(first, rest) => {
				self.expr(first)?;
				let mut jumps = Vec::new();
				for (at, (compare, value)) in rest.iter().enumerate() {
					self.expr(value)?;
					self.line = expr.line;
					if at + 1 < rest.len() {
						self.emit(Op::Dup);
						self.emit(Op::Sink);
						self.emit(Op::Compare(*compare));
						jumps.push(self.emit(Op::JumpIfFalseOrPop(0)));
					} else {
						self.emit(Op::Compare(*compare));
					}
				}
				if !jumps.is_empty() {
					let end = self.emit(Op::Jump(0));
					for jump in jumps {
						self.land(jump);
					}
					self.emit(Op::Swap);
					self.emit(Op::Pop);
					self.land(end);
				}
			},
			Kind::If(parts) => {
				let [test, yes, no] = &**parts;
				self.expr(test)?;
				let skip = self.emit(Op::JumpIfFalse(0));
				self.expr(yes)?;
				let end = self.emit(Op::Jump(0));
				self.land(skip);
				self.expr(no)?;
				self.land(end);
			},
			Kind::Lambda(def) => self.function(def)?,
			Kind::Comp(comp) => self.comprehension(comp)?,
			Kind::Attr(object, name) => {
				self.expr(object)?;
				self.line = expr.line;
				self.emit(Op::LoadAttr(*name));
			},
			Kind::Index(object, index) => {
				self.expr(object)?;
				self.expr(index)?;
				self.line = expr.line;
				self.emit(Op::LoadIndex);
			},
			Kind::Slice(parts) => {
				for part in &**parts {
					match part {
						Some(part) => self.expr(part)?,
						None => self.constant(Value::None),
					}
				}
				self.emit(Op::Slice);
			},
			Kind::Call(function, args) => self.call(expr.line, function, args)?,
			Kind::Star(_) => return self.error("can't use starred expression here"),
			Kind::Format(parts) => self.format(parts)?,
			Kind::Walrus(name, value) => {
				self.expr(value)?;
				self.emit(Op::Dup);
				self.store_name(*name)?;
			},
			Kind::Capture(name, value) => {
				self.expr(value)?;
				self.store_name(*name)?;
				self.constant(Value::Bool(true));
			},
			Kind::Yield(value) => {
				self.in_function("'yield' outside function")?;
				match value {
					Some(value) => self.expr(value)?,
					None => self.constant(Value::None),
				}
				self.emit(Op::Yield);
			},
			Kind::YieldFrom(value) => {
				self.in_function("'yield from' outside function")?;
				self.expr(value)?;
				self.emit(Op::Iter);
				self.constant(Value::None);
				self.emit(Op::YieldFrom);
			},
		}
		Ok(())
	}

	fn in_function(&mut self, message: &str) -> C {
		if self.unit().scope == Scope::Function {
			Ok(())
		} else {
			self.error(message)
		}
	}

	fn format(&mut self, parts: &[Part]) -> C {
		for part in parts {
			match part {
				Part::Text(text) => self.constant(Value::from(text.as_str())),
				Part::Field { value, conversion, spec } => {
					self.expr(value)?;
					self.format(spec)?;
					self.emit(Op::Format(*conversion));
				},
			}
		}
		self.emit(Op::Join(parts.len() as u32));
		Ok(())
	}

	fn call(&mut self, line: u32, function: &Expr, args: &[Arg]) -> C {
		if let Kind::Name(name) = function.kind
			&& args.is_empty()
			&& &*name.text() == "super"
			&& self.unit().scope == Scope::Function
		{
			let at = self.units.len() - 1;
			if let Some(cell) = self.captured(at, sym::CLASS)
				&& let Some(&first) = self.unit().locals.get_index(0).map(|(name, _)| name)
			{
				self.emit(Op::LoadCell(cell));
				self.load(first)?;
				self.emit(Op::Super);
				return Ok(());
			}
		}
		let simple = args
			.iter()
			.all(|arg| matches!(arg, Arg::One(_) | Arg::Named(..)));
		if !simple || args.len() > 200 {
			self.expr(function)?;
			self.emit(Op::List(0));
			for arg in args {
				match arg {
					Arg::One(value) => {
						self.expr(value)?;
						self.emit(Op::ListAdd(0));
					},
					Arg::Star(value) => {
						self.expr(value)?;
						self.emit(Op::ListExtend);
					},
					_ => {},
				}
			}
			self.emit(Op::Dict(0));
			for arg in args {
				match arg {
					Arg::Named(name, value) => {
						self.constant(Value::from(&*name.text()));
						self.expr(value)?;
						self.emit(Op::DictAdd(0));
					},
					Arg::Names(value) => {
						self.expr(value)?;
						self.emit(Op::DictMerge);
					},
					_ => {},
				}
			}
			self.line = line;
			self.emit(Op::CallSpread);
			return Ok(());
		}
		let names: Vec<Sym> = args
			.iter()
			.filter_map(|arg| match arg {
				Arg::Named(name, _) => Some(*name),
				_ => None,
			})
			.collect();
		if let (Kind::Attr(object, method), true) = (&function.kind, names.is_empty()) {
			self.expr(object)?;
			self.values(args)?;
			self.line = line;
			self.emit(Op::CallMethod(*method, args.len() as u16));
			return Ok(());
		}
		self.expr(function)?;
		self.values(args)?;
		self.line = line;
		if names.is_empty() {
			self.emit(Op::Call(args.len() as u32));
		} else {
			for (at, name) in names.iter().enumerate() {
				if names[..at].contains(name) {
					return self.error(format!("keyword argument repeated: {name}"));
				}
			}
			let keywords = &mut self.unit().code.keywords;
			keywords.push(names);
			let at = keywords.len() as u32 - 1;
			self.emit(Op::CallNamed(args.len() as u16, at));
		}
		Ok(())
	}

	fn values(&mut self, args: &[Arg]) -> C {
		args.iter().try_for_each(|arg| match arg {
			Arg::One(value) | Arg::Named(_, value) => self.expr(value),
			_ => Ok(()),
		})
	}

	fn comprehension(&mut self, comp: &Comp) -> C {
		let line = self.line;
		let items = Sym::new(".0");
		self.emit(Op::Tuple(0));
		self.emit(Op::Tuple(0));
		// The names it has, as a function whose parameter is the first
		// iterable.
		let mut scan = Scan::default();
		scan.assigned.insert(items);
		for (at, each) in comp.loops.iter().enumerate() {
			if at > 0 {
				scan.expr(&each.items);
			}
			scan.target(&each.target);
		}
		let own = scan.assigned.clone();
		for test in comp.loops.iter().flat_map(|each| &each.tests) {
			scan.expr(test);
		}
		scan.expr(&comp.item);
		comp.value.iter().for_each(|value| scan.expr(value));
		scan.assigned = own;
		scan.yields = comp.make == Make::Generator;
		let name = if comp.make == Make::Generator {
			"<genexpr>"
		} else {
			"<comprehension>"
		};
		self.begin(Scope::Function, name, scan, line);
		let code = &mut self.unit().code;
		code.plain = 1;
		code.hidden = comp.make != Make::Generator;
		match comp.make {
			Make::List => {
				self.emit(Op::List(0));
			},
			Make::Set => {
				self.emit(Op::Set(0));
			},
			Make::Dict => {
				self.emit(Op::Dict(0));
			},
			Make::Generator => {},
		}
		self.loops(comp, 0)?;
		if comp.make == Make::Generator {
			self.constant(Value::None);
		}
		self.emit(Op::Return);
		self.line = line;
		let code = self.end();
		let at = self.add_const(Value::Code(Rc::new(code)));
		self.emit(Op::Function(at));
		self.expr(&comp.loops[0].items)?;
		self.line = line;
		self.emit(Op::Iter);
		self.emit(Op::Call(1));
		Ok(())
	}

	fn loops(&mut self, comp: &Comp, at: usize) -> C {
		let Some(each) = comp.loops.get(at) else {
			self.expr(&comp.item)?;
			let depth = comp.loops.len() as u32;
			match comp.make {
				Make::List => {
					self.emit(Op::ListAdd(depth));
				},
				Make::Set => {
					self.emit(Op::SetAdd(depth));
				},
				Make::Dict => {
					if let Some(value) = &comp.value {
						self.expr(value)?;
					}
					self.emit(Op::DictAdd(depth));
				},
				Make::Generator => {
					self.emit(Op::Yield);
					self.emit(Op::Pop);
				},
			}
			return Ok(());
		};
		if at == 0 {
			self.emit(Op::LoadFast(0));
		} else {
			self.expr(&each.items)?;
			self.emit(Op::Iter);
		}
		let start = self.here();
		let out = self.emit(Op::For(0));
		self.store(&each.target)?;
		for test in &each.tests {
			self.expr(test)?;
			self.emit(Op::JumpIfFalse(start));
		}
		self.loops(comp, at + 1)?;
		self.emit(Op::Jump(start));
		self.land(out);
		Ok(())
	}
}

//! The machine that runs compiled Python: frames, calls, attributes,
//! iteration, classes and imports.

use std::{
	cell::{Cell, RefCell},
	path::PathBuf,
	rc::Rc,
	time::Duration,
};

use super::{
	Host,
	ast::Compare,
	compile::{Code, Op, Source},
	files, modules,
	random::Twister,
	types::{self, raise, type_error},
	value::{
		Class, Dict, Exc, Function, Generator, Globals, Instance, Iter, Module, Names, Part, R,
		Shared, Sym, Ty, Value, sym,
	},
};

/// How deep Python calls may nest.
const MAX_CALLS: usize = 1000;
/// How much of the thread's stack calls through Rust may use.
const MAX_STACK: usize = 900 << 10;
/// How many loops and calls pass between looks at the host.
const POLL: u64 = 4096;
/// The most items one list, or bytes one string, may be made with at once.
pub(super) const MAX_SIZE: usize = 50_000_000;

/// What a call hands a function.
#[derive(Default)]
pub(super) struct Args {
	/// The function's name, for its errors.
	pub(super) name: &'static str,
	pub(super) pos:  Vec<Value>,
	pub(super) kw:   Vec<(Sym, Value)>,
}

impl Args {
	/// Positional arguments alone.
	pub(super) fn of(pos: Vec<Value>) -> Self {
		Self { name: "", pos, kw: Vec::new() }
	}

	/// The arguments as parameters `names`, the first `required` of them
	/// needed.
	pub(super) fn bind<const N: usize>(
		self,
		names: [&str; N],
		required: usize,
	) -> R<[Option<Value>; N]> {
		let Self { name, pos, kw } = self;
		if pos.len() > N {
			let (few, s) = (if required < N { "at most" } else { "exactly" }, plural(N));
			return Err(type_error(format!(
				"{name}() takes {few} {N} argument{s} ({} given)",
				pos.len()
			)));
		}
		let mut out = [const { None }; N];
		for (slot, value) in out.iter_mut().zip(pos) {
			*slot = Some(value);
		}
		for (key, value) in kw {
			let text = key.text();
			let Some(at) = names.iter().position(|n| *n == &*text) else {
				return Err(type_error(format!("{name}() got an unexpected keyword argument '{key}'")));
			};
			if out[at].replace(value).is_some() {
				return Err(type_error(format!("{name}() got multiple values for argument '{key}'")));
			}
		}
		if let Some(at) = out[..required].iter().position(Option::is_none) {
			return Err(type_error(format!(
				"{name}() missing required argument '{}' (pos {})",
				names[at].trim_start_matches('_'),
				at + 1
			)));
		}
		Ok(out)
	}

	/// All its arguments, each needed, none named.
	pub(super) fn exactly<const N: usize>(self) -> R<[Value; N]> {
		if let Some((key, _)) = self.kw.first() {
			return Err(type_error(format!(
				"{}() takes no keyword arguments, not '{key}'",
				self.name
			)));
		}
		let given = self.pos.len();
		self.pos.try_into().map_err(|_| {
			let count = if N == 1 {
				String::from("one")
			} else {
				N.to_string()
			};
			type_error(format!(
				"{}() takes exactly {count} argument{} ({given} given)",
				self.name,
				plural(N)
			))
		})
	}

	/// The receiver, taken out.
	pub(super) fn this(&mut self) -> R<Value> {
		if self.pos.is_empty() {
			return Err(type_error(format!("unbound method {}() needs an argument", self.name)));
		}
		Ok(self.pos.remove(0))
	}
}

/// `s` unless `count` is one.
pub(super) const fn plural(count: usize) -> &'static str {
	if count == 1 { "" } else { "s" }
}

/// A `try` around what runs.
struct Guard {
	handler:  u32,
	stack:    usize,
	handling: usize,
	withs:    usize,
}

/// What becomes of a frame's value.
enum After {
	Push,
	/// It was `__init__`: the new object goes on instead.
	Object(Value),
	/// It was a class's body: the class goes on instead.
	Class(Box<(Vec<Value>, Vec<(Sym, Value)>)>),
}

/// A call that runs.
pub(super) struct Frame {
	code:     Rc<Code>,
	at:       usize,
	stack:    Vec<Value>,
	locals:   Vec<Option<Value>>,
	cells:    Vec<Shared>,
	guards:   Vec<Guard>,
	/// The exceptions its handlers handle, innermost last.
	handling: Vec<Exc>,
	/// The exits of the `with` blocks it is in.
	withs:    Vec<Value>,
	globals:  Globals,
	/// A class body's names.
	names:    Option<Globals>,
	after:    After,
}

impl Frame {
	fn new(code: Rc<Code>, globals: Globals) -> Self {
		Self {
			at: 0,
			stack: Vec::with_capacity(8),
			locals: vec![None; code.locals.len()],
			cells: (0..code.own_cells).map(|_| Shared::default()).collect(),
			guards: Vec::new(),
			handling: Vec::new(),
			withs: Vec::new(),
			globals,
			names: None,
			after: After::Push,
			code,
		}
	}

	fn line(&self) -> u32 {
		self
			.code
			.lines
			.get(self.at.saturating_sub(1))
			.copied()
			.unwrap_or(self.code.line)
	}

	fn pop(&mut self) -> Value {
		self.stack.pop().unwrap_or(Value::None)
	}

	fn push(&mut self, value: Value) {
		self.stack.push(value);
	}

	fn top(&self, below: usize) -> Value {
		self
			.stack
			.len()
			.checked_sub(below + 1)
			.map_or(Value::None, |at| self.stack[at].clone())
	}

	fn take(&mut self, count: usize) -> Vec<Value> {
		self.stack.split_off(self.stack.len().saturating_sub(count))
	}

	/// Goes on at the innermost handler of `error`; `Err` when there is none.
	fn catch(&mut self, error: Exc) -> Result<(), Exc> {
		let Some(guard) = self.guards.pop() else {
			return Err(error);
		};
		self.stack.truncate(guard.stack);
		self.handling.truncate(guard.handling);
		self.withs.truncate(guard.withs);
		self.handling.push(error);
		self.at = guard.handler as usize;
		Ok(())
	}
}

/// What a frame did.
enum Flow {
	Call(Box<Frame>),
	Return(Value),
	Yield(Value),
}

/// What a call came to at once.
enum Begun {
	Value(Value),
	Frame(Box<Frame>),
}

/// What a run frame ended with.
enum End {
	Return(Value),
	Yield(Value, Box<Frame>),
}

/// What an interpreter keeps between runs.
pub(super) struct State {
	/// The main module's variables.
	pub(super) globals:  Globals,
	pub(super) builtins: Names,
	/// The modules imported so far.
	pub(super) modules:  Names,
	pub(super) cwd:      PathBuf,
	/// The directory nothing leaves.
	pub(super) home:     PathBuf,
	/// The module's own generator, then those of `random.Random()`.
	pub(super) random:   Vec<Twister>,
	/// Where the program's own modules are.
	pub(super) path:     PathBuf,
	/// `sys.argv`.
	pub(super) argv:     Vec<String>,
	/// Loops and calls one run may take.
	pub(super) limit:    u64,
}

/// A run.
pub(super) struct Vm<'a> {
	pub(super) state: &'a mut State,
	pub(super) host:  &'a mut dyn Host,
	calls:            usize,
	ticks:            u64,
	/// Looks at the host in a row that said to stop.
	stops:            u32,
	/// No handler may keep it going any more.
	pub(super) fatal: bool,
	/// Where the stack was when the run began.
	base:             usize,
	/// What the last generator that ended returned.
	returned:         Value,
	/// The containers being shown, for one inside itself.
	pub(super) shown: Vec<usize>,
}

impl<'a> Vm<'a> {
	/// A run over `state` for `host`.
	pub(super) fn new(state: &'a mut State, host: &'a mut dyn Host) -> Self {
		let here = 0u8;
		Self {
			state,
			host,
			calls: 0,
			ticks: 0,
			stops: 0,
			fatal: false,
			base: std::ptr::from_ref(&here).addr(),
			returned: Value::None,
			shown: Vec::new(),
		}
	}

	/// Counts a loop or call; every [`POLL`] asks the host whether to go on.
	pub(super) fn tick(&mut self) -> R<()> {
		self.ticks += 1;
		if self.ticks.is_multiple_of(POLL) {
			return self.pause(Duration::ZERO);
		}
		Ok(())
	}

	/// Spends `time`.
	pub(super) fn pause(&mut self, time: Duration) -> R<()> {
		if self.ticks > self.state.limit {
			self.fatal = true;
			return Err(raise(
				"TimeoutError",
				"stopped: this program ran for too long for the demo computer",
			));
		}
		if self.host.pause(time) {
			self.stops = 0;
			return Ok(());
		}
		self.stops += 1;
		// A program that swallows the interrupt does not outlive its terminal.
		self.fatal |= self.stops > 2;
		Err(raise("KeyboardInterrupt", ""))
	}

	/// Refuses to make something of `size` items or bytes.
	pub(super) fn room(size: usize) -> R<()> {
		if size > MAX_SIZE {
			Err(raise("MemoryError", ""))
		} else {
			Ok(())
		}
	}

	// Running.

	/// Runs a module's code with `globals`.
	pub(super) fn module(&mut self, code: Rc<Code>, globals: Globals) -> R<Value> {
		self.run(Box::new(Frame::new(code, globals)))
	}

	fn run(&mut self, frame: Box<Frame>) -> R<Value> {
		match self.drive(frame)? {
			End::Return(value) => Ok(value),
			End::Yield(value, _) => Ok(value),
		}
	}

	/// Runs `frame` and what it calls until it returns or yields.
	fn drive(&mut self, frame: Box<Frame>) -> R<End> {
		let here = 0u8;
		if self.base.abs_diff(std::ptr::from_ref(&here).addr()) > MAX_STACK {
			return Err(recursion());
		}
		let calls = self.calls;
		let out = self.drive_frames(frame);
		self.calls = calls;
		out
	}

	fn drive_frames(&mut self, mut now: Box<Frame>) -> R<End> {
		let mut below: Vec<Box<Frame>> = Vec::new();
		loop {
			let mut result = self.step(&mut now);
			if let Ok(Flow::Call(_)) = &result {
				self.calls += 1;
				if self.calls > MAX_CALLS {
					self.calls -= 1;
					result = Err(recursion());
				}
			}
			match result {
				Ok(Flow::Call(next)) => below.push(std::mem::replace(&mut now, next)),
				Ok(Flow::Yield(value)) => return Ok(End::Yield(value, now)),
				Ok(Flow::Return(value)) => {
					let made = match std::mem::replace(&mut now.after, After::Push) {
						After::Push => Ok(value),
						After::Object(object) => Ok(object),
						After::Class(parts) => self.class(&now, *parts),
					};
					let Some(caller) = below.pop() else {
						return made.map(End::Return);
					};
					self.calls -= 1;
					now = caller;
					match made {
						Ok(value) => now.push(value),
						Err(error) => self.unwind(error, &mut now, &mut below)?,
					}
				},
				Err(error) => self.unwind(error, &mut now, &mut below)?,
			}
		}
	}

	/// Hands `error` to the nearest handler, leaving frames without one.
	fn unwind(&mut self, error: Exc, now: &mut Box<Frame>, below: &mut Vec<Box<Frame>>) -> R<()> {
		let mut error = error;
		loop {
			if !now.code.hidden && !now.code.source.own {
				let mut raised = error.0.raised.borrow_mut();
				raised.trace.push((Rc::clone(&now.code), now.line()));
			}
			if !self.fatal {
				if let Some(outer) = now.handling.last()
					&& !Rc::ptr_eq(&outer.0, &error.0)
					&& !Rc::ptr_eq(&error.0.class, &types::exception("StopIteration"))
				{
					let mut raised = error.0.raised.borrow_mut();
					if raised.context.is_none() {
						raised.context = Some(outer.clone());
					}
				}
				match now.catch(error) {
					Ok(()) => return Ok(()),
					Err(back) => error = back,
				}
			}
			let Some(caller) = below.pop() else {
				return Err(error);
			};
			self.calls -= 1;
			*now = caller;
		}
	}

	/// Runs `frame` until it calls, returns or yields.
	fn step(&mut self, f: &mut Frame) -> R<Flow> {
		loop {
			let op = f.code.ops[f.at];
			f.at += 1;
			match op {
				Op::Const(at) => f.push(f.code.consts[at as usize].clone()),
				Op::Pop => {
					f.stack.pop();
				},
				Op::Dup => f.push(f.top(0)),
				Op::Dup2 => {
					let (a, b) = (f.top(1), f.top(0));
					f.push(a);
					f.push(b);
				},
				Op::Swap => {
					let len = f.stack.len();
					f.stack.swap(len - 1, len - 2);
				},
				Op::Sink => {
					let top = f.pop();
					let at = f.stack.len() - 2;
					f.stack.insert(at, top);
				},
				Op::LoadFast(at) => match &f.locals[at as usize] {
					Some(value) => f.stack.push(value.clone()),
					None => return Err(unbound(f.code.locals[at as usize])),
				},
				Op::StoreFast(at) => {
					let value = f.pop();
					f.locals[at as usize] = Some(value);
				},
				Op::DelFast(at) => {
					if f.locals[at as usize].take().is_none() {
						return Err(unbound(f.code.locals[at as usize]));
					}
				},
				Op::LoadCell(at) => {
					let value = f.cells[at as usize].borrow().clone();
					match value {
						Some(value) => f.push(value),
						None => return Err(unbound_cell(&f.code, at)),
					}
				},
				Op::StoreCell(at) => {
					let value = f.pop();
					*f.cells[at as usize].borrow_mut() = Some(value);
				},
				Op::DelCell(at) => {
					if f.cells[at as usize].borrow_mut().take().is_none() {
						return Err(unbound_cell(&f.code, at));
					}
				},
				Op::LoadGlobal(name) => {
					let value = self.global(f, name)?;
					f.push(value);
				},
				Op::StoreGlobal(name) => {
					let value = f.pop();
					f.globals.borrow_mut().insert(name, value);
				},
				Op::DelGlobal(name) => {
					if f.globals.borrow_mut().shift_remove(&name).is_none() {
						return Err(self.unknown(f, name));
					}
				},
				Op::LoadName(name) => {
					let own = f
						.names
						.as_ref()
						.and_then(|n| n.borrow().get(&name).cloned());
					let value = match own {
						Some(value) => value,
						None => self.global(f, name)?,
					};
					f.push(value);
				},
				Op::LoadNameOrCell(at) => {
					let name = f.code.cells[at as usize];
					let own = f
						.names
						.as_ref()
						.and_then(|n| n.borrow().get(&name).cloned());
					let value = own.or_else(|| f.cells[at as usize].borrow().clone());
					match value {
						Some(value) => f.push(value),
						None => return Err(unbound_cell(&f.code, at)),
					}
				},
				Op::StoreName(name) => {
					let value = f.pop();
					let names = f.names.as_ref().unwrap_or(&f.globals);
					names.borrow_mut().insert(name, value);
				},
				Op::DelName(name) => {
					let names = f.names.as_ref().unwrap_or(&f.globals);
					if names.borrow_mut().shift_remove(&name).is_none() {
						return Err(self.unknown(f, name));
					}
				},
				Op::LoadAttr(name) => {
					let object = f.pop();
					let value = self.attr(&object, name)?;
					f.push(value);
				},
				Op::StoreAttr(name) => {
					let object = f.pop();
					let value = f.pop();
					self.set_attr(&object, name, value)?;
				},
				Op::DelAttr(name) => {
					let object = f.pop();
					self.del_attr(&object, name)?;
				},
				Op::LoadIndex => {
					let index = f.pop();
					let object = f.pop();
					let value = self.index(&object, &index)?;
					f.push(value);
				},
				Op::StoreIndex => {
					let index = f.pop();
					let object = f.pop();
					let value = f.pop();
					self.set_index(&object, index, value)?;
				},
				Op::DelIndex => {
					let index = f.pop();
					let object = f.pop();
					self.del_index(&object, &index)?;
				},
				Op::Unary(op) => {
					let value = f.pop();
					let value = self.unary(op, &value)?;
					f.push(value);
				},
				Op::Binary(op) => {
					let right = f.pop();
					let left = f.pop();
					let value = self.binary(op, &left, &right)?;
					f.push(value);
				},
				Op::InPlace(op) => {
					let right = f.pop();
					let left = f.pop();
					let value = self.in_place(op, &left, &right)?;
					f.push(value);
				},
				Op::Compare(op) => {
					let right = f.pop();
					let left = f.pop();
					let value = match (op, &left, &right) {
						(Compare::Lt, Value::Int(a), Value::Int(b)) => Value::Bool(a < b),
						(Compare::Eq, Value::Int(a), Value::Int(b)) => Value::Bool(a == b),
						_ => self.compare(op, &left, &right)?,
					};
					f.push(value);
				},
				Op::Jump(to) => {
					if (to as usize) < f.at {
						self.tick()?;
					}
					f.at = to as usize;
				},
				Op::JumpIfFalse(to) => {
					let value = f.pop();
					if !self.truth(&value)? {
						f.at = to as usize;
					}
				},
				Op::JumpIfTrue(to) => {
					let value = f.pop();
					if self.truth(&value)? {
						f.at = to as usize;
					}
				},
				Op::JumpIfFalseOrPop(to) => {
					let value = f.top(0);
					if self.truth(&value)? {
						f.pop();
					} else {
						f.at = to as usize;
					}
				},
				Op::JumpIfTrueOrPop(to) => {
					let value = f.top(0);
					if self.truth(&value)? {
						f.at = to as usize;
					} else {
						f.pop();
					}
				},
				Op::Tuple(count) => {
					let items = f.take(count as usize);
					f.push(Value::tuple(items));
				},
				Op::List(count) => {
					let items = f.take(count as usize);
					f.push(Value::list(items));
				},
				Op::Set(count) => {
					let items = f.take(count as usize);
					let set = self.set_of(items)?;
					f.push(Value::set(set));
				},
				Op::Dict(count) => {
					let mut items = f.take(count as usize * 2).into_iter();
					let dict = RefCell::new(Dict::default());
					while let (Some(key), Some(value)) = (items.next(), items.next()) {
						self.dict_set(&dict, key, value)?;
					}
					f.push(Value::dict(dict.into_inner()));
				},
				Op::Slice => {
					let mut parts = f.take(3).into_iter();
					let mut next = || parts.next().unwrap_or(Value::None);
					f.push(Value::Slice(Rc::new([next(), next(), next()])));
				},
				Op::Join(count) => {
					let parts = f.take(count as usize);
					let mut text = String::new();
					for part in &parts {
						if let Value::Str(part) = part {
							text.push_str(part);
						}
					}
					f.push(Value::from(text));
				},
				Op::ListAdd(below) => {
					let value = f.pop();
					if let Value::List(list) = &f.stack[f.stack.len() - 1 - below as usize] {
						list.borrow_mut().push(value);
					}
				},
				Op::SetAdd(below) => {
					let value = f.pop();
					if let Value::Set(set) = f.top(below as usize) {
						self.dict_set(&set, value, Value::None)?;
					}
				},
				Op::DictAdd(below) => {
					let value = f.pop();
					let key = f.pop();
					if let Value::Dict(dict) = f.top(below as usize) {
						self.dict_set(&dict, key, value)?;
					}
				},
				Op::ListExtend => {
					let items = f.pop();
					let items = self.collect(&items)?;
					if let Value::List(list) = f.top(0) {
						list.borrow_mut().extend(items);
					}
				},
				Op::DictUpdate | Op::DictMerge => {
					let from = f.pop();
					let Value::Dict(dict) = f.top(0) else {
						continue;
					};
					let pairs = self.pairs(&from)?;
					for (key, value) in pairs {
						if matches!(op, Op::DictMerge) {
							if !matches!(key, Value::Str(_)) {
								return Err(type_error("keywords must be strings"));
							}
							if self.dict_get(&dict, &key)?.is_some() {
								let key = self.str(&key)?;
								return Err(type_error(format!(
									"got multiple values for keyword argument '{key}'"
								)));
							}
						}
						self.dict_set(&dict, key, value)?;
					}
				},
				Op::ListToTuple | Op::ListToSet => {
					let items = self.collect(&f.pop())?;
					let value = if matches!(op, Op::ListToTuple) {
						Value::tuple(items)
					} else {
						Value::set(self.set_of(items)?)
					};
					f.push(value);
				},
				Op::Format(conversion) => {
					let spec = f.pop();
					let value = f.pop();
					let text = match (&spec, conversion, &value) {
						(Value::Str(spec), None, Value::Str(_)) if spec.is_empty() => value,
						(Value::Str(spec), ..) => {
							let value = match conversion {
								Some('r' | 'a') => Value::from(self.repr(&value)?),
								Some(_) => Value::from(self.str(&value)?),
								None => value,
							};
							Value::from(self.format(&value, spec)?)
						},
						_ => value,
					};
					f.push(text);
				},
				Op::Unpack(count) => {
					let value = f.pop();
					let count = count as usize;
					let items = self.unpack(&value, count, false)?;
					if items.len() != count {
						return Err(unequal(items.len(), count, ""));
					}
					f.stack.extend(items.into_iter().rev());
				},
				Op::UnpackStar(before, after) => {
					let value = f.pop();
					let mut items = self.unpack(&value, 0, true)?;
					let (before, after) = (before as usize, after as usize);
					if items.len() < before + after {
						return Err(unequal(items.len(), before + after, "at least "));
					}
					let tail = items.split_off(items.len() - after);
					let middle = items.split_off(before);
					f.stack.extend(tail.into_iter().rev());
					f.push(Value::list(middle));
					f.stack.extend(items.into_iter().rev());
				},
				Op::Iter => {
					let value = f.pop();
					let iter = self.iter(&value)?;
					f.push(iter);
				},
				Op::For(out) => {
					let next = match f.stack.last() {
						Some(Value::Iter(iter)) => {
							if let Iter::Range { next, left, step } = &mut *iter.borrow_mut() {
								if *left == 0 {
									Some(None)
								} else {
									let value = *next;
									*left -= 1;
									*next = next.wrapping_add(*step);
									Some(Some(Value::Int(value)))
								}
							} else {
								None
							}
						},
						_ => None,
					};
					let next = match next {
						Some(next) => next,
						None => {
							let iter = f.top(0);
							self.next(&iter)?
						},
					};
					match next {
						Some(value) => f.push(value),
						None => {
							f.pop();
							f.at = out as usize;
						},
					}
				},
				Op::Call(count) => {
					let pos = f.take(count as usize);
					let function = f.pop();
					match self.begin(&function, Args::of(pos))? {
						Begun::Value(value) => f.push(value),
						Begun::Frame(frame) => return Ok(Flow::Call(frame)),
					}
				},
				Op::CallNamed(count, names) => {
					let mut pos = f.take(count as usize);
					let function = f.pop();
					let names = &f.code.keywords[names as usize];
					let kw = pos.split_off(pos.len() - names.len());
					let kw = names.iter().copied().zip(kw).collect();
					match self.begin(&function, Args { name: "", pos, kw })? {
						Begun::Value(value) => f.push(value),
						Begun::Frame(frame) => return Ok(Flow::Call(frame)),
					}
				},
				Op::CallSpread => {
					let kw = f.pop();
					let pos = f.pop();
					let function = f.pop();
					let kw = self
						.pairs(&kw)?
						.into_iter()
						.filter_map(|(key, value)| match key {
							Value::Str(key) => Some((Sym::new(&key), value)),
							_ => None,
						})
						.collect();
					let args = Args { name: "", pos: self.collect(&pos)?, kw };
					match self.begin(&function, args)? {
						Begun::Value(value) => f.push(value),
						Begun::Frame(frame) => return Ok(Flow::Call(frame)),
					}
				},
				Op::CallMethod(name, count) => {
					let mut pos = f.take(count as usize);
					let object = f.pop();
					let function = match self.method_of(&object, name) {
						Some(function) => {
							pos.insert(0, object);
							function
						},
						None => self.attr(&object, name)?,
					};
					match self.begin(&function, Args::of(pos))? {
						Begun::Value(value) => f.push(value),
						Begun::Frame(frame) => return Ok(Flow::Call(frame)),
					}
				},
				Op::Function(at) => {
					let kw_defaults = self.collect(&f.pop())?;
					let defaults = self.collect(&f.pop())?;
					let Value::Code(code) = &f.code.consts[at as usize] else {
						continue;
					};
					let function = Function {
						defaults,
						kw_defaults: code.defaulted.iter().copied().zip(kw_defaults).collect(),
						closure: code
							.captures
							.iter()
							.map(|&cell| Rc::clone(&f.cells[cell as usize]))
							.collect(),
						globals: Rc::clone(&f.globals),
						attrs: RefCell::default(),
						code: Rc::clone(code),
					};
					f.push(Value::Func(Rc::new(function)));
				},
				Op::Class(at) => {
					let keywords = f.pop();
					let bases = f.pop();
					let Value::Code(code) = &f.code.consts[at as usize] else {
						continue;
					};
					let mut frame = Frame::new(Rc::clone(code), Rc::clone(&f.globals));
					frame.cells.extend(
						code
							.captures
							.iter()
							.map(|&cell| Rc::clone(&f.cells[cell as usize])),
					);
					frame.names = Some(Globals::default());
					let keywords = self
						.pairs(&keywords)?
						.into_iter()
						.filter_map(|(key, value)| match key {
							Value::Str(key) => Some((Sym::new(&key), value)),
							_ => None,
						})
						.collect();
					frame.after = After::Class(Box::new((self.collect(&bases)?, keywords)));
					return Ok(Flow::Call(Box::new(frame)));
				},
				Op::Super => {
					let object = f.pop();
					let Value::Class(class) = f.pop() else {
						return Err(raise("RuntimeError", "super(): __class__ cell not found"));
					};
					f.push(Value::Super(Rc::new((class, object))));
				},
				Op::Return => return Ok(Flow::Return(f.pop())),
				Op::Yield => return Ok(Flow::Yield(f.pop())),
				Op::YieldFrom => {
					let sent = f.pop();
					let iter = f.top(0);
					let next = match &iter {
						Value::Gen(generator) => self.resume(generator, Ok(sent))?,
						_ => self.next(&iter)?,
					};
					match next {
						Some(value) => {
							// Comes back here with what is sent on the stack.
							f.at -= 1;
							return Ok(Flow::Yield(value));
						},
						None => {
							f.pop();
							let value = match &iter {
								Value::Gen(_) => std::mem::replace(&mut self.returned, Value::None),
								_ => Value::None,
							};
							f.push(value);
						},
					}
				},
				Op::Try(handler) => f.guards.push(Guard {
					handler,
					stack: f.stack.len(),
					handling: f.handling.len(),
					withs: f.withs.len(),
				}),
				Op::EndTry => {
					f.guards.pop();
				},
				Op::Caught => {
					let caught = f
						.handling
						.last()
						.map_or(Value::None, |e| Value::Instance(Rc::clone(&e.0)));
					f.push(caught);
				},
				Op::Catches => {
					let class = f.pop();
					let is = match f.handling.last() {
						Some(error) => catches(&error.0.class, &class)?,
						None => false,
					};
					f.push(Value::Bool(is));
				},
				Op::EndCatch => {
					f.handling.pop();
				},
				Op::Reraise => {
					return Err(
						f.handling
							.last()
							.cloned()
							.unwrap_or_else(|| raise("RuntimeError", "No active exception to reraise")),
					);
				},
				Op::Raise(from) => {
					let from = if from { Some(f.pop()) } else { None };
					let what = f.pop();
					let error = self.exception(&what)?;
					if let Some(from) = from {
						let cause = if from.is_none() {
							None
						} else {
							Some(self.exception(&from)?)
						};
						let mut raised = error.0.raised.borrow_mut();
						raised.quiet = true;
						raised.cause = cause;
					}
					error.0.raised.borrow_mut().trace.clear();
					return Err(error);
				},
				Op::Assert(message) => {
					let error = if message {
						let message = f.pop();
						let class = Value::Class(types::exception("AssertionError"));
						let error = self.call(&class, Args::of(vec![message]))?;
						self.exception(&error)?
					} else {
						raise("AssertionError", "")
					};
					return Err(error);
				},
				Op::Enter => {
					let manager = f.pop();
					let (Some(enter), Some(exit)) =
						(self.special(&manager, sym::ENTER)?, self.special(&manager, sym::EXIT)?)
					else {
						return Err(type_error(format!(
							"'{}' object does not support the context manager protocol",
							types::name_of(&manager)
						)));
					};
					let value = self.call(&enter, Args::default())?;
					f.withs.push(exit);
					f.push(value);
				},
				Op::Exit => {
					if let Some(exit) = f.withs.pop() {
						self.call(&exit, Args::of(vec![Value::None; 3]))?;
					}
				},
				Op::ExitRaised => {
					let error = f.handling.last().map(|e| Rc::clone(&e.0));
					let stop = match (f.withs.pop(), error) {
						(Some(exit), Some(error)) => {
							let class = Value::Class(Rc::clone(&error.class));
							let args = vec![class, Value::Instance(error), Value::None];
							let value = self.call(&exit, Args::of(args))?;
							self.truth(&value)?
						},
						_ => false,
					};
					f.push(Value::Bool(stop));
				},
				Op::Import(at) => {
					let Value::Str(path) = f.code.consts[at as usize].clone() else {
						continue;
					};
					let module = self.import(&path, &f.code.source)?;
					f.push(module);
				},
				Op::ImportName(name) => {
					let module = f.top(0);
					let value = self.import_name(&module, name)?;
					f.push(value);
				},
				Op::ImportAll => {
					let Value::Module(module) = f.pop() else {
						continue;
					};
					let listed = module.names.borrow().get(&sym::ALL_).cloned();
					let wanted: Option<Vec<Sym>> = match listed {
						Some(listed) => Some(
							self
								.collect(&listed)?
								.iter()
								.filter_map(|name| match name {
									Value::Str(name) => Some(Sym::new(name)),
									_ => None,
								})
								.collect(),
						),
						None => None,
					};
					let names: Vec<(Sym, Value)> = module
						.names
						.borrow()
						.iter()
						.filter(|(name, _)| match &wanted {
							Some(wanted) => wanted.contains(name),
							None => !name.text().starts_with('_'),
						})
						.map(|(name, value)| (*name, value.clone()))
						.collect();
					f.globals.borrow_mut().extend(names);
				},
				Op::Annotate(name) => {
					let annotation = f.pop();
					let names = Rc::clone(f.names.as_ref().unwrap_or(&f.globals));
					let dict = names
						.borrow_mut()
						.entry(sym::ANNOTATIONS)
						.or_insert_with(|| Value::dict(Dict::default()))
						.clone();
					if let Value::Dict(dict) = dict {
						self.dict_set(&dict, Value::from(&*name.text()), annotation)?;
					}
				},
			}
		}
	}

	fn global(&self, f: &Frame, name: Sym) -> R<Value> {
		if let Some(value) = f.globals.borrow().get(&name) {
			return Ok(value.clone());
		}
		if let Some(value) = self.state.builtins.get(&name) {
			return Ok(value.clone());
		}
		Err(self.unknown(f, name))
	}

	/// The `NameError` for `name`, with the name it may be meant to be.
	fn unknown(&self, f: &Frame, name: Sym) -> Exc {
		let text = name.text();
		let globals = f.globals.borrow();
		let near = f
			.code
			.locals
			.iter()
			.chain(globals.keys())
			.chain(self.state.builtins.keys())
			.copied();
		let mut message = format!("name '{text}' is not defined");
		if let Some(near) = nearest(&text, near) {
			message.push_str(&format!(". Did you mean: '{near}'?"));
		} else if modules::exists(&text) {
			message.push_str(&format!(". Did you forget to import '{text}'?"));
		}
		raise("NameError", message)
	}

	// Calls.

	/// Calls `function` and waits for its value.
	pub(super) fn call(&mut self, function: &Value, args: Args) -> R<Value> {
		match self.begin(function, args)? {
			Begun::Value(value) => Ok(value),
			Begun::Frame(frame) => {
				self.calls += 1;
				if self.calls > MAX_CALLS {
					return Err(recursion());
				}
				let out = self.run(frame);
				self.calls = self.calls.saturating_sub(1);
				out
			},
		}
	}

	/// Calls `function` with `pos`.
	pub(super) fn call_with(&mut self, function: &Value, pos: Vec<Value>) -> R<Value> {
		self.call(function, Args::of(pos))
	}

	fn begin(&mut self, function: &Value, mut args: Args) -> R<Begun> {
		self.tick()?;
		match function {
			Value::Func(function) => self.enter(function, args),
			Value::Native(native) => {
				args.name = native.name;
				(native.run)(self, args).map(Begun::Value)
			},
			Value::Method(method) => {
				args.pos.insert(0, method.0.clone());
				self.begin(&method.1, args)
			},
			Value::StaticMethod(function) => self.begin(function, args),
			Value::Class(class) => self.instantiate(class, args),
			Value::Instance(instance) => match instance.class.custom(sym::CALL) {
				Some(call) => {
					args.pos.insert(0, function.clone());
					self.begin(&call, args)
				},
				None => Err(not_callable(function)),
			},
			_ => Err(not_callable(function)),
		}
	}

	/// The frame of a call of `function`, or its generator.
	fn enter(&self, function: &Rc<Function>, args: Args) -> R<Begun> {
		let code = &function.code;
		let mut frame = Frame::new(Rc::clone(code), Rc::clone(&function.globals));
		frame.cells.extend(function.closure.iter().cloned());
		bind(function, args, &mut frame.locals)?;
		for &(local, cell) in &code.boxed {
			*frame.cells[cell as usize].borrow_mut() = frame.locals[local as usize].take();
		}
		if code.generator {
			return Ok(Begun::Value(Value::Gen(Rc::new(Generator {
				frame:   RefCell::new(Some(Box::new(frame))),
				name:    function.name(),
				running: Cell::new(false),
			}))));
		}
		Ok(Begun::Frame(Box::new(frame)))
	}

	/// `class(…)`.
	fn instantiate(&mut self, class: &Rc<Class>, args: Args) -> R<Begun> {
		let Some(new) = class.lookup(sym::NEW) else {
			return Err(type_error(format!("cannot create '{}' instances", class.name)));
		};
		let mut given =
			Args { name: "", pos: Vec::with_capacity(args.pos.len() + 1), kw: Vec::new() };
		given.pos.push(Value::Class(Rc::clone(class)));
		given.pos.extend(args.pos.iter().cloned());
		given.kw.clone_from(&args.kw);
		if class.builtin {
			return self.begin(&new, given);
		}
		let custom_new = class.custom(sym::NEW).is_some();
		let init = class.lookup(sym::INIT);
		if !custom_new
			&& class.ty == Ty::Object
			&& class.custom(sym::INIT).is_none()
			&& !(args.pos.is_empty() && args.kw.is_empty())
		{
			return Err(type_error(format!("{}() takes no arguments", class.name)));
		}
		let object = self.call(&new, given)?;
		let is_own = matches!(&object, Value::Instance(i) if i.class.is(class));
		let Some(init) = init.filter(|_| is_own) else {
			return Ok(Begun::Value(object));
		};
		if custom_new && matches!(init, Value::Native(_)) {
			return Ok(Begun::Value(object));
		}
		let mut given = args;
		given.pos.insert(0, object.clone());
		match self.begin(&init, given)? {
			Begun::Value(_) => Ok(Begun::Value(object)),
			Begun::Frame(mut frame) => {
				frame.after = After::Object(object);
				Ok(Begun::Frame(frame))
			},
		}
	}

	/// The class a finished class body makes.
	fn class(
		&mut self,
		frame: &Frame,
		(bases, keywords): (Vec<Value>, Vec<(Sym, Value)>),
	) -> R<Value> {
		let names = frame
			.names
			.as_ref()
			.map(|names| names.borrow().clone())
			.unwrap_or_default();
		let module = match frame.globals.borrow().get(&sym::NAME) {
			Some(Value::Str(name)) => Rc::from(&***name),
			_ => Rc::from("__main__"),
		};
		let class = self.make_class(&frame.code.name, module, bases, names)?;
		if frame.code.own_cells == 1 {
			*frame.cells[0].borrow_mut() = Some(Value::Class(Rc::clone(&class)));
		}
		self.finish_class(&class, keywords)?;
		Ok(Value::Class(class))
	}

	/// A new class called `name` with `bases` and `names`.
	pub(super) fn make_class(
		&self,
		name: &str,
		module: Rc<str>,
		bases: Vec<Value>,
		names: Names,
	) -> R<Rc<Class>> {
		let mut classes: Vec<Rc<Class>> = Vec::new();
		for base in bases {
			match base {
				Value::Class(base)
					if matches!(base.ty, Ty::Bool | Ty::NoneType | Ty::Range | Ty::Slice) =>
				{
					return Err(type_error(format!(
						"type '{}' is not an acceptable base type",
						base.name
					)));
				},
				Value::Class(base) if base.ty == Ty::Type => {
					return Err(type_error("metaclasses do not run on the demo computer"));
				},
				Value::Class(base) => classes.push(base),
				_ => {
					return Err(type_error(format!(
						"bases must be classes, not '{}'",
						types::name_of(&base)
					)));
				},
			}
		}
		if classes.is_empty() {
			classes.push(types::class(Ty::Object));
		}
		let above = linear(&classes).ok_or_else(|| {
			type_error("Cannot create a consistent method resolution order (MRO) for bases")
		})?;
		let ty = classes
			.iter()
			.map(|class| class.ty)
			.find(|ty| *ty != Ty::Object)
			.unwrap_or(Ty::Object);
		for (key, value) in &names {
			let function = match value {
				Value::Func(function) => function,
				Value::StaticMethod(inner) | Value::ClassMethod(inner) => match &**inner {
					Value::Func(function) => function,
					_ => continue,
				},
				_ => continue,
			};
			let qualified = Value::from(format!("{name}.{key}"));
			function
				.attrs
				.borrow_mut()
				.entry(sym::QUALNAME)
				.or_insert(qualified);
		}
		Ok(Rc::new(Class {
			name: Sym::new(name),
			module,
			bases: classes,
			above,
			names: RefCell::new(names),
			ty,
			builtin: false,
		}))
	}

	/// Runs `__set_name__` and `__init_subclass__` for a new class.
	pub(super) fn finish_class(&mut self, class: &Rc<Class>, keywords: Vec<(Sym, Value)>) -> R<()> {
		let names: Vec<(Sym, Value)> = class
			.names
			.borrow()
			.iter()
			.filter(|(_, value)| matches!(value, Value::Instance(_)))
			.map(|(name, value)| (*name, value.clone()))
			.collect();
		for (name, value) in names {
			if let Value::Instance(instance) = &value
				&& let Some(set_name) = instance.class.custom(sym::SET_NAME)
			{
				let args =
					vec![value.clone(), Value::Class(Rc::clone(class)), Value::from(&*name.text())];
				self.call_with(&set_name, args)?;
			}
		}
		let hook = class.above.iter().find_map(|above| {
			if above.builtin {
				None
			} else {
				above.names.borrow().get(&sym::INIT_SUBCLASS).cloned()
			}
		});
		if let Some(hook) = hook {
			let hook = match hook {
				Value::ClassMethod(inner) => (*inner).clone(),
				other => other,
			};
			let kw = keywords
				.into_iter()
				.filter(|(name, _)| &*name.text() != "metaclass")
				.collect();
			self.call(&hook, Args { name: "", pos: vec![Value::Class(Rc::clone(class))], kw })?;
		}
		Ok(())
	}

	/// The exception `value` raises: an instance, or a class made one.
	pub(super) fn exception(&mut self, value: &Value) -> R<Exc> {
		let value = match value {
			Value::Class(class) if class.ty == Ty::Exception => self.call(value, Args::default())?,
			_ => value.clone(),
		};
		match value {
			Value::Instance(instance) if instance.class.ty == Ty::Exception => Ok(Exc(instance)),
			_ => Err(type_error("exceptions must derive from BaseException")),
		}
	}

	// Generators.

	/// Goes on with `generator`, handing it a value or an exception; `None`
	/// once it returned.
	pub(super) fn resume(&mut self, generator: &Rc<Generator>, with: R<Value>) -> R<Option<Value>> {
		if generator.running.get() {
			return Err(raise("ValueError", "generator already executing"));
		}
		let Some(mut frame) = generator.frame.borrow_mut().take() else {
			self.returned = Value::None;
			return with.map(|_| None);
		};
		self.tick()?;
		match with {
			// The first run has no `yield` waiting for a value.
			Ok(value) if frame.at > 0 => frame.push(value),
			Ok(_) => {},
			Err(error) => {
				error
					.0
					.raised
					.borrow_mut()
					.trace
					.push((Rc::clone(&frame.code), frame.line()));
				frame.catch(error)?;
			},
		}
		generator.running.set(true);
		let end = self.drive(frame);
		generator.running.set(false);
		match end {
			Ok(End::Yield(value, frame)) => {
				*generator.frame.borrow_mut() = Some(frame);
				Ok(Some(value))
			},
			Ok(End::Return(value)) => {
				self.returned = value;
				Ok(None)
			},
			Err(error) if error.is("StopIteration") => {
				Err(raise("RuntimeError", "generator raised StopIteration"))
			},
			Err(error) => Err(error),
		}
	}

	/// What the generator that just ended returned.
	pub(super) fn take_returned(&mut self) -> Value {
		std::mem::replace(&mut self.returned, Value::None)
	}

	// Iteration.

	/// `iter(value)`.
	pub(super) fn iter(&mut self, value: &Value) -> R<Value> {
		let iter = match value {
			Value::List(list) => Iter::List(Rc::clone(list), 0),
			Value::Tuple(items) => Iter::Tuple(Rc::clone(items), 0),
			Value::Str(text) => Iter::Str(Rc::clone(text), 0),
			Value::Bytes(bytes) => Iter::Bytes(Rc::clone(bytes), 0),
			Value::Range(range) => {
				Iter::Range { next: range.start, left: range.len(), step: range.step }
			},
			Value::Dict(dict) | Value::Set(dict) | Value::Frozen(dict) => Iter::Dict {
				dict: Rc::clone(dict),
				part: Part::Keys,
				at:   0,
				len:  dict.borrow().len(),
			},
			Value::View(dict, part) => {
				Iter::Dict { dict: Rc::clone(dict), part: *part, at: 0, len: dict.borrow().len() }
			},
			Value::Iter(_) | Value::Gen(_) => return Ok(value.clone()),
			Value::Instance(instance) => {
				if let Some(iter) = instance.class.custom(sym::ITER) {
					let made = self.call_with(&iter, vec![value.clone()])?;
					let fine = match &made {
						Value::Iter(_) | Value::Gen(_) => true,
						Value::Instance(made) => made.class.custom(sym::NEXT).is_some(),
						_ => false,
					};
					if !fine {
						return Err(type_error(format!(
							"iter() returned non-iterator of type '{}'",
							types::name_of(&made)
						)));
					}
					return Ok(made);
				}
				if instance.class.custom(sym::GETITEM).is_some() && instance.data.borrow().is_none() {
					Iter::Items(value.clone(), 0)
				} else {
					let data = value.plain();
					if matches!(data, Value::Instance(_)) {
						return Err(not_iterable(value));
					}
					return self.iter(&data);
				}
			},
			Value::Class(class) => match class.custom(sym::CLASS_ITER) {
				Some(hook) => {
					let items = self.call_with(&hook, vec![value.clone()])?;
					return self.iter(&items);
				},
				None => return Err(not_iterable(value)),
			},
			_ => return Err(not_iterable(value)),
		};
		Ok(Value::iter(iter))
	}

	/// The next value of an iterator, `None` at its end.
	pub(super) fn next(&mut self, iter: &Value) -> R<Option<Value>> {
		let iter = match iter {
			Value::Iter(iter) => iter,
			Value::Gen(generator) => return self.resume(generator, Ok(Value::None)),
			Value::Instance(instance) => {
				let Some(next) = instance.class.custom(sym::NEXT) else {
					return Err(not_iterator(iter));
				};
				return match self.call_with(&next, vec![iter.clone()]) {
					Ok(value) => Ok(Some(value)),
					Err(error) if error.is("StopIteration") => Ok(None),
					Err(error) => Err(error),
				};
			},
			_ => return Err(not_iterator(iter)),
		};
		self.tick()?;
		// What needs other code to run is taken out first: that code may use
		// this iterator.
		let mut state = iter.borrow_mut();
		let value = match &mut *state {
			Iter::List(list, at) => {
				let value = list.borrow().get(*at).cloned();
				*at += 1;
				value
			},
			Iter::Tuple(items, at) => {
				let value = items.get(*at).cloned();
				*at += 1;
				value
			},
			Iter::Str(text, at) => {
				let c = text[*at..].chars().next();
				*at += c.map_or(0, char::len_utf8);
				c.map(|c| Value::from(&*c.encode_utf8(&mut [0; 4])))
			},
			Iter::Bytes(bytes, at) => {
				let value = bytes.get(*at).map(|&b| Value::Int(b.into()));
				*at += 1;
				value
			},
			Iter::Range { next, left, step } => {
				if *left == 0 {
					None
				} else {
					let value = *next;
					*left -= 1;
					*next = next.wrapping_add(*step);
					Some(Value::Int(value))
				}
			},
			Iter::Dict { dict, part, at, len } => {
				let dict = dict.borrow();
				if dict.len() != *len {
					return Err(raise("RuntimeError", "dictionary changed size during iteration"));
				}
				dict.next_from(*at).map(|(next, entry)| {
					*at = next;
					match part {
						Part::Keys => entry.key.clone(),
						Part::Values => entry.value.clone(),
						Part::Items => Value::tuple(vec![entry.key.clone(), entry.value.clone()]),
					}
				})
			},
			Iter::Enumerate(of, at) => {
				let (of, number) = (of.clone(), *at);
				*at += 1;
				drop(state);
				let value = self.next(&of)?;
				return Ok(value.map(|value| Value::tuple(vec![Value::Int(number), value])));
			},
			Iter::Zip { of, strict } => {
				let (of, strict) = (of.clone(), *strict);
				drop(state);
				return self.zip_next(&of, strict);
			},
			Iter::Map(function, of) => {
				let (function, of) = (function.clone(), of.clone());
				drop(state);
				let mut args = Vec::with_capacity(of.len());
				for each in &of {
					match self.next(each)? {
						Some(value) => args.push(value),
						None => return Ok(None),
					}
				}
				return self.call_with(&function, args).map(Some);
			},
			Iter::Filter(function, of) => {
				let (function, of) = (function.clone(), of.clone());
				drop(state);
				while let Some(value) = self.next(&of)? {
					let keep = if function.is_none() {
						self.truth(&value)?
					} else {
						let keep = self.call_with(&function, vec![value.clone()])?;
						self.truth(&keep)?
					};
					if keep {
						return Ok(Some(value));
					}
				}
				return Ok(None);
			},
			Iter::Reversed(of, left) => {
				if *left == 0 {
					None
				} else {
					*left -= 1;
					let (of, at) = (of.clone(), *left);
					drop(state);
					return self.index(&of, &Value::from(at)).map(Some);
				}
			},
			Iter::Items(of, at) => {
				let (of, number) = (of.clone(), *at);
				*at += 1;
				drop(state);
				return match self.index(&of, &Value::Int(number)) {
					Ok(value) => Ok(Some(value)),
					Err(error) if error.is("IndexError") => Ok(None),
					Err(error) => Err(error),
				};
			},
			Iter::Until(function, last) => {
				let (function, last) = (function.clone(), last.clone());
				drop(state);
				let value = self.call(&function, Args::default())?;
				if self.eq(&value, &last)? {
					*iter.borrow_mut() = Iter::Done;
					return Ok(None);
				}
				return Ok(Some(value));
			},
			Iter::Done => None,
		};
		if value.is_none() {
			*state = Iter::Done;
		}
		Ok(value)
	}

	fn zip_next(&mut self, of: &[Value], strict: bool) -> R<Option<Value>> {
		if of.is_empty() {
			return Ok(None);
		}
		let mut items = Vec::with_capacity(of.len());
		for (at, each) in of.iter().enumerate() {
			if let Some(value) = self.next(each)? {
				items.push(value);
				continue;
			}
			if !strict {
				return Ok(None);
			}
			if at > 0 {
				return Err(raise(
					"ValueError",
					format!("zip() argument {} is shorter than argument {at}", at + 1),
				));
			}
			for (at, each) in of.iter().enumerate().skip(1) {
				if self.next(each)?.is_some() {
					return Err(raise(
						"ValueError",
						format!("zip() argument {} is longer than argument {at}", at + 1),
					));
				}
			}
			return Ok(None);
		}
		Ok(Some(Value::tuple(items)))
	}

	/// Every value of an iterable.
	pub(super) fn collect(&mut self, value: &Value) -> R<Vec<Value>> {
		match value {
			Value::List(list) => return Ok(list.borrow().clone()),
			Value::Tuple(items) => return Ok(items.to_vec()),
			Value::Range(range) => Self::room(range.len())?,
			_ => {},
		}
		let iter = self.iter(value)?;
		let mut out = Vec::new();
		while let Some(value) = self.next(&iter)? {
			if out.len() >= MAX_SIZE {
				return Err(raise("MemoryError", ""));
			}
			out.push(value);
		}
		Ok(out)
	}

	/// The values `value` unpacks into `count` targets, one more than that at
	/// most unless `all`.
	fn unpack(&mut self, value: &Value, count: usize, all: bool) -> R<Vec<Value>> {
		if all || matches!(value, Value::List(_) | Value::Tuple(_)) {
			return self.collect(value);
		}
		let iter = self.iter(value).map_err(|error| {
			if error.is("TypeError") {
				type_error(format!("cannot unpack non-iterable {} object", types::name_of(value)))
			} else {
				error
			}
		})?;
		let mut out = Vec::with_capacity(count + 1);
		while out.len() <= count
			&& let Some(value) = self.next(&iter)?
		{
			out.push(value);
		}
		Ok(out)
	}

	// Attributes.

	/// The function `object.name` binds, when it is a plain method: calling
	/// it with the object first saves making the bound method.
	fn method_of(&self, object: &Value, name: Sym) -> Option<Value> {
		match object {
			Value::Instance(instance) => {
				if instance.attrs.borrow().contains_key(&name) {
					return None;
				}
				instance
					.class
					.lookup(name)
					.filter(|value| matches!(value, Value::Func(_) | Value::Native(_)))
			},
			Value::Class(_)
			| Value::Module(_)
			| Value::Super(_)
			| Value::Func(_)
			| Value::Property(_) => None,
			_ => types::class_of(object)
				.lookup(name)
				.filter(|value| matches!(value, Value::Native(_))),
		}
	}

	/// `object.name`.
	pub(super) fn attr(&mut self, object: &Value, name: Sym) -> R<Value> {
		match self.find_attr(object, name)? {
			Some(value) => Ok(value),
			None => Err(self.no_attr(object, name)),
		}
	}

	/// The `AttributeError` for `object.name`.
	fn no_attr(&self, object: &Value, name: Sym) -> Exc {
		let mut message = match object {
			Value::Module(module) => format!("module '{}' has no attribute '{name}'", module.name),
			Value::Class(class) => format!("type object '{}' has no attribute '{name}'", class.name),
			Value::Super(_) => format!("'super' object has no attribute '{name}'"),
			_ => format!("'{}' object has no attribute '{name}'", types::name_of(object)),
		};
		if let Some(near) = nearest(&name.text(), self.dir(object).into_iter()) {
			message.push_str(&format!(". Did you mean: '{near}'?"));
		}
		raise("AttributeError", message)
	}

	/// The names `object` has.
	pub(super) fn dir(&self, object: &Value) -> Vec<Sym> {
		let of_class = |class: &Class, out: &mut Names| {
			for each in
				std::iter::once(&class.names).chain(class.above.iter().map(|above| &above.names))
			{
				out.extend(each.borrow().keys().map(|name| (*name, Value::None)));
			}
		};
		let mut out = Names::default();
		match object {
			Value::Module(module) => {
				out.extend(
					module
						.names
						.borrow()
						.keys()
						.map(|name| (*name, Value::None)),
				);
			},
			Value::Class(class) => of_class(class, &mut out),
			_ => {
				if let Value::Instance(instance) = object {
					out.extend(
						instance
							.attrs
							.borrow()
							.keys()
							.map(|name| (*name, Value::None)),
					);
				}
				of_class(&types::class_of(object), &mut out);
			},
		}
		let mut names: Vec<Sym> = out.into_keys().collect();
		names.sort_by_key(|name| name.text());
		names
	}

	/// `object.name`, `None` when it has none.
	pub(super) fn find_attr(&mut self, object: &Value, name: Sym) -> R<Option<Value>> {
		match object {
			Value::Instance(instance) => {
				let of_class = instance.class.lookup(name);
				if let Some(value @ Value::Property(_)) = &of_class {
					return self.bound(value, object, &instance.class).map(Some);
				}
				if let Some(value) = instance.attrs.borrow().get(&name) {
					return Ok(Some(value.clone()));
				}
				if let Some(value) = of_class {
					return self.bound(&value, object, &instance.class).map(Some);
				}
				if name == sym::CLASS {
					return Ok(Some(Value::Class(Rc::clone(&instance.class))));
				}
				if name == sym::DICT {
					let names: Vec<_> = instance
						.attrs
						.borrow()
						.iter()
						.map(|(name, value)| (Value::from(&*name.text()), value.clone()))
						.collect();
					return self.dict_of(names).map(Value::dict).map(Some);
				}
				if instance.class.ty == Ty::Exception
					&& let Some(value) = exception_attr(instance, name)
				{
					return Ok(Some(value));
				}
				if let Some(hook) = instance.class.custom(sym::GETATTR) {
					let args = vec![object.clone(), Value::from(&*name.text())];
					return self.call_with(&hook, args).map(Some);
				}
				Ok(None)
			},
			Value::Class(class) => self.class_attr(class, name),
			Value::Module(module) => {
				if let Some(value) = module.names.borrow().get(&name) {
					return Ok(Some(value.clone()));
				}
				Ok((name == sym::NAME).then(|| Value::from(&*module.name)))
			},
			Value::Super(of) => {
				let (after, object) = &**of;
				let class = match object {
					Value::Class(class) => Rc::clone(class),
					_ => types::class_of(object),
				};
				let mut above = std::iter::once(&class)
					.chain(&class.above)
					.skip_while(|class| !Rc::ptr_eq(class, after))
					.skip(1);
				let found = above.find_map(|class| class.names.borrow().get(&name).cloned());
				match found {
					Some(value) if name == sym::NEW => Ok(Some(value)),
					Some(value) => self.bound(&value, object, &class).map(Some),
					None => Ok(None),
				}
			},
			_ => {
				if let Some(value) = types::own_attr(object, name) {
					return Ok(Some(value));
				}
				let class = types::class_of(object);
				if name == sym::CLASS {
					return Ok(Some(Value::Class(class)));
				}
				match class.lookup(name) {
					Some(value) => self.bound(&value, object, &class).map(Some),
					None => Ok(None),
				}
			},
		}
	}

	fn class_attr(&mut self, class: &Rc<Class>, name: Sym) -> R<Option<Value>> {
		if let Some(value) = class.lookup(name)
			&& !(name == sym::DOC && value.is_none())
		{
			return Ok(Some(match value {
				Value::ClassMethod(function) => {
					Value::Method(Rc::new((Value::Class(Rc::clone(class)), (*function).clone())))
				},
				Value::StaticMethod(function) => (*function).clone(),
				Value::Instance(descriptor) if descriptor.class.custom(sym::GET).is_some() => {
					let descriptor = Value::Instance(descriptor);
					let Some(get) = self.special(&descriptor, sym::GET)? else {
						return Ok(None);
					};
					let args = vec![Value::None, Value::Class(Rc::clone(class))];
					self.call_with(&get, args)?
				},
				other => other,
			}));
		}
		Ok(match name {
			sym::NAME | sym::QUALNAME => Some(Value::from(&*class.name.text())),
			sym::MODULE => Some(Value::from(&*class.module)),
			sym::DOC => Some(Value::None),
			sym::CLASS => Some(Value::Class(types::class(Ty::Type))),
			sym::BASES => Some(Value::tuple(class.bases.iter().cloned().map(Value::Class).collect())),
			sym::MRO => Some(Value::tuple(
				std::iter::once(class)
					.chain(&class.above)
					.cloned()
					.map(Value::Class)
					.collect(),
			)),
			sym::DICT => {
				let names: Vec<_> = class
					.names
					.borrow()
					.iter()
					.map(|(name, value)| (Value::from(&*name.text()), value.clone()))
					.collect();
				Some(Value::dict(self.dict_of(names)?))
			},
			_ => None,
		})
	}

	/// `value`, an attribute of `class`, as `object` sees it.
	fn bound(&mut self, value: &Value, object: &Value, class: &Rc<Class>) -> R<Value> {
		Ok(match value {
			Value::Func(_) | Value::Native(_) => {
				Value::Method(Rc::new((object.clone(), value.clone())))
			},
			Value::ClassMethod(function) => {
				Value::Method(Rc::new((Value::Class(Rc::clone(class)), (**function).clone())))
			},
			Value::StaticMethod(function) => (**function).clone(),
			Value::Property(property) => {
				if property.get.is_none() {
					return Err(raise("AttributeError", "unreadable attribute"));
				}
				self.call_with(&property.get, vec![object.clone()])?
			},
			Value::Instance(descriptor) => match descriptor.class.custom(sym::GET) {
				Some(get) => {
					let args = vec![value.clone(), object.clone(), Value::Class(Rc::clone(class))];
					self.call_with(&get, args)?
				},
				None => value.clone(),
			},
			_ => value.clone(),
		})
	}

	/// `type(object).name` bound to the object, for the special methods.
	pub(super) fn special(&mut self, object: &Value, name: Sym) -> R<Option<Value>> {
		let class = match object {
			Value::Class(_) => return Ok(None),
			_ => types::class_of(object),
		};
		match class.lookup(name) {
			Some(value) => self.bound(&value, object, &class).map(Some),
			None => Ok(None),
		}
	}

	/// Calls the special method `name` a class written in Python gave
	/// `object`; `None` when there is none.
	pub(super) fn custom(
		&mut self,
		object: &Value,
		name: Sym,
		args: Vec<Value>,
	) -> R<Option<Value>> {
		let Value::Instance(instance) = object else {
			return Ok(None);
		};
		let Some(function) = instance.class.custom(name) else {
			return Ok(None);
		};
		let mut pos = Vec::with_capacity(args.len() + 1);
		if !matches!(function, Value::StaticMethod(_)) {
			pos.push(object.clone());
		}
		pos.extend(args);
		self.call_with(&function, pos).map(Some)
	}

	/// `object.name = value`.
	pub(super) fn set_attr(&mut self, object: &Value, name: Sym, value: Value) -> R<()> {
		if let Value::Instance(instance) = object
			&& let Some(hook) = instance.class.custom(sym::SETATTR)
		{
			let args = vec![object.clone(), Value::from(&*name.text()), value];
			return self.call_with(&hook, args).map(drop);
		}
		self.set_plain_attr(object, name, value)
	}

	/// [`Self::set_attr`] past the class's own `__setattr__`.
	pub(super) fn set_plain_attr(&mut self, object: &Value, name: Sym, value: Value) -> R<()> {
		match object {
			Value::Instance(instance) => {
				match instance.class.custom(name) {
					Some(Value::Property(property)) => {
						if property.set.is_none() {
							return Err(raise(
								"AttributeError",
								format!(
									"property '{name}' of '{}' object has no setter",
									instance.class.name
								),
							));
						}
						return self
							.call_with(&property.set, vec![object.clone(), value])
							.map(drop);
					},
					Some(Value::Instance(descriptor)) => {
						if let Some(set) = descriptor.class.custom(sym::SET) {
							let args = vec![Value::Instance(descriptor), object.clone(), value];
							return self.call_with(&set, args).map(drop);
						}
					},
					_ => {},
				}
				if let Some(slots) = instance.class.custom(sym::SLOTS)
					&& instance
						.class
						.above
						.iter()
						.all(|class| class.builtin || class.names.borrow().contains_key(&sym::SLOTS))
				{
					let slots = match slots {
						Value::Str(_) => vec![slots],
						_ => self.collect(&slots)?,
					};
					let known = slots
						.iter()
						.any(|slot| matches!(slot, Value::Str(slot) if ***slot == *name.text()));
					if !known {
						return Err(raise(
							"AttributeError",
							format!("'{}' object has no attribute '{name}'", instance.class.name),
						));
					}
				}
				instance.attrs.borrow_mut().insert(name, value);
			},
			Value::Class(class) if !class.builtin => {
				class.names.borrow_mut().insert(name, value);
			},
			Value::Class(class) => {
				return Err(type_error(format!(
					"cannot set '{name}' attribute of immutable type '{}'",
					class.name
				)));
			},
			Value::Module(module) => {
				module.names.borrow_mut().insert(name, value);
			},
			Value::Func(function) => {
				function.attrs.borrow_mut().insert(name, value);
			},
			_ => return Err(self.no_attr(object, name)),
		}
		Ok(())
	}

	/// `del object.name`.
	pub(super) fn del_attr(&mut self, object: &Value, name: Sym) -> R<()> {
		let removed = match object {
			Value::Instance(instance) => {
				if let Some(hook) = instance.class.custom(sym::DELATTR) {
					let args = vec![object.clone(), Value::from(&*name.text())];
					return self.call_with(&hook, args).map(drop);
				}
				if let Some(Value::Property(property)) = instance.class.custom(name)
					&& !property.del.is_none()
				{
					return self
						.call_with(&property.del, vec![object.clone()])
						.map(drop);
				}
				instance.attrs.borrow_mut().shift_remove(&name)
			},
			Value::Class(class) if !class.builtin => class.names.borrow_mut().shift_remove(&name),
			Value::Module(module) => module.names.borrow_mut().shift_remove(&name),
			_ => None,
		};
		if removed.is_none() {
			return Err(self.no_attr(object, name));
		}
		Ok(())
	}

	// Imports.

	/// `import path`: the outermost module of it.
	pub(super) fn import(&mut self, path: &str, from: &Source) -> R<Value> {
		let level = path.len() - path.trim_start_matches('.').len();
		let name = &path[level..];
		if level > 0 && from.own {
			return Err(raise(
				"ImportError",
				"attempted relative import with no known parent package",
			));
		}
		let mut parts = name.split('.');
		let first = parts.next().unwrap_or(name);
		if first.is_empty() {
			// `from . import x`: the folder's files, one by one.
			return Ok(Value::Module(Rc::new(Module {
				name:  Rc::from("."),
				names: Globals::default(),
			})));
		}
		let root = self.load(first, None)?;
		let mut outer = root.clone();
		let mut full = first.to_owned();
		for part in parts {
			full.push('.');
			full.push_str(part);
			let known = Sym::new(part);
			let Value::Module(module) = &outer else { break };
			let there = module.names.borrow().get(&known).cloned();
			let next = match there {
				Some(value) => value,
				None => {
					let next = self.load(&full, Some(first))?;
					module.names.borrow_mut().insert(known, next.clone());
					next
				},
			};
			outer = next;
		}
		Ok(root)
	}

	/// `from module import name`.
	fn import_name(&mut self, module: &Value, name: Sym) -> R<Value> {
		if let Some(value) = self.find_attr(module, name)? {
			return Ok(value);
		}
		let Value::Module(module) = module else {
			return Err(raise("ImportError", format!("cannot import name '{name}'")));
		};
		let full = if &*module.name == "." {
			name.to_string()
		} else {
			format!("{}.{name}", module.name)
		};
		if files::module(self.state, &full).is_some() {
			return self.load(&full, None);
		}
		let mut message = format!("cannot import name '{name}' from '{}'", module.name);
		if modules::exists(&module.name) {
			message.push_str(" (the demo computer has the common parts of it)");
		} else if let Some(near) = nearest(&name.text(), module.names.borrow().keys().copied()) {
			message.push_str(&format!(". Did you mean: '{near}'?"));
		}
		Err(raise("ImportError", message))
	}

	/// Module `name`, loaded the first time.
	fn load(&mut self, name: &str, package: Option<&str>) -> R<Value> {
		let key = Sym::new(name);
		if let Some(module) = self.state.modules.get(&key) {
			return Ok(module.clone());
		}
		let names = Globals::default();
		names.borrow_mut().insert(sym::NAME, Value::from(name));
		let module =
			Value::Module(Rc::new(Module { name: Rc::from(name), names: Rc::clone(&names) }));
		// A folder's file wins over a module of the same name, as in Python.
		let (text, shown, own) = if let Some((path, text)) = files::module(self.state, name) {
			let shown = files::shown(self.state, &path);
			names
				.borrow_mut()
				.insert(sym::FILE, Value::from(shown.as_str()));
			(text, shown, false)
		} else if modules::fill(self, name, &names)? {
			self.state.modules.insert(key, module.clone());
			let Some(text) = modules::source(name) else {
				return Ok(module);
			};
			(text.to_owned(), format!("<{name}>"), true)
		} else {
			let mut message = format!("No module named '{name}'");
			if let Some(package) = package {
				message.push_str(&format!("; '{package}' is not a package"));
			} else if modules::is_known(name) {
				message.push_str(" (it is not on the demo computer)");
			}
			return Err(raise("ModuleNotFoundError", message));
		};
		self.state.modules.insert(key, module.clone());
		let source = Rc::new(Source { name: Rc::from(shown), text: Rc::from(text), own });
		let run = super::code(&source)
			.map_err(|error| super::syntax_error(&error, &source))
			.and_then(|code| self.module(code, names));
		if let Err(error) = run {
			self.state.modules.shift_remove(&key);
			return Err(error);
		}
		Ok(module)
	}
}

/// Puts `args` in the parameters' places.
fn bind(function: &Function, args: Args, locals: &mut [Option<Value>]) -> R<()> {
	let code = &function.code;
	let name = || match function.attrs.borrow().get(&sym::QUALNAME) {
		Some(Value::Str(name)) => name.to_string(),
		_ => function.name().to_string(),
	};
	let given = args.pos.len();
	let mut pos = args.pos.into_iter();
	for (slot, value) in locals[..code.plain].iter_mut().zip(&mut pos) {
		*slot = Some(value);
	}
	let after = code.plain + code.named;
	if code.star {
		locals[after] = Some(Value::tuple(pos.collect()));
	} else if given > code.plain {
		let needed = code.plain - function.defaults.len();
		let takes = if function.defaults.is_empty() {
			format!("{needed} positional argument{}", plural(needed))
		} else {
			format!("from {needed} to {} positional arguments", code.plain)
		};
		let were = if given == 1 { "was" } else { "were" };
		return Err(type_error(format!("{}() takes {takes} but {given} {were} given", name())));
	}
	let mut rest: Option<Dict> = code.stars.then(Dict::default);
	for (key, value) in args.kw {
		let slot = code.locals[..after]
			.iter()
			.position(|param| *param == key)
			.filter(|&at| at >= code.only_pos);
		if let Some(at) = slot {
			if locals[at].replace(value).is_some() {
				return Err(type_error(format!(
					"{}() got multiple values for argument '{key}'",
					name()
				)));
			}
		} else if let Some(rest) = &mut rest {
			let key = Value::from(&*key.text());
			rest.push(super::ops::hash_str(&key), key, value);
		} else {
			return Err(type_error(format!(
				"{}() got an unexpected keyword argument '{key}'",
				name()
			)));
		}
	}
	if let Some(rest) = rest {
		locals[after + usize::from(code.star)] = Some(Value::dict(rest));
	}
	let first_default = code.plain - function.defaults.len();
	for (at, default) in function.defaults.iter().enumerate() {
		locals[first_default + at].get_or_insert_with(|| default.clone());
	}
	for (key, default) in &function.kw_defaults {
		if let Some(at) = code.locals[..after].iter().position(|param| param == key) {
			locals[at].get_or_insert_with(|| default.clone());
		}
	}
	let missing = |range: std::ops::Range<usize>| -> Vec<String> {
		range
			.filter(|&at| locals[at].is_none())
			.map(|at| format!("'{}'", code.locals[at]))
			.collect()
	};
	for (range, kind) in [(0..code.plain, "positional"), (code.plain..after, "keyword-only")] {
		let names = missing(range);
		if !names.is_empty() {
			let list = match names.as_slice() {
				[one] => one.clone(),
				[a, b] => format!("{a} and {b}"),
				[rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
				[] => String::new(),
			};
			return Err(type_error(format!(
				"{}() missing {} required {kind} argument{}: {list}",
				name(),
				names.len(),
				plural(names.len())
			)));
		}
	}
	Ok(())
}

/// The classes above a class with `bases`, nearest first (C3).
fn linear(bases: &[Rc<Class>]) -> Option<Vec<Rc<Class>>> {
	let mut lists: Vec<Vec<Rc<Class>>> = bases
		.iter()
		.map(|base| std::iter::once(base).chain(&base.above).cloned().collect())
		.collect();
	lists.push(bases.to_vec());
	let mut out = Vec::new();
	loop {
		lists.retain(|list| !list.is_empty());
		if lists.is_empty() {
			return Some(out);
		}
		let next = lists
			.iter()
			.map(|list| &list[0])
			.find(|head| {
				!lists
					.iter()
					.any(|list| list[1..].iter().any(|class| Rc::ptr_eq(class, head)))
			})
			.cloned()?;
		for list in &mut lists {
			if Rc::ptr_eq(&list[0], &next) {
				list.remove(0);
			}
		}
		out.push(next);
	}
}

/// Whether an exception of `class` is caught by `by`, a class or a tuple of
/// them.
fn catches(class: &Rc<Class>, by: &Value) -> R<bool> {
	match by {
		Value::Class(by) if by.ty == Ty::Exception => Ok(class.is(by)),
		Value::Tuple(all) => {
			for by in all.iter() {
				if catches(class, by)? {
					return Ok(true);
				}
			}
			Ok(false)
		},
		_ => {
			Err(type_error("catching classes that do not inherit from BaseException is not allowed"))
		},
	}
}

/// What an exception has besides the attributes it was given.
fn exception_attr(instance: &Rc<Instance>, name: Sym) -> Option<Value> {
	let raised = instance.raised.borrow();
	let value = |error: &Option<Exc>| {
		error
			.as_ref()
			.map_or(Value::None, |error| Value::Instance(Rc::clone(&error.0)))
	};
	let args = instance.attrs.borrow().get(&sym::ARGS).cloned();
	let first = || match args {
		Some(Value::Tuple(args)) => args.first().cloned(),
		_ => None,
	};
	match name {
		sym::CAUSE => Some(value(&raised.cause)),
		sym::CONTEXT => Some(value(&raised.context)),
		sym::TRACEBACK => Some(Value::None),
		sym::VALUE if instance.class.is(&types::exception("StopIteration")) => {
			Some(first().unwrap_or(Value::None))
		},
		sym::CODE if instance.class.is(&types::exception("SystemExit")) => {
			Some(first().unwrap_or(Value::None))
		},
		_ => None,
	}
}

fn recursion() -> Exc {
	raise("RecursionError", "maximum recursion depth exceeded")
}

fn unbound(name: Sym) -> Exc {
	raise(
		"UnboundLocalError",
		format!("cannot access local variable '{name}' where it is not associated with a value"),
	)
}

fn unbound_cell(code: &Code, at: u32) -> Exc {
	let name = code.cells[at as usize];
	if (at as usize) < code.own_cells {
		return unbound(name);
	}
	raise(
		"NameError",
		format!(
			"cannot access free variable '{name}' where it is not associated with a value in \
			 enclosing scope"
		),
	)
}

fn unequal(got: usize, wanted: usize, least: &str) -> Exc {
	raise(
		"ValueError",
		if got > wanted {
			format!("too many values to unpack (expected {wanted})")
		} else {
			format!("not enough values to unpack (expected {least}{wanted}, got {got})")
		},
	)
}

fn not_callable(value: &Value) -> Exc {
	type_error(format!("'{}' object is not callable", types::name_of(value)))
}

fn not_iterable(value: &Value) -> Exc {
	type_error(format!("'{}' object is not iterable", types::name_of(value)))
}

fn not_iterator(value: &Value) -> Exc {
	type_error(format!("'{}' object is not an iterator", types::name_of(value)))
}

/// The name of `among` that `text` most likely misspells.
fn nearest(text: &str, among: impl Iterator<Item = Sym>) -> Option<Rc<str>> {
	let most = text.chars().count().div_ceil(3).min(2);
	if text.len() < 3 {
		return None;
	}
	among
		.map(|name| name.text())
		.filter(|name| {
			!name.starts_with(['#', '.'])
				&& &**name != text
				&& name.starts_with('_') == text.starts_with('_')
		})
		.map(|name| (distance(text, &name), name))
		.filter(|(distance, _)| *distance <= most)
		.min_by_key(|(distance, _)| *distance)
		.map(|(_, name)| name)
}

/// How many letters to add, drop, change or swap to make `a` of `b`.
fn distance(a: &str, b: &str) -> usize {
	let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
	if a.len().abs_diff(b.len()) > 2 {
		return usize::MAX;
	}
	let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
	for i in 0..=a.len() {
		for j in 0..=b.len() {
			rows[i][j] = if i == 0 || j == 0 {
				i + j
			} else {
				let changed = rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
				let mut least = changed.min(rows[i - 1][j] + 1).min(rows[i][j - 1] + 1);
				if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
					least = least.min(rows[i - 2][j - 2] + 1);
				}
				least
			};
		}
	}
	rows[a.len()][b.len()]
}

impl Vm<'_> {
	/// Compiles `text` as code called `name`.
	pub(super) fn compiled(&self, text: &str, name: &str) -> R<Rc<Code>> {
		let source = Rc::new(Source { name: Rc::from(name), text: Rc::from(text), own: false });
		super::code(&source).map_err(|error| super::syntax_error(&error, &source))
	}
}

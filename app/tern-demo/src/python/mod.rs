//! A small Python: the demo computer's `python3` and the kernel of its
//! notebooks.
//!
//! [`Interp`] keeps a session's variables; [`Interp::exec`] runs a piece of
//! source and [`Interp::run_file`] a program. A [`Host`] takes what they
//! print and says when to stop. Source goes through [`lex`], [`parse`] and
//! [`compile`] to the machine in [`vm`]; most of the standard library here
//! is Python itself (`lib/*.py`).
//!
//! Programs read and write files below the home alone, and nothing else: no
//! processes, no network.

mod ast;
mod builtins;
mod compile;
mod files;
mod format;
mod lex;
mod modules;
mod ops;
mod parse;
mod random;
mod types;
mod value;
mod vm;

use std::{
	fmt,
	path::{Path, PathBuf},
	rc::Rc,
	time::Duration,
};

use self::{
	compile::{Code, Source},
	lex::Syntax,
	random::Twister,
	types::raise,
	value::{Exc, Globals, R, Sym, Value, sym},
	vm::{State, Vm},
};

/// Loops and calls a run may take that nobody can interrupt.
const ALONE: u64 = 50_000_000;
/// The same for a run its [`Host`] can stop.
const WATCHED: u64 = 5_000_000_000;

/// Where a run prints and what may stop it.
pub trait Host {
	/// Takes what the program prints.
	fn write(&mut self, text: &str);

	/// Takes what it writes to `sys.stderr`.
	fn write_error(&mut self, text: &str) {
		self.write(text);
	}

	/// Spends `time`: `false` when the program should stop. Asked with no
	/// time every few thousand steps, and by `time.sleep`.
	fn pause(&mut self, time: Duration) -> bool {
		std::thread::sleep(time);
		true
	}

	/// The line the user answers `input(prompt)` with; `None` where nobody
	/// can.
	fn input(&mut self, prompt: &str) -> Option<String> {
		let _ = prompt;
		None
	}

	/// Shows a value (`display(value)`).
	fn display(&mut self, value: Rich) {
		self.write(&format!("{}\n", value.text));
	}
}

/// A value in every form it has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rich {
	/// Its `repr`.
	pub text:     String,
	/// An HTML fragment.
	pub html:     Option<String>,
	/// An SVG document.
	pub svg:      Option<String>,
	/// Markdown.
	pub markdown: Option<String>,
	/// A PNG file.
	pub png:      Option<Vec<u8>>,
}

/// A program that ended with an exception.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
	/// The exception's class.
	pub name:      String,
	/// What it says.
	pub message:   String,
	/// Its traceback, as Python prints it, without a last line break.
	pub traceback: String,
	/// The exit code when it was `sys.exit()`.
	pub exit:      Option<i32>,
}

impl fmt::Display for Failure {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.traceback)
	}
}

/// A completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
	/// The text that replaces what was typed.
	pub text:      String,
	/// `function`, `class`, `module`, `instance` or `keyword`.
	pub kind:      &'static str,
	/// `name(parameters)` of a function or class.
	pub signature: Option<String>,
}

/// A variable of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variable {
	/// Its name.
	pub name:    String,
	/// Its type's name.
	pub kind:    String,
	/// Its length, when it has one.
	pub size:    Option<String>,
	/// The start of its `repr` on one line.
	pub summary: String,
}

/// A Python session.
pub struct Interp {
	state: State,
}

/// A host that hands what is printed to a function.
struct Printer<'a>(&'a mut dyn FnMut(&str));

impl Host for Printer<'_> {
	fn write(&mut self, text: &str) {
		(self.0)(text);
	}
}

impl Interp {
	/// A session in the directory `cwd`, which programs cannot leave.
	pub fn new(cwd: PathBuf) -> Self {
		let cwd = cwd.canonicalize().unwrap_or(cwd);
		let globals = Globals::default();
		globals
			.borrow_mut()
			.insert(sym::NAME, Value::from("__main__"));
		let mut seed = [0u8; 8];
		// Without the system's random numbers a session has the clock's.
		let now = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default();
		seed.copy_from_slice(&(now.as_nanos() as u64).to_le_bytes());
		let seed = u64::from_le_bytes(seed);
		Self {
			state: State {
				globals,
				builtins: builtins::all(),
				modules: value::Names::default(),
				home: cwd.clone(),
				path: cwd.clone(),
				argv: vec![String::new()],
				cwd,
				random: vec![Twister::new(&[seed as u32, (seed >> 32) as u32])],
				limit: ALONE,
			},
		}
	}

	/// Lets programs use every file below `home`, which reads `/Users/demo`.
	#[must_use]
	pub fn home(mut self, home: &Path) -> Self {
		self.state.home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
		self
	}

	/// Runs `source`, handing what it prints to `out`: the `repr` of a last
	/// expression that is not `None`, or the traceback.
	///
	/// # Errors
	/// The traceback when it raised or does not parse.
	pub fn exec(
		&mut self,
		source: &str,
		out: &mut dyn FnMut(&str),
	) -> Result<Option<String>, String> {
		self.state.limit = ALONE;
		match self.execute("<stdin>", source, &mut Printer(out)) {
			Ok(value) => Ok(value.map(|value| value.text)),
			Err(Failure { exit: Some(_), .. }) => Ok(None),
			Err(failure) => Err(failure.traceback),
		}
	}

	/// [`Self::exec`] for `host`, which can stop it.
	///
	/// # Errors
	/// When it raised or does not parse.
	pub fn run(&mut self, source: &str, host: &mut dyn Host) -> Result<Option<String>, Failure> {
		Ok(self
			.run_as("<stdin>", source, host)?
			.map(|value| value.text))
	}

	/// [`Self::run`] with the source called `name` in tracebacks: the last
	/// expression's value in every form it has.
	///
	/// # Errors
	/// When it raised or does not parse.
	pub fn run_as(
		&mut self,
		name: &str,
		source: &str,
		host: &mut dyn Host,
	) -> Result<Option<Rich>, Failure> {
		self.state.limit = WATCHED;
		self.execute(name, source, host)
	}

	/// Runs the program in `file` with `args`, as `python3 file args` does:
	/// prints its traceback itself; its exit code.
	pub fn run_file(&mut self, file: &Path, args: &[String], host: &mut dyn Host) -> i32 {
		let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
		let shown = files::shown(&self.state, &file);
		let text = match std::fs::read(&file) {
			Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
			Err(_) => {
				host.write_error(&format!(
					"python3: can't open file '{shown}': [Errno 2] No such file or directory\n"
				));
				return 2;
			},
		};
		if let Some(dir) = file.parent() {
			self.state.path = dir.to_path_buf();
		}
		self.state.argv = std::iter::once(shown.clone())
			.chain(args.iter().cloned())
			.collect();
		self
			.state
			.globals
			.borrow_mut()
			.insert(sym::FILE, Value::from(shown.as_str()));
		match self.run_as(&shown, &text, host) {
			Ok(_) => 0,
			Err(Failure { exit: Some(code), message, .. }) => {
				if !message.is_empty() {
					host.write_error(&format!("{message}\n"));
				}
				code
			},
			Err(failure) => {
				host.write_error(&format!("{failure}\n"));
				if failure.name == "KeyboardInterrupt" {
					130
				} else {
					1
				}
			},
		}
	}

	fn execute(
		&mut self,
		name: &str,
		source: &str,
		host: &mut dyn Host,
	) -> Result<Option<Rich>, Failure> {
		let source = Rc::new(Source { name: Rc::from(name), text: Rc::from(source), own: false });
		let globals = Rc::clone(&self.state.globals);
		let mut vm = Vm::new(&mut self.state, host);
		let value = code(&source)
			.map_err(|error| syntax_error(&error, &source))
			.and_then(|code| vm.module(code, Rc::clone(&globals)))
			.and_then(|value| {
				if value.is_none() {
					return Ok(None);
				}
				globals.borrow_mut().insert(sym::UNDERSCORE, value.clone());
				vm.rich(&value).map(Some)
			});
		value.map_err(|error| failure(&mut vm, &error))
	}

	/// What could complete `source` at byte `cursor`, best first, and the
	/// byte where the text they replace starts.
	pub fn complete(&mut self, source: &str, cursor: usize) -> (usize, Vec<Match>) {
		let before = source.get(..cursor).unwrap_or(source);
		let start = before
			.rfind(|c: char| c != '_' && !c.is_alphanumeric())
			.map_or(0, |at| at + before[at..].chars().next().map_or(1, char::len_utf8));
		let typed = &before[start..];
		if typed.starts_with(|c: char| c.is_ascii_digit()) {
			return (start, Vec::new());
		}
		let mut quiet = |_: &str| {};
		let mut host = Printer(&mut quiet);
		self.state.limit = ALONE;
		let globals = Rc::clone(&self.state.globals);
		let mut vm = Vm::new(&mut self.state, &mut host);
		let line = before.rsplit('\n').next().unwrap_or("").trim_start();
		let mut found: Vec<(String, Value)> = Vec::new();
		let mut words: Vec<&str> = Vec::new();
		if let Some(owner) = before[..start].strip_suffix('.') {
			if let Some(object) = owner_of(&mut vm, owner) {
				for name in vm.dir(&object) {
					// A property's getter is the program's code: not run for a list.
					let value = match types::class_of(&object).lookup(name) {
						Some(value @ Value::Property(_)) => value,
						_ => vm
							.find_attr(&object, name)
							.ok()
							.flatten()
							.unwrap_or(Value::None),
					};
					found.push((name.to_string(), value));
				}
			}
		} else if (line.starts_with("import ") || line.starts_with("from "))
			&& !line.contains(" import ")
		{
			words.extend(modules::names());
		} else {
			let from = line
				.strip_prefix("from ")
				.and_then(|rest| rest.split_once(" import "))
				.and_then(|(module, _)| vm.import(module.trim(), &own_source()).ok());
			if let Some(module) = from {
				for name in vm.dir(&module) {
					let value = vm
						.find_attr(&module, name)
						.ok()
						.flatten()
						.unwrap_or(Value::None);
					found.push((name.to_string(), value));
				}
			} else {
				let globals = globals.borrow();
				let all = globals.iter().chain(&vm.state.builtins);
				found.extend(all.map(|(name, value)| (name.to_string(), value.clone())));
				words.extend(lex::KEYWORDS);
			}
		}
		let module = line.starts_with("import ") || line.starts_with("from ");
		let mut out: Vec<Match> = Vec::new();
		for (name, value) in found {
			let hidden = name.starts_with(['_', '#']) && !typed.starts_with('_');
			if hidden || !name.starts_with(typed) || out.iter().any(|m| m.text == name) {
				continue;
			}
			let kind = match &value {
				Value::Func(_) | Value::Native(_) | Value::Method(_) => "function",
				Value::Class(_) => "class",
				Value::Module(_) => "module",
				_ => "instance",
			};
			let signature = builtins::signature(&mut vm, &value)
				.ok()
				.flatten()
				.map(|signature| format!("{name}{signature}"));
			out.push(Match { text: name, kind, signature });
		}
		out.extend(
			words
				.iter()
				.filter(|word| word.starts_with(typed))
				.map(|word| Match {
					text:      (*word).to_owned(),
					kind:      if module { "module" } else { "keyword" },
					signature: None,
				}),
		);
		if typed.is_empty() && !before[..start].ends_with('.') && !module {
			out.clear();
		}
		(start, out)
	}

	/// The session's variables, sorted by name.
	pub fn variables(&mut self) -> Vec<Variable> {
		let mut quiet = |_: &str| {};
		let mut host = Printer(&mut quiet);
		self.state.limit = ALONE;
		let globals = Rc::clone(&self.state.globals);
		let mut vm = Vm::new(&mut self.state, &mut host);
		let all: Vec<(String, Value)> = globals
			.borrow()
			.iter()
			.map(|(name, value)| (name.to_string(), value.clone()))
			.filter(|(name, value)| {
				!name.starts_with(['_', '#'])
					&& !matches!(
						value,
						Value::Module(_) | Value::Func(_) | Value::Native(_) | Value::Class(_)
					)
			})
			.collect();
		let mut out: Vec<Variable> = all
			.into_iter()
			.map(|(name, value)| {
				const MOST: usize = 120;
				let text = vm.repr(&value).unwrap_or_else(|_| String::from("…"));
				let mut summary: String = text
					.split_whitespace()
					.collect::<Vec<_>>()
					.join(" ")
					.chars()
					.take(MOST)
					.collect();
				if text.chars().count() > MOST {
					summary.push('…');
				}
				Variable {
					name,
					kind: types::name_of(&value),
					size: vm.len(&value).ok().map(|len| len.to_string()),
					summary,
				}
			})
			.collect();
		out.sort_by(|a, b| a.name.cmp(&b.name));
		out
	}

	/// What there is to say about the name at byte `cursor` of `source`: its
	/// signature and documentation, with its source when `whole`.
	pub fn inspect(&mut self, source: &str, cursor: usize, whole: bool) -> Option<String> {
		let part = |c: char| c == '_' || c == '.' || c.is_alphanumeric();
		let cursor = cursor.min(source.len());
		let start = source
			.get(..cursor)?
			.rfind(|c| !part(c))
			.map_or(0, |at| at + source[at..].chars().next().map_or(1, char::len_utf8));
		let end = source[cursor..]
			.find(|c: char| !part(c) || c == '.')
			.map_or(source.len(), |at| cursor + at);
		let path = source.get(start..end)?.trim_matches('.').to_owned();
		let mut quiet = |_: &str| {};
		let mut host = Printer(&mut quiet);
		self.state.limit = ALONE;
		let mut vm = Vm::new(&mut self.state, &mut host);
		let value = owner_of(&mut vm, &path)?;
		let mut out = String::new();
		match builtins::signature(&mut vm, &value).ok().flatten() {
			Some(signature) => out.push_str(&format!("Signature: {path}{signature}\n")),
			None => out.push_str(&format!("Value: {}\n", vm.repr(&value).ok()?)),
		}
		out.push_str(&format!("Type: {}\n", types::name_of(&value)));
		if let Ok(Some(doc)) = vm.find_attr(&value, sym::DOC)
			&& let Value::Str(doc) = doc
		{
			out.push_str(&format!("Docstring:\n{}\n", doc.trim()));
		}
		if whole && let Value::Func(function) = &value {
			let code = &function.code;
			let lines = code
				.source
				.text
				.lines()
				.skip(code.line as usize - 1)
				.take((code.last_line - code.line + 1) as usize);
			out.push_str("Source:\n");
			for line in lines {
				out.push_str(line);
				out.push('\n');
			}
		}
		Some(out)
	}
}

impl Drop for Interp {
	fn drop(&mut self) {
		// Functions hold the variables that hold them.
		let mut all = vec![std::mem::take(&mut *self.state.globals.borrow_mut())];
		for module in self.state.modules.values() {
			if let Value::Module(module) = module {
				all.push(std::mem::take(&mut *module.names.borrow_mut()));
			}
		}
	}
}

/// Whether `source` is the start of a longer piece: a REPL reads on.
pub fn incomplete(source: &str) -> bool {
	match parse::parse(source) {
		Err(error) => error.open,
		// A block ends with a blank line.
		Ok(body) => {
			let last = source.lines().next_back().unwrap_or("");
			body.last().is_some_and(|stmt| {
				matches!(
					stmt.kind,
					ast::Do::If(..)
						| ast::Do::While(..)
						| ast::Do::For(..)
						| ast::Do::Def(..)
						| ast::Do::Class(_)
						| ast::Do::Try { .. }
						| ast::Do::With(..)
				)
			}) && !last.trim().is_empty()
				&& !source.ends_with("\n\n")
		},
	}
}

/// The value of the dotted name `owner` ends with.
fn owner_of(vm: &mut Vm<'_>, owner: &str) -> Option<Value> {
	let start = owner
		.rfind(|c: char| c != '_' && c != '.' && !c.is_alphanumeric())
		.map_or(0, |at| at + owner[at..].chars().next().map_or(1, char::len_utf8));
	let path = &owner[start..];
	if path.is_empty() {
		// A literal's methods.
		let empty = match owner.chars().next_back()? {
			'"' | '\'' => Value::from(""),
			']' => Value::list(Vec::new()),
			'}' => Value::dict(value::Dict::default()),
			_ => return None,
		};
		return Some(empty);
	}
	let mut parts = path.split('.');
	let first = Sym::new(parts.next()?);
	let known = vm.state.globals.borrow().get(&first).cloned();
	let mut value = known.or_else(|| vm.state.builtins.get(&first).cloned())?;
	for part in parts {
		value = vm.find_attr(&value, Sym::new(part)).ok()??;
	}
	Some(value)
}

/// Compiles `source`.
fn code(source: &Rc<Source>) -> Result<Rc<Code>, Syntax> {
	compile::module(&parse::parse(&source.text)?, Rc::clone(source))
}

/// The source functions in Rust import from.
fn own_source() -> Source {
	Source { name: Rc::from("<demo>"), text: Rc::from(""), own: true }
}

/// The exception for source that is not Python.
fn syntax_error(error: &Syntax, source: &Source) -> Exc {
	let raised = raise(error.kind, error.message.as_str());
	let line = source
		.text
		.lines()
		.nth(error.line as usize - 1)
		.unwrap_or("");
	{
		let mut attrs = raised.0.attrs.borrow_mut();
		for (name, value) in [
			("msg", Value::from(error.message.as_str())),
			("filename", Value::from(&*source.name)),
			("lineno", Value::Int(error.line.into())),
			("offset", Value::Int(i64::from(error.col) + 1)),
			("text", Value::from(line)),
		] {
			attrs.insert(Sym::new(name), value);
		}
	}
	raised
}

/// What a run that raised `error` reports.
fn failure(vm: &mut Vm<'_>, error: &Exc) -> Failure {
	let name = error.0.class.full_name();
	// What an exception says may be the program's own code: it gets no
	// second chance to run on.
	vm.fatal = false;
	if error.is("SystemExit") {
		let (code, message) = builtins::exit_code(vm, error);
		return Failure {
			name,
			message: message.unwrap_or_default(),
			traceback: String::new(),
			exit: Some(code),
		};
	}
	let value = Value::Instance(Rc::clone(&error.0));
	let message = vm
		.str(&value)
		.unwrap_or_else(|_| String::from("<exception str() failed>"));
	let mut traceback = String::new();
	trace(vm, error, 0, &mut traceback);
	Failure { name, message, traceback: traceback.trim_end().to_owned(), exit: None }
}

/// Writes the traceback of `error` after those of what led to it.
fn trace(vm: &mut Vm<'_>, error: &Exc, depth: usize, out: &mut String) {
	const MOST: usize = 8;
	const REPEATS: usize = 3;
	let (cause, context) = {
		let raised = error.0.raised.borrow();
		(raised.cause.clone(), raised.context.clone().filter(|_| !raised.quiet))
	};
	let before = match (&cause, &context) {
		(Some(cause), _) => {
			Some((cause, "The above exception was the direct cause of the following exception:"))
		},
		(None, Some(context)) => {
			Some((context, "During handling of the above exception, another exception occurred:"))
		},
		_ => None,
	};
	if let Some((before, why)) = before
		&& depth < MOST
		&& !Rc::ptr_eq(&before.0, &error.0)
	{
		trace(vm, before, depth + 1, out);
		out.push_str(&format!("\n{why}\n\n"));
	}
	let raised = error.0.raised.borrow();
	if !raised.trace.is_empty() {
		out.push_str("Traceback (most recent call last):\n");
	}
	let mut last = String::new();
	let mut repeats = 0;
	let repeated = |repeats: usize, out: &mut String| {
		if repeats >= REPEATS {
			let more = repeats + 1 - REPEATS;
			let s = if more == 1 { "" } else { "s" };
			out.push_str(&format!("  [Previous line repeated {more} more time{s}]\n"));
		}
	};
	for (code, line) in raised.trace.iter().rev() {
		let mut entry = format!("  File \"{}\", line {line}, in {}\n", code.source.name, code.name);
		if let Some(text) = code.source.text.lines().nth(*line as usize - 1) {
			entry.push_str(&format!("    {}\n", text.trim()));
		}
		if entry == last {
			repeats += 1;
			if repeats >= REPEATS {
				continue;
			}
		} else {
			repeated(repeats, out);
			repeats = 0;
			last.clone_from(&entry);
		}
		out.push_str(&entry);
	}
	repeated(repeats, out);
	drop(raised);
	if error.is("SyntaxError") {
		let attrs = error.0.attrs.borrow();
		let get = |name| attrs.get(&Sym::new(name));
		if let (Some(Value::Str(file)), Some(Value::Int(line)), Some(Value::Str(text))) =
			(get("filename"), get("lineno"), get("text"))
		{
			out.push_str(&format!("  File \"{}\", line {line}\n", &***file));
			let bare = text.trim_start();
			if !bare.is_empty() {
				out.push_str(&format!("    {}\n", bare.trim_end()));
				if let Some(Value::Int(offset)) = get("offset") {
					let indent = text.chars() - bare.chars().count();
					let at = (*offset as usize - 1).saturating_sub(indent);
					out.push_str(&format!("    {}^\n", " ".repeat(at)));
				}
			}
		}
	}
	let value = Value::Instance(Rc::clone(&error.0));
	let message = vm
		.str(&value)
		.unwrap_or_else(|_| String::from("<exception str() failed>"));
	let name = error.0.class.full_name();
	if message.is_empty() {
		out.push_str(&format!("{name}\n"));
	} else {
		out.push_str(&format!("{name}: {message}\n"));
	}
	let notes = error.0.attrs.borrow().get(&sym::NOTES).cloned();
	if let Some(Value::List(notes)) = notes {
		for note in notes.borrow().iter() {
			if let Value::Str(note) = note {
				out.push_str(&format!("{}\n", &***note));
			}
		}
	}
}

impl Vm<'_> {
	/// `value` in every form it has.
	fn rich(&mut self, value: &Value) -> R<Rich> {
		let mut out = Rich { text: self.repr(value)?, ..Rich::default() };
		if matches!(value, Value::Instance(_)) {
			let mut form = |name| -> R<Option<Value>> {
				Ok(self
					.custom(value, name, Vec::new())?
					.filter(|value| !value.is_none()))
			};
			let text = |value: Option<Value>| match value {
				Some(Value::Str(text)) => Some(text.to_string()),
				_ => None,
			};
			out.html = text(form(sym::REPR_HTML)?);
			out.svg = text(form(sym::REPR_SVG)?);
			out.markdown = text(form(sym::REPR_MARKDOWN)?);
			if let Some(Value::Bytes(png)) = form(sym::REPR_PNG)? {
				out.png = Some(png.to_vec());
			}
		} else if let Value::List(list) = value {
			let items = list.borrow().clone();
			out.html = self.table(&items)?;
		}
		Ok(out)
	}

	/// A list of dicts as an HTML table, `None` when it is another list.
	fn table(&mut self, items: &[Value]) -> R<Option<String>> {
		const ROWS: usize = 100;
		let escape = |text: &str| {
			text
				.replace('&', "&amp;")
				.replace('<', "&lt;")
				.replace('>', "&gt;")
		};
		let mut columns: Vec<String> = Vec::new();
		let mut rows = Vec::new();
		for item in items.iter().take(ROWS) {
			let Value::Dict(dict) = item else {
				return Ok(None);
			};
			let mut row = Vec::new();
			for (key, value) in self.pairs(&Value::Dict(Rc::clone(dict)))? {
				let Value::Str(key) = key else {
					return Ok(None);
				};
				if !columns.iter().any(|column| **column == **key) {
					columns.push(key.to_string());
				}
				row.push((key.to_string(), self.str(&value)?));
			}
			rows.push(row);
		}
		if columns.is_empty() {
			return Ok(None);
		}
		let mut out = String::from("<table><thead><tr>");
		for column in &columns {
			out.push_str(&format!("<th>{}</th>", escape(column)));
		}
		out.push_str("</tr></thead><tbody>");
		for row in rows {
			out.push_str("<tr>");
			for column in &columns {
				let value = row
					.iter()
					.find(|(key, _)| key == column)
					.map_or("", |(_, v)| v);
				out.push_str(&format!("<td>{}</td>", escape(value)));
			}
			out.push_str("</tr>");
		}
		out.push_str("</tbody></table>");
		if items.len() > ROWS {
			out.push_str(&format!("<p>{} more rows</p>", items.len() - ROWS));
		}
		Ok(Some(out))
	}
}

/// The version of Python programs are told, as `3.13.0`.
pub fn version() -> String {
	let (major, minor, micro) = modules::VERSION;
	format!("{major}.{minor}.{micro}")
}

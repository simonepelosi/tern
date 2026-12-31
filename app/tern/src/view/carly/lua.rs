//! Carly's conversation-local Luau REPL and sliced awaitable driver.

use std::{
	cell::RefCell,
	collections::{HashMap, HashSet, VecDeque},
	fmt::Write as _,
	rc::Rc,
	time::{Duration, Instant},
};

use mlua::{
	AnyUserData, Function, Lua, MetaMethod, MultiValue, ObjectLike, Table, Thread, UserData,
	UserDataMethods, Value,
};
use serde_json::json;
use tern_carly::{Answer, Call, Image, Origin, Tool, ToolState};
use tern_plugins::{
	clock::Clock,
	vm::{Awaitable, Context, Owner, Profile, Setup, Slice, Step, Vm},
};

use super::tools::{Outcome, Pending};
use crate::{
	plugins::{cx, ops::Caller},
	view::Tern,
};

const PRELUDE: &str = r"
local is_root, is_awaitable = __root, __awaitable
__root, __awaitable = nil, nil
function await(a)
	if not is_root() then error('await: only at the top of a lua call, not inside your own coroutines', 2) end
	if not is_awaitable(a) then return a end
	local result, err = coroutine.yield(a)
	if err ~= nil then error(err, 2) end
	return result
end
function await_all(items)
	if not is_root() then error('await: only at the top of a lua call, not inside your own coroutines', 2) end
	if #items == 0 then return {} end
	local result, err = coroutine.yield(items)
	if err ~= nil then error(err, 2) end
	return result
end
plugins = setmetatable({}, {
	__index = function(_, id)
		if not cx:_plugin_has(id) then return nil end
		return setmetatable({}, {
			__index = function(_, name)
				if not cx:_plugin_has(id, name) then return nil end
				return function(...) return cx:_plugin_export(id, name, ...) end
			end,
		})
	end,
})
";
const TYPES: &str = include_str!("../../../../tern-plugins/types/tern.d.luau");
const CPU: Duration = Duration::from_secs(1);
const SOFT: Duration = Duration::from_millis(8);
const HARD: Duration = Duration::from_millis(50);
const PART: usize = 8 * 1024;
/// The most images one `lua` call may [`see`](install_see).
const SEE_COUNT: usize = 8;
/// The largest file `see` reads.
const SEE_BYTES: u64 = 5 * 1024 * 1024;

/// Images `see` read since the running call last collected them.
#[derive(Default)]
struct Seen {
	/// Each image with its path as the code gave it, in `see` order.
	images: Vec<(String, Image)>,
	/// How many images the running call already holds.
	base:   usize,
}

/// A stable facade that resolves methods against the current call's scoped
/// context.
struct CxProxy {
	domain:   Option<&'static str>,
	children: HashMap<&'static str, AnyUserData>,
	methods:  RefCell<HashMap<Rc<str>, Function>>,
}

impl CxProxy {
	fn target(&self, lua: &Lua) -> mlua::Result<AnyUserData> {
		let root = cx::current(lua)?;
		match self.domain {
			Some(domain) => root.get(domain),
			None => Ok(root),
		}
	}
}

impl UserData for CxProxy {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("<cx>"));
		methods.add_meta_method(MetaMethod::Index, |lua, proxy, key: mlua::LuaString| {
			let text = key.to_str()?;
			let text: &str = &text;
			if let Some(child) = proxy.children.get(text) {
				return Ok(Value::UserData(child.clone()));
			}
			if let Some(method) = proxy.methods.borrow().get(text) {
				return Ok(Value::Function(method.clone()));
			}
			let value: Value = proxy.target(lua)?.get(key)?;
			if !matches!(value, Value::Function(_)) {
				return Ok(value);
			}
			let domain = proxy.domain;
			let name: Rc<str> = Rc::from(text);
			let method_name = Rc::clone(&name);
			let method = lua.create_function(move |lua, mut args: MultiValue| {
				let Some(Value::UserData(receiver)) = args.pop_front() else {
					let path =
						domain.map_or_else(|| String::from("cx"), |domain| format!("cx.{domain}"));
					return Err(mlua::Error::runtime(format!(
						"call {path}:{method_name}(…) with a colon; {path}.{method_name}(…) passes no \
						 context"
					)));
				};
				let receiver = receiver.borrow::<Self>()?;
				if receiver.domain != domain {
					return Err(mlua::Error::runtime("cx method received a different context"));
				}
				let target = receiver.target(lua)?;
				target.call_method::<MultiValue>(method_name.as_ref(), args)
			})?;
			proxy.methods.borrow_mut().insert(name, method.clone());
			Ok(Value::Function(method))
		});
	}
}

fn install_cx(lua: &Lua) -> mlua::Result<()> {
	let mut children = HashMap::new();
	for domain in cx::SPACES.iter().map(|s| s.name) {
		children.insert(
			domain,
			lua.create_userdata(CxProxy {
				domain:   Some(domain),
				children: HashMap::new(),
				methods:  RefCell::default(),
			})?,
		);
	}
	let proxy =
		lua.create_userdata(CxProxy { domain: None, children, methods: RefCell::default() })?;
	lua.globals().set("cx", proxy)
}

/// Scratch state that survives calls until the omp conversation changes.
pub struct State {
	vm:           Rc<Vm>,
	conversation: u64,
	next:         u64,
	root:         Rc<RefCell<Option<Thread>>>,
	callers:      HashMap<u64, Caller>,
	steps:        Vec<(u64, String)>,
	ready:        VecDeque<tern_plugins::vm::Ready>,
	canvas:       Rc<RefCell<Vec<Function>>>,
	seen:         Rc<RefCell<Seen>>,
}

/// One tool coroutine, including its accumulated output and wait group.
pub struct LuaCall {
	vm:           Rc<Vm>,
	thread:       Thread,
	caller:       Caller,
	conversation: u64,
	n:            u64,
	deadline:     Instant,
	timeout:      u64,
	cpu:          Duration,
	checked:      Instant,
	prints:       String,
	blocked:      Vec<Waiting>,
	group:        bool,
	root:         Rc<RefCell<Option<Thread>>>,
	seen:         Rc<RefCell<Seen>>,
	images:       Vec<(String, Image)>,
}

struct Waiting {
	id:     u64,
	kind:   &'static str,
	result: Option<Result<Value, String>>,
}

impl State {
	/// The VM holding this conversation's globals and awaitables.
	pub fn vm(&self) -> &Vm {
		&self.vm
	}
}

impl LuaCall {
	/// Takes the prints and `see` images produced while this call stepped.
	fn collect(&mut self) {
		self.prints.push_str(&self.vm.take_prints());
		let mut seen = self.seen.borrow_mut();
		self.images.append(&mut seen.images);
		seen.base = self.images.len();
	}

	/// Cancels plugin exports owned by this tool without touching other tools.
	pub(crate) fn cancel(&self, app: &Tern) {
		crate::plugins::cancel_exports(app, self.vm.lua(), self.n);
	}

	/// Allows a frame to drain window callbacks before a headless command
	/// retries.
	pub fn due(&self, now: Instant) -> bool {
		now >= self.deadline.min(self.checked + SOFT)
	}

	/// A slice resumes on the next frame; blocked calls poll without spinning.
	pub fn next(&self) -> Instant {
		if self.blocked.is_empty() {
			Instant::now()
		} else {
			self
				.deadline
				.min(Instant::now() + Duration::from_millis(16))
		}
	}
}

/// The model-visible schema of the Lua REPL.
pub fn definition() -> Tool {
	Tool {
		name:        "lua".into(),
		label:       "Run Lua".into(),
		description: String::from(
			"Run Luau in Carly's own window VM. Globals persist in this conversation. cx.session \
			 reads panes and tabs; cx.layout arranges them; cx:run/open/command act in the window. \
			 The ordinary plugin APIs expose environment, files, processes, network and window \
			 actions; loadstring and file-module require are available. await(x) waits for process, \
			 fetch, sleep or terminal settle awaitables; synchronous values pass through unchanged. \
			 Prints and return values are your answer; see(path) shows you an image file with it. \
			 help() lists topics; help('cx.layout') shows declarations.",
		),
		parameters:  json!({ "type": "object", "properties": {
			"code": { "type": "string", "description": "A Luau chunk; return a value to see it." },
			"timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000,
				"description": "Wall time including awaits (default 30000, max 120000)." }
		}, "required": ["code"] }),
	}
}

fn conversation(app: &Tern) -> u64 {
	app.carly
		.brain
		.as_ref()
		.map_or_default(super::brain::Brain::conversation)
}

fn create(app: &Tern) -> Result<State, String> {
	let workspace = super::workspace().ok_or("Carly needs a configuration directory")?;
	let snippets = workspace.join("snippets");
	std::fs::create_dir_all(&snippets).map_err(|e| format!("cannot create Carly snippets: {e}"))?;
	let cache = stencil_os::user::Env::current()
		.cache_dir("Tern")
		.ok_or("Carly needs a cache directory")?;
	let key = app.session.window_key();
	let data = cache
		.join("carly")
		.join(if key.is_empty() { "main" } else { key })
		.join("lua");
	let vm = Rc::new(Vm::new(Setup {
		context: Context::Window,
		owner: Owner {
			id: String::from("carly"),
			name: String::from("Carly"),
			dir: snippets,
			..Owner::default()
		},
		data,
		wake: app.service_wake(super::Capability::Carly),
		profile: Profile::Carly,
		clock: Clock::default(),
	})?);
	install_cx(vm.lua()).map_err(|error| error.to_string())?;
	let root: Rc<RefCell<Option<Thread>>> = Rc::new(RefCell::new(None));
	install_prelude(vm.lua(), &root).map_err(|e| e.to_string())?;
	vm.lua()
		.globals()
		.set(
			"help",
			vm.lua()
				.create_function(|lua, topic: Option<String>| {
					let cx: mlua::AnyUserData = lua.globals().get("cx")?;
					if let Some(id) = topic.as_deref().and_then(|t| t.strip_prefix("plugins.")) {
						let text: String = cx.call_method("_plugin_help", id)?;
						return Ok(if text.is_empty() {
							format!("No exports for plugins.{id}")
						} else {
							text
						});
					}
					let mut text = help(topic.as_deref());
					if topic.is_none() {
						let exports: String = cx.call_method("_plugin_help", ())?;
						if !exports.is_empty() {
							text.push_str("\nPlugin exports:\n");
							text.push_str(&exports);
						}
					}
					Ok(text)
				})
				.map_err(|e| e.to_string())?,
		)
		.map_err(|e| e.to_string())?;
	let canvas = Rc::new(RefCell::new(Vec::new()));
	install_canvas(&vm, &canvas).map_err(|error| error.to_string())?;
	let seen = Rc::new(RefCell::new(Seen::default()));
	install_see(vm.lua(), &seen).map_err(|error| error.to_string())?;
	Ok(State {
		vm,
		conversation: conversation(app),
		next: 0,
		root,
		callers: HashMap::new(),
		steps: Vec::new(),
		ready: VecDeque::new(),
		canvas,
		seen,
	})
}

fn install_prelude(lua: &Lua, root: &Rc<RefCell<Option<Thread>>>) -> mlua::Result<()> {
	let current = Rc::clone(root);
	lua.globals().set(
		"__root",
		lua.create_function(move |lua, ()| {
			Ok(current
				.borrow()
				.as_ref()
				.is_some_and(|root| *root == lua.current_thread()))
		})?,
	)?;
	lua.globals().set(
		"__awaitable",
		lua.create_function(|_, value: Value| {
			Ok(matches!(value, Value::UserData(data) if data.is::<Awaitable>()))
		})?,
	)?;
	lua.load(PRELUDE).set_name("=carly-prelude").exec()
}

/// Installs `see(path)`, which reads a PNG, JPEG, GIF or WebP up to
/// [`SEE_BYTES`] for the running call's answer to show the model.
fn install_see(lua: &Lua, seen: &Rc<RefCell<Seen>>) -> mlua::Result<()> {
	let seen = Rc::clone(seen);
	lua.globals().set(
		"see",
		lua.create_function(move |_, path: String| {
			let fail = |why: &str| mlua::Error::runtime(format!("see: {path}: {why}"));
			let full = if let Some(rest) = path.strip_prefix("~/") {
				stencil_os::user::home()
					.ok_or_else(|| fail("no home directory"))?
					.join(rest)
			} else if std::path::Path::new(&path).is_absolute() {
				std::path::PathBuf::from(&path)
			} else {
				return Err(fail("needs an absolute or ~/ path"));
			};
			{
				let seen = seen.borrow();
				if seen.base + seen.images.len() >= SEE_COUNT {
					return Err(fail(&format!("at most {SEE_COUNT} images per lua call")));
				}
			}
			let image = super::attach::read_image(&full, Some(SEE_BYTES)).map_err(|why| fail(&why))?;
			seen.borrow_mut().images.push((path.clone(), image));
			Ok(())
		})?,
	)
}

fn install_canvas(vm: &Vm, handlers: &Rc<RefCell<Vec<Function>>>) -> mlua::Result<()> {
	let lua = vm.lua();
	let tern: Table = lua.globals().get("tern")?;
	let carly = match tern.get::<Option<Table>>("carly")? {
		Some(carly) => carly,
		None => lua.create_table()?,
	};
	crate::plugins::install_carly_tasks(lua, &carly)?;
	let handlers = Rc::clone(handlers);
	carly.set(
		"on_canvas",
		lua.create_function(move |_, handler: Function| {
			handlers.borrow_mut().push(handler);
			Ok(())
		})?,
	)?;
	tern.set("carly", carly)
}

/// Runs this conversation's canvas handlers with a fresh action context.
pub fn canvas_action(app: &mut Tern, event: &serde_json::Value) -> bool {
	let epoch = conversation(app);
	let Some(state) = app.carly.lua.as_mut() else {
		return false;
	};
	if state.conversation != epoch {
		return false;
	}
	let handlers = state.canvas.borrow().clone();
	if handlers.is_empty() {
		return false;
	}
	let vm = state.vm.clone();
	state.next += 1;
	let n = state.next;
	let caller = Caller::Carly {
		origin: Origin::Action,
		turn:   app
			.carly
			.brain
			.as_ref()
			.map_or_default(super::brain::Brain::turn),
	};
	state.callers.insert(n, caller.clone());
	vm.set_callback_scope(n);
	let handled = handlers.iter().any(|handler| {
		let result = cx::scoped(vm.lua(), app, &caller, |_| {
			let cx: AnyUserData = vm.lua().globals().get("cx")?;
			let payload = crate::plugins::canvas_table(vm.lua(), event)?;
			vm.call("canvas_action", HARD, |_| handler.call::<Value>((payload, cx)))
				.map_err(|error| mlua::Error::runtime(error.message))
		});
		match result {
			Ok(value) => !matches!(value, Value::Nil | Value::Boolean(false)),
			Err(error) => {
				app.session.out.toast(crate::session::Toast {
					level: stencil_kit::ToastLevel::Error,
					text:  String::from("Carly: canvas action failed"),
					sub:   error.to_string(),
					pane:  event.get("pane").and_then(serde_json::Value::as_u64),
				});
				false
			},
		}
	});
	process_steps(app, &vm, n);
	app.render();
	handled
}

/// Compiles and starts a Lua tool, lazily creating its conversation VM.
pub fn run(app: &mut Tern, call: &Call) -> Outcome {
	let Some(code) = call.args.get("code").and_then(serde_json::Value::as_str) else {
		return Answer::err("lua needs code").into();
	};
	let started = Instant::now();
	let epoch = conversation(app);
	if app
		.carly
		.lua
		.as_ref()
		.is_some_and(|state| state.conversation != epoch)
		&& let Some(state) = app.carly.lua.take()
	{
		crate::plugins::pending::cancel(app, state.vm.lua());
	}
	if app.carly.lua.is_none() {
		match create(app) {
			Ok(state) => app.carly.lua = Some(state),
			Err(error) => return Answer::err(error).into(),
		}
	}
	let turn = app
		.carly
		.brain
		.as_ref()
		.map_or_default(super::brain::Brain::turn);
	let state = app.carly.lua.as_mut().expect("Lua state just created");
	state.next += 1;
	let thread = match state.vm.load(&format!("lua#{}", state.next), code) {
		Ok(thread) => thread,
		Err(error) => {
			return Answer::err(prefix(
				state.next,
				&format!("error: {}", traceback(&error.to_string())),
			))
			.into();
		},
	};
	let timeout = call
		.args
		.get("timeout_ms")
		.and_then(serde_json::Value::as_u64)
		.unwrap_or(30_000)
		.clamp(1, 120_000);
	let mut pending = LuaCall {
		vm: state.vm.clone(),
		thread,
		caller: Caller::Carly { origin: call.origin, turn },
		conversation: epoch,
		n: state.next,
		deadline: started + Duration::from_millis(timeout),
		timeout,
		cpu: Duration::ZERO,
		checked: started,
		prints: String::new(),
		blocked: Vec::new(),
		group: false,
		root: state.root.clone(),
		seen: state.seen.clone(),
		images: Vec::new(),
	};
	state.callers.insert(pending.n, pending.caller.clone());
	match step(app, &mut pending, Instant::now()) {
		Some(answer) => Outcome::Now(answer),
		None => Outcome::Wait(Pending::Lua(pending)),
	}
}

/// Advances a coroutine by one bounded slice, or collects its await group.
pub fn step(app: &mut Tern, call: &mut LuaCall, now: Instant) -> Option<Answer> {
	call.checked = now;
	if conversation(app) != call.conversation || app.carly.lua.is_none() {
		return Some(Answer::err("Lua state reset"));
	}
	if now >= call.deadline {
		call.cancel(app);
		let waiting = call.blocked.first().map_or("slice", |w| w.kind);
		return Some(failed(
			call,
			format!("lua#{} timed out after {} ms (waiting for {waiting})", call.n, call.timeout),
		));
	}
	if call.cpu >= CPU {
		return Some(failed(call, format!("lua#{} ran 1000 ms of CPU", call.n)));
	}
	*call.seen.borrow_mut() = Seen { images: Vec::new(), base: call.images.len() };
	match callbacks(app, &call.vm) {
		Ok(cpu) => call.cpu += cpu,
		Err(error) => {
			call.collect();
			return Some(failed(call, error));
		},
	}
	call.collect();
	call.vm.set_callback_scope(call.n);
	process_steps(app, &call.vm, call.n);
	let mut args = MultiValue::new();
	if !call.blocked.is_empty() {
		for index in 0..call.blocked.len() {
			if call.blocked[index].result.is_none() {
				let id = call.blocked[index].id;
				call.blocked[index].result = call.blocked[..index]
					.iter()
					.find(|wait| wait.id == id)
					.and_then(|wait| wait.result.clone())
					.or_else(|| call.vm.outcome(id));
			}
		}
		if call.blocked.iter().any(|w| w.result.is_none()) {
			return None;
		}
		let mut results = Vec::new();
		let mut error = None;
		for wait in &mut call.blocked {
			match wait.result.take().expect("all waits completed") {
				Ok(value) => results.push(value),
				Err(why) => {
					error = Some(why);
					results.push(Value::Nil);
				},
			}
		}
		let value = if call.group {
			match call.vm.lua().create_sequence_from(results) {
				Ok(table) => Value::Table(table),
				Err(error) => return Some(failed(call, error.to_string())),
			}
		} else {
			results.into_iter().next().unwrap_or(Value::Nil)
		};
		let err = error
			.map(|error| call.vm.lua().create_string(error))
			.transpose();
		match err {
			Ok(err) => args = MultiValue::from_vec(vec![value, err.map_or(Value::Nil, Value::String)]),
			Err(error) => return Some(failed(call, error.to_string())),
		}
		call.blocked.clear();
	}
	if call.cpu >= CPU {
		return Some(failed(call, format!("lua#{} ran 1000 ms of CPU", call.n)));
	}
	*call.root.borrow_mut() = Some(call.thread.clone());
	let start = Instant::now();
	let result = cx::scoped(call.vm.lua(), app, &call.caller, |_| {
		let step = call
			.vm
			.resume(&call.thread, args, Slice { soft: SOFT, hard: HARD });
		call.prints.push_str(&call.vm.take_prints());
		let formatted = match &step {
			Step::Done(values) => Some(
				call
					.vm
					.call(&format!("lua#{}-inspect", call.n), HARD, |_| {
						let returned = returns(values)?;
						call.prints.push_str(&call.vm.take_prints());
						Ok(combine(&call.prints, (!values.is_empty()).then_some(returned.as_str())))
					})
					.map_err(|error| mlua::Error::runtime(error.message))?,
			),
			_ => None,
		};
		Ok((step, formatted))
	});
	call.cpu += start.elapsed();
	*call.root.borrow_mut() = None;
	call.collect();
	if call.cpu >= CPU {
		return Some(failed(call, format!("lua#{} ran 1000 ms of CPU", call.n)));
	}
	if Instant::now() >= call.deadline {
		return Some(failed(
			call,
			format!("lua#{} timed out after {} ms (waiting for slice)", call.n, call.timeout),
		));
	}
	process_steps(app, &call.vm, call.n);
	match result {
		Err(error) => Some(failed(call, error.to_string())),
		Ok((Step::Failed(error), _)) => Some(failed(call, error)),
		Ok((Step::Preempted, _)) => None,
		Ok((Step::Done(values), formatted)) => {
			let _ = call
				.vm
				.lua()
				.globals()
				.set("_", values.front().cloned().unwrap_or(Value::Nil));
			let _ = call.vm.lua().globals().set("_out", call.prints.as_str());
			let mut text = formatted.expect("completed values formatted");
			for (index, (path, _)) in call.images.iter().enumerate() {
				if !text.is_empty() && !text.ends_with('\n') {
					text.push('\n');
				}
				let _ = write!(text, "[image {}: {path}]", index + 1);
			}
			let answer = Answer::ok(prefix(call.n, &text));
			Some(
				call
					.images
					.drain(..)
					.fold(answer, |answer, (_, image)| answer.with_image(image)),
			)
		},
		Ok((Step::Yielded(values), _)) => {
			let value = values.front()?;
			call.group = false;
			let waits = match value {
				Value::UserData(data) => data.borrow::<Awaitable>().map(|a| vec![(a.id, a.kind)]),
				Value::Table(table) => {
					call.group = true;
					table
						.clone()
						.sequence_values::<mlua::AnyUserData>()
						.map(|data| {
							let data = data?;
							let a = data.borrow::<Awaitable>()?;
							Ok((a.id, a.kind))
						})
						.collect::<mlua::Result<Vec<_>>>()
				},
				_ => Err(mlua::Error::runtime("await expects an awaitable or await_all group")),
			};
			match waits {
				Ok(waits) if !waits.is_empty() => {
					call.blocked = waits
						.into_iter()
						.map(|(id, kind)| Waiting { id, kind, result: None })
						.collect();
					None
				},
				Ok(_) => Some(failed(call, String::from("await_all expects a nonempty group"))),
				Err(error) => Some(failed(call, error.to_string())),
			}
		},
	}
}

/// Shows the VM's processes as command steps of the running turn: new ones
/// running, finished ones done or failed (on whichever turn holds them).
fn process_steps(app: &mut Tern, vm: &Vm, n: u64) {
	let mut changed = false;
	for (id, argv) in vm.take_processes() {
		let step = format!("lua#{n}-process-{id}");
		super::record(app, super::Step {
			id:      step.clone(),
			label:   argv.join(" "),
			state:   ToolState::Running,
			command: true,
		});
		if let Some(state) = &mut app.carly.lua {
			state.steps.push((id, step));
		}
		changed = true;
	}
	for (id, success) in vm.take_process_outcomes() {
		let step = app.carly.lua.as_mut().and_then(|state| {
			let index = state.steps.iter().position(|(process, _)| *process == id)?;
			Some(state.steps.remove(index).1)
		});
		if let Some(step) = step {
			for turn in &mut app.carly.turns {
				if let Some(known) = turn.steps.iter_mut().find(|s| s.id == step) {
					known.state = if success {
						ToolState::Done
					} else {
						ToolState::Failed
					};
					changed = true;
					break;
				}
			}
		}
	}
	if changed {
		super::sync(app);
	}
}

fn callbacks(app: &mut Tern, vm: &Vm) -> Result<Duration, String> {
	let mut cpu = Duration::ZERO;
	let ready = vm.ready();
	if let Some(state) = &mut app.carly.lua {
		state.ready.extend(ready);
	}
	while cpu < SOFT {
		let Some(ready) = app
			.carly
			.lua
			.as_mut()
			.and_then(|state| state.ready.pop_front())
		else {
			break;
		};
		let caller = app
			.carly
			.lua
			.as_ref()
			.and_then(|state| state.callers.get(&ready.scope))
			.cloned()
			.ok_or_else(|| String::from("Lua callback has no originating call"))?;
		vm.set_callback_scope(ready.scope);
		let start = Instant::now();
		cx::scoped(vm.lua(), app, &caller, |_| {
			let cx: AnyUserData = vm.lua().globals().get("cx")?;
			let mut args = ready.args;
			args.push(Value::UserData(cx));
			vm.call(&format!("lua#{}-{}", ready.scope, ready.hook), HARD, |_| {
				ready.func.call::<()>(MultiValue::from_vec(args))
			})
			.map_err(|error| mlua::Error::runtime(error.message))
		})
		.map_err(|error| error.to_string())?;
		cpu += start.elapsed();
	}
	Ok(cpu)
}

/// Runs detached VM callbacks and updates steps even after their tool returned.
pub fn poll(app: &mut Tern) {
	if app
		.carly
		.lua
		.as_ref()
		.is_some_and(|state| state.conversation != conversation(app))
		&& let Some(state) = app.carly.lua.take()
	{
		crate::plugins::pending::cancel(app, state.vm.lua());
	}
	if app
		.carly
		.waits
		.iter()
		.any(|(_, wait)| matches!(wait, Pending::Lua(_)))
	{
		return;
	}
	// The `carly tool` world commands run where omp does, not on iOS.
	#[cfg(hosts)]
	if matches!(app.carly.world, Some(Pending::Lua(_))) {
		return;
	}
	let Some(state) = &app.carly.lua else {
		return;
	};
	if state.conversation != conversation(app) {
		return;
	}
	let vm = state.vm.clone();
	let n = state.next;
	if let Err(error) = callbacks(app, &vm) {
		tracing::warn!(%error, "Carly Lua callback failed");
	}
	process_steps(app, &vm, n);
}

/// The earliest sleep or timer in Carly's scratch VM.
pub fn deadline(app: &Tern) -> Option<Instant> {
	app.carly.lua.as_ref().and_then(|state| {
		if state.ready.is_empty() {
			state.vm.next_deadline()
		} else {
			Some(Instant::now())
		}
	})
}

fn failed(call: &LuaCall, why: String) -> Answer {
	let _ = call.vm.lua().globals().set("_out", call.prints.as_str());
	let error = cap(&format!("error: {}", traceback(&why)), PART);
	let text = format!(
		"{}{}{error}",
		cap(&call.prints, PART),
		if call.prints.is_empty() || call.prints.ends_with('\n') {
			""
		} else {
			"\n"
		}
	);
	Answer::err(prefix(call.n, &cap(&text, 16 * 1024 - 64)))
}

fn prefix(call: u64, text: &str) -> String {
	let notice = if call == 1 {
		"(fresh Lua state: earlier globals are gone)\n"
	} else {
		""
	};
	format!("{notice}{}", cap(text, 16 * 1024 - notice.len()))
}

fn traceback(text: &str) -> String {
	let mut out = String::new();
	let mut hidden = false;
	for (n, line) in text.lines().enumerate() {
		if n == 0 || line.contains("lua#") || line == "stack traceback:" {
			if hidden {
				out.push_str("\n…");
				hidden = false;
			}
			if !out.is_empty() {
				out.push('\n');
			}
			let line = line.trim();
			out.push_str(line.strip_prefix("runtime error: ").unwrap_or(line));
		} else {
			hidden = true;
		}
	}
	if hidden {
		out.push_str("\n…");
	}
	out
}

fn returns(values: &MultiValue) -> mlua::Result<String> {
	Ok(if values.len() == 1 {
		match values.front() {
			Some(Value::String(s)) => s.to_string_lossy(),
			Some(value) => inspect(value, 0, &mut HashSet::new())?,
			None => String::new(),
		}
	} else {
		values
			.iter()
			.map(|value| inspect(value, 0, &mut HashSet::new()))
			.collect::<mlua::Result<Vec<_>>>()?
			.join(", ")
	})
}

fn combine(prints: &str, returned: Option<&str>) -> String {
	let mut out = cap(prints, PART);
	if let Some(returned) = returned {
		if !out.is_empty() && !out.ends_with('\n') {
			out.push('\n');
		}
		out.push_str("→ ");
		out.push_str(&cap(returned, PART - 4));
	}
	if out.is_empty() {
		out.push_str("(no output)");
	}
	out
}

#[cfg(test)]
fn answer(prints: &str, values: &MultiValue) -> mlua::Result<String> {
	let returned = returns(values)?;
	Ok(combine(prints, (!values.is_empty()).then_some(returned.as_str())))
}

fn cap(text: &str, max: usize) -> String {
	if text.len() <= max {
		return text.to_owned();
	}
	let first = text.floor_char_boundary(2048.min(max / 4));
	let last = text.ceil_char_boundary(text.len().saturating_sub(max.saturating_sub(first + 64)));
	format!("{}\n… {} bytes cut …\n{}", &text[..first], last - first, &text[last..])
}

fn quoted(text: &str) -> String {
	if text.len() > 200 || text.contains('\n') {
		let mut level = 2;
		while text.contains(&format!("]{}]", "=".repeat(level))) {
			level += 1;
		}
		let eq = "=".repeat(level);
		format!("[{eq}[{text}]{eq}]")
	} else {
		format!("{text:?}")
	}
}

fn number(value: f64) -> String {
	if !value.is_finite() || value == 0.0 {
		return value.to_string();
	}
	let scientific = format!("{value:.13e}");
	let (mantissa, exponent) = scientific.split_once('e').expect("scientific notation");
	let exponent: i32 = exponent.parse().expect("numeric exponent");
	if (-4..14).contains(&exponent) {
		let precision = (13 - exponent).max(0) as usize;
		let rounded: f64 = scientific.parse().unwrap_or(value);
		let fixed = format!("{rounded:.precision$}");
		if fixed.contains('.') {
			fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
		} else {
			fixed
		}
	} else {
		format!("{}e{exponent:+}", mantissa.trim_end_matches('0').trim_end_matches('.'))
	}
}

fn array_index(key: &Value, len: usize) -> Option<usize> {
	let index = match key {
		Value::Integer(n) => usize::try_from(*n).ok()?,
		Value::Number(n) if n.is_finite() && n.fract() == 0.0 && *n > 0.0 => *n as usize,
		_ => return None,
	};
	(index > 0 && index <= len).then_some(index)
}

fn inspect(value: &Value, depth: usize, path: &mut HashSet<usize>) -> mlua::Result<String> {
	Ok(match value {
		Value::Nil => String::from("nil"),
		Value::Boolean(value) => value.to_string(),
		Value::Integer(value) => value.to_string(),
		Value::Number(value) => number(*value),
		Value::String(value) => quoted(&value.to_string_lossy()),
		Value::Function(_) => String::from("<function>"),
		Value::LightUserData(value) if value.0.is_null() => String::from("null"),
		Value::UserData(value) => {
			if let Ok(a) = value.borrow::<Awaitable>() {
				return Ok(format!("<awaitable {}>", a.kind));
			}
			if let Some(func) = value
				.metatable()
				.ok()
				.and_then(|mt| mt.get::<mlua::Function>("__tostring").ok())
			{
				func.call::<String>(value.clone())?
			} else {
				String::from("<userdata>")
			}
		},
		Value::Table(table) => {
			let id = table.to_pointer().addr();
			if path.contains(&id) {
				return Ok(String::from("<cycle>"));
			}
			if depth >= 4 {
				return Ok(String::from("{…}"));
			}
			path.insert(id);
			let len = table.raw_len();
			let mut entries: Vec<_> = table.clone().pairs::<Value, Value>().flatten().collect();
			entries.sort_by_cached_key(|(key, _)| {
				if let Some(index) = array_index(key, len) {
					return (0, format!("{index:020}"));
				}
				match key {
					Value::String(s) => (1, s.to_string_lossy()),
					_ => (2, format!("{key:?}")),
				}
			});
			let mut parts = Vec::new();
			for (key, value) in entries.iter().take(100) {
				let val = inspect(value, depth + 1, path)?;
				parts.push(match key {
					key if array_index(key, len).is_some() => val,
					Value::String(s) => {
						let s = s.to_string_lossy();
						let keyword = matches!(
							s.as_str(),
							"and"
								| "break"
								| "do"
								| "else"
								| "elseif"
								| "end"
								| "false"
								| "for"
								| "function"
								| "if"
								| "in"
								| "local"
								| "nil"
								| "not"
								| "or"
								| "repeat"
								| "return"
								| "then"
								| "true"
								| "until"
								| "while"
						);
						let ident = !keyword
							&& !s.is_empty()
							&& s.chars().enumerate().all(|(n, c)| {
								c == '_' || c.is_ascii_alphabetic() || (n > 0 && c.is_ascii_digit())
							});
						format!(
							"{} = {val}",
							if ident {
								s
							} else {
								format!("[{}]", quoted(&s))
							}
						)
					},
					_ => format!("[{}] = {val}", inspect(key, depth + 1, path)?),
				});
			}
			if entries.len() > 100 {
				parts.push(format!("--[[ … {} more ]]", entries.len() - 100));
			}
			path.remove(&id);
			format!("{{{}}}", parts.join(", "))
		},
		_ => String::from("<userdata>"),
	})
}

fn hidden(field: &str) -> bool {
	matches!(
		field,
		"getenv"
			| "command"
			| "bind"
			| "override"
			| "route"
			| "chrome"
			| "css"
			| "on"
			| "block"
			| "lens"
			| "secrets"
	)
}

fn help(topic: Option<&str>) -> String {
	let Some(topic) = topic else {
		let mut topics = vec![String::from("cx")];
		topics.extend(cx::SPACES.iter().map(|s| format!("cx.{}", s.name)));
		let mut host = false;
		for line in TYPES
			.lines()
			.skip_while(|line| *line != "declare tern: {")
			.skip(1)
		{
			if let Some(doc) = line.strip_prefix("\t---") {
				host |= doc.contains("Host only");
			} else if line.starts_with('\t')
				&& !line.starts_with("\t\t")
				&& let Some((name, _)) = line.trim().split_once(':')
			{
				if !host && !hidden(name) {
					topics.push(format!("tern.{name}"));
				}
				host = false;
			} else if line == "\t}," {
				host = false;
			}
		}
		return format!(
			"Topics: {}. Async: await(a), await_all({{a,b}}); see(path) shows you an image; saved \
			 snippets: require('name').",
			topics.join(", ")
		);
	};
	let space = topic
		.strip_prefix("cx.")
		.and_then(|name| cx::SPACES.iter().find(|s| s.name == name));
	let name = match (topic, space) {
		("cx", _) => "WindowCx",
		(_, Some(space)) => space.luau,
		(other, None) => other,
	};
	if name == "WindowCx" || space.is_some() {
		let marker = format!("declare extern type {name} ");
		if let Some(start) = TYPES.find(&marker) {
			let rest = &TYPES[start..];
			let block = rest.split_once("\nend").map_or(rest, |(block, _)| block);
			let mut out = format!("{block}\nend");
			let types = exported_in(block);
			if let Some(first) = types.first() {
				let _ = write!(out, "\nTypes: {} (help('{first}') shows one)", types.join(", "));
			}
			return out;
		}
	}
	if let Some(declaration) = exported_type(name) {
		return declaration;
	}
	if let Some(field) = name.strip_prefix("tern.") {
		if field == "carly" {
			let declaration = TYPES
				.lines()
				.find(|line| line.trim_start().starts_with("on_canvas:"))
				.unwrap_or("");
			return format!("--- Carly VM: consumes owner-addressed canvas actions.\n{declaration}");
		}
		if hidden(field) {
			return format!("{topic} is not installed in Carly's VM");
		}
		let mut lines = TYPES
			.lines()
			.skip_while(|line| *line != "declare tern: {")
			.skip(1)
			.peekable();
		let mut docs = Vec::new();
		while let Some(line) = lines.next() {
			if line.starts_with("\t---") {
				docs.push(line);
				continue;
			}
			if line.starts_with(&format!("\t{field}:")) {
				if docs.iter().any(|line| line.contains("Host only")) {
					break;
				}
				let mut out = docs.join("\n");
				out.push('\n');
				out.push_str(line);
				while lines
					.peek()
					.is_some_and(|line| line.starts_with("\t\t") || *line == "\t},")
				{
					out.push('\n');
					out.push_str(lines.next().expect("peeked line"));
				}
				return out;
			}
			if !line.trim().is_empty() {
				docs.clear();
			}
		}
	}
	format!("Unknown help topic {topic}; call help() for topics")
}

/// Exported type names referenced in `block`, in first-appearance order.
fn exported_in(block: &str) -> Vec<&str> {
	let mut names: Vec<&str> = Vec::new();
	for word in block.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
		if !word.is_empty() && !names.contains(&word) && exported_type(word).is_some() {
			names.push(word);
		}
	}
	names
}

/// The `---` docs and full declaration of exported Luau type `name`.
fn exported_type(name: &str) -> Option<String> {
	let lines: Vec<&str> = TYPES.lines().collect();
	let (eq, generic) = (format!("export type {name} ="), format!("export type {name}<"));
	let start = lines
		.iter()
		.position(|line| line.starts_with(&eq) || line.starts_with(&generic))?;
	let docs = lines[..start]
		.iter()
		.rev()
		.take_while(|line| line.starts_with("---"))
		.count();
	let mut end = start;
	let mut depth = 0i32;
	loop {
		let line = lines[end];
		if !line.trim_start().starts_with("--") {
			depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
		}
		end += 1;
		if depth <= 0 || end == lines.len() {
			break;
		}
	}
	while lines.get(end).is_some_and(|line| line.starts_with("\t|")) {
		end += 1;
	}
	Some(lines[start - docs..end].join("\n"))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A hang guard for calls the tests make directly: the window's 50 ms
	/// ([`HARD`]) would trip on a loaded run.
	const BUDGET: Duration = Duration::from_secs(10);

	#[test]
	fn await_refuses_child_coroutines_and_empty_groups_do_not_yield() {
		let lua = mlua::Lua::new();
		let root: Rc<RefCell<Option<Thread>>> = Rc::new(RefCell::new(None));
		install_prelude(&lua, &root).unwrap();
		let thread = lua
			.create_thread(
				lua.load(
					"local c = coroutine.create(function() await(nil) end); return coroutine.resume(c)",
				)
				.into_function()
				.unwrap(),
			)
			.unwrap();
		*root.borrow_mut() = Some(thread.clone());
		let (ok, error): (bool, String) = thread.resume(()).unwrap();
		assert!(!ok);
		assert!(error.contains("only at the top of a lua call"));
		let thread = lua
			.create_thread(lua.load("return await_all({})").into_function().unwrap())
			.unwrap();
		*root.borrow_mut() = Some(thread.clone());
		let result: mlua::Table = thread.resume(()).unwrap();
		assert_eq!(result.raw_len(), 0);
	}

	#[test]
	fn await_preserves_sync_values_and_only_yields_for_awaitables() {
		let dir = tempfile::tempdir().unwrap();
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: String::from("carly"),
				name: String::from("Carly"),
				dir: dir.path().to_path_buf(),
				..Owner::default()
			},
			profile: Profile::Carly,
			data:    dir.path().join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
		})
		.unwrap();
		let lua = vm.lua();
		let root = Rc::new(RefCell::new(None));
		install_prelude(lua, &root).unwrap();
		let deferred = vm.hold("test").unwrap();
		lua.globals().set("deferred", deferred.clone()).unwrap();
		let thread = lua
			.create_thread(
				lua.load(
					"local rows = {{pane = 42}}; assert(await(42) == 42); assert(await(rows) == rows \
					 and rows[1].pane == 42); assert(await(nil) == nil and await(false) == false); \
					 assert(await(cx_value) == cx_value); return await(deferred)",
				)
				.into_function()
				.unwrap(),
			)
			.unwrap();
		lua.globals()
			.set("cx_value", lua.create_userdata(TestValue).unwrap())
			.unwrap();
		*root.borrow_mut() = Some(thread.clone());
		let yielded: AnyUserData = thread.resume(()).unwrap();
		assert_eq!(
			yielded.borrow::<Awaitable>().unwrap().id,
			deferred.borrow::<Awaitable>().unwrap().id
		);
		let result: String = thread.resume(("finished", Value::Nil)).unwrap();
		assert_eq!(result, "finished");
	}

	struct TestValue;
	impl UserData for TestValue {}

	#[test]
	fn strings_are_raw_only_as_the_single_return() {
		let lua = mlua::Lua::new();
		let s = Value::String(lua.create_string("a\nb").unwrap());
		assert_eq!(answer("", &MultiValue::from_vec(vec![s.clone()])).unwrap(), "→ a\nb");
		assert_eq!(
			answer("", &MultiValue::from_vec(vec![s, Value::Integer(2)])).unwrap(),
			"→ [==[a\nb]==], 2"
		);
	}

	#[test]
	fn cycles_depth_and_entry_limits_are_visible() {
		let lua = mlua::Lua::new();
		let t = lua.create_table().unwrap();
		t.set("self", t.clone()).unwrap();
		assert_eq!(inspect(&Value::Table(t), 0, &mut HashSet::new()).unwrap(), "{self = <cycle>}");
		let value: Value = lua.load("return {{{{{1}}}}}").eval().unwrap();
		assert_eq!(inspect(&value, 0, &mut HashSet::new()).unwrap(), "{{{{{…}}}}}");
		let value: Value = lua
			.load("local t={} for i=1,105 do t[i]=i end return t")
			.eval()
			.unwrap();
		assert!(
			inspect(&value, 0, &mut HashSet::new())
				.unwrap()
				.contains("5 more")
		);
	}

	#[test]
	fn caps_preserve_utf8_and_both_ends() {
		let text = format!("first{}last", "🦀".repeat(8000));
		let clipped = cap(&text, PART);
		assert!(clipped.len() <= PART);
		assert!(clipped.starts_with("first") && clipped.ends_with("last"));
		assert!(clipped.contains("bytes cut"));
	}

	#[test]
	fn whole_answers_stay_capped_and_tracebacks_keep_only_calls() {
		let lua = mlua::Lua::new();
		let text = "x".repeat(20000);
		let values = MultiValue::from_vec(vec![Value::String(lua.create_string(&text).unwrap())]);
		let out = prefix(1, &answer(&text, &values).unwrap());
		assert!(out.len() <= 16 * 1024);
		assert!(out.contains("bytes cut"));
		let error = traceback(
			"runtime error: lua#7:3: broken\nstack traceback:\n[C]: error\ncarly-prelude:8\nlua#7:3: \
			 f",
		);
		assert!(error.starts_with("lua#7:3: broken"));
		assert!(!error.contains("runtime error: "));
		assert!(error.contains("lua#7:3: f"));
		assert!(!error.contains("[C]") && !error.contains("carly-prelude"));
	}

	#[test]
	fn numbers_and_keyword_keys_are_valid_lua_literals() {
		assert_eq!(number(1.234567890123456), "1.2345678901235");
		assert_eq!(number(1e20), "1e+20");
		assert_eq!(number(42.0), "42");
		let lua = mlua::Lua::new();
		let value: Value = lua.load("return {['end']=true, ['a-b']=2}").eval().unwrap();
		assert_eq!(
			inspect(&value, 0, &mut HashSet::new()).unwrap(),
			"{[\"a-b\"] = 2, [\"end\"] = true}"
		);
	}

	#[test]
	fn stored_context_survives_a_busy_loop_and_await_but_needs_a_live_call() {
		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let call = Call {
			id:     String::from("durable-context"),
			name:   String::from("lua"),
			origin: Origin::User,
			args:   json!({ "code": r"
				local s = cx.session
				local layout, canvas, browser = cx.layout, cx.canvas, cx.browser
				local before = s:focused()
				local until_at = tern.now() + 24
				while tern.now() < until_at do end
				local after_slice = s:focused()
				await(tern.sleep(1))
				stored_context = function() return s:focused() end
				return before == after_slice and after_slice == s:focused()
					and layout == cx.layout and canvas == cx.canvas and browser == cx.browser
			", "timeout_ms": 10_000 }),
		};
		// A hang guard past the call's own timeout.
		let started = Instant::now();
		let mut outcome = run(&mut app, &call);
		let answer = loop {
			assert!(started.elapsed() < Duration::from_secs(20), "context test did not settle");
			match outcome {
				Outcome::Now(answer) => break answer,
				Outcome::Wait(mut wait) => {
					if let Some(answer) = wait.step(&mut app, Instant::now()) {
						break answer;
					}
					app.poll();
					std::thread::sleep(Duration::from_millis(1));
					outcome = Outcome::Wait(wait);
				},
			}
		};
		assert!(!answer.error, "{}", answer.text);
		assert!(answer.text.ends_with("→ true"), "{}", answer.text);
		let vm = &app.carly.lua.as_ref().unwrap().vm;
		let error = vm
			.call("outside a call", BUDGET, |lua| lua.load("return stored_context()").eval::<Value>())
			.unwrap_err();
		assert!(error.message.contains("needs a scoped window callback"));
		let call = Call {
			args: json!({ "code": "return stored_context() == cx.session:focused()" }),
			..call
		};
		let mut outcome = run(&mut app, &call);
		let answer = loop {
			match outcome {
				Outcome::Now(answer) => break answer,
				// A slice out of wall time goes on at once: it awaits nothing.
				Outcome::Wait(Pending::Lua(mut slice)) if slice.blocked.is_empty() => {
					outcome = match step(&mut app, &mut slice, Instant::now()) {
						Some(answer) => Outcome::Now(answer),
						None => Outcome::Wait(Pending::Lua(slice)),
					};
				},
				Outcome::Wait(_) => panic!("the stored context read is synchronous"),
			}
		};
		assert!(!answer.error, "{}", answer.text);
		assert!(answer.text.ends_with("→ true"), "{}", answer.text);
	}

	/// Runs `code` as a `lua` call to its answer.
	fn settle(app: &mut Tern, code: &str) -> Answer {
		let call = Call {
			id:     String::from("see"),
			name:   String::from("lua"),
			origin: Origin::User,
			args:   json!({ "code": code }),
		};
		let started = Instant::now();
		let mut outcome = run(app, &call);
		loop {
			assert!(started.elapsed() < Duration::from_secs(20), "lua call did not settle");
			match outcome {
				Outcome::Now(answer) => return answer,
				Outcome::Wait(mut wait) => {
					if let Some(answer) = wait.step(app, Instant::now()) {
						return answer;
					}
					app.poll();
					std::thread::sleep(Duration::from_millis(1));
					outcome = Outcome::Wait(wait);
				},
			}
		}
	}

	#[test]
	fn see_shows_an_image_file_and_refuses_anything_else() {
		use stencil_encoding::base64::{Engine as _, STANDARD};

		use crate::{session::Session, settings::Settings};

		let dir = std::env::temp_dir().join(format!("tern-see-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let png = dir.join("x.png");
		let bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";
		std::fs::write(&png, bytes).unwrap();
		let text = dir.join("notes.txt");
		std::fs::write(&text, "just some text").unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));

		let shown = settle(&mut app, &format!("see({:?})", png.display().to_string()));
		let refused = settle(&mut app, &format!("see({:?})", text.display().to_string()));
		std::fs::remove_dir_all(&dir).unwrap();

		assert!(!shown.error, "{}", shown.text);
		assert!(
			shown
				.text
				.ends_with(&format!("[image 1: {}]", png.display())),
			"{}",
			shown.text
		);
		assert_eq!(shown.images, [Image {
			mime: String::from("image/png"),
			data: STANDARD.encode(bytes),
		}]);
		assert!(refused.error);
		assert!(refused.images.is_empty());
		assert!(
			refused
				.text
				.contains(&format!("see: {}: not a PNG", text.display())),
			"{}",
			refused.text
		);
	}

	#[test]
	fn help_slices_shared_types_and_hides_registrations() {
		assert!(help(Some("cx.session")).contains("function panes"));
		assert!(!help(Some("cx.session")).contains("function split"));
		assert!(help(Some("tern.fs")).contains("read:"));
		assert!(!help(Some("tern.fs")).contains("Host only"));
		assert!(help(Some("tern.route")).contains("not installed"));
		assert!(help(Some("tern.secrets")).contains("not installed"));
		assert!(!help(None).contains("tern.secrets"));
		assert!(help(Some("tern.base64")).contains("decode:"));
	}

	#[test]
	fn help_resolves_exported_types() {
		let change = help(Some("CanvasChange"));
		assert!(change.contains("set:"));
		assert!(change.trim_end().ends_with('}'));
		assert!(help(Some("DocEdit")).contains("| { heading: string"));
		let canvas = help(Some("cx.canvas"));
		let types = canvas.lines().last().unwrap();
		assert!(types.starts_with("Types:") && types.contains("CanvasChange"));
	}
}

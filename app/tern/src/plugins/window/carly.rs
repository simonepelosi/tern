//! Loaded plugin exports and bounded request context for Carly.

use std::{
	cell::RefCell,
	rc::Rc,
	time::{Duration, Instant},
};

use mlua::{
	AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataFields, UserDataMethods, Value,
};
use serde_json::Value as Json;
use tern_plugins::{
	api::json::{from_json, to_json_at},
	vm::{Awaitable, Vm},
};

use super::{CALL, FORMATTER, Handlers, Window, cx, toast, with};
use crate::{plugins::ops, view::Tern};

/// Most bytes of one export argument or answer, as encoded JSON.
const MAX_RESULT: usize = 1024 * 1024;
/// Most characters of a `call:fail` message.
const MAX_FAIL: usize = 16 * 1024;

/// A documented function registered in one plugin's VM.
pub(super) struct Export {
	name: String,
	sig:  String,
	doc:  String,
	func: Function,
	args: Option<usize>,
}

/// A cross-VM answer kept by callbacks until answered, expired or reloaded.
pub(super) struct Pending {
	lua:   Lua,
	id:    u64,
	scope: u64,
	state: Rc<RefCell<Reply>>,
}

#[derive(Default)]
struct Reply {
	result:   Option<Result<Json, String>>,
	deadline: Option<Instant>,
	finished: bool,
}

impl Reply {
	fn inactive(&mut self) -> bool {
		if !self.finished
			&& self.result.is_none()
			&& self.deadline.is_some_and(|due| due <= Instant::now())
		{
			self.finished = true;
			self.result = Some(Err(
				stencil_i18n::tr!("cli.plugins_window_carly.plugin_export_timed_out").into_owned(),
			));
		}
		self.finished || self.result.is_some()
	}
}

struct ExportCall(Rc<RefCell<Reply>>);
struct Waiting;
impl UserData for Waiting {}

impl UserData for ExportCall {
	fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
		fields.add_field_method_get("cancelled", |_, call| Ok(call.0.borrow_mut().inactive()));
	}

	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("reply", |_, call, value: Value| {
			if call.0.borrow_mut().inactive() {
				return Ok(false);
			}
			let result = answer(&value, "reply");
			call.0.borrow_mut().result = Some(result);
			Ok(true)
		});
		methods.add_method("fail", |_, call, message: String| {
			let mut state = call.0.borrow_mut();
			if state.inactive() {
				return Ok(false);
			}
			state.result = Some(Err(message.chars().take(MAX_FAIL).collect()));
			Ok(true)
		});
		methods.add_method("wait", |lua, call, ms: Option<u64>| {
			call.0.borrow_mut().deadline =
				Some(Instant::now() + Duration::from_millis(ms.unwrap_or(30_000).clamp(1, 120_000)));
			lua.create_userdata(Waiting)
		});
	}
}

struct ResultBytes(usize);

impl std::io::Write for ResultBytes {
	fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
		self.0 += bytes.len();
		if self.0 > MAX_RESULT {
			return Err(std::io::Error::other(
				stencil_i18n::tr!("cli.plugins_window_carly.export_value_exceeds_mib").into_owned(),
			));
		}
		Ok(bytes.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

fn bounded(json: Json, path: &str) -> Result<Json, String> {
	serde_json::to_writer(ResultBytes(0), &json).map_err(|error| format!("{path}: {error}"))?;
	Ok(json)
}

fn encoded(value: &Value, path: &str) -> Result<Json, String> {
	bounded(to_json_at(value, path).map_err(|e| e.to_string())?, path)
}

/// `value` as an export's whole answer: a string over [`MAX_RESULT`] is cut
/// to fit and ends with `[… N bytes cut]`; any other value over it fails.
fn answer(value: &Value, path: &str) -> Result<Json, String> {
	match to_json_at(value, path).map_err(|e| e.to_string())? {
		Json::String(text) => bounded(Json::String(cut(text)), path),
		json => bounded(json, path),
	}
}

/// `text`, or its longest prefix (on a char boundary) that encodes as a JSON
/// string of at most [`MAX_RESULT`] bytes with the `[… N bytes cut]` marker
/// appended.
fn cut(mut text: String) -> String {
	/// Bytes `c` takes inside a JSON string (`serde_json`'s escapes).
	fn escaped(c: char) -> usize {
		match c {
			'"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
			c if u32::from(c) < 0x20 => 6,
			c => c.len_utf8(),
		}
	}
	let marker = |cut: usize| {
		stencil_i18n::tr!(
			"cli.plugins_window_carly.bytes_cut",
			cut = stencil_i18n::Arg::display(&cut),
		)
	};
	// The quotes, and the longest marker this text can need.
	let room = MAX_RESULT - 2 - marker(text.len()).chars().map(escaped).sum::<usize>();
	let (mut total, mut end) = (0, None);
	for (i, c) in text.char_indices() {
		total += escaped(c);
		if total > room && end.is_none() {
			end = Some(i);
		}
	}
	match end {
		Some(end) if total + 2 > MAX_RESULT => {
			let marker = marker(text.len() - end);
			text.truncate(end);
			text.push_str(&marker);
			text
		},
		_ => text,
	}
}

/// Adds window-only export and context registrations to a plugin's API.
pub(super) fn install(vm: &Vm, handlers: &Rc<RefCell<Handlers>>) -> mlua::Result<()> {
	let lua = vm.lua();
	let carly = lua.create_table()?;
	install_tasks(lua, &carly)?;
	let h = Rc::clone(handlers);
	carly.set(
		"export",
		lua.create_function(move |_, (name, spec, func): (String, Table, Function)| {
			if name.is_empty()
				|| name.len() > 24
				|| !name.as_bytes()[0].is_ascii_lowercase()
				|| !name
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
			{
				return Err(mlua::Error::runtime(
					"tern.carly.export: name must match [a-z][a-z0-9_]{0,23}",
				));
			}
			let sig: String = spec.get("sig")?;
			let doc: String = spec.get("doc")?;
			if sig.trim().is_empty() || doc.trim().is_empty() || sig.len() > 1024 || doc.len() > 1024 {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_window_carly.tern_carly_export_sig_and_doc_need")
						.into_owned(),
				));
			}
			let mut h = h.borrow_mut();
			if h.carly_exports.len() >= 16 && !h.carly_exports.iter().any(|e| e.name == name) {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_window_carly.tern_carly_export_at_most_exports_per")
						.into_owned(),
				));
			}
			h.carly_exports.retain(|e| e.name != name);
			let info = func.info();
			let args =
				(!info.is_vararg && info.num_params >= 2).then(|| usize::from(info.num_params - 2));
			h.carly_exports.push(Export { name, sig, doc, func, args });
			h.changed = true;
			Ok(())
		})?,
	)?;
	let h = Rc::clone(handlers);
	carly.set(
		"context",
		lua.create_function(move |_, func: Function| {
			let mut h = h.borrow_mut();
			h.carly_context = Some(func);
			h.changed = true;
			Ok(())
		})?,
	)?;
	vm.api().set("carly", carly)
}

/// Installs the shared task API; each call resolves the current scoped window.
pub fn install_tasks(lua: &Lua, carly: &Table) -> mlua::Result<()> {
	use mlua::ObjectLike;

	carly.set(
		"schedule",
		lua.create_function(|lua, spec: Value| {
			cx::current(lua)?.call_method::<u32>("_carly_schedule", spec)
		})?,
	)?;
	carly.set(
		"tasks",
		lua.create_function(|lua, ()| cx::current(lua)?.call_method::<Value>("_carly_tasks", ()))?,
	)?;
	carly.set(
		"cancel",
		lua.create_function(|lua, id: Value| {
			cx::current(lua)?.call_method::<bool>("_carly_cancel", id)
		})?,
	)?;
	Ok(())
}

/// Lists loaded plugins' exports, or the signature and documentation of one
/// plugin.
pub fn help(app: &Tern, topic: Option<&str>) -> String {
	let mut out = Vec::new();
	for p in &app.plugins.registry.plugins {
		let h = p.handlers.borrow();
		if topic.is_some_and(|id| id != p.vm.id()) {
			continue;
		}
		for export in &h.carly_exports {
			out.push(if topic.is_some() {
				format!("plugins.{}.{}{}\n{}", p.vm.id(), export.name, export.sig, export.doc)
			} else {
				format!("plugins.{}.{}", p.vm.id(), export.name)
			});
		}
	}
	out.join("\n")
}

/// Whether a plugin namespace or export is currently visible to Carly.
pub fn visible(app: &Tern, id: &str, name: Option<&str>) -> bool {
	app.plugins
		.registry
		.plugins
		.iter()
		.find(|p| p.vm.id() == id)
		.is_some_and(|p| {
			let h = p.handlers.borrow();
			name.map_or(!h.carly_exports.is_empty(), |name| {
				h.carly_exports.iter().any(|e| e.name == name)
			})
		})
}

/// Invokes the current export in its owner's VM and returns a uniform
/// awaitable.
pub fn call(
	lua: &Lua,
	app: &mut Tern,
	caller: &ops::Caller,
	id: &str,
	name: &str,
	args: MultiValue,
) -> mlua::Result<AnyUserData> {
	let args = args
		.iter()
		.enumerate()
		.map(|(i, value)| encoded(value, &format!("args[{}]", i + 1)))
		.collect::<Result<Vec<_>, _>>()
		.map_err(mlua::Error::runtime)?;
	let awaitable = Awaitable::hold(lua, "export")?;
	let await_id = awaitable.borrow::<Awaitable>()?.id;
	let state = Rc::new(RefCell::new(Reply::default()));
	with(app, true, |window, app| {
		let result = (|| {
			let p = window
				.registry
				.plugins
				.iter()
				.find(|p| p.vm.id() == id)
				.ok_or_else(|| {
					stencil_i18n::tr!(
						"cli.plugins_window_carly.plugin_is_not_loaded",
						id = stencil_i18n::Arg::display(&id),
					)
				})?;
			let (func, arity) = p
				.handlers
				.borrow()
				.carly_exports
				.iter()
				.find(|e| e.name == name)
				.map(|e| (e.func.clone(), e.args))
				.ok_or_else(|| {
					stencil_i18n::tr!(
						"cli.plugins_window_carly.no_export_plugins",
						id = stencil_i18n::Arg::display(&id),
						name = stencil_i18n::Arg::display(&name),
					)
				})?;
			if arity.is_some_and(|arity| args.len() > arity) {
				return Err(stencil_i18n::tr!(
					"cli.plugins_window_carly.plugins_too_many_arguments",
					id = stencil_i18n::Arg::display(&id),
					name = stencil_i18n::Arg::display(&name),
				));
			}
			let result = p.vm.call(
				&stencil_i18n::tr!(
					"cli.plugins_window_carly.export",
					name = stencil_i18n::Arg::display(&name),
				),
				CALL,
				|plugin_lua| {
					let mut values = MultiValue::from_vec(
						args
							.iter()
							.map(|v| from_json(plugin_lua, v))
							.collect::<mlua::Result<Vec<_>>>()?,
					);
					while values.len() < arity.unwrap_or(0) {
						values.push_back(Value::Nil);
					}
					cx::scoped(plugin_lua, app, caller, |cx| {
						values.push_back(Value::UserData(cx));
						values.push_back(Value::UserData(
							plugin_lua.create_userdata(ExportCall(state.clone()))?,
						));
						func.call::<MultiValue>(values)
					})
				},
			);
			match result {
				Ok(values) => {
					let mut reply = state.borrow_mut();
					if reply.result.is_none() {
						if values.len() == 1
							&& matches!(values.front(), Some(Value::UserData(v))
							if v.is::<Waiting>())
							&& reply.deadline.is_some()
						{
							p.handlers.borrow_mut().carly_pending.push(Pending {
								lua:   lua.clone(),
								id:    await_id,
								scope: Vm::callback_scope(lua),
								state: state.clone(),
							});
							return Ok(None);
						}
						reply.result = Some(if values.is_empty() {
							Err(
								stencil_i18n::tr!(
									"cli.plugins_window_carly.plugin_export_returned_no_answer"
								)
								.into_owned(),
							)
						} else if values.len() == 1 {
							answer(values.front().expect("one value"), "result")
						} else {
							values
								.iter()
								.enumerate()
								.map(|(i, v)| encoded(v, &format!("result[{}]", i + 1)))
								.collect::<Result<Vec<_>, _>>()
								.and_then(|values| bounded(Json::Array(values), "result"))
						});
					}
					reply.finished = true;
					Ok(reply.result.take())
				},
				Err(failure) => {
					if failure.tripped
						&& let Some(toast) = toast(p, &failure)
					{
						app.session.out.toast(toast);
					}
					state.borrow_mut().finished = true;
					Err(failure.first_line().to_owned())
				},
			}
		})();
		match result {
			Ok(None) => {},
			Ok(Some(result)) => finish(lua, await_id, result),
			Err(error) => Awaitable::settle(lua, await_id, Err(error)),
		}
	});
	Ok(awaitable)
}

fn finish(lua: &Lua, id: u64, result: Result<Json, String>) {
	let result = result.and_then(|json| from_json(lua, &json).map_err(|e| e.to_string()));
	Awaitable::settle(lua, id, result);
}

/// The earliest export answer or timeout, including exports not currently being
/// awaited.
#[cfg(hosts)]
pub(super) fn deadline(window: &Window) -> Option<Instant> {
	window
		.registry
		.plugins
		.iter()
		.filter_map(|p| {
			p.handlers
				.borrow()
				.carly_pending
				.iter()
				.filter_map(|pending| {
					let state = pending.state.borrow();
					if state.result.is_some() {
						Some(Instant::now())
					} else {
						state.deadline
					}
				})
				.min()
		})
		.min()
}

/// Completes callback answers and expired waits in every plugin.
pub(super) fn poll(window: &Window) {
	for p in &window.registry.plugins {
		p.handlers.borrow_mut().carly_pending.retain(|pending| {
			let mut state = pending.state.borrow_mut();
			let result = state.result.take().or_else(|| {
				state
					.deadline
					.filter(|due| *due <= Instant::now())
					.map(|_| {
						Err(
							stencil_i18n::tr!("cli.plugins_window_carly.plugin_export_timed_out")
								.into_owned(),
						)
					})
			});
			if let Some(result) = result {
				state.finished = true;
				finish(&pending.lua, pending.id, result);
				false
			} else {
				true
			}
		});
	}
}

/// Cancels exports owned by a reset VM, or just one cancelled tool scope.
pub fn cancel(app: &Tern, lua: &Lua, scope: Option<u64>) {
	for p in &app.plugins.registry.plugins {
		p.handlers.borrow_mut().carly_pending.retain(|pending| {
			if pending.lua.weak() != lua.weak() || scope.is_some_and(|scope| scope != pending.scope) {
				return true;
			}
			pending.state.borrow_mut().finished = true;
			Awaitable::settle(
				&pending.lua,
				pending.id,
				Err(stencil_i18n::tr!("cli.plugins_window_carly.lua_call_cancelled").into_owned()),
			);
			false
		});
	}
}

/// Fails outstanding exports before their owning plugin VM is replaced.
pub(super) fn reload(window: &Window) {
	for p in &window.registry.plugins {
		for pending in p.handlers.borrow_mut().carly_pending.drain(..) {
			pending.state.borrow_mut().finished = true;
			Awaitable::settle(
				&pending.lua,
				pending.id,
				Err(stencil_i18n::tr!(
					"cli.plugins_window_carly.plugin_reloaded_before_answering",
					value_1 = stencil_i18n::Arg::display(&(p.vm.id())),
				)),
			);
		}
	}
}

/// Builds bounded plugin data and advertises exports without blocking a request
/// on failures.
pub fn context(app: &mut Tern) -> String {
	with(app, false, |window, app| {
		let mut out = String::new();
		let mut remaining = 1600;
		for p in &window.registry.plugins {
			if remaining == 0 {
				continue;
			}
			let (func, exports) = {
				let h = p.handlers.borrow();
				(
					h.carly_context.clone(),
					h.carly_exports
						.iter()
						.map(|e| e.name.as_str())
						.collect::<Vec<_>>()
						.join(", "),
				)
			};
			let text = func
				.and_then(|func| {
					// Vm::call enforces the provider's budget. A second wall-clock
					// check can discard a successful call after scheduler
					// preemption.
					p.vm
						.call("carly context", FORMATTER, |lua| {
							cx::scoped(lua, app, &ops::Caller::Plugin(p.vm.id().to_owned()), |cx| {
								func.call::<Option<String>>(cx)
							})
						})
						.ok()
						.flatten()
				})
				.unwrap_or_default();
			if text.is_empty() && exports.is_empty() {
				continue;
			}
			let line = format!(
				"- {}: {}{}{}",
				p.vm.name(),
				text,
				if exports.is_empty() {
					""
				} else {
					"; exports: "
				},
				exports
			)
			.split_whitespace()
			.collect::<Vec<_>>()
			.join(" ");
			let line: String = line.chars().take(400.min(remaining)).collect();
			remaining -= line.chars().count();
			out.push_str(&line);
			out.push('\n');
		}
		if out.is_empty() {
			out
		} else {
			format!("\nPlugins:\n{out}")
		}
	})
}

#[cfg(test)]
mod tests {
	use std::{
		path::PathBuf,
		sync::atomic::{AtomicU64, Ordering},
	};

	use tern_plugins::{
		clock::Clock,
		vm::{Context, Owner, Profile, Setup},
	};

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// The budget of the tests' own calls into a VM: the window's 50 ms
	/// ([`Context::budget`]) would trip on a loaded run.
	const BUDGET: Duration = Duration::from_secs(10);

	static NEXT: AtomicU64 = AtomicU64::new(0);

	struct TestDir(PathBuf);
	impl Drop for TestDir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	struct Harness {
		app: Tern,
		vm:  Vm,
		dir: TestDir,
	}

	fn harness(source: &str) -> Harness {
		let dir = TestDir(std::env::temp_dir().join(format!(
			"tern-carly-exports-{}-{}",
			std::process::id(),
			NEXT.fetch_add(1, Ordering::Relaxed)
		)));
		std::fs::create_dir_all(&dir.0).unwrap();
		let make = |id: &str| {
			Vm::new(Setup {
				context: Context::Window,
				owner:   Owner {
					id: id.to_owned(),
					name: id.to_owned(),
					dir: dir.0.clone(),
					..Owner::default()
				},
				profile: Profile::Plugin,
				data:    dir.0.join(id),
				wake:    stencil_thread::Wake::Noop,
				clock:   Clock::default(),
			})
			.unwrap()
		};
		let vm = make("carly");
		let plugin = make("hello");
		let handlers = Rc::new(RefCell::new(Handlers::default()));
		super::super::install(&plugin, &handlers, stencil_thread::Wake::Noop).unwrap();
		plugin
			.call("entry", BUDGET, |lua| lua.load(source).exec())
			.unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), dir.0.clone(), true));
		app.plugins = Window::default();
		app.plugins
			.registry
			.plugins
			.push(super::super::WindowPlugin {
				pending: Default::default(),
				skip: 0,
				vm: plugin,
				lookups: super::super::Lookups::new("hello", dir.0.clone(), stencil_thread::Wake::Noop),
				style_revision: None,
				handlers,
				ui: Vec::new(),
				_icons: tern_surface::icons::PackageIcons::default(),
			});
		app.plugins.registry.live = true;
		Harness { app, vm, dir }
	}

	fn caller() -> ops::Caller {
		ops::Caller::Carly { origin: tern_carly::Origin::User, turn: 1 }
	}

	fn invoke(h: &mut Harness, name: &str, args: MultiValue) -> AnyUserData {
		call(h.vm.lua(), &mut h.app, &caller(), "hello", name, args).unwrap()
	}

	fn result(h: &Harness, data: &AnyUserData) -> Option<Result<Json, String>> {
		h.vm
			.outcome(data.borrow::<Awaitable>().unwrap().id)
			.map(|result| result.map(|value| to_json_at(&value, "result").unwrap()))
	}

	const EXPORTS: &str = r#"
		tern.carly.export("greet", {sig="(name: string) -> string", doc="A greeting."},
			function(name, cx, call) return "Hello, " .. name end)
		tern.carly.export("later", {sig="() -> string", doc="A delayed greeting."},
			function(cx, call)
				tern.timer(0, function() call:reply("later") end)
				return call:wait(10000)
			end)
		tern.carly.export("optional", {sig="(name: string?) -> string", doc="An optional argument."},
			function(name, cx, call) return name or "default" end)
		tern.carly.export("bad", {sig="() -> never", doc="A failure."},
			function(cx, call) call:fail("deliberate failure") end)
		tern.carly.export("boom", {sig="() -> never", doc="A thrown failure."},
			function() error("export exploded") end)
		tern.carly.context(function(cx) return "fixture context" end)
	"#;

	#[test]
	fn loaded_exports_are_visible_and_callable_by_default() {
		let mut h = harness(EXPORTS);
		let args =
			MultiValue::from_vec(vec![Value::String(h.vm.lua().create_string("Ada").unwrap())]);
		let value = invoke(&mut h, "greet", args);
		assert_eq!(result(&h, &value), Some(Ok(Json::from("Hello, Ada"))));
		assert!(visible(&h.app, "hello", None));
		assert!(visible(&h.app, "hello", Some("greet")));
		assert!(help(&h.app, Some("hello")).contains("greet(name: string) -> string\nA greeting."));
		assert!(context(&mut h.app).contains("fixture context"));
	}

	#[test]
	fn exports_use_normal_plugin_environment_and_filesystem_capabilities() {
		let mut h = harness(
			r#"
			tern.carly.export("write", {sig="(path: string) -> string", doc="Write a file."},
				function(path, cx, call)
					tern.fs.write(path, "plugin wrote this"):next(function(_, err)
						if err then call:fail(err)
						else call:reply(tern.getenv("PATH") or "") end
					end)
					return call:wait(10000)
				end)
		"#,
		);
		let outside = TestDir(h.dir.0.with_extension("outside"));
		std::fs::create_dir_all(&outside.0).unwrap();
		let file = outside.0.join("answer.txt");
		let args = MultiValue::from_vec(vec![Value::String(
			h.vm
				.lua()
				.create_string(file.to_string_lossy().as_ref())
				.unwrap(),
		)]);
		let value = invoke(&mut h, "write", args);
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			super::super::poll(&mut h.app);
			if let Some(result) = result(&h, &value) {
				assert_eq!(result, Ok(Json::from(std::env::var("PATH").unwrap_or_default())));
				break;
			}
			assert!(Instant::now() < deadline, "plugin export never replied");
			std::thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(std::fs::read_to_string(file).unwrap(), "plugin wrote this");
	}

	#[test]
	fn synchronous_async_explicit_and_thrown_answers_cross_vms() {
		let mut h = harness(EXPORTS);
		let args =
			MultiValue::from_vec(vec![Value::String(h.vm.lua().create_string("Ada").unwrap())]);
		let sync = invoke(&mut h, "greet", args);
		assert_eq!(result(&h, &sync), Some(Ok(Json::from("Hello, Ada"))));
		let optional = invoke(&mut h, "optional", MultiValue::new());
		assert_eq!(result(&h, &optional), Some(Ok(Json::from("default"))));
		let extra = invoke(&mut h, "optional", MultiValue::from_vec(vec![Value::Nil, Value::Nil]));
		assert!(
			result(&h, &extra)
				.unwrap()
				.unwrap_err()
				.contains("too many arguments")
		);
		let later = invoke(&mut h, "later", MultiValue::new());
		assert!(result(&h, &later).is_none());
		super::super::poll(&mut h.app);
		assert_eq!(result(&h, &later), Some(Ok(Json::from("later"))));
		let bad = invoke(&mut h, "bad", MultiValue::new());
		assert_eq!(result(&h, &bad), Some(Err(String::from("deliberate failure"))));
		let boom = invoke(&mut h, "boom", MultiValue::new());
		assert!(
			result(&h, &boom)
				.unwrap()
				.unwrap_err()
				.contains("export exploded")
		);
	}

	#[test]
	fn reload_and_cancellation_fail_pending_calls_and_ignore_late_replies() {
		let mut h = harness(EXPORTS);
		let later = invoke(&mut h, "later", MultiValue::new());
		reload(&h.app.plugins);
		assert_eq!(
			result(&h, &later),
			Some(Err(String::from("plugin `hello` reloaded before answering")))
		);
		super::super::poll(&mut h.app);
		assert!(result(&h, &later).is_none());
		h.vm.set_callback_scope(7);
		let later = invoke(&mut h, "later", MultiValue::new());
		cancel(&h.app, h.app.plugins.registry.plugins[0].vm.lua(), None);
		assert!(result(&h, &later).is_none());
		cancel(&h.app, h.vm.lua(), Some(8));
		assert!(result(&h, &later).is_none());
		cancel(&h.app, h.vm.lua(), Some(7));
		assert_eq!(result(&h, &later), Some(Err(String::from("Lua call cancelled"))));
	}

	#[test]
	fn detached_export_deadline_fails_before_a_late_callback() {
		let mut h = harness(EXPORTS);
		let later = invoke(&mut h, "later", MultiValue::new());
		let due = Instant::now();
		h.app.plugins.registry.plugins[0]
			.handlers
			.borrow_mut()
			.carly_pending[0]
			.state
			.borrow_mut()
			.deadline = Some(due);
		assert_eq!(deadline(&h.app.plugins), Some(due));
		poll(&h.app.plugins);
		assert_eq!(result(&h, &later), Some(Err(String::from("plugin export timed out"))));
		super::super::poll(&mut h.app);
		assert!(result(&h, &later).is_none());
	}

	#[test]
	fn agent_state_changes_reach_listening_plugins_once_each() {
		let mut h = harness(
			"seen = {}
			tern.on('agent_state', function(ev)
				table.insert(seen, string.format('%d %s %s', ev.pane, tostring(ev.old), ev.new))
			end)",
		);
		let id = h
			.app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let seen = |h: &Harness| -> String {
			h.app.plugins.registry.plugins[0]
				.vm
				.call("read", BUDGET, |lua| lua.load("return table.concat(seen, ';')").eval())
				.unwrap()
		};
		let look = |h: &mut Harness| {
			h.app.plugins.agents.at = None;
			super::super::poll(&mut h.app);
		};
		// The first look learns the states; nothing changed yet.
		look(&mut h);
		let first = crate::plugins::cx::agents::state(h.app.session.pane(id).expect("agent"));
		assert!(first != "working" && first != "exited", "{first}");
		assert_eq!(seen(&h), "");
		h.app.session.pane_mut(id).expect("agent").agent.pending = true;
		look(&mut h);
		look(&mut h);
		let pane = crate::plugins::ops::lua_id(id);
		assert_eq!(seen(&h), format!("{pane} {first} working"), "once per change");
		h.app.session.pane_mut(id).expect("agent").exited = Some(0);
		look(&mut h);
		assert_eq!(seen(&h), format!("{pane} {first} working;{pane} working exited"));
	}

	#[test]
	fn over_budget_context_is_dropped_and_other_providers_are_bounded() {
		let mut h = harness("tern.carly.context(function() while true do end end)");
		assert_eq!(context(&mut h.app), "");
		let p = &h.app.plugins.registry.plugins[0];
		p.vm
			.call("replace context", BUDGET, |lua| {
				lua.load("tern.carly.context(function() return string.rep('x', 1000) end)")
					.exec()
			})
			.unwrap();
		// A tripped provider stays paused, even after re-registration.
		assert_eq!(context(&mut h.app), "");
		let mut h = harness("tern.carly.context(function() return string.rep('x', 1000) end)");
		let text = context(&mut h.app);
		assert!(!text.is_empty(), "successful provider context must not be discarded");
		assert_eq!(text.lines().last().unwrap().chars().count(), 400);
	}

	#[test]
	fn arguments_and_replies_reject_unsupported_values_with_their_paths() {
		let mut h = harness(
			r#"
			tern.carly.export("invalid", {sig="() -> any", doc="Bad nested value."},
				function() return {items = {function() end}} end)
			tern.carly.export("invalidcx", {sig="() -> any", doc="A scoped context."},
				function(cx) return {context = cx} end)
		"#,
		);
		let bad = invoke(&mut h, "invalid", MultiValue::new());
		assert!(
			result(&h, &bad)
				.unwrap()
				.unwrap_err()
				.contains("result.items[1]")
		);
		let bad = invoke(&mut h, "invalidcx", MultiValue::new());
		assert!(
			result(&h, &bad)
				.unwrap()
				.unwrap_err()
				.contains("result.context")
		);
		let cyclic: Value = h
			.vm
			.lua()
			.load("local t = {}; t.self = t; return t")
			.eval()
			.unwrap();
		let error = call(
			h.vm.lua(),
			&mut h.app,
			&caller(),
			"hello",
			"invalid",
			MultiValue::from_vec(vec![cyclic]),
		)
		.unwrap_err()
		.to_string();
		assert!(error.contains("args[1].self: cyclic table"));
		assert_eq!(MAX_RESULT, 1 << 20);
		let error = bounded(Json::String("x".repeat(MAX_RESULT)), "reply").unwrap_err();
		assert_eq!(error, "reply: export value exceeds 1 MiB");
		assert!(bounded(Json::String("x".repeat(MAX_RESULT - 2)), "reply").is_ok());
	}

	#[test]
	fn long_string_answers_are_cut_to_the_cap_with_a_marker() {
		let mut h = harness(
			r#"
			tern.carly.export("long", {sig="() -> string", doc="A long answer."},
				function() return string.rep("é", 600000) end)
			tern.carly.export("quotes", {sig="() -> string", doc="A long escaped reply."},
				function(cx, call)
					tern.timer(0, function() call:reply(string.rep('"', 600000)) end)
					return call:wait(10000)
				end)
			tern.carly.export("fits", {sig="() -> string", doc="An answer at the cap."},
				function() return string.rep("x", 1024 * 1024 - 2) end)
		"#,
		);
		let cut_answer = |json: Json, char_len: usize, original: usize| {
			let encoded = serde_json::to_vec(&json).unwrap().len();
			assert!((MAX_RESULT - 64..=MAX_RESULT).contains(&encoded), "{encoded} bytes");
			let text = json.as_str().unwrap();
			let (kept, marker) = text.rsplit_once("\n[… ").unwrap();
			let removed: usize = marker.strip_suffix(" bytes cut]").unwrap().parse().unwrap();
			assert_eq!(kept.len() + removed, original);
			assert_eq!(kept.len() % char_len, 0, "cut on a character boundary");
		};
		let long = invoke(&mut h, "long", MultiValue::new());
		cut_answer(result(&h, &long).unwrap().unwrap(), 2, 1_200_000);
		let quotes = invoke(&mut h, "quotes", MultiValue::new());
		super::super::poll(&mut h.app);
		cut_answer(result(&h, &quotes).unwrap().unwrap(), 1, 600_000);
		let fits = invoke(&mut h, "fits", MultiValue::new());
		assert_eq!(result(&h, &fits), Some(Ok(Json::String("x".repeat(MAX_RESULT - 2)))));
	}

	#[test]
	fn oversized_non_string_answers_fail_naming_the_cap() {
		let mut h = harness(
			r#"
			tern.carly.export("table", {sig="() -> {string}", doc="A huge table."},
				function() return {string.rep("x", 1024 * 1024)} end)
			tern.carly.export("many", {sig="() -> (string, string)", doc="Huge values."},
				function() return string.rep("x", 600000), string.rep("y", 600000) end)
		"#,
		);
		for name in ["table", "many"] {
			let value = invoke(&mut h, name, MultiValue::new());
			let error = result(&h, &value).unwrap().unwrap_err();
			assert!(error.contains("exceeds 1 MiB"), "{name}: {error}");
		}
	}

	#[test]
	fn plugin_callbacks_can_ask_carly_and_loaded_plugin_actions_are_callable() {
		use mlua::ObjectLike;

		let mut h = harness(
			r#"
			tern.carly.export("value", {sig="() -> number", doc="A value."},
				function() return 1 end)
			tern.command({id="mark", title="Mark", run=function(cx)
				cx:toast("info", "action reached plugin")
			end})
		"#,
		);
		for hook in ["timer", "window_start", "carly context", "export value"] {
			with(&mut h.app, false, |window, app| {
				let p = &window.registry.plugins[0];
				p.vm.call(hook, BUDGET, |lua| {
					cx::scoped(lua, app, &ops::Caller::Plugin(String::from("hello")), |cx| {
						cx.call_method::<()>("ask_carly", hook)
					})
				})
			})
			.unwrap();
			assert!(crate::view::carly::is_open(&h.app));
			assert_eq!(
				crate::view::carly::history(&h.app.ui)
					.last()
					.map(String::as_str),
				Some(hook)
			);
		}
		with(&mut h.app, false, |window, app| {
			let p = &window.registry.plugins[0];
			p.vm
				.call("command ask", BUDGET, |lua| {
					cx::scoped(lua, app, &ops::Caller::Plugin(String::from("hello")), |cx| {
						cx.call_method::<()>("ask_carly", "a user question")
					})
				})
				.unwrap();
		});
		assert!(crate::view::carly::is_open(&h.app));
		assert_eq!(
			crate::view::carly::history(&h.app.ui)
				.last()
				.map(String::as_str),
			Some("a user question")
		);
		assert_eq!(
			crate::view::carly::state(&h.app)["field"],
			"",
			"a submitted question leaves the field"
		);
		let action = |h: &mut Harness, name: &str| {
			cx::scoped(h.vm.lua(), &mut h.app, &caller(), |cx| cx.call_method::<()>("action", name))
		};
		action(&mut h, "plugin.hello.mark").unwrap();
		let toast = h
			.app
			.ui
			.children(h.app.ui.body())
			.iter()
			.copied()
			.find(|&node| h.app.ui.has_class(node, "toast"))
			.expect("the plugin action displays its toast");
		assert_eq!(h.app.ui.text_content(toast), "action reached plugin");
	}

	#[test]
	fn export_lookup_observes_reregistration_without_recreating_carly_vm() {
		let mut h = harness(EXPORTS);
		h.app.plugins.registry.plugins[0]
			.vm
			.call("replace export", BUDGET, |lua| {
				lua.load(
					r#"
			tern.carly.export("greet", {sig="() -> string", doc="New version."},
				function() return "replaced" end)
		"#,
				)
				.exec()
			})
			.unwrap();
		let value = invoke(&mut h, "greet", MultiValue::new());
		assert_eq!(result(&h, &value), Some(Ok(Json::from("replaced"))));
	}
}

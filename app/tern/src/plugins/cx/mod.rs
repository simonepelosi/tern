//! The `cx` window handlers get: userdata over `&mut Tern` that the
//! [`Lua::scope`] of the call destroys, so it works only while the handler
//! runs (a `cx` a plugin keeps errors when used later), with one namespace
//! per domain beside its actions: `cx.session` (panes and tabs), `cx.layout`
//! (arranging them), `cx.canvas`, `cx.whiteboard`, `cx.browser`, …
//! ([`SPACES`]). It and its namespaces are plain userdata whose method tables
//! each VM builds once (`expiring`); scoped userdata would build them again
//! on every call, and a window handles a call per timer, event and line of
//! subprocess output.
//!
//! A new domain is a file with a scoped userdata (`app` and `caller`), a row
//! in [`SPACES`] and an arm in [`space`]; Carly's `cx` proxy and `help` read
//! [`SPACES`]. Methods for an existing namespace go in a domain file with
//! `methods<'a, M: UserDataMethods<SessionCx<'a>>>`, registered from
//! `SessionCx::add_methods` (likewise for `LayoutCx`). Stored contexts expire.
//!
//! Pane and tab ids cross into Lua as numbers ([`lua_id`]): Luau numbers are
//! doubles, so this machine's ids go as they are and a remote host's are
//! packed below 2^53, where the id stays exact.

use std::{
	cell::{RefCell, RefMut},
	marker::PhantomData,
	rc::Rc,
};

use mlua::{
	AnyUserData, Function, Lua, LuaString, MetaMethod, Scope, Table, UserData, UserDataMethods,
};
use stencil_kit::ToastLevel;

use crate::{
	daemon::identity::WINDOW_KEY_ENV,
	plugins::ops::{Caller, app_id, lua_id},
	session::Toast,
	view::{
		Tern,
		commands::Command,
		file,
		notices::{self, PluginNotice},
	},
};

pub mod actions;
pub mod agents;
mod ask;
#[cfg(desktop)]
mod board;
mod browser;
pub mod canvas;
pub(crate) mod cap;
mod carly;
#[cfg(desktop)]
mod db;
#[cfg(desktop)]
mod docs;
#[cfg(desktop)]
mod git;
mod github;
mod layout;
pub mod layout_ext;
#[cfg(desktop)]
mod lsp;
mod notebook;
mod notes;
pub mod places;
#[cfg(hosts)]
pub mod procs;
mod read;
mod screen;
mod session;
pub mod settings;
#[cfg(desktop)]
mod settle;
mod tools;
#[cfg(desktop)]
mod whiteboard;
mod workspace;

/// The session context passed to domain method registration.
pub(super) struct SessionCx<'a> {
	/// The scoped window.
	pub(super) app:    Shared<'a>,
	/// Who calls: the owner of the notes it sets.
	pub(super) caller: Rc<Caller>,
}

impl UserData for SessionCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		session::methods(methods);
		notes::methods(methods);
		layout_ext::session_methods(methods);
		read::methods(methods);
		canvas::session_methods(methods);
		#[cfg(desktop)]
		settle::methods(methods);
	}
}

/// The layout context passed to domain method registration.
pub(super) struct LayoutCx<'a> {
	/// The scoped window.
	pub(super) app:    Shared<'a>,
	/// Caller identity for arrangement Undo grouping.
	pub(super) caller: Rc<Caller>,
}

impl UserData for LayoutCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		layout::methods(methods);
		layout_ext::methods(methods);
	}
}

/// The window every part of one `cx` reaches: `'static` while [`Lent`] for
/// one [`scoped`] call, emptied when the call returns.
type Shared<'a> = Rc<RefCell<Option<&'a mut Tern>>>;

/// `app` lent to one [`scoped`] call as a [`Shared<'static>`], so the `cx`
/// and its namespaces can be plain userdata ([`expiring`]). Dropping it takes
/// the window back: every clone of the slot left anywhere then holds `None`.
struct Lent<'a> {
	/// The slot every part of the `cx` holds.
	shared: Shared<'static>,
	/// Holds the borrow of the window for as long as the slot may have it.
	_app:   PhantomData<&'a mut Tern>,
}

impl<'a> Lent<'a> {
	fn new(app: &'a mut Tern) -> Self {
		// SAFETY: the `'static` reference lives only in the slot, which `drop`
		// empties before `'a` ends (`Lent` keeps `app` borrowed until then),
		// and is reached only through `borrow`, whose `RefMut` is a method
		// call's local that cannot move the reference out. A clone of the slot
		// that outlives the call (a destroyed `cx` Lua has not collected yet)
		// finds `None`.
		let app: &'static mut Tern = unsafe { &mut *std::ptr::from_mut(app) };
		Self { shared: Rc::new(RefCell::new(Some(app))), _app: PhantomData }
	}
}

impl Drop for Lent<'_> {
	fn drop(&mut self) {
		self.shared.borrow_mut().take();
	}
}

/// `data` as userdata that ends with `scope`: plain userdata, whose method
/// table the VM builds the first time it meets `T` and keeps, destroyed when
/// the scope ends so a kept value errors like expired scoped userdata.
fn expiring<'scope, T: UserData + 'static>(
	lua: &Lua,
	scope: &'scope Scope<'scope, '_>,
	data: T,
) -> mlua::Result<AnyUserData> {
	let value = lua.create_userdata(data)?;
	let held = value.clone();
	// Nothing borrows it once the call returned; if something did, it keeps
	// only the emptied slot ([`Lent`]).
	scope.add_destructor(move || {
		let _ = held.destroy();
	});
	Ok(value)
}

/// One `cx.<name>` namespace and the Luau type `tern.d.luau` declares for it.
pub struct Space {
	/// The field name (`cx.session`).
	pub name: &'static str,
	/// Its declared type (`SessionCx`), what Carly's `help` shows.
	pub luau: &'static str,
}

/// Every `cx` namespace, in `help` order.
pub const SPACES: &[Space] = &[
	Space { name: "cap", luau: "CapabilityCx" },
	Space { name: "session", luau: "SessionCx" },
	Space { name: "sessions", luau: "SessionsCx" },
	Space { name: "hosts", luau: "HostsCx" },
	Space { name: "layout", luau: "LayoutCx" },
	Space { name: "canvas", luau: "CanvasCx" },
	#[cfg(desktop)]
	Space { name: "whiteboard", luau: "WhiteboardCx" },
	#[cfg(desktop)]
	Space { name: "docs", luau: "DocsCx" },
	#[cfg(desktop)]
	Space { name: "lsp", luau: "LspCx" },
	#[cfg(desktop)]
	Space { name: "board", luau: "BoardCx" },
	Space { name: "browser", luau: "BrowserCx" },
	#[cfg(desktop)]
	Space { name: "db", luau: "DbCx" },
	Space { name: "settings", luau: "SettingsCx" },
	#[cfg(desktop)]
	Space { name: "git", luau: "GitCx" },
	Space { name: "github", luau: "GitHubCx" },
	Space { name: "notebook", luau: "NotebookCx" },
	Space { name: "screen", luau: "ScreenCx" },
	Space { name: "actions", luau: "ActionsCx" },
	Space { name: "agents", luau: "AgentsCx" },
	#[cfg(hosts)]
	Space { name: "procs", luau: "ProcsCx" },
];

/// Builds namespace `name` ([`SPACES`]) for one scoped call.
fn space<'scope>(
	lua: &Lua,
	name: &str,
	scope: &'scope Scope<'scope, '_>,
	app: &Shared<'static>,
	caller: &Rc<Caller>,
) -> mlua::Result<AnyUserData> {
	let app = Rc::clone(app);
	let caller = Rc::clone(caller);
	match name {
		"cap" => expiring(lua, scope, cap::CapCx { app, caller }),
		"session" => expiring(lua, scope, SessionCx { app, caller }),
		"sessions" => expiring(lua, scope, places::SessionsCx { app }),
		"hosts" => expiring(lua, scope, places::HostsCx { app, caller }),
		"layout" => expiring(lua, scope, LayoutCx { app, caller }),
		"canvas" => expiring(lua, scope, canvas::CanvasCx { app, caller }),
		#[cfg(desktop)]
		"whiteboard" => expiring(lua, scope, whiteboard::WhiteboardCx { app, caller }),
		#[cfg(desktop)]
		"docs" => expiring(lua, scope, docs::DocsCx { app, caller }),
		#[cfg(desktop)]
		"lsp" => expiring(lua, scope, lsp::LspCx { app, caller }),
		#[cfg(desktop)]
		"board" => expiring(lua, scope, board::BoardCx { app }),
		"browser" => expiring(lua, scope, browser::BrowserCx { app }),
		#[cfg(desktop)]
		"db" => expiring(lua, scope, db::DbCx { app }),
		"settings" => expiring(lua, scope, settings::SettingsCx { app, caller }),
		#[cfg(desktop)]
		"git" => expiring(lua, scope, git::GitCx { app, caller }),
		"github" => expiring(lua, scope, github::GitHubCx { app }),
		"notebook" => expiring(lua, scope, notebook::NotebookCx { app }),
		"screen" => expiring(lua, scope, screen::ScreenCx { app }),
		"actions" => expiring(lua, scope, actions::ActionsCx { app }),
		"agents" => expiring(lua, scope, agents::AgentsCx { app, caller }),
		#[cfg(hosts)]
		"procs" => expiring(lua, scope, procs::ProcsCx { app }),
		_ => Err(mlua::Error::runtime(stencil_i18n::tr!(
			"cli.plugins_cx_mod.no_cx_namespace",
			name = stencil_i18n::Arg::display(&name),
		))),
	}
}

/// Runs `f` with a fresh `cx` over `app`. The `cx` and its namespaces stop
/// working when `f` returns.
pub fn scoped<R>(
	lua: &Lua,
	app: &mut Tern,
	caller: &Caller,
	f: impl FnOnce(AnyUserData) -> mlua::Result<R>,
) -> mlua::Result<R> {
	let caller = Rc::new(caller.clone());
	// Processes the call starts script this window: its key, which a
	// reconnect may have changed since the last call.
	tern_plugins::vm::Vm::set_process_env(lua, WINDOW_KEY_ENV, app.session.window_key());
	let lent = Lent::new(app);
	let app = &lent.shared;
	lua.scope(|scope| {
		// A timer or a line of subprocess output often doesn't use any of the
		// namespaces at all: they are built on first use. The factory and
		// everything it creates expire with this same scope.
		let spaces = scope.create_function_mut({
			let app = Rc::clone(app);
			let caller = Rc::clone(&caller);
			let mut built = Vec::<(&'static str, AnyUserData)>::new();
			move |lua, key: LuaString| {
				let key = key.to_str()?;
				if let Some((_, value)) = built.iter().find(|(name, _)| *name == &*key) {
					return Ok(Some(value.clone()));
				}
				let Some(spec) = SPACES.iter().find(|s| s.name == &*key) else {
					return Ok(None);
				};
				let value = space(lua, spec.name, scope, &app, &caller)?;
				built.push((spec.name, value.clone()));
				Ok(Some(value))
			}
		})?;
		let cx = expiring(lua, scope, Cx { app: Rc::clone(app), caller, spaces })?;
		let previous: Option<AnyUserData> = lua.named_registry_value("tern.window.cx")?;
		lua.set_named_registry_value("tern.window.cx", cx.clone())?;
		let result = f(cx);
		lua.set_named_registry_value("tern.window.cx", previous)?;
		result
	})
}

/// The current scoped window, never a context saved by plugin code.
pub fn current(lua: &Lua) -> mlua::Result<AnyUserData> {
	lua.named_registry_value::<Option<AnyUserData>>("tern.window.cx")?
		.ok_or_else(|| {
			mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_mod.tern_carly_needs_a_scoped_window_callback")
					.into_owned(),
			)
		})
}

/// The window, unless the `cx` is already in use further up the stack or its
/// call returned.
fn borrow<'b, 'a>(app: &'b Shared<'a>) -> mlua::Result<RefMut<'b, &'a mut Tern>> {
	let slot = app.try_borrow_mut().map_err(|_| {
		mlua::Error::runtime(
			stencil_i18n::tr!("cli.plugins_cx_mod.cx_is_already_in_use").into_owned(),
		)
	})?;
	RefMut::filter_map(slot, Option::as_mut).map_err(|_| mlua::Error::UserDataDestructed)
}

/// The pane string `spec` names: a Lua id written out ([`app_id`]: what
/// `cx` hands out, `tern ls`'s ids on this machine), else what
/// [`Session::resolve`](crate::session::Session::resolve) makes of it
/// (`@focused`, a title, a program name).
fn resolve_spec(session: &crate::session::Session, spec: &str) -> Option<u64> {
	spec
		.trim()
		.parse::<i64>()
		.ok()
		.and_then(|n| session.resolve(&app_id(n).to_string()))
		.or_else(|| session.resolve(spec))
}

/// The plugin whose notifications `caller` posts (`cx:notify`); Carly
/// posts none.
fn notifier(caller: &Caller) -> mlua::Result<&str> {
	match caller {
		Caller::Plugin(id) => Ok(id),
		Caller::Carly { .. } => Err(mlua::Error::runtime(
			stencil_i18n::tr!("cli.plugins_cx_mod.cx_notify_is_for_plugins").into_owned(),
		)),
	}
}

/// Resolve the same toast levels as surface and host plugins.
fn level(name: &str) -> mlua::Result<ToastLevel> {
	ToastLevel::named(name).ok_or_else(|| {
		mlua::Error::runtime(stencil_i18n::tr!(
			"cli.plugins_cx_mod.unknown_toast_level_success_info_or_error",
			name = stencil_i18n::Arg::display(&name),
		))
	})
}

/// What `cx` is: the window's actions, with its namespaces ([`SPACES`])
/// beside them.
struct Cx<'a> {
	/// The window.
	app:    Shared<'a>,
	/// The caller's identity.
	caller: Rc<Caller>,
	/// Looks up or creates a namespace by name ([`SPACES`]).
	spaces: Function,
}

impl UserData for Cx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		carly::methods(methods);
		tools::methods(methods);
		ask::methods(methods);
		methods.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("<cx>"));
		// Methods win; any other key is a namespace or nil.
		methods.add_meta_method(MetaMethod::Index, |_, cx, key: LuaString| {
			cx.spaces.call::<Option<AnyUserData>>(key)
		});
		methods.add_method("run", |_, cx, (pane, text): (i64, String)| {
			let mut app = borrow(&cx.app)?;
			let pane = app.session.pane_mut(app_id(pane)).ok_or_else(|| {
				mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_mod.no_program_runs_in_that_pane").into_owned(),
				)
			})?;
			let term = pane.term.as_mut().ok_or_else(|| {
				mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_mod.no_program_runs_in_that_pane").into_owned(),
				)
			})?;
			term.write(text.as_bytes());
			// A line Carly submits to an agent is her prompt.
			if cx.caller.is_carly() && text.ends_with('\r') && !text.trim().is_empty() {
				pane.carly_prompted();
			}
			Ok(())
		});
		methods.add_method(
			"open",
			|_, cx, (target, how, opts): (String, Option<String>, Option<Table>)| {
				let reveal = layout_ext::reveal(opts.as_ref())?;
				let mut app = borrow(&cx.app)?;
				crate::plugins::ops::layout::begin(&mut app, &cx.caller);
				let shown = layout_ext::Shown::capture(&app.session);

				let result = crate::plugins::ops::layout::open(&mut app, &target, how.as_deref())
					.map_err(mlua::Error::runtime);
				if !reveal {
					shown.restore(&mut app.session);
				}
				result
			},
		);
		methods.add_method("command", |_, cx, id: String| {
			let command = Command::from_id(&id).ok_or_else(|| {
				mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_mod.unknown_command",
					id = stencil_i18n::Arg::display(&id),
				))
			})?;
			let mut app = borrow(&cx.app)?;
			crate::view::window::run_command(&mut app, command);
			Ok(())
		});
		methods.add_method(
			"toast",
			|_, cx, (level_name, text, sub): (String, String, Option<String>)| {
				let level = level(&level_name)?;
				let mut app = borrow(&cx.app)?;
				app.session
					.out
					.toast(Toast { level, text, sub: sub.unwrap_or_default(), pane: None });
				Ok(())
			},
		);
		methods.add_method("notify", |_, cx, opts: Table| {
			let plugin = notifier(&cx.caller)?;
			let title = opts
				.get::<Option<String>>("title")?
				.filter(|title| !title.trim().is_empty())
				.ok_or_else(|| {
					mlua::Error::runtime(
						stencil_i18n::tr!("cli.plugins_cx_mod.cx_notify_title_is_missing").into_owned(),
					)
				})?;
			let notice = PluginNotice {
				id: opts.get::<Option<String>>("id")?.unwrap_or_default(),
				title,
				body: opts.get::<Option<String>>("body")?.unwrap_or_default(),
				silent: opts.get::<Option<bool>>("sound")? == Some(false),
				pane: opts.get::<Option<i64>>("pane")?.map(app_id),
			};
			Ok(notices::post_for_plugin(&mut **borrow(&cx.app)?, plugin, notice))
		});
		methods.add_method("remove_notification", |_, cx, id: Option<String>| {
			let plugin = notifier(&cx.caller)?;
			notices::remove_for_plugin(
				&mut **borrow(&cx.app)?,
				plugin,
				id.as_deref().unwrap_or_default(),
			);
			Ok(())
		});
		methods.add_method("copy", |_, cx, text: String| {
			borrow(&cx.app)?.ui.copy(text);
			Ok(())
		});
		// What `tern … --window` takes and `tern inspect` lists: "" for the
		// first window.
		methods.add_method("window_key", |_, cx, ()| {
			Ok(borrow(&cx.app)?.session.window_key().to_owned())
		});
		methods.add_method(
			"new_block",
			|_, cx, (kind, args, how, opts):
				(String, Option<Vec<String>>, Option<String>, Option<Table>)| {
				let reveal = layout_ext::reveal(opts.as_ref())?;
				let placement = layout_ext::Placement::parse(opts.as_ref())?;
				let mut app = borrow(&cx.app)?;
				let shown = layout_ext::Shown::capture(&app.session);
				let focus = app.session.focus_id();
				let how = match how.as_deref() {
					None => file::Where::Default,
					Some(name) => super::how(name, focus)
						.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!(
							"cli.plugins_cx_mod.unknown_how",
							name = stencil_i18n::Arg::display(&name),
						)))?,
				};
				let how = placement.place(&app.session, how)?;
				let host = app.session.current_host();
				let pane = app.session
					.new_plugin_block(host, &kind, args.unwrap_or_default(), None, how);
				if let Some(pane) = pane {
					placement.size(&mut app, pane, how);
				}
				if !reveal { shown.restore(&mut app.session); }
				Ok(pane.map(lua_id))
			},
		);
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::{path::PathBuf, time::Duration};

	use mlua::MultiValue;
	use tern_plugins::{
		clock::Clock,
		vm::{Context, Owner, Profile, Setup, Vm},
	};

	use super::{Caller, scoped};
	use crate::{session::Session, settings::Settings, view::Tern};

	/// Generous: a loaded test run must not trip the window's budget.
	const BUDGET: Duration = Duration::from_secs(10);

	pub(super) struct Dir(pub(super) PathBuf);
	impl Drop for Dir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// Runs `code` as a plugin handler with `cx` in scope.
	fn run<R: mlua::FromLuaMulti>(vm: &Vm, app: &mut Tern, code: &str) -> R {
		vm.call("test", BUDGET, |lua| {
			scoped(lua, app, &Caller::Plugin(String::from("test")), |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(code).eval::<R>()
			})
		})
		.expect("the handler runs")
	}

	/// A window VM for plugin `test`, its files under `dir`.
	pub(super) fn window_vm(dir: &Dir) -> Vm {
		std::fs::create_dir_all(&dir.0).expect("VM dir");
		Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: "test".into(),
				name: "Test".into(),
				dir: dir.0.clone(),
				..Owner::default()
			},
			data:    dir.0.join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
			profile: Profile::Plugin,
		})
		.expect("VM")
	}

	#[test]
	fn namespaces_keep_identity_within_a_call_and_expire_with_it() {
		let dir = Dir(std::env::temp_dir().join(format!("tern-cx-scope-{}", std::process::id())));
		let vm = window_vm(&dir);
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		run::<()>(
			&vm,
			&mut app,
			r"
			saved = cx
			agents = cx.agents
			assert(cx.unknown == nil and cx.agents == agents)
			assert(#agents:list() == 0)
		",
		);
		run::<()>(
			&vm,
			&mut app,
			r"
			assert(not pcall(function() return saved.layout end))
			assert(not pcall(function() return agents:list() end))
			assert(#cx.agents:list() == 0)
		",
		);
	}

	#[test]
	fn agents_list_returns_only_a_live_local_pty_pid() {
		let cwd = std::env::temp_dir();
		let mut app = Tern::new(Session::new(Settings::default(), cwd.clone(), true));
		let id = app.session.new_agent(cwd.clone(), String::from("sh"), None);
		let lua = mlua::Lua::new();
		let list_pid = |app: &mut Tern| {
			scoped(&lua, app, &Caller::Plugin(String::from("test")), |cx| {
				lua.globals().set("cx", cx)?;
				lua.load("return cx.agents:list()[1].pid")
					.eval::<Option<u32>>()
			})
			.expect("inspect agent")
		};
		assert_eq!(list_pid(&mut app), None);
		let term = stencil_term::Terminal::spawn_command(
			"/bin/sh",
			&["-c", "read -r line"],
			&cwd,
			80,
			24,
			stencil_thread::Wake::Noop,
		)
		.expect("start PTY child");
		let pid = term.child_pid().expect("PTY PID");
		app.session.pane_mut(id).expect("agent").term = Some(term);
		assert_eq!(list_pid(&mut app), Some(pid));
	}

	/// A shell run with a command keeps it in its own process group: the
	/// command is in front, while `program` still names the block's own.
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	#[test]
	fn a_pane_names_the_command_its_shell_waits_on() {
		let cwd = std::env::temp_dir();
		let mut app = Tern::new(Session::new(Settings::default(), cwd.clone(), true));
		let id = app.session.new_agent(cwd.clone(), String::from("sh"), None);
		let term = stencil_term::Terminal::spawn_command(
			"/bin/sh",
			&["-c", "cat; :"],
			&cwd,
			80,
			24,
			stencil_thread::Wake::Noop,
		)
		.expect("start PTY child");
		app.session.pane_mut(id).expect("agent").term = Some(term);
		let lua = mlua::Lua::new();
		let names = |app: &mut Tern| {
			scoped(&lua, app, &Caller::Plugin(String::from("test")), |cx| {
				lua.globals().set("cx", cx)?;
				lua.globals().set("id", super::lua_id(id))?;
				lua.load("local p = cx.session:pane(id); return p.program, p.foreground_program")
					.eval::<(Option<String>, Option<String>)>()
			})
			.expect("inspect pane")
		};
		let deadline = std::time::Instant::now() + BUDGET;
		let program = loop {
			let (program, front) = names(&mut app);
			if front.as_deref() == Some("cat") {
				break program;
			}
			assert!(std::time::Instant::now() < deadline, "cat never came in front: {front:?}");
			std::thread::sleep(Duration::from_millis(5));
		};
		assert!(program.is_some_and(|p| p != "cat"), "`program` keeps its meaning");
		app.session.pane_mut(id).expect("agent").exited = Some(0);
		assert_eq!(names(&mut app).1, None, "nothing runs");
	}

	/// A window makes a call per timer, event and line of output: the `cx`
	/// and its namespaces reuse the VM's method tables instead of building
	/// their own on every call.
	#[test]
	fn calls_reuse_the_cx_method_tables() {
		use mlua::{Function, ObjectLike, Value};

		let dir = Dir(std::env::temp_dir().join(format!("tern-cx-tables-{}", std::process::id())));
		let vm = window_vm(&dir);
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		// The values themselves, not their addresses: held, a first call's
		// table cannot be collected and its address taken by the next one's.
		let mut tables = || -> (Function, Value) {
			vm.call("test", BUDGET, |lua| {
				scoped(lua, &mut app, &Caller::Plugin(String::from("test")), |cx| {
					let session: mlua::AnyUserData = cx.get("session")?;
					Ok((
						cx.metatable()?.get::<Function>("__tostring")?,
						session.metatable()?.get::<Value>("__index")?,
					))
				})
			})
			.expect("the handler runs")
		};
		let (cx, session) = tables();
		let (cx_again, session_again) = tables();
		assert_eq!(cx.to_pointer(), cx_again.to_pointer(), "the cx's table");
		assert_eq!(session.to_pointer(), session_again.to_pointer(), "cx.session's table");
	}

	#[cfg(desktop)]
	#[test]
	fn docs_read_follows_symlinks_from_the_callers_directory() {
		let dir = Dir(std::env::temp_dir().join(format!("tern-cx-read-{}", std::process::id())));
		let vm = window_vm(&dir);
		std::fs::create_dir_all(dir.0.join("other/sub")).unwrap();
		std::os::unix::fs::symlink("other/sub", dir.0.join("link")).unwrap();
		std::fs::write(dir.0.join("note"), "wrong").unwrap();
		std::fs::write(dir.0.join("other/note"), "right").unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), dir.0.clone(), true));
		let pane = app.session.focus_id().unwrap();
		app.session
			.pane_mut(pane)
			.unwrap()
			.dir
			.path
			.clone_from(&dir.0);
		let data: mlua::AnyUserData = run(&vm, &mut app, "return cx.docs:read('link/../note')");
		let id = data.borrow::<tern_plugins::vm::Awaitable>().unwrap().id;
		app.session.pane_mut(pane).unwrap().dir.path = dir.0.join("other");
		let deadline = std::time::Instant::now() + BUDGET;
		loop {
			crate::plugins::pending::poll(&mut app);
			if let Some(result) = vm.outcome(id) {
				let mlua::Value::String(text) = result.unwrap() else {
					panic!("document text")
				};
				assert_eq!(text.to_str().unwrap(), "right");
				break;
			}
			assert!(std::time::Instant::now() < deadline, "document read never settled");
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	#[test]
	fn a_plugin_clears_a_panes_alert_in_place_or_by_a_focus_pass() {
		let dir = Dir(std::env::temp_dir().join(format!("tern-cx-alert-{}", std::process::id())));
		let vm = window_vm(&dir);
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let away = app.session.focus_id().expect("a pane");
		app.session.new_tab();
		let here = app.session.focus_id().expect("a pane");
		let alert = |app: &Tern| app.session.pane(away).and_then(|p| p.signals.alert);
		app.session
			.record(away, crate::session::Alert::Waiting, String::new());
		let cleared: bool =
			run(&vm, &mut app, &format!("return cx.session:clear_alert({})", super::lua_id(away)));
		assert!(cleared);
		assert_eq!(alert(&app), None);
		assert!(app.session.inbox.is_empty());
		assert_eq!(app.session.focus_id(), Some(here), "the focus stays");

		app.session
			.record(away, crate::session::Alert::Waiting, String::new());
		run::<()>(
			&vm,
			&mut app,
			&format!(
				"cx.layout:focus({}) cx.layout:focus({})",
				super::lua_id(away),
				super::lua_id(here)
			),
		);
		assert_eq!(app.session.focus_id(), Some(here));
		assert_eq!(alert(&app), None, "a focus pass reads it");
		assert!(app.session.inbox.is_empty());
	}

	#[test]
	fn a_plugin_knows_its_window_key_and_its_processes_script_that_window() {
		let dir = Dir(std::env::temp_dir().join(format!("tern-cx-key-{}", std::process::id())));
		let vm = window_vm(&dir);
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		assert_eq!(run::<String>(&vm, &mut app, "return cx:window_key()"), "");
		app.session.set_window_key(String::from("2"));
		assert_eq!(run::<String>(&vm, &mut app, "return cx:window_key()"), "2");
		run::<()>(
			&vm,
			&mut app,
			r#"tern.process.run({"sh", "-c", "printf %s \"$TERN_WINDOW_KEY\""}, function(r) got = r.stdout end)"#,
		);
		let deadline = std::time::Instant::now() + BUDGET;
		let ready = loop {
			let ready = vm.ready();
			if !ready.is_empty() {
				break ready;
			}
			assert!(std::time::Instant::now() < deadline, "the process ended");
			std::thread::sleep(Duration::from_millis(10));
		};
		for r in ready {
			vm.call(r.hook, BUDGET, |_| r.func.call::<()>(MultiValue::from_vec(r.args)))
				.expect("the callback runs");
		}
		assert_eq!(run::<String>(&vm, &mut app, "return got"), "2");
	}
}

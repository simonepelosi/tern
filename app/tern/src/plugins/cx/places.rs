//! Sessions and machines, shared by window Lua and Carly's direct tools.

use std::path::PathBuf;

use mlua::{Table, UserData, UserDataMethods, Value as LuaValue};
use serde_json::{Value, json};
use tern_plugins::api::json as lua_json;

use super::{Shared, app_id, borrow, lua_id};
use crate::{
	plugins::ops::places::{change_session, host_info, resolve_session},
	session::hosts::{self, HostId, HostState},
	view::Tern,
};

/// The scoped session lifecycle API.
pub(super) struct SessionsCx<'a> {
	/// The window.
	pub(super) app: Shared<'a>,
}

/// The scoped machine API.
pub(super) struct HostsCx<'a> {
	/// The window.
	pub(super) app:    Shared<'a>,
	/// Who calls: a plugin's `send` reaches its own host half.
	pub(super) caller: std::rc::Rc<super::Caller>,
}

/// How long `cx.hosts:send` waits for an answer by default (ms).
const SEND_TIMEOUT_MS: u64 = 30_000;
/// The longest `cx.hosts:send` waits for an answer (ms).
const SEND_TIMEOUT_MAX_MS: u64 = 600_000;

/// Converts session specs at the Lua boundary, never passing packed ids into
/// JSON doubles.
fn session_spec(value: LuaValue) -> mlua::Result<Option<Value>> {
	Ok(match value {
		LuaValue::Nil => None,
		LuaValue::Integer(id) => Some(json!(app_id(id))),
		LuaValue::Number(id) if id.is_finite() && id.fract() == 0.0 && id >= 0.0 => {
			Some(json!(app_id(id as i64)))
		},
		LuaValue::String(s) => {
			let spec = s.to_str()?;
			if spec == "@current" {
				None
			} else {
				Some(
					spec
						.parse::<i64>()
						.map_or_else(|_| json!(&*spec), |id| json!(app_id(id))),
				)
			}
		},
		_ => {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_places.session_needs_an_id_name_or_current")
					.into_owned(),
			));
		},
	})
}

/// A session row in Lua's exact-id numbering.
fn session_row(app: &Tern, id: u64) -> Value {
	let space = app.session.space_of(id).expect("resolved session");
	json!({ "id": lua_id(space.id), "name": space.name, "color": space.color.map(crate::session::TabColor::key),
		"host": hosts::host_of(space.id), "current": space.id == app.session.space,
		"locked": space.locked, "note": space.note, "tabs": app.session.space_tabs(space.id).len() })
}

impl UserData for SessionsCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("list", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			let rows: Vec<_> = app
				.session
				.spaces
				.iter()
				.map(|s| session_row(&app, s.id))
				.collect();
			lua_json::from_json(lua, &json!(rows))
		});
		methods.add_method("current", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			lua_json::from_json(lua, &session_row(&app, app.session.space))
		});
		methods.add_method("create", |lua, cx, opts: Option<Table>| {
			let mut args = json!({ "operation": "create" });
			let cwd = if let Some(opts) = opts {
				if let Some(name) = opts.get::<Option<String>>("name")? {
					args["name"] = json!(name);
				}
				opts.get::<Option<String>>("cwd")?.map(PathBuf::from)
			} else {
				None
			};
			let mut app = borrow(&cx.app)?;
			let id = change_session(&mut app, &args, cwd).map_err(mlua::Error::runtime)?;
			lua_json::from_json(lua, &session_row(&app, id))
		});
		for operation in ["switch", "close"] {
			methods.add_method(operation, move |_, cx, spec: LuaValue| {
				let spec = session_spec(spec)?;
				let mut args = json!({ "operation": operation });
				if let Some(spec) = spec {
					args["session"] = spec;
				}
				let mut app = borrow(&cx.app)?;
				change_session(&mut app, &args, None).map_err(mlua::Error::runtime)?;
				Ok(())
			});
		}
		methods.add_method("rename", |_, cx, (spec, name): (LuaValue, String)| {
			let mut args = json!({ "operation": "rename", "name": name });
			if let Some(spec) = session_spec(spec)? {
				args["session"] = spec;
			}
			let mut app = borrow(&cx.app)?;
			change_session(&mut app, &args, None).map_err(mlua::Error::runtime)?;
			Ok(())
		});
		for (operation, locked) in [("lock", true), ("unlock", false)] {
			methods.add_method(operation, move |_, cx, spec: LuaValue| {
				let spec = session_spec(spec)?;
				let mut app = borrow(&cx.app)?;
				let id = resolve_session(&app, spec.as_ref()).map_err(mlua::Error::runtime)?;
				app.session.set_locked(id, locked);
				Ok(())
			});
		}
	}
}

/// Resolves a host slot, exact address, case-insensitive name, or
/// @current/local.
fn resolve_host(app: &Tern, value: LuaValue) -> mlua::Result<HostId> {
	let id = match value {
		LuaValue::Nil => Some(app.session.current_host()),
		LuaValue::Integer(id) => HostId::try_from(id).ok(),
		LuaValue::Number(id)
			if id.is_finite() && id.fract() == 0.0 && (0.0..=255.0).contains(&id) =>
		{
			Some(id as HostId)
		},
		LuaValue::String(s) => {
			let spec = s.to_str()?;
			match &*spec {
				"@current" => Some(app.session.current_host()),
				"local" => Some(hosts::LOCAL),
				_ => spec.parse::<HostId>().ok().or_else(|| {
					app.session
						.hosts()
						.iter()
						.find(|h| h.name.eq_ignore_ascii_case(&spec) || h.address() == &*spec)
						.map(|h| h.id)
				}),
			}
		},
		_ => None,
	};
	id.filter(|id| app.session.host(*id).is_some())
		.ok_or_else(|| {
			mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_places.unknown_host_use_cx_hosts_list").into_owned(),
			)
		})
}

/// A host row with Lua-numbered membership and measured link latency.
pub fn host_row(app: &Tern, id: HostId) -> Result<Value, String> {
	let host = app
		.session
		.host(id)
		.ok_or_else(|| stencil_i18n::tr!("cli.plugins_cx_places.host_disconnected").into_owned())?;
	let mut row = host_info(app, host);
	row["sessions"] = json!(
		app.session
			.spaces
			.iter()
			.filter(|s| hosts::host_of(s.id) == id)
			.map(|s| lua_id(s.id))
			.collect::<Vec<_>>()
	);
	row["panes"] = json!(
		app.session
			.panes
			.iter()
			.filter(|p| hosts::host_of(p.id) == id)
			.map(|p| lua_id(p.id))
			.collect::<Vec<_>>()
	);
	row["rtt_ms"] = app
		.session
		.host_rtt(id)
		.map_or(Value::Null, |d| json!(d.as_secs_f64() * 1000.0));
	Ok(row)
}

impl UserData for HostsCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		// A message to this plugin's host half on a host, answered by its
		// `message` hooks ([`crate::plugins::messages`]).
		methods.add_method(
			"send",
			|lua, cx, (spec, data, opts): (LuaValue, LuaValue, Option<Table>)| {
				let super::Caller::Plugin(plugin) = &*cx.caller else {
					return Err(mlua::Error::runtime(
						"cx.hosts:send: only a plugin's window half sends to its host half",
					));
				};
				let timeout = match opts {
					Some(opts) => opts.get::<Option<u64>>("timeout_ms")?,
					None => None,
				}
				.unwrap_or(SEND_TIMEOUT_MS)
				.clamp(1, SEND_TIMEOUT_MAX_MS);
				let data = lua_json::to_json(&data)?.to_string();
				let mut app = borrow(&cx.app)?;
				let host = resolve_host(&app, spec)?;
				crate::plugins::messages::send(lua, &mut app, host, plugin, data, timeout)
			},
		);
		methods.add_method("list", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			let rows = app
				.session
				.hosts()
				.iter()
				.map(|h| host_row(&app, h.id))
				.collect::<Result<Vec<_>, _>>()
				.map_err(mlua::Error::runtime)?;
			lua_json::from_json(lua, &json!(rows))
		});
		methods.add_method("current", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			lua_json::from_json(
				lua,
				&host_row(&app, app.session.current_host()).map_err(mlua::Error::runtime)?,
			)
		});
		#[cfg(hosts)]
		methods.add_method("add", |lua, cx, address: String| {
			let mut app = borrow(&cx.app)?;
			let id = app
				.session
				.add_host(&address)
				.map_err(mlua::Error::runtime)?;
			wait_connected(lua, &mut app, id)
		});
		methods.add_method("switch", |_, cx, spec: LuaValue| {
			let mut app = borrow(&cx.app)?;
			let id = resolve_host(&app, spec)?;
			connected(&app, id).map_err(mlua::Error::runtime)?;
			app.session.switch_host(id);
			Ok(())
		});
		methods.add_method("trust", |_, cx, (spec, fingerprint): (LuaValue, String)| {
			let mut app = borrow(&cx.app)?;
			let id = resolve_host(&app, spec)?;
			match app.session.host(id).map(|h| &h.link.state) {
				Some(HostState::Verify(expected)) if expected == &fingerprint => {
					app.session.trust_host(id);
					Ok(())
				},
				Some(HostState::Verify(_)) => Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_places.fingerprint_does_not_match").into_owned(),
				)),
				_ => Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_places.host_is_not_waiting_for_key_verification")
						.into_owned(),
				)),
			}
		});
		methods.add_method("disconnect", |_, cx, spec: LuaValue| {
			let mut app = borrow(&cx.app)?;
			let id = resolve_host(&app, spec)?;
			if id == hosts::LOCAL {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_places.cannot_disconnect_local_host").into_owned(),
				));
			}
			app.session.disconnect_host(id);
			Ok(())
		});
		methods.add_method("terminal", |_, cx, (spec, opts): (LuaValue, Option<Table>)| {
			let launch = super::layout::terminal_launch(opts.as_ref())?;
			let mut app = borrow(&cx.app)?;
			let id = resolve_host(&app, spec)?;
			connected(&app, id).map_err(mlua::Error::runtime)?;
			app.session.switch_host(id);
			let pane = app.session.new_tab_with(launch).ok_or_else(|| {
				mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_places.could_not_open_terminal").into_owned(),
				)
			})?;
			Ok(lua_id(pane))
		});
	}
}

/// Holds a host connection until attached, failed or removed; verification
/// stays pending.
#[cfg(hosts)]
fn wait_connected(lua: &mlua::Lua, app: &mut Tern, id: HostId) -> mlua::Result<mlua::AnyUserData> {
	crate::plugins::pending::hold(lua, app, "host", None, move |app, _| {
		match app.session.host(id).map(|h| &h.link.state) {
			Some(HostState::Connected) => Some(host_row(app, id)),
			Some(HostState::Failed(error)) => Some(Err(error.clone())),
			None => {
				Some(Err(stencil_i18n::tr!("cli.plugins_cx_places.host_disconnected").into_owned()))
			},
			_ => None,
		}
	})
}

#[cfg(all(test, hosts))]
mod tests {
	use mlua::Lua;
	use tern_plugins::clock::Clock;

	use super::*;
	use crate::{
		plugins::{
			cx::{self, Caller},
			ops::places::{session, sessions},
		},
		session::Session,
		settings::Settings,
		view::read::Caps,
	};

	fn run(app: &mut Tern, caller: &Caller, code: &str) -> mlua::Result<()> {
		let lua = Lua::new();
		cx::scoped(&lua, app, caller, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(code).exec()
		})
	}

	#[test]
	fn places_session_lifecycle_shared_by_plugins_and_carly() {
		for caller in [Caller::Plugin(String::from("test")), Caller::Carly {
			origin: tern_carly::Origin::Action,
			turn:   1,
		}] {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			run(
				&mut app,
				&caller,
				"
				local original = cx.sessions:current().id
				local s = cx.sessions:create({name='Build', cwd='/tmp'})
				assert(s.name == 'Build' and s.current and s.tabs == 1)
				assert(cx.session:pane('@focused').cwd == '/tmp')
				cx.sessions:rename(s.id, 'Ship')
				cx.sessions:lock('Ship')
				assert(cx.sessions:current().locked)
				cx.sessions:unlock()
				assert(not cx.sessions:current().locked)
				cx.sessions:switch(original)
				cx.sessions:close(s.id)
				assert(#cx.sessions:list() == 1)
				assert(not pcall(function() cx.sessions:create({name='  '}) end))
				assert(not pcall(function() cx.sessions:switch('missing') end))
				assert(not pcall(function() cx.sessions:rename(nil, '') end))
			",
			)
			.expect("session lifecycle");
			assert_eq!(
				session(&mut app, &json!({"operation":"list"})).expect("direct list"),
				sessions(&app, &Caps::default())
			);
		}
	}

	#[test]
	fn places_remote_ids_latency_membership_and_disconnect() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let host = app.session.stage_host("tester@places").expect("host");
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, Some(String::from("Remote")));
		app.session
			.set_host_rtt(host, Some(std::time::Duration::from_millis(47)));
		run(
			&mut app,
			&Caller::Plugin(String::from("test")),
			"
			local host = cx.hosts:current()
			assert(host.name == 'places' and host.state == 'connected')
			assert(host.rtt_ms == 47 and #host.sessions == 1 and #host.panes == 1)
			local session = cx.sessions:current().id
			cx.hosts:switch('local')
			cx.sessions:switch(session)
			assert(cx.hosts:current().id == host.id)
			local pane = cx.hosts:terminal(host.id, {cwd='/tmp', command='printf places', agent=false})
			assert(cx.session:pane(pane).cwd == '/tmp')
			assert(cx.session:pane(pane).kind == 'terminal')
			assert(cx.hosts:current().panes[2] == pane)
			cx.hosts:disconnect(host.id)
			assert(cx.hosts:current().id == 0 and #cx.hosts:list() == 1)
			assert(not pcall(function() cx.hosts:disconnect('local') end))
			assert(not pcall(function() cx.hosts:switch('missing') end))
		",
		)
		.expect("remote membership");
	}

	#[test]
	fn places_host_awaitable_waits_for_connection_or_failure() {
		use tern_plugins::vm::{Awaitable, Context, Owner, Profile, Setup, Vm};

		struct Dir(PathBuf);
		impl Drop for Dir {
			fn drop(&mut self) {
				let _ = std::fs::remove_dir_all(&self.0);
			}
		}
		let unique = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.expect("clock")
			.as_nanos();
		let dir =
			Dir(std::env::temp_dir().join(format!("tern-places-{}-{unique}", std::process::id())));
		std::fs::create_dir_all(&dir.0).expect("VM dir");
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: String::from("test"),
				name: String::from("Test"),
				dir: dir.0.clone(),
				..Owner::default()
			},
			data:    dir.0.join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
			profile: Profile::Plugin,
		})
		.expect("VM");
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let host = app.session.stage_host("tester@places").expect("host");
		let data = wait_connected(vm.lua(), &mut app, host).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(vm.outcome(id).is_none());
		app.session
			.set_host_state(host, HostState::Verify(String::from("fingerprint")));
		crate::plugins::pending::poll(&mut app);
		assert!(vm.outcome(id).is_none());
		app.session.set_host_state(host, HostState::Connected);
		crate::plugins::pending::poll(&mut app);
		let row = vm.outcome(id).expect("settled").expect("connected");
		let LuaValue::Table(row) = row else {
			panic!("host table")
		};
		assert_eq!(row.get::<u8>("id").expect("host id"), host);

		app.session.set_host_state(host, HostState::Connecting);
		let data = wait_connected(vm.lua(), &mut app, host).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		app.session
			.set_host_state(host, HostState::Failed(String::from("unreachable")));
		crate::plugins::pending::poll(&mut app);
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error == "unreachable"));

		app.session.set_host_state(host, HostState::Connecting);
		let data = wait_connected(vm.lua(), &mut app, host).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		app.session.disconnect_host(host);
		crate::plugins::pending::poll(&mut app);
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error == "host disconnected"));
	}

	#[test]
	fn places_connecting_hosts_cannot_spawn_and_fingerprints_must_match() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let host = app.session.stage_host("tester@places").expect("host");
		app.session
			.set_host_state(host, HostState::Verify(String::from("sha256:expected")));
		run(
			&mut app,
			&Caller::Plugin(String::from("test")),
			"
			assert(not pcall(function() cx.hosts:terminal('places') end))
			assert(not pcall(function() cx.hosts:trust('places', 'wrong') end))
			assert(cx.hosts:list()[2].detail.fingerprint == 'sha256:expected')
		",
		)
		.expect("connection boundaries");
	}
}

/// Refuses creating/switching panes on a host whose connection is not ready.
fn connected(app: &Tern, id: HostId) -> Result<(), String> {
	match app.session.host(id).map(|h| &h.link.state) {
		Some(HostState::Connected) => Ok(()),
		Some(state) => Err(state.describe()),
		None => Err(stencil_i18n::tr!("cli.plugins_cx_places.host_disconnected").into_owned()),
	}
}

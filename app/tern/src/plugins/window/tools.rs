//! `tern.tools`: Tern's built-in host tools and workspace context exposed to
//! window plugins behind the existing capability model (`tools` /
//! `tools.write`). Every call executes through the same registry and
//! dispatcher Carly uses (`crate::view::carly::tools`).

use mlua::{AnyUserData, Lua, ObjectLike, Value};
use tern_plugins::vm::Vm;

use crate::plugins::cx;

fn current(lua: &Lua) -> mlua::Result<AnyUserData> {
	cx::current(lua).map_err(|_| mlua::Error::runtime("tern.tools needs a scoped window callback"))
}

/// Installs `tern.tools` (`list`, `context`, `call`) in a window plugin's VM.
pub(super) fn install(vm: &Vm) -> mlua::Result<()> {
	let lua = vm.lua();
	let tools = lua.create_table()?;
	tools.set(
		"list",
		lua.create_function(|lua, ()| current(lua)?.call_method::<Value>("_tools_list", ()))?,
	)?;
	tools.set(
		"context",
		lua.create_function(|lua, target: Option<i64>| {
			current(lua)?.call_method::<String>("_tools_context", target)
		})?,
	)?;
	tools.set(
		"call",
		lua.create_function(|lua, (name, args): (String, Option<Value>)| {
			current(lua)?.call_method::<AnyUserData>("_tools_call", (name, args))
		})?,
	)?;
	vm.api().set("tools", tools)
}

#[cfg(test)]
mod tests {
	use tern_plugins::{
		manifest::{self, Package, Paths},
		sources::Sources,
		vm::Children,
	};

	use super::super::{Registry, Window, WindowPlugin, poll, run_action, settle};
	use crate::{session::Session, settings::Settings, view::Tern};

	fn window_with(
		entry: &str,
		capabilities: &[&str],
		grants: &[&str],
	) -> (Tern, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::write(dir.path().join("window.luau"), entry).expect("entry");
		let package = Package {
			dir: dir.path().to_path_buf(),
			manifest: manifest::Manifest {
				schema: 1,
				id: String::from("helper"),
				name: String::from("Helper"),
				version: String::from("0.1.0"),
				window: Some(String::from("window.luau")),
				capabilities: capabilities.iter().map(|s| (*s).to_owned()).collect(),
				..manifest::Manifest::default()
			},
			..Package::default()
		};
		let paths = Paths { plugins: dir.path().to_path_buf(), data: dir.path().join("data") };
		let plugin = WindowPlugin::start(
			&package,
			Sources::read(&package, "window.luau", &paths).expect("the entry reads"),
			&paths,
			"test",
			stencil_thread::Wake::Noop,
			tern_plugins::clock::Clock::default(),
			&Children::default(),
		)
		.expect("window entry loads");
		let mut settings = Settings::default();
		if !grants.is_empty() {
			settings.plugin_grants.insert(
				String::from("helper/window"),
				grants.iter().map(|s| (*s).to_owned()).collect(),
			);
		}
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.plugins = Window {
			registry: Registry { plugins: vec![plugin], live: true, ..Registry::default() },
			..Window::default()
		};
		app.plugins.rebuild();
		settle(&mut app);
		(app, dir)
	}

	fn result(app: &Tern) -> serde_json::Value {
		let raw: String = app.plugins.registry.plugins[0]
			.vm
			.lua()
			.globals()
			.get("RESULT")
			.expect("RESULT global set by plugin");
		serde_json::from_str(&raw).expect("valid json")
	}

	#[test]
	fn tools_require_approval_and_separate_read_from_write() {
		let entry = r#"
			local tern = require("tern")
			tern.command({
				id = "probe",
				title = "Probe",
				run = function()
					local ok_list, err_list = pcall(tern.tools.list)
					local ok_ctx, err_ctx = pcall(tern.tools.context)
					local ok_call, err_call = pcall(tern.tools.call, "inspect", { object = "window" })
					RESULT = tern.json.encode({
						list = not ok_list and string.find(tostring(err_list), "permission denied: tools", 1, true) ~= nil,
						ctx = not ok_ctx and string.find(tostring(err_ctx), "permission denied: tools", 1, true) ~= nil,
						call = not ok_call and string.find(tostring(err_call), "permission denied: tools", 1, true) ~= nil,
					})
				end,
			})
		"#;
		// Declared in manifest, not yet approved by user -> denied.
		let (mut app, _dir) = window_with(entry, &["tools", "tools.write"], &[]);
		assert!(run_action(&mut app, "plugin.helper.probe"));
		assert_eq!(result(&app), serde_json::json!({ "list": true, "ctx": true, "call": true }));

		// Approved for read-only `tools`: list hides write-only tools, read calls
		// succeed, write calls fail.
		let read_entry = r#"
			local tern = require("tern")
			tern.command({
				id = "read",
				title = "Read",
				run = function()
					local list = tern.tools.list()
					local has_inspect, has_open, has_lua = false, false, false
					for _, t in list do
						if t.name == "inspect" then has_inspect = true end
						if t.name == "open" then has_open = true end
						if t.name == "lua" then has_lua = true end
					end
					local ctx = tern.tools.context()
					local ok_write, err_write = pcall(tern.tools.call, "open", { tab = 1 })
					local ok_sess_write, err_sess_write = pcall(tern.tools.call, "session", { operation = "create", name = "x" })
					tern.tools.call("inspect", { object = "window" }):next(function(res, err)
						RESULT = tern.json.encode({
							has_inspect = has_inspect,
							has_open = has_open,
							has_lua = has_lua,
							has_outline = string.find(ctx, "Window outline:", 1, true) ~= nil,
							write_denied = not ok_write and string.find(tostring(err_write), "permission denied: tools.write", 1, true) ~= nil,
							sess_write_denied = not ok_sess_write and string.find(tostring(err_sess_write), "permission denied: tools.write", 1, true) ~= nil,
							inspect_ok = err == nil and res ~= nil and res.error == false and string.find(res.text, "session", 1, true) ~= nil,
						})
					end)
				end,
			})
		"#;
		let (mut app, _dir) = window_with(read_entry, &["tools", "tools.write"], &["tools"]);
		assert!(run_action(&mut app, "plugin.helper.read"));
		poll(&mut app);
		assert_eq!(
			result(&app),
			serde_json::json!({
				"has_inspect": true,
				"has_open": false,
				"has_lua": false,
				"has_outline": true,
				"write_denied": true,
				"sess_write_denied": true,
				"inspect_ok": true,
			})
		);
	}

	#[test]
	fn tools_write_grants_mutating_host_tools_and_keeps_lua_private() {
		let entry = r#"
			local tern = require("tern")
			tern.command({
				id = "act",
				title = "Act",
				run = function(cx)
					local first = cx.session:focused()
					local list = tern.tools.list()
					local has_open, has_lua = false, false
					for _, t in list do
						if t.name == "open" then has_open = true end
						if t.name == "lua" then has_lua = true end
					end
					local ok_lua, err_lua = pcall(tern.tools.call, "lua", { code = "return 1" })
					tern.tools.call("run_command", { command = "new_tab" }):next(function(tab_res)
						tern.tools.call("open", { block = tostring(first) }):next(function(open_res, err, cx2)
							RESULT = tern.json.encode({
								has_open = has_open,
								has_lua = has_lua,
								lua_unknown = not ok_lua and string.find(tostring(err_lua), "unknown tool", 1, true) ~= nil,
								tab_ok = tab_res ~= nil and tab_res.error == false,
								open_ok = open_res ~= nil and open_res.error == false and err == nil,
								refocused = cx2.session:focused() == first,
							})
						end)
					end)
				end,
			})
		"#;
		let (mut app, _dir) =
			window_with(entry, &["tools", "tools.write"], &["tools", "tools.write"]);
		assert!(run_action(&mut app, "plugin.helper.act"));
		poll(&mut app);
		poll(&mut app);
		assert_eq!(
			result(&app),
			serde_json::json!({
				"has_open": true,
				"has_lua": false,
				"lua_unknown": true,
				"tab_ok": true,
				"open_ok": true,
				"refocused": true,
			})
		);
	}

	/// Runs `code` in plugin `helper`'s VM.
	fn exec(app: &Tern, code: &str) {
		app.plugins.registry.plugins[0]
			.vm
			.lua()
			.load(code)
			.exec()
			.expect("runs");
	}

	#[test]
	fn a_carly_export_reaches_tools_with_the_plugins_approvals_not_carlys() {
		use mlua::MultiValue;
		use tern_plugins::{
			api::json::to_json_at,
			clock::Clock,
			vm::{Awaitable, Context, Owner, Profile, Setup, Vm},
		};

		let entry = r#"
			local tern = require("tern")
			tern.carly.export("probe", { sig = "() -> string", doc = "Probes tern.tools." },
				function(cx, call)
					local ok_list, err_list = pcall(tern.tools.list)
					local ok_write, err_write = pcall(tern.tools.call, "open", { tab = 1 })
					return tern.json.encode({
						list = ok_list or tostring(err_list),
						write = ok_write or tostring(err_write),
					})
				end)
		"#;
		let dir = tempfile::tempdir().expect("tempdir");
		let carly = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: String::from("carly"),
				name: String::from("Carly"),
				dir: dir.path().to_path_buf(),
				..Owner::default()
			},
			profile: Profile::Carly,
			data:    dir.path().join("carly"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
		})
		.expect("Carly's VM");
		let caller =
			crate::plugins::ops::Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		let probe = |grants: &[&str]| {
			let (mut app, _dir) = window_with(entry, &["tools", "tools.write"], grants);
			let data = super::super::carly::call(
				carly.lua(),
				&mut app,
				&caller,
				"helper",
				"probe",
				MultiValue::new(),
			)
			.expect("an awaitable");
			let id = data.borrow::<Awaitable>().expect("awaitable").id;
			let raw = carly
				.outcome(id)
				.expect("answered at once")
				.map(|value| to_json_at(&value, "result").expect("json"))
				.expect("the export answers");
			serde_json::from_str::<serde_json::Value>(raw.as_str().expect("text")).expect("json")
		};
		let denied = probe(&[]);
		assert!(
			denied["list"]
				.as_str()
				.is_some_and(|e| e.contains("permission denied: tools")),
			"Carly calling an unapproved plugin's export reaches no tool: {denied}"
		);
		let read = probe(&["tools"]);
		assert_eq!(read["list"], true, "{read}");
		assert!(
			read["write"]
				.as_str()
				.is_some_and(|e| e.contains("permission denied: tools.write")),
			"nor a write it was not approved for: {read}"
		);
	}

	#[test]
	fn a_process_list_waits_past_its_first_poll_for_the_sample() {
		use std::time::{Duration, Instant};

		if !stencil_procs::SUPPORTED {
			return;
		}
		let entry = r#"
			local tern = require("tern")
			tern.command({
				id = "procs",
				title = "Processes",
				run = function()
					tern.tools.call("processes", {}):next(function(res, err)
						RESULT = tern.json.encode({ ok = res ~= nil and not res.error, err = err or "" })
					end)
				end,
			})
		"#;
		let (mut app, _dir) = window_with(entry, &["tools"], &["tools"]);
		assert!(run_action(&mut app, "plugin.helper.procs"));
		let asked = Instant::now();
		// Past the first poll and the old one-second slack after it, with no
		// sample with rates yet: the call waits on.
		crate::plugins::pending::poll_at(&mut app, asked + Duration::from_secs(3));
		poll(&mut app);
		assert_eq!(app.carly.pending.len(), 1, "the call still waits for its sample");
		exec(&app, "assert(RESULT == nil, RESULT)");
		app.procs
			.land(crate::session::hosts::LOCAL, stencil_procs::Snapshot {
				seq:    9,
				procs:  Vec::new(),
				totals: stencil_procs::Totals::default(),
				took:   Duration::ZERO,
			});
		crate::plugins::pending::poll_at(&mut app, asked + Duration::from_secs(4));
		poll(&mut app);
		assert!(app.carly.pending.is_empty());
		assert_eq!(result(&app), serde_json::json!({ "ok": true, "err": "" }));
	}

	#[test]
	fn unloading_a_plugin_drops_its_tool_waits_and_their_vm() {
		if !stencil_procs::SUPPORTED {
			return;
		}
		let entry = r#"
			local tern = require("tern")
			tern.command({
				id = "procs",
				title = "Processes",
				run = function() tern.tools.call("processes", {}) end,
			})
		"#;
		let (mut app, _dir) = window_with(entry, &["tools"], &["tools"]);
		assert!(run_action(&mut app, "plugin.helper.procs"));
		assert_eq!(app.carly.pending.len(), 1, "the call waits for a sample");
		// As a reload or turning it off does.
		let plugin = app.plugins.registry.plugins.remove(0);
		let vm = plugin.vm.lua().weak();
		super::super::unload(&plugin, &mut app);
		drop(plugin);
		assert!(app.carly.pending.is_empty(), "its wait went with it");
		assert!(vm.try_upgrade().is_none(), "and nothing keeps its VM");
	}

	#[test]
	fn remote_block_ids_round_trip_between_cx_and_tools() {
		use crate::session::{Tab, hosts};

		let entry = r#"
			local tern = require("tern")
			tern.command({
				id = "trip",
				title = "Trip",
				run = function(cx)
					local far = cx.session:focused()
					local written = string.format("%.0f", far)
					local ctx = tern.tools.context(far)
					tern.tools.call("open", { block = NEAR }):next(function(_, _, cx2)
						local left = cx2.session:focused() ~= far
						tern.tools.call("open", { block = far }):next(function(res, err, cx3)
							local back = err == nil and res ~= nil and not res.error and cx3.session:focused() == far
							tern.tools.call("inspect", { object = "block", block = written }):next(function(seen)
								RESULT = tern.json.encode({
									packed = far >= 2 ^ 52,
									left = left,
									back = back,
									text = res ~= nil and string.find(res.text, written, 1, true) ~= nil,
									context = string.find(ctx, written, 1, true) ~= nil,
									inspect = seen ~= nil and not seen.error,
								})
							end)
						end)
					end)
				end,
			})
		"#;
		let (mut app, _dir) =
			window_with(entry, &["tools", "tools.write"], &["tools", "tools.write"]);
		let near = app.session.focus_id().expect("a local block");
		app.session.new_tab();
		let at = app.session.nav.active;
		let local = app.session.tabs[at].focus;
		// Another host's block, as its daemon numbers it.
		let far = hosts::tagged(1, (0x12 << 32) | 3);
		app.session.pane_mut(local).expect("the new block").id = far;
		let (tab, space) = (app.session.tabs[at].id, app.session.tabs[at].space);
		app.session.tabs[at] = Tab::alone(tab, space, far);
		app.session.focus(far);
		assert_eq!(app.session.focus_id(), Some(far));
		exec(&app, &format!("NEAR = {}", crate::plugins::ops::lua_id(near)));
		assert!(run_action(&mut app, "plugin.helper.trip"));
		for _ in 0..8 {
			poll(&mut app);
		}
		assert_eq!(
			result(&app),
			serde_json::json!({
				"packed": true,
				"left": true,
				"back": true,
				"text": true,
				"context": true,
				"inspect": true,
			})
		);
	}

	#[test]
	fn registered_actions_are_listed_and_run_by_label_from_a_window_command() {
		let entry = r#"
			local tern = require("tern")
			HELLO = 0
			tern.command({ id = "hello", title = "Say Hello Twice", run = function() HELLO += 1 end })
			tern.command({
				id = "probe",
				title = "Probe",
				run = function()
					tern.tools.call("actions", { query = "say hello twice" }):next(function(found)
						tern.tools.call("actions", { action = "Say Hello Twice" }):next(function(ran)
							RESULT = tern.json.encode({
								listed = found ~= nil and string.find(found.text, "plugin.helper.hello", 1, true) ~= nil,
								ran = ran ~= nil and not ran.error,
							})
						end)
					end)
				end,
			})
		"#;
		let (mut app, _dir) =
			window_with(entry, &["tools", "tools.write"], &["tools", "tools.write"]);
		assert!(run_action(&mut app, "plugin.helper.probe"));
		for _ in 0..3 {
			poll(&mut app);
		}
		assert_eq!(result(&app), serde_json::json!({ "listed": true, "ran": true }));
		exec(&app, "assert(HELLO == 1, HELLO)");
	}

	#[test]
	fn tools_reject_calls_outside_a_scoped_window_callback() {
		let entry = r#"
			local tern = require("tern")
			local ok, err = pcall(tern.tools.list)
			assert(not ok and string.find(tostring(err), "scoped window callback", 1, true))
		"#;
		let (_app, _dir) = window_with(entry, &["tools"], &["tools"]);
	}
}

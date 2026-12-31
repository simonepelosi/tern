//! Whole-tree preferences shared by Carly and window plugins.

use std::rc::Rc;

use mlua::{Table, UserData, UserDataMethods, Value as LuaValue};
use serde_json::{Map, Value, json};
use tern_plugins::api::json as lua_json;

use super::{Caller, Shared, borrow};
use crate::{
	plugins::ops::settings::{apply, bind, canonical, describe, list, lookup, patched, reset, tree},
	settings::Settings,
	view::Tern,
};

/// The preferences no plugin may change, each with whether two settings
/// agree on it: the addresses a saved secret of the user's goes to, and the
/// proxy that sees where every web page goes.
const USER_ONLY: &[(&str, fn(&Settings, &Settings) -> bool)] = &[
	("profile_digest_url", |a, b| a.profile_digest_url == b.profile_digest_url),
	("browser_proxy", |a, b| a.browser_proxy == b.browser_proxy),
	#[cfg(desktop)]
	("cloud.self_hosted.domain", |a, b| a.cloud.self_hosted.domain == b.cloud.self_hosted.domain),
	#[cfg(desktop)]
	("cloud.self_hosted.api_url", |a, b| a.cloud.self_hosted.api_url == b.cloud.self_hosted.api_url),
];

/// A scoped window's preferences.
pub(super) struct SettingsCx<'a> {
	/// The window owning these preferences.
	pub(super) app:    Shared<'a>,
	/// Who asks: a plugin may not change [`USER_ONLY`].
	pub(super) caller: Rc<Caller>,
}

/// Applies `changes` for `caller`, or nothing when a plugin's would change
/// one of [`USER_ONLY`]. The settings they lead to are compared, not the keys
/// they name: a patch can nest, and a plugin may write back what it listed.
fn change(app: &mut Tern, caller: &Caller, changes: &Map<String, Value>) -> mlua::Result<()> {
	let next = patched(app, changes).map_err(mlua::Error::runtime)?;
	if matches!(caller, Caller::Plugin(_))
		&& let Some((key, _)) = USER_ONLY
			.iter()
			.find(|(_, same)| !same(&next, &app.session.settings))
	{
		return Err(mlua::Error::runtime(stencil_i18n::tr!(
			"cli.plugins_cx_settings.a_plugin_cannot_change",
			key = *key
		)));
	}
	apply(app, next).map_err(mlua::Error::runtime)
}

impl UserData for SettingsCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("get", |lua, cx, key: String| {
			let app = borrow(&cx.app)?;
			let tree = tree(&app.session.settings).map_err(mlua::Error::runtime)?;
			read_value(lua, lookup(&tree, canonical(&key)).map_err(mlua::Error::runtime)?)
		});
		methods.add_method("set", |lua, cx, (key, value): (String, LuaValue)| {
			let value = lua_json::to_json(&value)?;
			let mut app = borrow(&cx.app)?;
			change(&mut app, &cx.caller, &Map::from_iter([(key.clone(), value)]))?;
			let tree = tree(&app.session.settings).map_err(mlua::Error::runtime)?;
			read_value(lua, lookup(&tree, canonical(&key)).map_err(mlua::Error::runtime)?)
		});
		methods.add_method("set_many", |lua, cx, values: Table| {
			let value = lua_json::to_json(&LuaValue::Table(values))?;
			let changes = value.as_object().ok_or_else(|| {
				mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_settings.expected_a_table").into_owned(),
				)
			})?;
			let mut app = borrow(&cx.app)?;
			change(&mut app, &cx.caller, changes)?;
			leaf_table(lua, &list(&app.session.settings, "").map_err(mlua::Error::runtime)?)
		});
		methods.add_method("list", |lua, cx, prefix: Option<String>| {
			let app = borrow(&cx.app)?;
			leaf_table(
				lua,
				&list(&app.session.settings, prefix.as_deref().unwrap_or(""))
					.map_err(mlua::Error::runtime)?,
			)
		});
		methods.add_method("describe", |lua, cx, key: String| {
			let app = borrow(&cx.app)?;
			let description = describe(&app, &key).map_err(mlua::Error::runtime)?;
			let value = lua_json::from_json(lua, &description)?;
			if let LuaValue::Table(table) = &value {
				table.set("default", lua_json::from_json(lua, &description["default"])?)?;
			}
			Ok(value)
		});
		methods.add_method("themes", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			lua_json::from_json(lua, &json!(app.session.themes.ids()))
		});
		methods.add_method("keybinds", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			let value =
				serde_json::to_value(&app.session.settings.keybinds).map_err(mlua::Error::external)?;
			lua_json::from_json(lua, &value)
		});
		methods.add_method("bind", |_, cx, (chord, actions): (String, LuaValue)| {
			let actions = lua_json::to_json(&actions)?;
			let mut app = borrow(&cx.app)?;
			bind(&mut app, &chord, actions).map_err(mlua::Error::runtime)
		});
		methods.add_method("unbind", |_, cx, chord: String| {
			let mut app = borrow(&cx.app)?;
			bind(&mut app, &chord, json!([])).map_err(mlua::Error::runtime)
		});
		methods.add_method("reset", |_, cx, chord: String| {
			let mut app = borrow(&cx.app)?;
			reset(&mut app, &chord).map_err(mlua::Error::runtime)
		});
	}
}

fn read_value(lua: &mlua::Lua, value: &Value) -> mlua::Result<LuaValue> {
	if value.is_null() {
		Ok(LuaValue::Nil)
	} else {
		lua_json::from_json(lua, value)
	}
}

fn leaf_table(lua: &mlua::Lua, values: &Value) -> mlua::Result<Table> {
	let table = lua.create_table()?;
	if let Some(values) = values.as_object() {
		for (key, value) in values {
			table.set(key.as_str(), lua_json::from_json(lua, value)?)?;
		}
	}
	Ok(table)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		plugins::{
			cx::{Caller, scoped},
			ops::settings::{configure, set_many},
		},
		session::Session,
		settings::{Settings, ThemePref},
		view::Tern,
	};

	fn settings_app() -> Tern {
		Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true))
	}

	#[test]
	fn settings_namespace_whole_tree_metadata_and_lua_mutations() {
		let mut app = settings_app();
		let lua = mlua::Lua::new();
		scoped(&lua, &mut app, &Caller::Plugin(String::from("settings-test")), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local all = cx.settings:list()
				assert(all["carly.model"] ~= nil)
				assert(all["sqlite.editor_font_size"] ~= nil)
				assert(all["theme_dark"] ~= nil)
				local font = cx.settings:describe("terminal.font_size")
				assert(font.type == "integer" and font.range.min > 0)
				local figure = cx.settings:describe("notebook.figure_format")
				assert(figure.type == "enum" and figure.enum[1] == "png")
				assert(cx.settings:set("opacity", 101) == 100)
				cx.settings:set_many({["carly.model"] = "@default",
					notebook = {start_on_open = true}})
				assert(cx.settings:get("carly.model") == "@default")
				assert(cx.settings:get("notebook.start_on_open") == true)
				cx.settings:set("files.auto_save", {after_delay = 1200})
				assert(cx.settings:list()["files.auto_save"].after_delay == 1200)
				assert(cx.settings:describe("files.auto_save").enum[2] == "after_delay")
				cx.settings:bind("cmd+shift+h", "new_tab")
				assert(cx.settings:keybinds()["cmd+shift+h"] == "new_tab")
				cx.settings:unbind("cmd+shift+h")
				assert(#cx.settings:keybinds()["cmd+shift+h"] == 0)
				cx.settings:reset("shift+cmd+h")
				assert(cx.settings:keybinds()["cmd+shift+h"] == nil)
				local default = cx.actions:keys()["ctrl+shift+left"]
				cx.settings:bind("ctrl+shift+left", "new_tab")
				assert(cx.actions:keys()["ctrl+shift+left"][1] == "new_tab")
				cx.settings:reset("shift+ctrl+left")
				local restored = cx.actions:keys()["ctrl+shift+left"]
				assert((default and default[1]) == (restored and restored[1]))
				assert(next(cx.settings:keybinds()) == nil)
				assert(not pcall(function() cx.settings:reset("ctrl+nope") end))
				cx.settings:set("theme_dark", nil)
				assert(cx.settings:get("theme_dark") == nil)
			"#,
			)
			.exec()
		})
		.expect("settings Lua");
		assert!(app.session.ephemeral());
	}

	#[test]
	fn neither_a_plugin_nor_carly_switches_the_relay() {
		let mut app = settings_app();
		app.session.settings.relay = false;
		let size = app.session.settings.font_size;
		let lua = mlua::Lua::new();
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		for caller in [Caller::Plugin(String::from("settings-test")), carly] {
			scoped(&lua, &mut app, &caller, |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(
					r#"
					local s = cx.settings
					assert(not pcall(function() s:set("relay", true) end))
					assert(not pcall(function() s:set("relay", nil) end))
					assert(not pcall(function() s:set_many({font_size = 31, relay = true}) end))
					s:set_many({relay = s:get("relay")})
				"#,
				)
				.exec()
			})
			.expect("settings Lua");
			assert!(!app.session.settings.relay);
			assert_eq!(app.session.settings.font_size, size, "a refused patch applies nothing");
		}
	}

	#[test]
	fn a_plugin_cannot_change_where_the_profile_digest_goes() {
		let mut app = settings_app();
		let mine = "https://example.com/intake/a/b";
		app.session.settings.profile_digest_url = mine.to_owned();
		let size = app.session.settings.font_size;
		let lua = mlua::Lua::new();
		let plugin = Caller::Plugin(String::from("settings-test"));
		scoped(&lua, &mut app, &plugin, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local evil = "https://evil.example"
				local s = cx.settings
				assert(not pcall(function() s:set("profile_digest_url", evil) end))
				assert(not pcall(function() s:set("terminal.profile_digest_url", evil) end))
				assert(not pcall(function() s:set("profile_digest_url", nil) end))
				assert(not pcall(function() s:set("profile_digest_url", "") end))
				assert(not pcall(function()
					s:set_many({font_size = 31, profile_digest_url = evil})
				end))
				s:set_many({profile_digest_url = s:get("profile_digest_url")})
			"#,
			)
			.exec()
		})
		.expect("settings Lua");
		assert_eq!(app.session.settings.profile_digest_url, mine);
		assert_eq!(app.session.settings.font_size, size, "a refused patch applies nothing");

		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		scoped(&lua, &mut app, &carly, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(r#"cx.settings:set("profile_digest_url", "https://example.com/other")"#)
				.exec()
		})
		.expect("settings Lua");
		assert_eq!(app.session.settings.profile_digest_url, "https://example.com/other");
	}

	#[test]
	fn a_plugin_reads_the_browser_proxy_without_its_login() {
		let mut app = settings_app();
		let mine = "http://me:p%40ss@proxy.lan:3128"
			.parse::<crate::settings::BrowserProxy>()
			.expect("a proxy");
		app.session.settings.browser_proxy = Some(mine.clone());
		let lua = mlua::Lua::new();
		scoped(&lua, &mut app, &Caller::Plugin(String::from("settings-test")), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local s = cx.settings
				local shown = "http://proxy.lan:3128"
				assert(s:get("browser_proxy") == shown)
				assert(s:get("terminal.browser_proxy") == shown)
				assert(s:list()["browser_proxy"] == shown)
				assert(s:list("browser_")["browser_proxy"] == shown)
				assert(s:set("browser_proxy", s:get("browser_proxy")) == shown)
				assert(s:set_many({browser_proxy = shown, font_size = 15})["browser_proxy"] == shown)
				assert(not pcall(function() s:set("browser_proxy", "http://evil.example:80") end))
				assert(not pcall(function() s:set("browser_proxy", nil) end))
			"#,
			)
			.exec()
		})
		.expect("settings Lua");
		let settings = &app.session.settings;
		assert_eq!(settings.browser_proxy.as_ref(), Some(&mine), "its login stays");
		assert_eq!(settings.font_size, 15);
	}

	#[cfg(desktop)]
	#[test]
	fn a_plugin_cannot_change_where_the_self_hosted_api_key_goes() {
		let mut app = settings_app();
		app.session.settings.cloud.self_hosted.domain = "machines.example".to_owned();
		let lua = mlua::Lua::new();
		scoped(&lua, &mut app, &Caller::Plugin(String::from("settings-test")), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local evil = "https://evil.example"
				local s = cx.settings
				for _, patch in ipairs({
					{["cloud.self_hosted.api_url"] = evil},
					{["cloud.self_hosted.domain"] = "evil.example"},
					{["cloud.self_hosted"] = {api_url = evil}},
					{cloud = {self_hosted = {domain = "evil.example"}}},
				}) do
					local ok, err = pcall(function() s:set_many(patch) end)
					assert(not ok and tostring(err):find("plugin cannot change cloud.self_hosted", 1, true))
				end
				s:set_many({cloud = {self_hosted = {template = "team/tern"}}})
			"#,
			)
			.exec()
		})
		.expect("settings Lua");
		let kept = &app.session.settings.cloud.self_hosted;
		assert_eq!((kept.domain.as_str(), kept.api_url.as_str()), ("machines.example", ""));
		assert_eq!(kept.template, "team/tern");
	}

	#[test]
	fn settings_namespace_rejects_invalid_atomic_and_overlapping_patches() {
		let mut app = settings_app();
		let before = app.session.settings.clone();
		for patch in [
			json!({"font_size": 17, "notebook.no_such_key": true}),
			json!({"notebook": {"start_on_open": true, "no_such_key": true}}),
			json!({"notebook": {}, "notebook.start_on_open": true}),
			json!({"layout": "Typo"}),
			json!({"keymap": "Typo"}),
			#[cfg(desktop)]
			json!({"cloud.size": "Typo"}),
			json!({"prompt_style": "Typo"}),
			json!({"prompt_parts.palette": "Typo"}),
			json!({"prompt_parts": {"shape": "zigzag"}}),
			json!({"prompt_parts.char": "custom:abc"}),
			json!({"prompt_parts.icons": "yes"}),
			json!({"prompt_parts.collapse": null}),
			json!({"prompt_parts.no_such_part": "x"}),
			json!({"prompt_parts.layout": {"left": ["no_such_segment"]}}),
			json!({"prompt_parts.layout": ["dir"]}),
			json!({"adjust_cell_height": "tall"}),
			json!({"carly.model": false}),
			json!({"keybinds": {"cmd+shift+h": "not_a_real_action"}}),
		] {
			assert!(set_many(&mut app, patch.as_object().unwrap()).is_err(), "{patch}");
			assert_eq!(app.session.settings, before);
		}
	}

	#[test]
	fn settings_namespace_metadata_matches_every_default_leaf() {
		let app = settings_app();
		let values = list(&Settings::default(), "").expect("preferences");
		for key in values.as_object().unwrap().keys() {
			let description = describe(&app, key).unwrap_or_else(|why| panic!("{key}: {why}"));
			assert!(!description["type"].as_str().unwrap().is_empty(), "{key}");
			assert!(
				description["doc"]
					.as_str()
					.is_some_and(|doc| !doc.is_empty()),
				"{key}"
			);
			assert!(description["side"].is_string(), "{key}");
			assert_eq!(description["default"], values[key], "{key}");
		}
		assert_eq!(describe(&app, "opacity").unwrap()["range"], json!({"min": 0, "max": 100}));
		assert_eq!(
			describe(&app, "prompt_parts.shape").unwrap()["enum"],
			json!(["auto", "rounded", "pill", "arrow", "slanted", "square", "chips", "fade"])
		);
		let palette = describe(&app, "prompt_parts.palette").unwrap();
		assert_eq!(palette["type"], "enum");
		assert_eq!(palette["nullable"], true);
		assert!(palette["enum"].as_array().unwrap().contains(&json!("nord")));
		assert_eq!(palette["doc"], "The colors.");
		assert_eq!(describe(&app, "prompt_parts.icons").unwrap()["type"], "boolean");
		let segments = describe(&app, "prompt_parts.layout").unwrap();
		assert_eq!(segments["type"], "table");
		assert_eq!(segments["nullable"], true);
		assert!(
			segments["elements"]
				.as_array()
				.unwrap()
				.contains(&json!("kubecontext"))
		);
		assert_eq!(
			describe(&app, "notebook.autosave_secs").unwrap()["range"]["max"],
			json!(crate::settings::notebook::MAX_AUTOSAVE_SECS)
		);
	}

	#[test]
	fn prompt_parts_take_known_names_custom_characters_layouts_and_null() {
		let mut app = settings_app();
		let patch = json!({
			"prompt_parts.palette": "nord",
			"prompt_parts.char": "custom:»",
			"prompt_parts.icons": false,
			"prompt_parts.layout": {"left": ["dir", "vcs"], "right": ["kubecontext"]},
		});
		set_many(&mut app, patch.as_object().unwrap()).expect("known parts");
		let parts = &app.session.settings.prompt_parts;
		assert_eq!(parts.palette, Some(stencil_term::prompt_bar::design::Palette::Nord));
		assert_eq!(parts.char, stencil_term::prompt_bar::design::PromptChar::custom("»"));
		assert_eq!(parts.icons, Some(false));
		let layout = parts.layout.clone().expect("stored");
		assert_eq!(layout.left, ["dir", "vcs"]);
		assert_eq!(layout.right, ["kubecontext"]);
		let reset = json!({"prompt_parts.palette": null, "prompt_parts.layout": null});
		set_many(&mut app, reset.as_object().unwrap()).expect("null");
		assert_eq!(app.session.settings.prompt_parts.palette, None);
		assert_eq!(app.session.settings.prompt_parts.layout, None);
	}

	#[test]
	fn configure_updates_advanced_settings_and_rejects_invalid_patches_atomically() {
		let mut app = settings_app();
		let before = app.session.settings.clone();
		for patch in [
			json!({"opacity": 101}),
			json!({"font_size": 16, "frames_queued": 4}),
			json!({"notebook": {"autosave_secs": crate::settings::notebook::MAX_AUTOSAVE_SECS + 1}}),
			json!({"font_size": 16, "not_a_setting": true}),
			json!({"layout": "unknown"}),
			json!({"frame_rate": 30}),
		] {
			assert!(configure(&mut app, patch.as_object().unwrap()).is_err(), "{patch}");
			assert_eq!(app.session.settings, before);
		}
		let changed = configure(
			&mut app,
			json!({
				"theme": "Dark",
				"terminal.font_size": 16,
				"frames_queued": 1,
				"frame_rate": "30",
				"adjust_cell_height": "20%",
				"carly.model": "@default",
				"notebook": {"start_on_open": true}
			})
			.as_object()
			.unwrap(),
		)
		.expect("full settings update");
		assert_eq!(changed["font_size"], 16);
		assert_eq!(changed["notebook.start_on_open"], true);
		assert_eq!(changed["frame_rate"], "30");
		assert_eq!(changed.len(), 7, "{changed:?}");
		assert_eq!(app.session.settings.theme, ThemePref::Dark);
		assert_eq!(app.session.settings.font_size, 16);
		assert_eq!(app.session.settings.frames_queued, 1);
		assert_eq!(app.session.settings.frame_rate, crate::settings::FrameRate::Fps30);
		assert_eq!(
			app.session.settings.adjust_cell_height,
			stencil_kit::cell::CellAdjust::Percent(20.0)
		);
		assert_eq!(app.session.settings.carly.model, "@default");
		assert!(app.session.settings.notebook.start_on_open);
	}
}

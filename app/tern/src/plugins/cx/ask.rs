//! `cx:pick` and `cx:prompt`: Tern's quick picker over the focused pane, or
//! in the command palette's place (`placement = "window"`), asking the user to
//! choose one of a plugin's items or to type a line ([`picker::ask`]). Each
//! returns an awaitable the answer settles: the chosen item (the very table
//! passed in) or the typed text, `nil` when the user dismissed the picker.

use mlua::{AnyUserData, Lua, Table, UserDataMethods, Value};
use tern_icons::Icon;
use tern_plugins::vm::Awaitable;

use super::{Cx, borrow};
use crate::view::{
	Tern,
	picker::{self, Answer, Ask, Item, Placement, Question},
};

/// Registers `pick` and `prompt` on the window `cx`.
pub(super) fn methods<'a, M: UserDataMethods<Cx<'a>>>(methods: &mut M) {
	methods.add_method("pick", |lua, cx, opts: Table| {
		let icon = icon(Some(&opts))?;
		let list: Table = opts.get::<Option<Table>>("items")?.ok_or_else(|| {
			mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_ask.cx_pick_items_is_missing").into_owned(),
			)
		})?;
		let mut items = Vec::new();
		let mut tables = Vec::new();
		for (n, value) in list.sequence_values::<Value>().enumerate() {
			let Value::Table(table) = value? else {
				return Err(mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_ask.cx_pick_item_is_not_a_table",
					value_1 = stencil_i18n::Arg::display(&(n + 1)),
				)));
			};
			let label = table.get::<Option<String>>("label")?.ok_or_else(|| {
				mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_ask.cx_pick_item_has_no_label",
					value_1 = stencil_i18n::Arg::display(&(n + 1)),
				))
			})?;
			items.push(Item {
				label,
				detail: table.get::<Option<String>>("detail")?.unwrap_or_default(),
				group: table.get::<Option<String>>("group")?.unwrap_or_default(),
				icon: named(table.get("icon")?).unwrap_or(icon),
				current: table.get::<Option<bool>>("current")?.unwrap_or(false),
			});
			tables.push(table);
		}
		let placement = placement(Some(&opts), "cx:pick")?;
		if items.is_empty() {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_ask.cx_pick_items_is_empty").into_owned(),
			));
		}
		let ask = Ask {
			placeholder: text(Some(&opts), "placeholder")?.unwrap_or_default(),
			icon,
			action: text(Some(&opts), "action")?.unwrap_or_else(|| String::from("select")),
			question: Question::Items(items),
			placement,
		};
		let mut app = borrow(&cx.app)?;
		show(lua, &mut app, "pick", ask, move |_, answer| {
			Ok(match answer {
				Some(Answer::Item(i)) => tables.get(i).cloned().map_or(Value::Nil, Value::Table),
				_ => Value::Nil,
			})
		})
	});
	methods.add_method("prompt", |lua, cx, opts: Option<Table>| {
		let opts = opts.as_ref();
		let ask = Ask {
			placeholder: text(opts, "placeholder")?.unwrap_or_default(),
			icon:        icon(opts)?,
			action:      text(opts, "action")?.unwrap_or_else(|| String::from("confirm")),
			question:    Question::Text(text(opts, "value")?.unwrap_or_default()),
			placement:   placement(opts, "cx:prompt")?,
		};
		let mut app = borrow(&cx.app)?;
		show(lua, &mut app, "prompt", ask, |lua, answer| match answer {
			Some(Answer::Text(text)) => lua.create_string(text).map(Value::String),
			_ => Ok(Value::Nil),
		})
	});
}

/// Shows `ask` and returns an awaitable of `kind` that its answer settles
/// with what `value` makes of it.
fn show(
	lua: &Lua,
	app: &mut Tern,
	kind: &'static str,
	ask: Ask,
	value: impl FnOnce(&Lua, Option<Answer>) -> mlua::Result<Value> + 'static,
) -> mlua::Result<AnyUserData> {
	let data = Awaitable::hold(lua, kind)?;
	let id = data.borrow::<Awaitable>()?.id;
	let lua = lua.clone();
	picker::ask(app, ask, move |answer| {
		let result = value(&lua, answer).map_err(|e| e.to_string());
		Awaitable::settle(&lua, id, result);
	});
	Ok(data)
}

/// Option `key` of `opts`, a string when given.
fn text(opts: Option<&Table>, key: &str) -> mlua::Result<Option<String>> {
	opts.map_or(Ok(None), |opts| opts.get(key))
}

/// Where `opts.placement` draws the question of `method`; over the pane
/// when absent.
fn placement(opts: Option<&Table>, method: &str) -> mlua::Result<Placement> {
	match text(opts, "placement")?.as_deref() {
		None | Some("pane") => Ok(Placement::Pane),
		Some("window") => Ok(Placement::Window),
		Some(_) => Err(mlua::Error::runtime(stencil_i18n::tr!(
			"cli.plugins_cx_ask.placement_is_unknown",
			method = stencil_i18n::Arg::display(&method),
		))),
	}
}

/// The field's icon `opts` names; unknown or absent: `puzzle`, as for a
/// `tern.command` row.
fn icon(opts: Option<&Table>) -> mlua::Result<Icon> {
	Ok(named(text(opts, "icon")?).unwrap_or(Icon::Puzzle))
}

/// The Tern icon called `name`.
fn named(name: Option<String>) -> Option<Icon> {
	tern_surface::icons::named(&name?)
}

#[cfg(test)]
mod tests {
	use std::{path::PathBuf, time::Duration};

	use mlua::{AnyUserData, Value};
	use tern_plugins::{
		clock::Clock,
		vm::{Awaitable, Context, Owner, Profile, Setup, Vm},
	};

	use super::super::{Caller, scoped};
	use crate::{
		session::Session,
		settings::Settings,
		view::{Tern, palette, picker},
	};

	/// The handlers' budget. Not the window's 50 ms
	/// ([`Context::budget`]): the first question lays out the never-drawn
	/// headless window (~25 ms idle), which a loaded test run pushes past
	/// it, failing the call with "exceeded 50 ms".
	const BUDGET: Duration = Duration::from_secs(10);

	struct Dir(PathBuf);
	impl Drop for Dir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A window VM and a headless window, not yet drawn: no pane shows.
	fn setup(name: &str) -> (Dir, Vm, Tern) {
		let dir = Dir(std::env::temp_dir().join(format!("tern-ask-{name}-{}", std::process::id())));
		std::fs::create_dir_all(&dir.0).expect("VM dir");
		let vm = Vm::new(Setup {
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
		.expect("VM");
		let app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		(dir, vm, app)
	}

	/// Runs `code` as a plugin handler with `cx` in scope, under [`BUDGET`].
	fn run<R: mlua::FromLuaMulti>(vm: &Vm, app: &mut Tern, code: &str) -> Result<R, String> {
		vm.call("test", BUDGET, |lua| {
			scoped(lua, app, &Caller::Plugin(String::from("test")), |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(code).eval::<R>()
			})
		})
		.map_err(|failure| failure.to_string())
	}

	/// The settled answer of awaitable `data`: `None` while it waits.
	fn answer(vm: &Vm, data: &AnyUserData) -> Option<Value> {
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		vm.outcome(id)
			.map(|result| result.expect("questions never fail"))
	}

	#[test]
	fn a_pick_answers_with_the_chosen_items_own_table_and_dismissals_with_nil() {
		let (_dir, vm, mut app) = setup("pick");
		let pick = r#"return cx:pick({ items = {
			{ label = "origin" },
			{ label = "upstream", url = "upstream.git" },
		} })"#;
		let data: AnyUserData = run(&vm, &mut app, pick).expect("pick");
		assert!(picker::is_open(&app));
		assert!(answer(&vm, &data).is_none(), "nothing chosen yet");
		// Filtering leaves the second item as the first row: the answer is
		// the item, not the row's position.
		picker::set_query(&mut app, "up");
		picker::choose_selected(&mut app, false);
		assert!(!picker::is_open(&app));
		let Some(Value::Table(item)) = answer(&vm, &data) else {
			panic!("the chosen item");
		};
		assert_eq!(item.get::<String>("url").expect("url"), "upstream.git");

		let data: AnyUserData = run(&vm, &mut app, pick).expect("pick");
		picker::cancel(&mut app);
		assert!(matches!(answer(&vm, &data), Some(Value::Nil)), "Esc answers nil");
	}

	#[test]
	fn a_prompt_answers_with_the_typed_text_and_nil_once_another_question_replaces_it() {
		let (_dir, vm, mut app) = setup("prompt");
		let first: AnyUserData =
			run(&vm, &mut app, r#"return cx:prompt({ value = "feature/" })"#).expect("prompt");
		let second: AnyUserData = run(&vm, &mut app, "return cx:prompt()").expect("prompt");
		assert!(matches!(answer(&vm, &first), Some(Value::Nil)), "one question at a time");
		picker::set_query(&mut app, "feature/ask");
		picker::choose_selected(&mut app, false);
		let Some(Value::String(text)) = answer(&vm, &second) else {
			panic!("the typed text");
		};
		assert_eq!(text.to_str().expect("utf-8"), "feature/ask");
	}

	#[test]
	fn a_question_placed_in_the_window_takes_the_palettes_place_and_arrival() {
		let (_dir, vm, mut app) = setup("placement");
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		// The left edge, top and width of the card `sel`; its height follows its
		// rows.
		let card = |app: &mut Tern, sel: &str| {
			app.render();
			let node = app.ui.query_all(sel).expect("selector")[0];
			let r = app.ui.rect(node).raw();
			(r.x, r.y, r.w)
		};
		// Whether the question's dim or card is animating in.
		let arriving = |app: &Tern| {
			let effects = app.ui.animations();
			["#pick", "#pick > .cmdk"].iter().any(|sel| {
				let node = app.ui.query_all(sel).expect("selector")[0];
				effects.iter().any(|effect| effect.node == node)
			})
		};
		palette::open(&mut app);
		let palette = card(&mut app, "#pal > .cmdk");
		for (code, window) in [
			("cx:prompt()", false),
			("cx:prompt({ placement = 'window' })", true),
			("cx:pick({ items = { { label = 'a' } }, placement = 'pane' })", false),
			("cx:pick({ items = { { label = 'a' } }, placement = 'window' })", true),
		] {
			run::<()>(&vm, &mut app, code).expect(code);
			let drawn = card(&mut app, "#pick > .cmdk");
			assert_eq!(drawn == palette, window, "{code}: {drawn:?}, palette {palette:?}");
			assert_eq!(arriving(&app), !window, "{code}: the arrival on its first frame");
		}
		picker::cancel(&mut app);
		for code in [
			"cx:prompt({ placement = 'center' })",
			"cx:pick({ items = { { label = 'a' } }, placement = 'center' })",
		] {
			let failure = run::<()>(&vm, &mut app, code).expect_err(code);
			assert!(failure.contains("placement must be"), "{code}: {failure}");
			assert!(!picker::is_open(&app), "{code}");
		}
	}

	#[test]
	fn a_pick_without_labeled_items_raises_and_shows_nothing() {
		let (_dir, vm, mut app) = setup("invalid");
		for (code, error) in [
			("cx:pick({ items = {} })", "cx:pick: items is empty"),
			(
				"cx:pick({ items = { { label = 'a' }, { detail = 'b' } } })",
				"cx:pick: item 2 has no label",
			),
			("cx:pick({})", "cx:pick: items is missing"),
		] {
			let failure = run::<()>(&vm, &mut app, code).expect_err(code);
			assert!(failure.contains(error), "{code}: {failure}");
			assert!(!picker::is_open(&app), "{code}");
		}
	}
}

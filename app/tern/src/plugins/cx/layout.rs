//! Pane and tab arrangement method registration.

use std::path::{Path, PathBuf};

use mlua::{Table, UserDataMethods, Value};

use super::{
	Caller, LayoutCx, app_id, borrow,
	layout_ext::{self, Shown, finish},
	lua_id, workspace,
};
use crate::{
	layout::{Axis, Dir, Place},
	plugins::ops::layout::{begin, launch_dir},
	session::{Launch, LaunchRole, PluginBlock, Session, TabSpec, hosts},
	view::Tern,
};

/// Registers pane and tab mutations on each scoped context.
pub(super) fn methods<'a, M: UserDataMethods<LayoutCx<'a>>>(methods: &mut M) {
	methods.add_method("new_tab", |_, cx, (spec, opts): (Option<Table>, Option<Table>)| {
		let reveal = layout_ext::reveal(opts.as_ref())?;
		let name = session_name(opts.as_ref())?;
		let mut launch = launch(spec.as_ref())?;
		let mut app = borrow(&cx.app)?;
		let anchor = app.session.focus_id();
		let host = prepare_launch(&app.session, &cx.caller, anchor, &mut launch)?;
		let shown = Shown::capture(&app.session);

		begin(&mut app, &cx.caller);
		let pane =
			open_tab(&mut app.session, host, name.as_deref(), |session| session.new_tab_with(launch));
		if !reveal {
			shown.restore(&mut app.session);
		}
		Ok(pane.map(lua_id))
	});
	methods.add_method(
		"split",
		|_, cx, (target, side, spec, opts): (i64, String, Option<Table>, Option<Table>)| {
			let reveal = layout_ext::reveal(opts.as_ref())?;
			let side = dir(&side)?;
			let mut launch = launch(spec.as_ref())?;
			let mut app = borrow(&cx.app)?;
			let target = app_id(target);
			let host = prepare_launch(&app.session, &cx.caller, Some(target), &mut launch)?;
			let shown = Shown::capture(&app.session);

			begin(&mut app, &cx.caller);
			if let Some(host) = host {
				app.session.switch_host(host);
			}
			let pane = if host.is_some_and(|host| hosts::host_of(target) != host) {
				// An SSH-hop directory lives on the attached host, not the
				// local terminal that reported it.
				app.session.new_tab_with(launch)
			} else {
				app.session.split_at(target, side, launch)
			};
			if !reveal {
				shown.restore(&mut app.session);
			} else if opts.is_some()
				&& let Some(pane) = pane
			{
				app.session.focus(pane);
			}
			Ok(pane.map(lua_id))
		},
	);
	// A pane a plugin or Carly focuses counts as seen at once: the view's
	// dwell (`view::inbox`) keeps the user's hops through tabs from clearing
	// alerts, not a caller's deliberate pass.
	methods.add_method("focus", |_, cx, pane: i64| {
		let mut app = borrow(&cx.app)?;
		let pane = app_id(pane);
		app.session.focus(pane);
		if app.session.focus_id() == Some(pane) {
			app.session.clear_alert(pane);
		}
		Ok(())
	});
	methods.add_method("close", |_, cx, pane: i64| {
		let mut app = borrow(&cx.app)?;
		crate::view::file::close_now(&mut app, app_id(pane));
		Ok(())
	});
	methods.add_method(
		"move",
		|_, cx, (pane, target, side, opts): (i64, i64, String, Option<Table>)| {
			let reveal = layout_ext::reveal(opts.as_ref())?;
			let place = if side == "swap" {
				Place::Swap
			} else {
				Place::Edge(dir(&side)?)
			};
			let mut app = borrow(&cx.app)?;
			let pane = app_id(pane);
			let shown = Shown::capture(&app.session);

			begin(&mut app, &cx.caller);
			let ok = app.session.move_pane(pane, app_id(target), place);
			finish(&mut app, shown, (ok && reveal).then_some(pane));
			Ok(ok)
		},
	);
	methods.add_method("resize", |_, cx, (pane, side, cells): (i64, String, f64)| {
		let side = dir(&side)?;
		if !cells.is_finite() {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_layout.cells_must_be_a_finite_number").into_owned(),
			));
		}
		let mut app = borrow(&cx.app)?;

		begin(&mut app, &cx.caller);
		Ok(resize(&mut app, app_id(pane), side, cells))
	});
	methods.add_method("tab", |_, cx, (spec, opts): (Table, Option<Table>)| {
		let reveal = layout_ext::reveal(opts.as_ref())?;
		let name = session_name(opts.as_ref())?;
		let mut spec = workspace::spec(&spec)?;
		let mut app = borrow(&cx.app)?;
		let anchor = app.session.focus_id();
		let host = match caller_location(&app.session, &cx.caller, anchor, None)? {
			Some((host, cwd)) => {
				normalize_tab(host, &cwd, &mut spec);
				Some(host)
			},
			None => None,
		};
		let shown = Shown::capture(&app.session);

		begin(&mut app, &cx.caller);
		let (tab, missing) = open_tab(&mut app.session, host, name.as_deref(), |session| {
			session.build_tab(session.space, &spec)
		});
		if !reveal {
			shown.restore(&mut app.session);
		}
		let error = (!missing.is_empty()).then(|| {
			stencil_i18n::tr!(
				"cli.plugins_cx_layout.could_not_start",
				value_1 = stencil_i18n::Arg::display(&(missing.join(", "))),
			)
		});
		Ok((tab.map(lua_id), error))
	});
}

/// The `session` option of a new tab: the name of the session it opens in. A
/// session id raises rather than naming a session after the number.
fn session_name(opts: Option<&Table>) -> mlua::Result<Option<String>> {
	let name = match opts.map(|t| t.get::<Value>("session")).transpose()? {
		None | Some(Value::Nil) => return Ok(None),
		Some(Value::String(name)) => name.to_str()?.trim().to_owned(),
		Some(other) => {
			return Err(mlua::Error::runtime(format!(
				"session must be a session's name, not a {}",
				other.type_name()
			)));
		},
	};
	if name.is_empty() {
		return Err(mlua::Error::runtime(
			stencil_i18n::tr!("cli.plugins_ops_places.session_name_cannot_be_blank").into_owned(),
		));
	}
	Ok(Some(name))
}

/// Runs `open`, which opens a tab in the current session, on `host` (`None`:
/// the current one): in its session called `name`, made when missing
/// ([`Session::open_in_named`]), else in the one it shows.
fn open_tab<T>(
	session: &mut Session,
	host: Option<hosts::HostId>,
	name: Option<&str>,
	open: impl FnOnce(&mut Session) -> T,
) -> T {
	if let Some(name) = name {
		let host = host.unwrap_or_else(|| session.current_host());
		return session.open_in_named(host, name, open);
	}
	if let Some(host) = host {
		session.switch_host(host);
	}
	open(session)
}

/// Carly launches inherit the anchor's machine and directory, not the
/// new-tab Home preference. Plugins retain their ordinary launch defaults.
fn prepare_launch(
	session: &Session,
	caller: &Caller,
	anchor: Option<u64>,
	launch: &mut Launch,
) -> mlua::Result<Option<hosts::HostId>> {
	match caller_location(session, caller, anchor, launch.cwd.as_deref())? {
		Some((host, cwd)) => {
			launch.cwd = Some(cwd);
			Ok(Some(host))
		},
		None => Ok(None),
	}
}

fn caller_location(
	session: &Session,
	caller: &Caller,
	anchor: Option<u64>,
	cwd: Option<&Path>,
) -> mlua::Result<Option<(hosts::HostId, PathBuf)>> {
	match caller {
		Caller::Plugin(_) => Ok(None),
		Caller::Carly { .. } => terminal_location(session, anchor, cwd)
			.map(Some)
			.map_err(mlua::Error::runtime),
	}
}

/// An OSC 7 directory from an SSH hop must never become a local path.
fn terminal_location(
	session: &Session,
	anchor: Option<u64>,
	cwd: Option<&Path>,
) -> Result<(hosts::HostId, PathBuf), String> {
	let pane = anchor.and_then(|id| session.pane(id));
	let host = match pane.and_then(|pane| pane.dir.host.as_deref()) {
		Some(name) => session
			.hosts()
			.iter()
			.find(|host| hosts::names_machine_of(session.hosts(), host.id, name))
			.map(|host| host.id)
			.ok_or_else(|| {
				stencil_i18n::tr!(
					"cli.plugins_cx_layout.the_focused_directory_is_on_which_is",
					name = stencil_i18n::Arg::display(&name),
				)
			})?,
		None => pane.map_or_else(|| session.current_host(), |pane| hosts::host_of(pane.id)),
	};
	let path = match cwd {
		Some(path) => launch_dir(host, Some(path), Path::new("")),
		None => pane.map_or_else(|| Session::shell_home(host), |pane| pane.dir.path.clone()),
	};
	Ok((host, path))
}

fn normalize_tab(host: hosts::HostId, inherited: &Path, spec: &mut TabSpec) {
	let cwd = launch_dir(host, spec.cwd.as_deref(), inherited);
	spec.launch.cwd = Some(launch_dir(host, spec.launch.cwd.as_deref(), &cwd));
	if let Some(sides) = &mut spec.sides {
		normalize_tab(host, &cwd, &mut sides.0);
		normalize_tab(host, &cwd, &mut sides.1);
	}
	spec.cwd = Some(cwd);
}

/// A side named `right`, `down`, `left` or `up`.
pub(super) fn dir(name: &str) -> mlua::Result<Dir> {
	match name {
		"right" => Ok(Dir::Right),
		"down" => Ok(Dir::Down),
		"left" => Ok(Dir::Left),
		"up" => Ok(Dir::Up),
		_ => Err(mlua::Error::runtime(stencil_i18n::tr!(
			"cli.plugins_cx_layout.unknown_direction_right_down_left_or_up",
			name = stencil_i18n::Arg::display(&name),
		))),
	}
}

/// What a `launch` table asks a new pane to run (none: the shell).
pub(super) fn launch(spec: Option<&Table>) -> mlua::Result<Launch> {
	let Some(spec) = spec else {
		return Ok(Launch::default());
	};
	let mut launch = terminal_launch(Some(spec))?;
	launch.block = spec
		.get::<Option<String>>("block")?
		.map(|kind| -> mlua::Result<_> {
			Ok(PluginBlock {
				kind,
				args: spec.get::<Option<Vec<String>>>("args")?.unwrap_or_default(),
			})
		})
		.transpose()?;
	Ok(launch)
}

/// The terminal options shared with `cx.hosts:terminal`, which opens no plugin
/// blocks.
pub(super) fn terminal_launch(spec: Option<&Table>) -> mlua::Result<Launch> {
	let Some(spec) = spec else {
		return Ok(Launch::default());
	};
	Ok(Launch {
		cwd:     spec.get::<Option<String>>("cwd")?.map(PathBuf::from),
		command: spec.get("command")?,
		role:    if spec.get::<Option<bool>>("agent")? == Some(false) {
			LaunchRole::Terminal
		} else {
			LaunchRole::Auto
		},
		block:   None,
	})
}

/// Moves pane `pane`'s nearest divider toward `side` by about `cells` of
/// its cells (negative: the other way); false when no split runs that way.
fn resize(app: &mut Tern, pane: u64, side: Dir, cells: f64) -> bool {
	let side = if cells < 0.0 { side.opposite() } else { side };
	let axis = side.axis();
	let Some(divider) = app
		.session
		.tabs
		.iter()
		.find_map(|t| t.root.nearest_divider(pane, axis))
	else {
		return false;
	};
	let cell = crate::view::stage::cell_share(app, pane);
	let cell = match axis {
		Axis::Row => cell.w,
		Axis::Column => cell.h,
	};
	// `resize` steps in fractions of the split's own length.
	let step = (cells.abs() as f32) * cell / divider.span();
	let floor = crate::view::stage::floor(app);
	app.session.resize_pane(pane, side, step, floor)
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;
	use crate::{
		plugins::cx,
		settings::{Settings, TabDir},
	};

	const fn carly() -> Caller {
		Caller::Carly { origin: tern_carly::Origin::User, turn: 1 }
	}

	fn run(app: &mut Tern, code: &str) -> mlua::Result<()> {
		run_as(app, &carly(), code)
	}

	fn run_as(app: &mut Tern, caller: &Caller, code: &str) -> mlua::Result<()> {
		let lua = mlua::Lua::new();
		cx::scoped(&lua, app, caller, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(code).exec()
		})
	}

	#[test]
	fn a_tab_in_a_named_session_makes_it_once_with_that_tab_first() {
		for caller in [Caller::Plugin("test".into()), carly()] {
			let session = Session::new(Settings::default(), PathBuf::from("/home"), true);
			let mut app = Tern::new(session);
			run_as(
				&mut app,
				&caller,
				"
				local home = cx.sessions:current()
				local first = cx.layout:new_tab({command='one'}, {session='Profiles'})
				local made = cx.sessions:current()
				assert(made.name == 'Profiles' and made.tabs == 1, 'only the tab asked for')
				assert(cx.session:focused() == first)

				-- Naming its only tab leaves the session findable by its name.
				cx.layout:name_tab(cx.session:tab_of(first), 'api')
				cx.sessions:switch(home.id)
				local tab = cx.layout:tab({name='web', {}, {}}, {session=' profiles ', focus=false})
				assert(cx.sessions:current().id == home.id, 'focus=false keeps what is shown')
				local all = cx.session:sessions()
				assert(#all == 2 and all[2].name == 'Profiles' and #all[2].tabs == 2)
				assert(all[2].tabs[2] == tab)

				-- As the first tab of another, unseen, a tree works too.
				tab = cx.layout:tab({name='web', {}, {}}, {session='Trees', focus=false})
				assert(cx.sessions:current().id == home.id)
				all = cx.session:sessions()
				assert(#all == 3 and all[3].name == 'Trees' and #all[3].tabs == 1)
				assert(all[3].tabs[1] == tab)
			",
			)
			.expect("tabs in named sessions");
		}
	}

	#[test]
	fn a_tab_that_cannot_open_leaves_no_session_and_the_window_as_it_was() {
		let session = Session::new(Settings::default(), PathBuf::from("/home"), true);
		let mut app = Tern::new(session);
		run(
			&mut app,
			"
			local focus, home = cx.session:focused(), cx.sessions:current().id
			cx.sessions:create({name='Other'})
			cx.layout:focus(focus)
			for _, name in {'Profiles', 'Other'} do
				local launch = {block='missing.block'}
				assert(cx.layout:new_tab(launch, {session=name}) == nil)
				local tab, why = cx.layout:tab({launch=launch}, {session=name})
				assert(tab == nil and why)
				assert(#cx.sessions:list() == 2 and cx.session:focused() == focus)
			end
			for _, bad in {'  ', 7, true} do
				assert(not pcall(function() cx.layout:new_tab({}, {session=bad}) end))
			end
			assert(#cx.session:tabs() == 2 and cx.sessions:current().id == home)
		",
		)
		.expect("failures change nothing");
	}

	#[test]
	fn a_named_session_is_looked_up_on_the_host_the_tab_opens_on() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/home"), true);
		let local = session.new_space(Some("Profiles".into()));
		let remote = session.stage_host("developer@devbox").unwrap();
		session.new_space_on(remote, Some("Build".into()));
		let mut app = Tern::new(session);
		run_as(
			&mut app,
			&Caller::Plugin("test".into()),
			"cx.layout:new_tab({command='ls'}, {session='Profiles'})",
		)
		.unwrap();
		assert_eq!(app.session.space_tabs(local).len(), 1);
		assert_eq!(app.session.current_space().name, "Profiles");
		assert_eq!(app.session.current_host(), remote);
		assert_eq!(app.session.space_tabs(app.session.space).len(), 1);
	}

	#[test]
	fn carly_terminal_directory_keeps_machine_and_ignores_new_tab_home() {
		let settings = Settings { new_tabs: TabDir::Home, ..Settings::default() };
		let mut session = Session::new(settings, PathBuf::from("/home"), true);
		let focus = session.focus_id().unwrap();
		session.pane_mut(focus).unwrap().dir.path = PathBuf::from("/project");
		assert_eq!(
			terminal_location(&session, Some(focus), None).unwrap(),
			(hosts::LOCAL, PathBuf::from("/project"))
		);
		let remote = session.stage_host("developer@devbox").unwrap();
		session.switch_host(remote);
		let remote_focus = session.focus_id().unwrap();
		session.pane_mut(remote_focus).unwrap().dir.path = PathBuf::from("/srv/project");
		assert_eq!(
			terminal_location(&session, Some(remote_focus), None).unwrap(),
			(remote, PathBuf::from("/srv/project"))
		);
		assert_eq!(
			terminal_location(&session, Some(remote_focus), Some(Path::new("~/project"))).unwrap(),
			(remote, PathBuf::from("~/project"))
		);
		session.set_host_identity(remote, crate::daemon::identity::Identity {
			hops: vec![crate::daemon::identity::Hop::new(
				"test",
				crate::daemon::identity::Method::SshKey,
				"10.0.0.2",
				"devbox",
				"developer",
			)],
		});
		session.focus(focus);
		session.pane_mut(focus).unwrap().dir.host = Some("devbox".into());
		assert_eq!(
			terminal_location(&session, Some(focus), None).unwrap(),
			(remote, PathBuf::from("/project")),
			"SSH-hop directory retains its machine"
		);
		session.pane_mut(focus).unwrap().dir.host = Some("unattached.invalid".into());
		assert!(terminal_location(&session, Some(focus), None).is_err());
	}

	#[test]
	fn carly_launches_and_workspace_leaves_expand_home_on_the_anchor_host() {
		for code in [
			"assert(cx.layout:new_tab({cwd='~/project', command='ls'}))",
			"assert(cx.layout:split(cx.session:focused(), 'right', {cwd='~/project', command='ls'}))",
			"assert(cx.layout:tab({cwd='~/project', {launch={command='ls'}}, {launch={cwd='~', \
			 command='ls'}}}))",
		] {
			let mut session = Session::new(Settings::default(), PathBuf::from("/home"), true);
			let focus = session.focus_id().unwrap();
			let remote = session.stage_host("developer@devbox").unwrap();
			session.set_host_identity(remote, crate::daemon::identity::Identity {
				hops: vec![crate::daemon::identity::Hop::new(
					"test",
					crate::daemon::identity::Method::SshKey,
					"10.0.0.2",
					"devbox",
					"developer",
				)],
			});
			session.pane_mut(focus).unwrap().dir.host = Some("devbox".into());
			let mut app = Tern::new(session);
			run(&mut app, code).unwrap();
			let launched: Vec<_> = app
				.session
				.panes
				.iter()
				.filter(|p| p.agent.command.as_deref() == Some("ls"))
				.collect();
			assert!(!launched.is_empty(), "{code}");
			assert!(launched.iter().all(|p| hosts::host_of(p.id) == remote), "{code}");
			assert!(
				launched
					.iter()
					.all(|p| p.dir.path == Path::new("~/project") || p.dir.path == Path::new("~")),
				"{code}"
			);
		}
	}

	#[test]
	fn a_workspace_leaf_takes_the_focus_it_asks_for() {
		// The spec, and the command of the pane its tab leaves focused.
		for (spec, want) in [
			("{L('a')}, {split='down', {L('b')}, {L('c')}}", "c"),
			("{L('a'), focus=true}, {split='down', {L('b')}, {L('c')}}", "a"),
			("{L('a')}, {split='down', {L('b'), focus=true}, {L('c')}}", "b"),
			// The first of several, though `c` opens before `b`.
			("{split='down', {L('a')}, {L('b'), focus=true}}, {L('c'), focus=true}", "b"),
			// A split is no leaf, and `false` asks for nothing.
			("{L('a'), focus=false}, {split='down', focus=true, {L('b')}, {L('c')}}", "c"),
			// A leaf that can't start leaves the focus where it would be.
			("{split='down', {L('a')}, {L('b')}}, {launch={block='no.such'}, focus=true}", "b"),
			// Half a split is its one leaf.
			("{L('a'), focus=true}", "a"),
		] {
			for reveal in [true, false] {
				let session = Session::new(Settings::default(), PathBuf::from("/home"), true);
				let before = session.focus_id();
				let mut app = Tern::new(session);
				let spec = spec.replace("L(", "launch=L(");
				run(
					&mut app,
					&format!(
						"local function L(c) return {{command=c}} end; assert(cx.layout:tab({{{spec}}}, \
						 {{focus={reveal}}}))"
					),
				)
				.unwrap();
				let built = app.session.tabs.last().unwrap();
				let focused = app.session.pane(built.focus).unwrap();
				assert_eq!(focused.agent.command.as_deref(), Some(want), "{spec}");
				let shown = if reveal { Some(built.focus) } else { before };
				assert_eq!(app.session.focus_id(), shown, "{spec}, focus={reveal}");
			}
		}
	}

	#[test]
	fn carly_launch_failure_is_atomic_and_plugin_defaults_stay_unchanged() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/home"), true);
		let focus = session.focus_id().unwrap();
		session.pane_mut(focus).unwrap().dir.host = Some("unattached.invalid".into());
		let mut launch = Launch::default();
		assert!(
			prepare_launch(&session, &Caller::Plugin("test".into()), Some(focus), &mut launch)
				.unwrap()
				.is_none()
		);
		assert!(launch.cwd.is_none());
		let mut app = Tern::new(session);
		let count = app.session.panes.len();
		for code in [
			"cx.layout:new_tab()",
			"cx.layout:split(cx.session:focused(), 'right')",
			"cx.layout:tab({})",
		] {
			assert!(run(&mut app, code).is_err(), "{code}");
			assert_eq!(app.session.panes.len(), count);
			assert_eq!(app.session.focus_id(), Some(focus));
		}
	}

	/// A | (B | C) split toward `dir` (`right` or `down`) with no grid
	/// measured yet; the last pane's leading edge along it after `code` (with
	/// `c` the last pane) ran, in fractions of the tab.
	fn nested_edge(dir: &str, code: &str) -> mlua::Result<f32> {
		let session = Session::new(Settings::default(), PathBuf::from("/home"), true);
		let mut app = Tern::new(session);
		run(
			&mut app,
			&format!(
				"local b = cx.layout:split(cx.session:focused(), '{dir}'); local c = \
				 cx.layout:split(b, '{dir}'); {code}"
			),
		)?;
		let root = &app.session.tab().unwrap().root;
		let c = *root.leaves().last().unwrap();
		let (rects, _) = root.layout(crate::layout::FULL);
		let rect = rects.iter().find(|(id, _)| *id == c).unwrap().1;
		Ok(if dir == "down" { rect.y } else { rect.x })
	}

	#[test]
	fn resize_before_a_grid_is_measured_moves_by_the_cells_asked_and_adds_up() {
		let left = |code: &str| nested_edge("right", code);
		let start = left("").unwrap();
		let once = left("assert(cx.layout:resize(c, 'left', 8))").unwrap();
		let twice = left("cx.layout:resize(c, 'left', 4); cx.layout:resize(c, 'left', 4)").unwrap();
		// Unmeasured, a tab counts 80 columns: 8 of them are a tenth of it.
		assert!((start - once - 0.1).abs() < 1e-4, "moved {} of the tab", start - once);
		assert!((once - twice).abs() < 1e-5, "two calls of 4 land at {twice}, one of 8 at {once}");
		for cells in ["0/0", "math.huge"] {
			assert!(left(&format!("cx.layout:resize(c, 'left', {cells})")).is_err());
		}
		// And 24 rows: 3 of them are an eighth of it.
		let top = nested_edge("down", "").unwrap();
		let up = nested_edge("down", "assert(cx.layout:resize(c, 'up', 3))").unwrap();
		assert!((top - up - 0.125).abs() < 1e-4, "moved {} of the tab", top - up);
	}
}

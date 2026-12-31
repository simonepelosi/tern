/// A `#fragment` finds its heading as GitHub anchors it: repeats
/// numbered per view, an emoji's dash kept, `user-content-` and case
/// ignored, and only under the root asked.
#[test]
fn fragments_find_their_headings_as_github_anchors_them() {
	use stencil_ui::{Document, Tag};
	let mut ui = Document::new();
	let body = ui.body();
	let view = |ui: &mut Document, parent, anchors: &[&str]| {
		let md = ui.create(Tag::Div);
		ui.add_class(md, "md");
		ui.append(parent, md);
		anchors
			.iter()
			.map(|anchor| {
				let h = ui.create(Tag::H2);
				ui.set_attr(h, "data-anchor", (*anchor).to_owned());
				ui.append(md, h);
				h
			})
			.collect::<Vec<_>>()
	};
	let pane = ui.create(Tag::Div);
	ui.append(body, pane);
	let other = ui.create(Tag::Div);
	ui.append(body, other);
	let elsewhere = view(&mut ui, other, &["setup"]);
	let first = view(&mut ui, pane, &["notes", "-rocket-launch", "notes"]);
	let second = view(&mut ui, pane, &["notes", "setup"]);
	let find = |fragment| super::heading_in(&ui, pane, fragment);
	assert_eq!(find("#notes"), Some(first[0]));
	assert_eq!(find("#notes-1"), Some(first[2]));
	assert_eq!(find("#user-content-Rocket-Launch"), None, "the emoji's dash is kept");
	assert_eq!(find("#-rocket-launch"), Some(first[1]));
	assert_eq!(find("#user-content-setup"), Some(second[1]));
	assert_ne!(find("#setup"), Some(elsewhere[0]), "another pane's heading");
	assert_eq!(find("#missing"), None);
}

#[cfg(native)]
#[test]
fn overdue_plugin_wakes_do_not_multiply_a_self_rearming_timer() {
	use crate::{plugins, session::Session, settings::Settings};

	let dir = tempfile::tempdir().unwrap();
	let mut app = super::Tern::new(Session::new(Settings::default(), dir.path().to_owned(), true));
	app.poll();
	app.ui.update(0.0);
	app.ui.run_callbacks();
	app.drain_deferred();
	plugins::load_entry(
		&mut app,
		dir.path(),
		"probe",
		r#"
		local tern = require("tern")
		local n = 0
		local function tick()
			n += 1
			tern.command({id = "tick" .. n, title = "Tick " .. n, run = function() end})
			tern.timer(0, tick)
		end
		tern.timer(0, tick)
	"#,
	);
	// Several service deliveries find the same due work before a frame.
	let now = super::Instant::now();
	for _ in 0..8 {
		app.wake_for_plugins(now);
	}
	for turn in 1..=2 {
		app.ui.update(turn as f64 * 2.0);
		app.ui.run_callbacks();
		app.drain_deferred();
		assert_eq!(app.plugins.commands().len(), turn);
	}
}

/// A headless window with a package `probe` whose `window.luau` is `entry`,
/// loaded the way world command `plugins fixtures` loads packages.
#[cfg(desktop)]
fn probe_window(entry: &str) -> (super::Tern, tempfile::TempDir) {
	use crate::{plugins, session::Session, settings::Settings};

	let dir = tempfile::tempdir().unwrap();
	let probe = dir.path().join("probe");
	std::fs::create_dir_all(&probe).unwrap();
	std::fs::write(
		probe.join("plugin.toml"),
		"schema = 1\nid = \"probe\"\nname = \"Probe\"\nversion = \"1\"\nwindow = \"window.luau\"\n",
	)
	.unwrap();
	std::fs::write(probe.join("window.luau"), entry).unwrap();
	let mut app = super::Tern::new(Session::new(Settings::default(), dir.path().to_owned(), true));
	app.poll();
	app.ui.update(0.0);
	app.ui.run_callbacks();
	app.drain_deferred();
	plugins::use_dir_here(dir.path().to_owned());
	app.session.reload_plugins();
	plugins::reload(&mut app);
	land_reload(&mut app);
	(app, dir)
}

/// Waits until the reload under way has replaced the plugins.
#[cfg(desktop)]
fn land_reload(app: &mut super::Tern) {
	let started = std::time::Instant::now();
	while app.plugins.reading() {
		assert!(started.elapsed() < std::time::Duration::from_secs(10), "the reload never landed");
		std::thread::sleep(std::time::Duration::from_millis(1));
		app.deliver_services();
	}
}

/// A package's `plugin.toml` whose reads block, as on a disk that stopped
/// answering: a FIFO nobody writes to.
#[cfg(all(desktop, unix))]
struct Stall {
	answer:   flume::Sender<()>,
	answered: std::thread::JoinHandle<()>,
}

#[cfg(all(desktop, unix))]
impl Stall {
	/// The longest a stall lasts, so a window that waits for it fails its
	/// test instead of hanging it.
	const LIMIT: std::time::Duration = std::time::Duration::from_secs(4);

	/// Stalls reads of the manifest `path` until [`Stall::end`], which
	/// answers them with what it held.
	fn start(path: &std::path::Path) -> Self {
		use std::{ffi::CString, io::Write as _, os::unix::ffi::OsStrExt};

		let held = std::fs::read(path).unwrap();
		let fifo = path.with_extension("fifo");
		let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
		// SAFETY: `name` is a live, NUL-terminated path; mkfifo retains no
		// pointer.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		std::fs::rename(&fifo, path).unwrap();
		let path = path.to_owned();
		let (answer, asked) = flume::bounded(1);
		let answered = stencil_thread::Builder::new("plugin-stall", stencil_thread::Qos::User)
			.spawn(move || {
				let _ = asked.recv_timeout(Self::LIMIT);
				std::fs::rename(&path, &fifo).unwrap();
				std::fs::write(&path, &held).unwrap();
				// Read and write: opening a FIFO that way never blocks.
				let mut pipe = std::fs::OpenOptions::new()
					.read(true)
					.write(true)
					.open(&fifo)
					.unwrap();
				pipe.write_all(&held).unwrap();
				std::fs::remove_file(&fifo).unwrap();
			})
			.unwrap();
		Self { answer, answered }
	}

	fn end(self) {
		let _ = self.answer.send(());
		self.answered.join().unwrap();
	}
}

/// Regression: a reload read every package on the UI thread, so a disk slow to
/// answer froze the window. The plugins it has run on until the new ones are
/// read.
#[cfg(all(desktop, unix))]
#[test]
fn a_reload_on_a_stalled_disk_leaves_the_window_and_its_plugins_running() {
	let entry = |id: &str| {
		format!(
			r#"
			local tern = require("tern")
			tern.command({{id = "{id}", title = "{id}", run = function()
				tern.command({{id = "{id}_ran", title = "Ran", run = function() end}})
			end}})
			"#
		)
	};
	let (mut app, dir) = probe_window(&entry("old"));
	let has = |app: &super::Tern, id: &str| app.plugins.commands().iter().any(|c| c.action == id);
	assert!(has(&app, "plugin.probe.old"));
	let package = dir.path().join("probe");
	std::fs::write(package.join("window.luau"), entry("new")).unwrap();

	for one in [false, true] {
		let stall = Stall::start(&package.join("plugin.toml"));
		let started = std::time::Instant::now();
		if one {
			crate::plugins::reload_one(&mut app, "probe");
		} else {
			crate::plugins::reload(&mut app);
		}
		// Asked again meanwhile, as an edit's watch and the daemon both do.
		crate::plugins::reload_one(&mut app, "probe");
		let took = started.elapsed();
		assert!(took < Stall::LIMIT / 2, "the window waited {took:?} for the disk");
		let running = if one {
			"plugin.probe.new"
		} else {
			"plugin.probe.old"
		};
		assert!(crate::plugins::run_action(&mut app, running), "the loaded plugin still runs");
		assert!(has(&app, &format!("{running}_ran")));

		stall.end();
		land_reload(&mut app);
		assert!(!has(&app, &format!("{running}_ran")), "the plugin started afresh");
		assert!(has(&app, "plugin.probe.new") && !has(&app, "plugin.probe.old"));
	}
}

#[cfg(desktop)]
#[test]
fn widget_styles_follow_the_renderer_through_focus_and_reload() {
	use std::fs;

	use stencil_ui::{color::Rgba, css::Property};
	use tern_plugins::{
		catalog::{Catalog, Entry},
		widget::{HostWidget, WidgetView, style_revision},
	};

	use crate::{
		daemon::{
			client::{Client, Welcome},
			identity::Identity,
			wire::{self, Reply},
		},
		plugins,
		session::{
			Session,
			hosts::{LOCAL, host_of},
		},
		settings::{Settings, ThemePref},
		widgets::Placed,
	};

	const LOCAL_CSS: &str = ":scope .wg-v { color: #3399ff !important }";
	const OLD_CSS: &str = ".wg-v { background-color: red }";
	const NEW_CSS: &str = ".wg-v { background-color: green }";

	let dir = tempfile::tempdir().unwrap();
	let package = dir.path().join("css-probe");
	fs::create_dir(&package).unwrap();
	fs::write(
		package.join("plugin.toml"),
		"schema = 1\nid = \"css-probe\"\nname = \"CSS Probe\"\nversion = \"2\"\nhost = \
		 \"host.luau\"\nwidget_styles = [\"widget.css\"]\n",
	)
	.unwrap();
	fs::write(package.join("host.luau"), "").unwrap();
	fs::write(package.join("widget.css"), LOCAL_CSS).unwrap();
	plugins::use_dir_here(dir.path().to_path_buf());
	let settings = Settings {
		widgets: vec![Placed::new("css-probe/sample"), Placed::new("css-probe/remote-only")],
		..Settings::default()
	};
	let mut app = super::Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let welcome = |plugins| Welcome {
		ids: 1 << 20,
		layout: None,
		identity: Identity::local(),
		conn: 1,
		build: None,
		version: wire::VERSION,
		plugins,
		window: Some(String::from("1")),
	};
	let catalog = |css: &str| {
		Catalog {
			plugins: vec![Entry {
				id: "css-probe".into(),
				name: "CSS Probe".into(),
				css: "html { --probe-global: red }".into(),
				widget_css: css.into(),
				..Entry::default()
			}],
			..Catalog::default()
		}
		.to_json()
	};
	let widgets = |client: &Client, text: &str, css: &str, ids: &[&str]| {
		let widgets: Vec<_> = ids
			.iter()
			.map(|id| HostWidget {
				plugin: "css-probe".into(),
				id: (*id).into(),
				name: (*id).into(),
				styles: vec!["text".into()],
				style_revision: style_revision(css),
				view: Some(WidgetView { text: text.into(), ..WidgetView::default() }),
				..HostWidget::default()
			})
			.collect();
		client.replay(Reply::Widgets { widgets: serde_json::to_string(&widgets).unwrap() });
	};
	let local = Client::replaying(wire::VERSION);
	app.session.attach(local.clone(), welcome(None));
	widgets(&local, "v2", LOCAL_CSS, &["sample"]);
	plugins::reload(&mut app);
	land_reload(&mut app);
	let remote = Client::replaying(wire::VERSION);
	let host = app
		.session
		.attach_client("box", remote.clone(), welcome(Some(catalog(OLD_CSS))))
		.unwrap();
	widgets(&remote, "v1", OLD_CSS, &["sample", "remote-only"]);

	let frame = |app: &mut super::Tern| {
		app.poll();
		super::plugins::sync_css(app);
		super::widgets::sync(app);
		app.ui.update(0.0);
	};
	#[track_caller]
	fn check(app: &super::Tern, id: &str, text: &str, bg: stencil_ui::color::Rgba8) {
		let node = app
			.ui
			.query_all(&format!("#widgetbar [data-widget='css-probe/{id}'] .wg-v"))
			.unwrap()[0];
		assert_eq!(
			app.ui.text_content(node),
			text,
			"{id}, focused pane: {:?}",
			app.session.focused().map(|pane| pane.id),
		);
		let style = &app.ui.node(node).style().computed;
		assert_eq!(style.color(Property::BackgroundColor).to_rgba8(), bg, "{id} {text}");
		if text == "v2" {
			assert_eq!(style.color(Property::Color).to_rgba8(), Rgba::from_u32(0x3399ff).to_rgba8());
		}
	}
	let focus = |app: &mut super::Tern, host| {
		app.session.switch_host(host);
		frame(app);
		assert_eq!(app.session.focused().map(|pane| host_of(pane.id)), Some(host));
	};
	let clear = Rgba::TRANSPARENT.to_rgba8();
	let red = Rgba::from_u32(0xff0000).to_rgba8();
	let green = Rgba::from_u32(0x008000).to_rgba8();
	for appearance in [ThemePref::Light, ThemePref::Dark] {
		app.session.set_appearance(appearance);
		focus(&mut app, LOCAL);
		check(&app, "sample", "v2", clear);
		check(&app, "remote-only", "v1", red);
		assert_eq!(
			app.ui
				.node(app.ui.root())
				.style()
				.computed
				.var_color("--probe-global"),
			Some(Rgba::from_u32(0xff0000)),
			"remote global CSS still applies"
		);
		focus(&mut app, host);
		check(&app, "sample", "v1", red);
	}

	// Catalog and render replies can reach the window in either order. The
	// intervening frame must not paint v1 with v3's CSS, or vice versa.
	let update_catalog = |css| {
		remote.replay(Reply::Plugins {
			id:      0,
			catalog: catalog(css),
			plugin:  "css-probe".into(),
		})
	};
	update_catalog(NEW_CSS);
	frame(&mut app);
	check(&app, "sample", "v1", clear);
	widgets(&remote, "v3", NEW_CSS, &["sample", "remote-only"]);
	frame(&mut app);
	check(&app, "sample", "v3", green);
	widgets(&remote, "v1", OLD_CSS, &["sample", "remote-only"]);
	frame(&mut app);
	check(&app, "sample", "v1", clear);
	update_catalog(OLD_CSS);
	frame(&mut app);
	check(&app, "sample", "v1", red);
	focus(&mut app, LOCAL);
	check(&app, "sample", "v2", clear);
	check(&app, "remote-only", "v1", red);

	// Reinstall local after remote, reversing their registration order.
	plugins::reload_one(&mut app, "css-probe");
	land_reload(&mut app);
	frame(&mut app);
	check(&app, "sample", "v2", clear);
	focus(&mut app, host);
	check(&app, "sample", "v1", red);
}

/// Regression: the files a `tern.css` sheet names were looked up on the UI
/// thread, so a disk slow to answer froze the window. The sheet waits for them
/// instead: a new one styles what needs no file meanwhile, in its place in the
/// cascade, and a replaced one stays until its successor is ready.
#[cfg(desktop)]
#[test]
fn a_plugin_sheet_waits_for_the_files_it_names_off_the_window_thread() {
	let (mut app, dir) = probe_window(
		r##"
		local tern = require("tern")
		local function sheet(id, name, source)
			tern.command({id = id, title = id, run = function() tern.css(name, source) end})
		end
		sheet("one", "art", ".a{color:red;background-image:url(one.svg)}")
		sheet("two", "art", ".a{color:lime;background-image:url(two.svg)}")
		sheet("none", "art", ".a{filter:url(#f)}")
		sheet("later", "later", ".a{color:blue}")
		"##,
	);
	let package = dir.path().join("probe");
	for file in ["one.svg", "two.svg"] {
		std::fs::write(package.join(file), "<svg/>").unwrap();
	}
	let run = |app: &mut super::Tern, id: &str| {
		assert!(crate::plugins::run_action(app, &format!("plugin.probe.{id}")));
	};
	let sheets = |app: &super::Tern| -> Vec<(String, String)> {
		app.ui
			.sheets()
			.iter()
			.filter_map(|s| {
				Some((s.name.strip_prefix("plugin:local:probe:")?.to_owned(), s.source.to_owned()))
			})
			.collect()
	};

	run(&mut app, "one");
	let now = sheets(&app);
	assert!(
		now[0].1.contains("color:red") && !now[0].1.contains("one.svg"),
		"the handler's call looked the file up itself: {now:?}"
	);
	run(&mut app, "later");
	land_reload(&mut app);
	let now = sheets(&app);
	assert_eq!(now.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["art", "later"]);
	assert!(now[0].1.contains("one.svg"), "{now:?}");

	run(&mut app, "two");
	assert_eq!(sheets(&app), now, "the sheet in place stays until the next is ready");
	// Replaced again, maybe before its files are found: the last one wins.
	run(&mut app, "one");
	run(&mut app, "two");
	land_reload(&mut app);
	let now = sheets(&app);
	assert!(now[0].1.contains("color:lime") && now[0].1.contains("two.svg"), "{now:?}");

	// One that names no file is in place at once, and the lookup it overtook
	// never lands on it.
	run(&mut app, "one");
	run(&mut app, "none");
	assert_eq!(sheets(&app)[0].1, ".a{filter:url(#f)}");
	assert!(!app.plugins.reading());
	app.deliver_services();
	assert_eq!(sheets(&app)[0].1, ".a{filter:url(#f)}");
}

/// What a headless frame does to the plugins at app time `ms`: moves their
/// clock, runs the document's timers and delivers what the services
/// published. It never polls the plugins itself, so only a poll the window
/// scheduled for them reaches them.
#[cfg(desktop)]
fn plugin_frame(app: &mut super::Tern, ms: f64) {
	app.tick_plugin_clock(ms);
	app.ui.update(ms);
	app.ui.run_callbacks();
	app.drain_deferred();
	app.deliver_services();
}

#[cfg(desktop)]
#[test]
fn a_key_command_reports_its_budget_pause_before_it_resumes() {
	use stencil_ui::{Key, KeyPress, Modifiers};

	let (mut app, _dir) = probe_window(
		r#"
		local tern = require("tern")
		tern.on("budget", function(ev)
			tern.command({id = ev.state, title = ev.state, run = function() end})
		end)
		tern.command({id = "spin", title = "Spin", keys = {"Alt+F9"}, run = function()
			while true do end
		end})
	"#,
	);
	plugin_frame(&mut app, 100.0);
	let mods = Modifiers { alt: true, ..Modifiers::default() };
	super::keys::keydown_app(&mut app, &KeyPress::new(Key::F(9), mods), mods, 100.0);
	plugin_frame(&mut app, 116.0);
	let has = |app: &super::Tern, id: &str| app.plugins.commands().iter().any(|c| c.action == id);
	assert!(has(&app, "plugin.probe.paused"), "the next frame hears the pause");
	assert!(!has(&app, "plugin.probe.resumed"));
	let resume = app.wakes.plugin_wake.expect("a poll for the resumption");
	plugin_frame(&mut app, 132.0);
	assert!(resume > 132.0 && app.wakes.plugin_wake == Some(resume), "idle until resumption");
}

/// Plugin source whose `tick` counts itself as a command and re-arms.
#[cfg(desktop)]
const TICKING_WINDOW: &str = r#"
	local tern = require("tern")
	local n = 0
	local function tick()
		n += 1
		tern.command({id = "tick" .. n, title = "Tick " .. n, run = function() end})
		tern.timer(100, tick)
	end
"#;

#[cfg(desktop)]
#[test]
fn a_window_timer_armed_by_plugins_reload_fires_as_time_passes() {
	let entry = format!("{TICKING_WINDOW}\ntern.timer(100, tick)\n");
	let (mut app, _dir) = probe_window(&entry);
	assert_eq!(app.plugins.commands().len(), 0, "nothing is due at load");
	for tick in 1..=4 {
		plugin_frame(&mut app, f64::from(tick) * 150.0);
		assert_eq!(app.plugins.commands().len(), tick as usize, "one tick per 150 ms frame");
	}
	// Time standing still leaves the pending timer and its poll alone.
	let scheduled = app.wakes.plugin_wake;
	assert!(scheduled.is_some(), "the pending timer has a poll scheduled");
	for _ in 0..5 {
		plugin_frame(&mut app, 600.0);
	}
	assert_eq!(app.plugins.commands().len(), 4);
	assert_eq!(app.wakes.plugin_wake, scheduled, "frames without time passing rescheduled the poll");
}

/// `tern plugin reload <id>` reloads one package: a timer its new code
/// arms fires too.
#[cfg(desktop)]
#[test]
fn a_window_timer_armed_by_one_plugin_reload_fires_as_time_passes() {
	let (mut app, dir) = probe_window("");
	plugin_frame(&mut app, 150.0);
	assert_eq!(app.plugins.commands().len(), 0, "the plugin armed nothing");
	let entry = format!("{TICKING_WINDOW}\ntern.timer(100, tick)\n");
	std::fs::write(dir.path().join("probe").join("window.luau"), entry).unwrap();
	crate::plugins::reload_one(&mut app, "probe");
	land_reload(&mut app);
	assert_eq!(app.plugins.commands().len(), 0, "nothing is due at load");
	for tick in 1..=3 {
		plugin_frame(&mut app, 150.0 + f64::from(tick) * 150.0);
		assert_eq!(app.plugins.commands().len(), tick as usize, "one tick per 150 ms frame");
	}
}

#[cfg(desktop)]
#[test]
fn a_window_timer_armed_by_a_command_fires_as_time_passes() {
	let entry = format!(
		r#"{TICKING_WINDOW}
		tern.command({{id = "go", title = "Go", run = function() tern.timer(100, tick) end}})
		"#
	);
	let (mut app, _dir) = probe_window(&entry);
	plugin_frame(&mut app, 150.0);
	assert_eq!(app.plugins.commands().len(), 1, "only the command, no timer yet");
	assert!(crate::plugins::run_action(&mut app, "plugin.probe.go"));
	for tick in 1..=3 {
		plugin_frame(&mut app, 150.0 + f64::from(tick) * 150.0);
		assert_eq!(app.plugins.commands().len(), 1 + tick as usize, "one tick per 150 ms frame");
	}
}

/// Real time passes while the plugins' clock holds still (`tern shot`, a
/// test): a timer a handler arms then is still due before an older, longer
/// one.
#[cfg(desktop)]
#[test]
fn a_sooner_window_timer_armed_after_real_time_passed_fires_first() {
	let has = |app: &super::Tern, id: &str| {
		app.plugins
			.commands()
			.iter()
			.any(|c| c.action == format!("plugin.probe.{id}"))
	};
	let entry = r#"
		local tern = require("tern")
		tern.command({id = "go", title = "Go", run = function()
			tern.timer(100, function() tern.command({id = "short", title = "Short", run = function() end}) end)
		end})
		tern.timer(200, function() tern.command({id = "long", title = "Long", run = function() end}) end)
	"#;
	let (mut app, _dir) = probe_window(entry);
	std::thread::sleep(std::time::Duration::from_millis(400));
	assert!(crate::plugins::run_action(&mut app, "plugin.probe.go"));
	plugin_frame(&mut app, 150.0);
	assert!(has(&app, "short"), "the 100 ms timer fires once virtual time passes it");
	assert!(!has(&app, "long"), "the 200 ms timer is not due yet");
	plugin_frame(&mut app, 250.0);
	assert!(has(&app, "long"));
}

#[test]
fn plugin_scheme_links_are_never_handed_to_the_system() {
	assert!(super::plugin_scheme("tern-x://hello"));
	assert!(super::plugin_scheme("TERN-Example:thing"));
	assert!(!super::plugin_scheme("tern://open"));
	assert!(!super::plugin_scheme("https://tern-x.dev"));
	assert!(!super::plugin_scheme("mailto:tern-x@example.com"));
	assert!(!super::plugin_scheme("file:///tmp/tern-x"));
}

/// Neither an unclaimed link nor a plugin redirect may send a system-delivered
/// `tern:` link back to Tern. A click can still reach the registered instance.
#[cfg(desktop)]
#[test]
fn an_own_link_the_system_hands_over_never_goes_back_to_it() {
	use stencil_ui::Modifiers;
	use stencil_window::system::{HasSystem, SystemEvent};

	fn opened(app: &super::Tern) -> Vec<String> {
		app.system.json()["log"]
			.as_array()
			.expect("a log")
			.iter()
			.filter(|entry| entry["op"] == "open-url")
			.map(|entry| entry["url"].as_str().expect("a url").to_owned())
			.collect()
	}
	let (mut app, _dir) = probe_window(
		r#"
		local tern = require("tern")
		tern.route.link(function(link)
			if link.url == "tern://probe/go" then
				tern.command({id = "took", title = "Took", run = function() end})
				return { handled = true }
			elseif link.url == "tern://probe/echo" then
				return { url = link.url }
			elseif link.url == "tern://probe/other" then
				return { url = "TeRn://other" }
			elseif link.url == "tern://probe/contact" then
				return { url = "mailto:help@example.com" }
			end
			return nil
		end)
	"#,
	);
	let hand_over = |app: &mut super::Tern, url: &str| {
		app.system_event(&SystemEvent::OpenUrl(url.to_owned()));
	};

	hand_over(&mut app, "tern://probe/go");
	assert!(
		app.plugins
			.commands()
			.iter()
			.any(|c| c.action == "plugin.probe.took"),
		"a plugin still takes the link"
	);
	let shows_error = |app: &super::Tern| {
		let message = stencil_i18n::tr!("stage.session_link.tern_can_t_open_this_link");
		app.ui
			.query_all(".toast[role=alert]")
			.unwrap()
			.into_iter()
			.any(|el| app.ui.text_content(el).contains(message.as_ref()))
	};
	assert!(!shows_error(&app), "no error for a handled link");
	hand_over(&mut app, "tern://something/else?x=1");
	assert!(shows_error(&app), "an unclaimed link shows the error alert");
	for url in
		["TERN://Something", "tern:", "tern://ompx?v=1", "tern://probe/echo", "tern://probe/other"]
	{
		hand_over(&mut app, url);
	}
	assert_eq!(opened(&app), Vec::<String>::new());

	hand_over(&mut app, "mailto:me@example.com");
	hand_over(&mut app, "tern://probe/contact");
	super::open_url(&mut app, 0, "tern://omp?v=1&pane=7", Modifiers::default());
	super::open_url(&mut app, 0, "tern://probe/echo", Modifiers::default());
	assert_eq!(opened(&app), [
		"mailto:me@example.com",
		"mailto:help@example.com",
		"tern://omp?v=1&pane=7",
		"tern://probe/echo"
	]);
}

/// With "Tern for localhost" a click opens loopback links in a browser block
/// and other sites in the default browser, ⌥ in the other place each; the
/// two plain choices send every site to one place.
#[test]
fn web_links_open_where_the_setting_sends_their_host() {
	use stencil_ui::Modifiers;

	use crate::{
		session::Session,
		settings::{LinkTarget, Settings},
	};

	const LOCAL: [&str; 3] =
		["http://localhost:5173/", "http://127.0.0.1:8080/callback?code=1", "http://[::1]:3000/"];
	const OTHER: [&str; 2] =
		["https://vitejs.dev/guide/", "https://example.com/?to=http://localhost"];

	// Whether a click on `url` opened a browser block, not the browser.
	let in_tern = |link_target: LinkTarget, url: &str, alt: bool| {
		let settings =
			Settings { shell: String::from("/bin/sh"), link_target, ..Settings::default() };
		let mut app = super::Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let pane = app.session.focus_id().expect("a terminal");
		let mods = Modifiers { alt, ..Modifiers::default() };
		super::follow_link(&mut app, pane, url, mods, true, super::LinkOrigin::InApp);
		let block = app.session.focused().is_some_and(|p| p.page().is_some());
		let system = app.system.json();
		let browser = system["log"]
			.as_array()
			.expect("the shell calls")
			.iter()
			.any(|call| call["op"] == "open-url" && call["url"] == url);
		assert_ne!(block, browser, "{url} opens in one place");
		block
	};
	for url in LOCAL {
		assert!(in_tern(LinkTarget::Localhost, url, false), "{url}");
		assert!(!in_tern(LinkTarget::Localhost, url, true), "⌥ {url}");
	}
	for url in OTHER {
		assert!(!in_tern(LinkTarget::Localhost, url, false), "{url}");
		assert!(in_tern(LinkTarget::Localhost, url, true), "⌥ {url}");
	}
	for url in LOCAL.into_iter().chain(OTHER) {
		assert!(in_tern(LinkTarget::Tern, url, false), "{url}");
		assert!(!in_tern(LinkTarget::Browser, url, false), "{url}");
	}
}

/// Live edits parse without errors, whether the source parser reads
/// declarations with their rules or separately.
#[test]
fn stylesheets_parse() -> std::io::Result<()> {
	use std::{fs, path::Path};

	use stencil_ui::css::{StyleRule, parse_stylesheet, parse_stylesheet_deferred};

	fn check(name: &str, css: &str) {
		let (eager, errors) = parse_stylesheet(css, name);
		assert!(errors.is_empty(), "{name}: {errors:?}");
		let (deferred, errors) = parse_stylesheet_deferred(css, name);
		assert!(errors.is_empty(), "{name}: {errors:?}");
		assert_eq!(eager.rules.len(), deferred.rules.len(), "{name}");
		for (eager, rule) in eager.rules.iter().zip(deferred.rules) {
			let (declarations, errors) = rule.declarations.parse(css, name);
			assert!(errors.is_empty(), "{name}: {errors:?}");
			let StyleRule { selectors, media, layer, conditions, starting, line, column, .. } = rule;
			let rule =
				StyleRule { selectors, declarations, media, layer, conditions, starting, line, column };
			assert_eq!(eager, &rule, "{name}");
		}
		assert_eq!(eager.keyframes, deferred.keyframes, "{name}");
	}

	// Cover lazy and platform-specific views without mounting them all.
	fn check_dir(dir: &Path) -> std::io::Result<()> {
		for entry in fs::read_dir(dir)? {
			let entry = entry?;
			let path = entry.path();
			if entry.file_type()?.is_dir() {
				check_dir(&path)?;
			} else if path.extension().is_some_and(|ext| ext == "css") {
				check(&path.to_string_lossy(), &fs::read_to_string(&path)?);
			}
		}
		Ok(())
	}

	<super::Tern as stencil_window::App>::register_plugins();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let packs = [&stencil_theme_geist::GEIST, &stencil_theme_geist::PRODUCT];
	let sheets = packs
		.iter()
		.flat_map(|pack| pack.tokens)
		.chain([&stencil_kit::sheets::BASE])
		.chain(packs.iter().flat_map(|pack| pack.skins))
		.chain(stencil_kit::SHEETS)
		.chain(stencil_markdown_view::SHEETS)
		.chain([&stencil_termview::SHEET])
		.chain(tern_surface::SHEETS)
		.chain([&stencil_canvas::view::SHEET])
		.chain(stencil_editor::SHEETS);
	for sheet in sheets {
		check(sheet.name, sheet.css);
	}
	check_dir(&stencil_checkout::crate_dir!().join("styles"))
}

/// Shared class names must not leak styles between unrelated components.
#[test]
fn component_styles_stay_in_their_components() {
	use stencil_ui::{
		Document, Tag,
		css::{Keyword, Property},
		sheet,
	};

	<super::Tern as stencil_window::App>::register_plugins();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut ui = Document::new();
	let packs = [&stencil_theme_geist::GEIST, &stencil_theme_geist::PRODUCT];
	stencil_kit::install(&mut ui, &packs);
	stencil_kit::add_sheets(&mut ui, stencil_markdown_view::SHEETS);
	stencil_kit::add_sheets(&mut ui, &[stencil_termview::SHEET]);
	stencil_kit::add_sheets(&mut ui, tern_surface::SHEETS);
	stencil_kit::add_sheets(&mut ui, &[super::SHELL, super::THEMES]);
	stencil_kit::add_sheets(&mut ui, stencil_editor::SHEETS);
	let root = ui.root();
	ui.style(root).var("--tn-zoom", 1.25);

	let el = |ui: &mut Document, parent, classes: &str| {
		let el = ui.create(Tag::Div);
		for class in classes.split_whitespace() {
			ui.add_class(el, class);
		}
		ui.append(parent, el);
		el
	};
	let body = ui.body();
	let tn_sql = el(&mut ui, body, "tn-sql");
	ui.attach_component_sheets(
		tn_sql,
		"tn-sql",
		std::iter::once(&super::sqlite::SHEET).chain(super::sqlite::SKINS),
	);
	let sqlite_bar = el(&mut ui, tn_sql, "sq-bar");
	let region = el(&mut ui, body, "sf-region sf-layer");
	ui.style(region).set(Property::Zoom, 1.25);
	let picker = el(&mut ui, region, "sf sf-picker sq-bar");
	let picker_icon = el(&mut ui, picker, "pk-ic");
	let hand = el(&mut ui, body, "pk-hand");
	ui.attach_component_sheets(hand, "park", &[sheet!("../../styles/park.css")]);
	let card = el(&mut ui, hand, "pk-c");
	let card_icon = el(&mut ui, card, "pk-ic");
	let avatar = el(&mut ui, region, "sf-avatar logo");
	let plain_avatar = el(&mut ui, region, "sf-avatar");
	let peek = el(&mut ui, body, "tp zoom");
	ui.attach_component_sheets(peek, "peek", &[sheet!("../../styles/peek.css")]);
	let stage = el(&mut ui, body, "tn-stage");
	ui.attach_component_sheets(stage, super::stage::STAGE_HOST, &[
		super::stage::STAGE,
		sheet!("../../styles/pip.css"),
	]);
	let guide = el(&mut ui, stage, "tn-pip-g tl");
	let tabs = el(&mut ui, body, "tl-ctl");
	ui.attach_component_sheets(tabs, "tabs", &[sheet!("../../styles/tabs.css")]);
	let head = el(&mut ui, stage, "tn-head");
	let head_status = el(&mut ui, head, "tn-st");
	let palette = el(&mut ui, body, "");
	ui.set_attr(palette, "id", "pal");
	ui.attach_component_sheets(palette, "palette", &[
		sheet!("../../styles/overlays.css"),
		sheet!("../../styles/deck.css", filter = "monochrome"),
	]);
	let palette_status = el(&mut ui, palette, "tn-st tn-pl-st");
	ui.set_attr(palette_status, "data-st", "working");
	ui.update(0.0);

	assert_eq!(
		ui.node(sqlite_bar).style().computed.zoom(),
		1.25,
		"the block's own toolbar follows the font"
	);
	assert_eq!(
		ui.node(picker).style().computed.zoom(),
		1.25,
		"the picker is zoomed by its region alone"
	);
	assert_eq!(
		ui.node(picker).style().computed.font_size(),
		16.25,
		"SQLite's toolbar font does not override the picker"
	);
	assert_eq!(
		ui.node(picker_icon).style().computed.font_size(),
		16.25,
		"the picker icon keeps its own font"
	);
	assert_eq!(
		ui.node(card_icon).style().computed.font_size(),
		20.0,
		"parked cards keep their icon size"
	);
	assert!(
		ui.node(card_icon)
			.style()
			.computed
			.is(Property::Width, Keyword::Auto),
		"picker icon sizing does not reach parked cards"
	);
	assert!(
		ui.node(peek)
			.style()
			.computed
			.is(Property::Height, Keyword::Auto),
		"the diagram zoom control does not set the peek's height"
	);
	assert_eq!(
		ui.node(avatar)
			.style()
			.computed
			.get(Property::BorderTopLeftRadius),
		ui.node(plain_avatar)
			.style()
			.computed
			.get(Property::BorderTopLeftRadius),
		"the home button does not round provider avatars"
	);
	assert_eq!(
		ui.node(guide)
			.style()
			.computed
			.color(Property::BackgroundColor)
			.a(),
		0.0,
		"PiP guides do not take a traffic light's fill"
	);
	assert!(
		ui.node(head_status)
			.style()
			.computed
			.is(Property::Display, Keyword::None),
		"empty pane-header statuses stay hidden"
	);
	assert!(
		ui.node(palette_status)
			.style()
			.computed
			.is(Property::Display, Keyword::InlineFlex),
		"palette status chips are not hidden by the pane header"
	);
}

/// A click outside Settings closes it from a deferred action that no view
/// tracks: the drain that runs it must present the sheet's scrim again, or the
/// dark scrim stays and keeps catching clicks until something else renders.
#[test]
fn a_scrim_click_closes_settings_and_its_scrim_in_the_same_turn() {
	use super::{Tern, defer, prefs};
	use crate::{session::Session, settings::Settings};

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	// As the palette's or a menu's command opens it.
	defer(&mut app.ui, |app| prefs::open(app, None));
	app.drain_deferred();
	let scrim = app.ui.query_all(".tn-pf-scrim").unwrap()[0];
	assert!(prefs::is_open(&app), "the command opened Settings");
	assert!(app.ui.matches(scrim, ".on"), "the open sheet dims the stage");

	assert!(app.ui.click(scrim));
	app.drain_deferred();
	assert!(!prefs::is_open(&app), "the scrim click closed Settings");
	assert!(!app.ui.matches(scrim, ".on"), "the scrim went with the sheet");
}

#[cfg(desktop)]
#[test]
fn carly_outgoing_bubble_paints_an_opaque_contrast_safe_fill_in_both_appearances() {
	use stencil_ui::css::Property;

	use super::{Tern, carly};
	use crate::{
		session::Session,
		settings::{Settings, ThemePref},
	};

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	carly::block::open(&mut app);
	carly::world::Script::Ask(String::from("hello"))
		.run(&mut app)
		.unwrap();
	app.render();

	for appearance in [ThemePref::Light, ThemePref::Dark] {
		app.session.set_appearance(appearance);
		app.apply_theme(false);
		app.ui.update(0.0);

		let bubbles = app.ui.query_all(".cb-side.out .cb-bubble").unwrap();
		assert_eq!(bubbles.len(), 1, "{appearance:?}: expected one mounted outgoing bubble");
		let computed = &app.ui.node(bubbles[0]).style().computed;
		let bg = computed.color(Property::BackgroundColor);
		let fg = computed.color(Property::Color);
		assert_eq!(bg.a(), 1.0, "{appearance:?}: outgoing bubble background must be opaque");
		let contrast = fg.to_rgba8().rgb().contrast(bg.to_rgba8().rgb());
		assert!(contrast >= 4.5, "{appearance:?}: bubble contrast {contrast:.2}:1 < 4.5:1");
	}
}

/// In a dark theme a window that decorates itself shows a light edge on every
/// side, over whatever covers the window; one the system decorates shows none.
#[cfg(native)]
#[test]
fn a_dark_window_without_system_decorations_draws_its_edge_over_everything() {
	use stencil_kit::chrome::controls::Controls;
	use stencil_ui::{
		Tag,
		color::Rgba,
		css::{Keyword, Property},
		gfx::{Gpu, Image, Renderer},
	};

	use super::{Tern, csd};
	use crate::{
		session::Session,
		settings::{Settings, ThemePref},
	};
	const W: u32 = 320;
	const H: u32 = 200;

	let gpu = Gpu::new().expect("GPU");
	let mut renderer = Renderer::new(&gpu);
	let mut app = Tern::new(Session::new(
		Settings { theme: ThemePref::Dark, ..Settings::default() },
		std::env::temp_dir(),
		true,
	));
	app.apply_theme(false);
	app.ui.set_viewport(W as f32, H as f32, 1.0);
	let cover = app.ui.create(Tag::Div);
	app.ui
		.style(cover)
		.set(Property::Position, Keyword::Fixed)
		.text(Property::Inset, "0")
		.text(Property::ZIndex, "9999")
		.set(Property::BackgroundColor, Rgba::BLACK);
	let body = app.ui.body();
	app.ui.append(body, cover);

	let mut now = 0.0;
	let mut frame = |app: &mut Tern, controls| -> Image {
		csd::force(app, controls);
		now += 1000.0;
		app.ui.update(now);
		let clear = app.ui.canvas_color();
		app.ui.scene(&gpu, &mut renderer);
		let (scene, glyphs) = app.ui.last_frame();
		renderer.render_to_image(&gpu, scene, glyphs, W, H, 1.0, clear)
	};
	let sides = [(W / 2, 0), (W / 2, H - 1), (0, H / 2), (W - 1, H / 2)];
	let inside = (W / 2, H / 2);

	let own = frame(&mut app, Controls::Buttons);
	let face = own.pixel(inside.0, inside.1).rgb();
	for (x, y) in sides {
		let edge = own.pixel(x, y).rgb();
		assert!(edge.contrast(face) >= 1.25, "no edge at {x},{y}: {edge:?} on {face:?}");
	}
	let system = frame(&mut app, Controls::System);
	for (x, y) in sides {
		assert_eq!(system.pixel(x, y).rgb(), face, "an edge at {x},{y} inside the system's");
	}
}

#[cfg(native)]
#[test]
fn lens_bar_selected_option_stays_legible_when_backdrop_flips() {
	use stencil_ui::{
		Retention, Tag,
		color::Rgba,
		css::{Keyword, Property},
		gfx::{Gpu, Image, Rect, Renderer},
		headless::{self, Phase},
		input::{InputEvent, Modifiers, Pointer},
	};

	use super::Tern;
	use crate::{
		session::Session,
		settings::{Settings, ThemePref},
	};
	fn rel_luma(c: Rgba) -> f32 {
		let lin = |v: f32| {
			let v = v.clamp(0.0, 1.0);
			if v <= 0.04045 {
				v / 12.92
			} else {
				((v + 0.055) / 1.055).powf(2.4)
			}
		};
		0.2126 * lin(c.0[0]) + 0.7152 * lin(c.0[1]) + 0.0722 * lin(c.0[2])
	}

	fn over(fg: Rgba, bg: Rgba) -> Rgba {
		let a = fg.a().clamp(0.0, 1.0);
		Rgba::new(
			fg.0[0] * a + bg.0[0] * (1.0 - a),
			fg.0[1] * a + bg.0[1] * (1.0 - a),
			fg.0[2] * a + bg.0[2] * (1.0 - a),
			1.0,
		)
	}

	fn contrast(fg: Rgba, bg: Rgba) -> f32 {
		let l1 = rel_luma(fg);
		let l2 = rel_luma(bg);
		let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
		(hi + 0.05) / (lo + 0.05)
	}

	fn sample_rendered_pill(
		frame: &Image,
		pill: Rect,
		under: Rgba,
		expect_dark_text: bool,
	) -> (Rgba, Rgba, f32) {
		let x0 = (pill.x.ceil().max(0.0) as u32 + 2).min(frame.width);
		let y0 = (pill.y.ceil().max(0.0) as u32 + 2).min(frame.height);
		let x1 = ((pill.x + pill.w).floor().max(0.0) as u32)
			.saturating_sub(2)
			.min(frame.width);
		let y1 = ((pill.y + pill.h).floor().max(0.0) as u32)
			.saturating_sub(2)
			.min(frame.height);
		assert!(x1 > x0 + 4 && y1 > y0 + 2, "rendered pill rect too small: {pill:?}");
		let mut samples = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
		for y in y0..y1 {
			for x in x0..x1 {
				samples.push(over(Rgba::from(frame.pixel(x, y)), under));
			}
		}
		samples.sort_by(|a, b| rel_luma(*a).total_cmp(&rel_luma(*b)));
		let bg = samples[samples.len() / 2];
		let fg = if expect_dark_text {
			samples[0]
		} else {
			*samples.last().unwrap()
		};
		(fg, bg, contrast(fg, bg))
	}

	let gpu = Gpu::new().expect("GPU");
	let mut renderer = Renderer::new(&gpu);
	let mut app = Tern::new(Session::new(
		Settings { theme: ThemePref::Light, ..Settings::default() },
		std::env::temp_dir(),
		true,
	));
	stencil_kit::set_glass(&mut app.ui);
	super::picker::sync_style(&mut app);
	app.apply_theme(false);
	app.ui.set_viewport(320.0, 200.0, 1.0);

	// Hide default shell chrome so the translucent window clear lies directly
	// under the fragment.
	if let Ok(panels) = app.ui.query_all("#panel") {
		for n in panels {
			app.ui.style(n).set(Property::Display, Keyword::None);
		}
	}

	let body = app.ui.body();
	let region = app.ui.create(Tag::Div);
	app.ui.add_class(region, "sf-region");
	app.ui.add_class(region, "sf-main");
	app.ui.set_retention(region, Retention::WINDOWED);
	app.ui
		.style(region)
		.set(Property::Position, Keyword::Fixed)
		.set(Property::Left, 20.0)
		.set(Property::Top, 40.0)
		.set(Property::Width, 260.0)
		.set(Property::Height, 80.0);
	app.ui.append(body, region);

	// Paint solid test backdrops inside the same retained fragment so backdrop
	// sensing reads them.
	let plate = app.ui.create(Tag::Div);
	app.ui
		.style(plate)
		.set(Property::Position, Keyword::Absolute)
		.set(Property::Left, 0.0)
		.set(Property::Top, 0.0)
		.text(Property::Width, "100%")
		.text(Property::Height, "100%")
		.set(Property::Display, Keyword::None);
	app.ui.append(region, plate);

	let block = app.ui.create(Tag::Div);
	app.ui.add_class(block, "sf");
	app.ui.add_class(block, "sf-block");
	app.ui.style(block).set(Property::MarginTop, 30.0);
	app.ui.append(region, block);

	let bar = app.ui.create(Tag::Div);
	app.ui.add_class(bar, "sf-block-bar");
	app.ui.append(block, bar);

	let seg = app.ui.create(Tag::Div);
	app.ui.add_class(seg, "sf-block-seg");
	app.ui.append(bar, seg);

	let opt_on = app.ui.create(Tag::Button);
	app.ui.add_class(opt_on, "sf-block-opt");
	app.ui.add_class(opt_on, "on");
	app.ui.append_text(opt_on, "Native");
	app.ui.append(seg, opt_on);

	let opt_raw = app.ui.create(Tag::Button);
	app.ui.add_class(opt_raw, "sf-block-opt");
	app.ui.append_text(opt_raw, "Raw");
	app.ui.append(seg, opt_raw);

	let mdl = app.ui.create(Tag::Div);
	app.ui.add_class(mdl, "mdl");
	app.ui
		.style(mdl)
		.set(Property::Position, Keyword::Absolute)
		.set(Property::Left, 0.0)
		.set(Property::Bottom, 0.0)
		.set(Property::Width, 80.0)
		.set(Property::Height, 24.0)
		.set(Property::Display, Keyword::None);
	let mdl_ic = app.ui.create(Tag::Div);
	app.ui.add_class(mdl_ic, "mdl-ic");
	app.ui
		.style(mdl_ic)
		.set(Property::Width, 24.0)
		.set(Property::Height, 24.0);
	app.ui.append(mdl, mdl_ic);
	app.ui.append(region, mdl);

	app.ui.update(0.0);
	let bar_center = app.ui.rect(bar).raw().center();
	app.ui.handle_input(InputEvent::PointerMove {
		x:       bar_center.x,
		y:       bar_center.y,
		pointer: Pointer::default(),
		mods:    Modifiers::default(),
	});

	let mut now = 0.0;
	let mut drive_sense = |app: &mut Tern| -> Image {
		for _ in 0..3 {
			now += 500.0;
			app.ui.update(now);
			let clear = app.ui.canvas_color();
			app.ui.scene(&gpu, &mut renderer);
			let (scene, glyphs) = app.ui.last_frame();
			let _ = renderer.render_to_image(&gpu, scene, glyphs, 320, 200, 1.0, clear);
			while headless::settle(Phase::Render) {}
		}
		now += 300.0;
		app.ui.update(now);
		let clear = app.ui.canvas_color();
		app.ui.scene(&gpu, &mut renderer);
		let (scene, glyphs) = app.ui.last_frame();
		renderer.render_to_image(&gpu, scene, glyphs, 320, 200, 1.0, clear)
	};

	// 1) Translucent light glass window (windowed fragment over translucent
	//    clear): must not flip dark.
	let light_clear = app.ui.canvas_color();
	assert!(
		light_clear.a() < 1.0 && rel_luma(light_clear) > 0.7,
		"light glass clear: {light_clear:?}"
	);
	let frame = drive_sense(&mut app);
	assert!(
		!app.ui.matches(bar, ":-stencil-backdrop-dark"),
		"light glass window must not trigger :-stencil-backdrop-dark"
	);
	assert!(
		app.ui.matches(bar, ":-stencil-backdrop-light"),
		"light glass window should match :-stencil-backdrop-light"
	);
	let light_desktop = Rgba::new(light_clear.r(), light_clear.g(), light_clear.b(), 1.0);
	let pill_rect = app.ui.rect(opt_on).raw();
	let (fg, bg, c) = sample_rendered_pill(&frame, pill_rect, light_desktop, true);
	assert!(rel_luma(bg) > 0.65, "light glass rendered pill bg should stay light: {bg:?}");
	assert!(rel_luma(fg) < 0.25, "light glass rendered pill text should stay dark: {fg:?}");
	assert!(c >= 4.5, "light glass rendered contrast={c:.2} (fg={fg:?}, bg={bg:?})");

	// 2) Light theme over an actual black surface: flips dark, but active
	//    segment stays light-on-dark.
	app.ui
		.style(plate)
		.set(Property::Display, Keyword::Block)
		.set(Property::BackgroundColor, Rgba::BLACK);
	let frame = drive_sense(&mut app);
	assert!(
		app.ui.matches(bar, ":-stencil-backdrop-dark"),
		"black plate under light theme must flip :-stencil-backdrop-dark"
	);
	let seg_bg = app
		.ui
		.node(seg)
		.style()
		.computed
		.color(Property::BackgroundColor);
	assert!(
		seg_bg.0[0] > 0.8 && seg_bg.0[1] > 0.8 && seg_bg.0[2] > 0.8,
		"flipped dark bar --fill-2 should use white ink wash: {seg_bg:?}"
	);
	let pill_rect = app.ui.rect(opt_on).raw();
	let (fg, bg, c) = sample_rendered_pill(&frame, pill_rect, Rgba::BLACK, false);
	assert!(rel_luma(bg) < 0.25, "flipped dark rendered pill bg should stay dark: {bg:?}");
	assert!(rel_luma(fg) > 0.6, "flipped dark rendered pill text should stay light: {fg:?}");
	assert!(c >= 4.5, "flipped dark rendered contrast={c:.2} (fg={fg:?}, bg={bg:?})");

	// 3) Dark theme over a white surface: flips light, and active segment uses
	//    dark-on-light contrast.
	app.session.settings.theme = ThemePref::Dark;
	app.apply_theme(false);
	super::picker::sync_style(&mut app);
	app.ui
		.style(plate)
		.set(Property::BackgroundColor, Rgba::WHITE);
	let frame = drive_sense(&mut app);
	assert!(
		app.ui.matches(bar, ":-stencil-backdrop-light")
			&& !app.ui.matches(bar, ":-stencil-backdrop-dark"),
		"white plate under dark theme must flip :-stencil-backdrop-light"
	);
	let pill_rect = app.ui.rect(opt_on).raw();
	let (fg, bg, c) = sample_rendered_pill(&frame, pill_rect, Rgba::WHITE, true);
	assert!(rel_luma(bg) > 0.65, "flipped light rendered pill bg should stay light: {bg:?}");
	assert!(rel_luma(fg) < 0.25, "flipped light rendered pill text should stay dark: {fg:?}");
	assert!(c >= 4.5, "flipped light rendered contrast={c:.2} (fg={fg:?}, bg={bg:?})");

	// 4) Shadow-only backdrop-sensed surface (.mdl) keeps the theme's own
	//    --fill-2 ink wash instead of flipping to white when crossing dark.
	app.session.settings.theme = ThemePref::Light;
	app.apply_theme(false);
	super::picker::sync_style(&mut app);
	app.ui
		.style(plate)
		.set(Property::BackgroundColor, Rgba::BLACK);
	app.ui.style(mdl).set(Property::Display, Keyword::Flex);
	let _ = drive_sense(&mut app);
	assert!(
		app.ui.matches(mdl, ":-stencil-backdrop-dark"),
		".mdl over black plate should still match :-stencil-backdrop-dark for busy/dark shadow"
	);
	let mdl_ic_bg = app
		.ui
		.node(mdl_ic)
		.style()
		.computed
		.color(Property::BackgroundColor);
	assert!(
		mdl_ic_bg.a() > 0.0 && mdl_ic_bg.r() < 0.3 && mdl_ic_bg.g() < 0.3 && mdl_ic_bg.b() < 0.3,
		".mdl-ic must keep light theme dark-ink --fill-2 wash instead of flipping white: \
		 {mdl_ic_bg:?}"
	);
}

/// An inactive window (`html.inactive` / `.sf-blurred`) pauses decorative
/// working tab shimmers, working icon pulses, and surface shimmer/spindle
/// loops so background windows stop burning GPU/CPU redraws while the user
/// works in another app.
#[cfg(native)]
#[test]
fn inactive_window_pauses_working_tab_and_surface_animations() {
	use std::path::PathBuf;

	use stencil_ui::{Tag, css::Property};

	use crate::{session::Session, settings::Settings, view::Tern};

	let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	// Mark the first tab working with a face + label and attach a blurred
	// surface region holding a shimmer + spindle.
	let tab = *app
		.ui
		.query_all("button.tt")
		.expect("valid selector")
		.first()
		.expect("at least one rendered tab button");
	app.ui.add_class(tab, "working");
	let face = *app
		.ui
		.query_all("button.tt .tn-face")
		.expect("valid selector")
		.first()
		.expect("tab face");
	app.ui.set_attr(face, "data-st", "working");
	let name = *app
		.ui
		.query_all("button.tt .nm")
		.expect("valid selector")
		.first()
		.expect("tab label");

	let body = app.ui.body();
	let region = app.ui.create(Tag::Div);
	app.ui.add_class(region, "sf-region");
	app.ui.append(body, region);
	let shimmer = app.ui.create(Tag::Span);
	app.ui.add_class(shimmer, "sf-fx-shimmer");
	app.ui.append(region, shimmer);
	let spindle = app.ui.create(Tag::Span);
	app.ui.add_class(spindle, "sf-spindle");
	app.ui.append(region, spindle);
	// Surface sheet is mounted lazily with a surface; attach it directly for
	// testing `.sf-blurred` rules.
	app.ui
		.attach_component_sheets(region, "sf-test", tern_surface::SHEETS);

	// Focused window: animations run and spindle is active.
	stencil_window::update(&mut app, 100.0);
	assert_ne!(
		app.ui
			.node(name)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"focused working tab shimmer runs"
	);
	assert_ne!(
		app.ui
			.node(face)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"focused working tab face pulse runs"
	);
	assert_ne!(
		app.ui.node(spindle).style().computed.var("--sf-spindle"),
		Some("still"),
		"focused spindle runs"
	);

	// Unfocused window: html.inactive + .sf-blurred rest animations cleanly
	// (`animation: none`) rather than freezing mid-opacity or off-track.
	let root = app.ui.root();
	app.ui.add_class(root, "inactive");
	app.ui.add_class(region, "sf-blurred");

	// Mount an indeterminate `.sf-progress` bar *while already blurred* and
	// an OSC 9;4 `.tn-prog.on.ind` bar while inactive: both must show a
	// visible resting fill overlapping their track instead of holding off-screen
	// at translateX(-100%).
	let progress = app.ui.create(Tag::Div);
	app.ui.add_class(progress, "sf-progress");
	app.ui.add_class(progress, "indeterminate");
	app.ui.append(region, progress);
	let track = app.ui.create(Tag::Div);
	app.ui.add_class(track, "track");
	app.ui.append(progress, track);
	let fill = app.ui.create(Tag::Div);
	app.ui.add_class(fill, "fill");
	app.ui.append(track, fill);

	let pane_body = *app
		.ui
		.query_all(".tn-body")
		.expect("valid selector")
		.first()
		.expect("pane body");
	let pane_prog = app.ui.create(Tag::Div);
	app.ui.add_class(pane_prog, "tn-prog");
	app.ui.add_class(pane_prog, "on");
	app.ui.add_class(pane_prog, "ind");
	app.ui
		.style(pane_prog)
		.set(Property::Width, stencil_ui::css::Length::Percent(30.0));
	app.ui.append(pane_body, pane_prog);

	stencil_window::update(&mut app, 200.0);
	assert_eq!(
		app.ui
			.node(name)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"inactive window stops working tab shimmer"
	);
	assert_eq!(
		app.ui
			.node(face)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"inactive window rests working tab face at full opacity"
	);
	assert_eq!(
		app.ui
			.node(shimmer)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"blurred surface stops working shimmer"
	);
	assert_eq!(
		app.ui.node(spindle).style().computed.var("--sf-spindle"),
		Some("still"),
		"blurred surface holds spindle still"
	);

	// Mounted shimmer & pulse skeletons, indeterminate attachment bars,
	// animated images, trace spinners, and recording dots pause when blurred /
	// inactive.
	let sk_shimmer = app.ui.create(Tag::Div);
	app.ui.add_class(sk_shimmer, "sf-skeleton");
	app.ui.set_attr(sk_shimmer, "data-variant", "shimmer");
	let sk_shimmer_in = app.ui.create(Tag::Div);
	app.ui.add_class(sk_shimmer_in, "sk-in");
	let sk_bar = app.ui.create(Tag::I);
	app.ui.add_class(sk_bar, "sk-b");
	app.ui.append(sk_shimmer_in, sk_bar);
	app.ui.append(sk_shimmer, sk_shimmer_in);
	app.ui.append(region, sk_shimmer);

	let sk_pulse = app.ui.create(Tag::Div);
	app.ui.add_class(sk_pulse, "sf-skeleton");
	app.ui.set_attr(sk_pulse, "data-variant", "pulse");
	let sk_pulse_in = app.ui.create(Tag::Div);
	app.ui.add_class(sk_pulse_in, "sk-in");
	app.ui.append(sk_pulse, sk_pulse_in);
	app.ui.append(region, sk_pulse);

	let att_host = app.ui.create(Tag::Div);
	app.ui.add_class(att_host, "sf-attachment");
	let att_bar = app.ui.create(Tag::Div);
	app.ui.add_class(att_bar, "att-bar");
	app.ui.add_class(att_bar, "indeterminate");
	let att_fill = app.ui.create(Tag::I);
	app.ui.append(att_bar, att_fill);
	app.ui.append(att_host, att_bar);
	app.ui.append(region, att_host);

	let img_frame = app.ui.create(Tag::Div);
	app.ui.add_class(img_frame, "sf-img-frame");
	app.ui.append(region, img_frame);
	let trace_spin = app.ui.create(Tag::Span);
	app.ui.add_class(trace_spin, "sf-trace-spin");
	app.ui.append(region, trace_spin);
	let rec_host = app.ui.create(Tag::Div);
	app.ui.add_class(rec_host, "tn-rec");
	let rec_dot = app.ui.create(Tag::Span);
	app.ui.add_class(rec_dot, "tn-rec-dot");
	app.ui.append(rec_host, rec_dot);
	app.ui.append(pane_body, rec_host);
	stencil_window::update(&mut app, 250.0);
	assert_eq!(
		app.ui
			.node(sk_pulse_in)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"blurred surface stops pulse skeleton"
	);
	let sk_after = app
		.ui
		.children(sk_bar)
		.iter()
		.copied()
		.find(|&n| app.ui.node(n).pseudo == Some(stencil_ui::css::PseudoElement::After));
	assert!(
		sk_after.is_none_or(|n| {
			app.ui
				.node(n)
				.style()
				.computed
				.get(Property::Display)
				.to_string()
				== "none"
				|| app
					.ui
					.node(n)
					.style()
					.computed
					.get(Property::AnimationName)
					.to_string()
					== "none"
		}),
		"blurred surface hides/stops shimmer skeleton ::after sweep"
	);
	assert_eq!(
		app.ui
			.node(att_fill)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"blurred surface stops indeterminate attachment bar"
	);
	assert_eq!(
		app.ui
			.node(att_fill)
			.style()
			.computed
			.get(Property::Width)
			.to_string(),
		"100%",
		"blurred indeterminate attachment bar rests as a full-width muted bar"
	);
	assert_eq!(
		app.ui.node(img_frame).style().computed.var("--sf-anim-img"),
		Some("still"),
		"blurred surface holds animated pictures still"
	);
	assert_eq!(
		app.ui
			.node(trace_spin)
			.style()
			.computed
			.get(Property::AnimationName)
			.to_string(),
		"none",
		"blurred surface stops trace spinner"
	);
	assert_eq!(
		app.ui
			.node(rec_dot)
			.style()
			.computed
			.get(Property::AnimationPlayState)
			.to_string(),
		"paused",
		"inactive window pauses recording indicator dot"
	);

	let track_rect = app.ui.rect(track).raw();
	let fill_rect = app.ui.rect(fill).raw();
	assert!(
		track_rect.w > 0.0
			&& fill_rect.w > 0.0
			&& fill_rect.x >= track_rect.x - 0.5
			&& fill_rect.x + fill_rect.w <= track_rect.x + track_rect.w + 0.5,
		"blurred indeterminate .sf-progress fill must overlap its track: track={track_rect:?} \
		 fill={fill_rect:?}"
	);
	let body_rect = app.ui.rect(pane_body).raw();
	let prog_rect = app.ui.rect(pane_prog).raw();
	assert!(
		prog_rect.w >= body_rect.w * 0.95 && prog_rect.x >= body_rect.x - 0.5,
		"inactive .tn-prog.ind must render full-width on-track instead of off-screen: \
		 body={body_rect:?} prog={prog_rect:?}"
	);
}

/// A window attached to a remote host whose service forwards connections
/// for this login when `forward`; no link carries them.
#[cfg(desktop)]
fn remote_window(forward: bool) -> (super::Tern, crate::session::hosts::HostId) {
	use crate::{
		daemon::{
			client::{self, Welcome},
			identity::Identity,
			remote::Service,
			wire,
		},
		session::Session,
		settings::Settings,
	};

	let mut app = super::Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	let (client, _) = client::recording(wire::VERSION, None);
	let welcome = Welcome {
		ids:      1 << 20,
		layout:   None,
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  wire::VERSION,
		plugins:  None,
		window:   None,
	};
	let host = app
		.session
		.attach_client("box", client, welcome)
		.expect("a host");
	app.session
		.set_host_service(host, Service { forward, ..Service::default() });
	(app, host)
}

/// Only a link to the `localhost` of a remote host that forwards
/// connections offers its page to the default browser through a port here,
/// first when a click does that too.
#[cfg(desktop)]
#[test]
fn a_remote_localhost_link_offers_to_forward_its_port() {
	use crate::{
		session::hosts::{LOCAL, tagged},
		settings::LinkTarget,
	};

	let offered = |app: &super::Tern, host, url: &str| {
		super::menus::link_items(app, tagged(host, 1), url.to_owned(), false, LinkTarget::Tern)
			.iter()
			.position(|item| item.label == "Forward port and open in default browser")
	};
	let page = "http://localhost:5173/app?x=1";
	let (app, host) = remote_window(false);
	assert_eq!(offered(&app, host, page), None, "the host forwards nothing for this login");
	let (mut app, host) = remote_window(true);
	for url in [page, "http://127.0.0.1:5173", "http://[::1]:5173/"] {
		assert!(offered(&app, host, url).is_some_and(|at| at > 0), "{url}");
		assert_eq!(offered(&app, LOCAL, url), None, "{url} is this machine's");
	}
	assert_eq!(offered(&app, host, "http://example.com:5173/"), None);
	assert_eq!(offered(&app, host, "https://localhost:5173/"), None);
	app.session.settings.forward_localhost_links = true;
	assert_eq!(offered(&app, host, page), Some(0));
}

/// With the setting on, a click on a remote host's `localhost` link goes to
/// the forward (which here has no link to run over, and says so) and an ⌥
/// one to a browser block; every other click opens a browser block as before.
#[cfg(desktop)]
#[test]
fn clicks_forward_remote_localhost_links_only_with_the_setting_on() {
	use stencil_ui::Modifiers;

	use crate::session::hosts::{HostId, LOCAL, tagged};

	#[derive(Debug, PartialEq, Eq)]
	enum Went {
		Block,
		Forward,
	}
	fn click(app: &mut super::Tern, host: HostId, url: &str, alt: bool) -> Went {
		let toasts = |app: &super::Tern| app.ui.query_all(".toast").expect("a selector").len();
		let before = toasts(app);
		let mods = Modifiers { alt, ..Modifiers::default() };
		super::follow_link(app, tagged(host, 1), url, mods, true, super::LinkOrigin::InApp);
		let forwarded = toasts(app) > before;
		assert_ne!(app.session.browser_showing(url).is_some(), forwarded, "{url}: one place");
		if forwarded {
			Went::Forward
		} else {
			Went::Block
		}
	}

	let (mut app, host) = remote_window(true);
	assert!(!app.session.settings.forward_localhost_links, "off until asked for");
	assert_eq!(click(&mut app, host, "http://localhost:1/", false), Went::Block);
	app.session.settings.forward_localhost_links = true;
	assert_eq!(click(&mut app, host, "http://localhost:2/", false), Went::Forward);
	assert_eq!(click(&mut app, host, "http://localhost:3/", true), Went::Block);
	assert_eq!(click(&mut app, LOCAL, "http://localhost:4/", false), Went::Block);
	assert_eq!(click(&mut app, host, "https://example.com/", false), Went::Block);

	let (mut app, host) = remote_window(false);
	app.session.settings.forward_localhost_links = true;
	assert_eq!(click(&mut app, host, "http://localhost:5/", false), Went::Block);
}

/// The tab column of a see-through window over a desktop that hides its text:
/// a white window through macOS's material behind a dark theme, black behind
/// a light one. From the default opacity up its text is the theme's own.
#[cfg(native)]
#[test]
fn side_tabs_read_over_a_desktop_at_every_opacity() {
	use stencil_ui::{
		Preferences,
		color::{Rgb8, Rgba8},
		css::Property,
		gfx::{Gpu, Renderer},
	};

	use super::Tern;
	use crate::{
		session::Session,
		settings::{Settings, TabOrientation, ThemePref},
	};

	const SIZE: (u32, u32) = (900, 600);
	let over = |top: Rgba8, desktop: u8| {
		let a = f32::from(top.a()) / 255.0;
		let [r, g, b] = top.rgb().0.map(|c| {
			f32::from(c)
				.mul_add(a, f32::from(desktop) * (1.0 - a))
				.round() as u8
		});
		Rgb8::new(r, g, b)
	};

	let gpu = Gpu::new().expect("GPU");
	let mut renderer = Renderer::new(&gpu);
	let mut app = Tern::new(Session::new(
		Settings { tabs: TabOrientation::Vertical, ..Settings::default() },
		std::env::temp_dir(),
		true,
	));
	stencil_kit::set_glass(&mut app.ui);
	app.ui.set_viewport(SIZE.0 as f32, SIZE.1 as f32, 1.0);
	app.render();

	let mut now = 0.0;
	for (appearance, desktop) in [(ThemePref::Dark, 167), (ThemePref::Light, 0)] {
		app.session.set_appearance(appearance);
		app.apply_theme(false);
		for increase_contrast in [false, true] {
			let preferences = app.ui.preferences();
			app.ui
				.set_preferences(Preferences { increase_contrast, ..preferences });
			for opacity in [0, 35, 60, 100] {
				app.session.settings.opacity = opacity;
				super::picker::sync_style(&mut app);
				for _ in 0..3 {
					now += 500.0;
					app.ui.update(now);
				}
				if opacity >= 60 && !increase_contrast {
					let bar = app.ui.query_all("#sidebar").unwrap()[0];
					let ink = app.ui.node(bar).style().computed.color(Property::Color);
					let own = app.tint.expect("a theme").chrome.ink;
					assert_eq!(ink.to_rgba8(), own.opaque(), "{appearance:?} at {opacity} %");
				}
				let clear = app.ui.canvas_color();
				app.ui.scene(&gpu, &mut renderer);
				let (scene, glyphs) = app.ui.last_frame();
				let frame = renderer.render_to_image(&gpu, scene, glyphs, SIZE.0, SIZE.1, 1.0, clear);
				// Quiet tabs read as marks do; more contrast makes all of it text.
				let min = if increase_contrast { 4.4 } else { 3.0 };

				let mut labels = app.ui.query_all("#sidebar .lbl").unwrap();
				labels.retain(|&label| app.ui.rect(label).raw().w > 0.0);
				assert!(labels.len() >= 2, "the session and its tab: {}", labels.len());
				for label in labels {
					let at = app.ui.rect(label).raw();
					let beside = frame.pixel(at.x as u32 - 3, at.center().y as u32);
					let ground = over(beside, desktop);
					let ink = app.ui.node(label).style().computed.color(Property::Color);
					let contrast = ink.to_rgba8().rgb().contrast(ground);
					assert!(
						contrast >= min,
						"{appearance:?} at {opacity} %, more contrast {increase_contrast}: \
						 {contrast:.2}:1 ({ink:?} on {ground:?})"
					);
				}
			}
		}
	}
}

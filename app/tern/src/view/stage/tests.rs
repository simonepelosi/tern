use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use stencil_kit::Select;
use stencil_platform::PowerEvent;
use stencil_ui::{InputEvent, Key, KeyPress, Modifiers, Pointer, PointerButton};
use stencil_window::system::{HasSystem, SystemEvent};

use super::*;
use crate::{
	daemon::{
		client::{Client, Welcome},
		identity::Identity,
		wire,
	},
	session::{HibernatedMeta, Session, tests::Played},
	settings::Settings,
};

mod folds;
mod select;

/// A frame at `t` ms, as a window draws it; whether it asks for another.
fn frame_at(app: &mut Tern, t: f64) -> bool {
	let ticked = stencil_window::Doc::tick(app, t);
	stencil_window::update(app, t) || ticked
}

/// Plays from `t` until a sleeping pane that just left sight has let its
/// terminal and views go ([`LINGER_MS`]); the time then.
fn outlast(app: &mut Tern, t: f64) -> f64 {
	let due = t + LINGER_MS;
	frame_at(app, due);
	frame_at(app, due + 8.33);
	due + 8.33
}

/// Whether pane view `root` holds a transcript still filling in
/// ([`tern_surface::View::pace`]: `.sf-filling`).
fn filling(ui: &stencil_ui::Document, root: NodeId) -> bool {
	ui.has_class(root, "sf-filling") || ui.children(root).iter().any(|&c| filling(ui, c))
}

/// Shows, for the first time, a tab whose pane holds a resumed omp
/// transcript it never showed (as one the session daemon kept across a
/// restart), after the window idled 2 s resting, or with the user's
/// input held (`rest`). Returns whether its transcript was still filling
/// in on the frame that showed it, and the frames the last second of the
/// idling asked for.
fn first_show(rest: bool) -> (bool, usize) {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1440.0, 900.0, 1.0);
	app.session.new_tab();
	// A long omp transcript, left open: the recording ends closing its surface.
	let recording = std::fs::read_to_string("goldens/fixtures/omp-scrollback.jsonl").unwrap();
	let open = recording
		.lines()
		.filter(|line| !line.contains(r#""verb":"x""#))
		.collect::<Vec<_>>()
		.join("\n");
	let bytes = super::super::surface::recorded(&open);
	let pane = app.session.focus_id().expect("a pane");
	app.session
		.pane_mut(pane)
		.and_then(|p| p.term.as_mut())
		.expect("a terminal")
		.screen_mut()
		.feed(&bytes);
	app.session.select_tab(0);
	app.render();
	let policy = app.ui.frame_policy();
	app.ui
		.set_frame_policy(stencil_ui::anim::FramePolicy { interacting: !rest, ..policy });
	let mut t = 0.0;
	let mut asked = 0;
	for n in 0..240 {
		t += 8.33;
		asked += usize::from(frame_at(&mut app, t) && n >= 120);
	}
	app.ui
		.set_frame_policy(stencil_ui::anim::FramePolicy { interacting: false, ..policy });
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, t + 8.33);
	let root = app.stage.pane_root(pane).expect("its view");
	(filling(&app.ui, root), asked)
}

/// A tab never shown since its panes mounted warms up while the window
/// rests, then asks for no frames, and shows its transcript whole on the
/// frame that shows it. Shown before it warmed up (input held), the
/// transcript fills in over the next frames instead of holding that one.
#[test]
fn a_tab_never_shown_warms_up_while_the_window_rests() {
	let (cold, _) = first_show(false);
	let (warmed, asked) = first_show(true);
	assert!(cold, "shown cold, the transcript fills in");
	assert!(!warmed, "warmed up, the transcript shows whole at once");
	assert_eq!(asked, 0, "frames asked for at rest once warm");
}

/// Delivers the Focus/Blur events focus moves queued, then the frame's
/// deferred hooks, as a frame does.
fn deliver(app: &mut Tern) {
	app.ui.dispatch_pending();
	app.drain_deferred();
}

/// An omp chat surface `s1`: `turns` turns in `main` (a prompt `p{n}` and
/// three answers saying "Needle"), an empty composer `ed` in `dock`,
/// focused.
fn chat_surface(turns: usize) -> Vec<u8> {
	let mut ops = vec![
		serde_json::json!(["add", "main", "s1", null, {"id": "main", "k": "col"}]),
		serde_json::json!(["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "composer", "k": "col", "p": {"composerPart": "composer"}, "c": [
				{"id": "ed", "k": "editor", "p": {"text": ""}},
			]},
		]}]),
	];
	for turn in 0..turns {
		let prompt = format!("p{turn}");
		ops.push(serde_json::json!(["add", prompt, "main", null, {
			"id": prompt, "k": "text", "p": {"chatPart": "prompt", "text": format!("Question {turn}")},
		}]));
		for work in 0..3 {
			let id = format!("w{turn}.{work}");
			ops.push(serde_json::json!(["add", id, "main", null, {"id": id, "k": "col", "c": [
				{"id": format!("{id}.t"), "k": "text", "p": {"text": format!("Answer {turn} part {work} Needle")}},
			]}]));
		}
	}
	ops.push(serde_json::json!(["focus", "ed"]));
	let open = serde_json::json!({"id": "s1", "mode": "inline", "chat": true});
	let frame = serde_json::json!({"sf": "s1", "s": 1, "ops": ops});
	format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").into_bytes()
}

/// A screen its program drew [`chat_surface`] of `turns` turns on.
fn chat_screen(turns: usize) -> stencil_term::Screen {
	let mut screen = surface_screen();
	screen.feed(&chat_surface(turns));
	screen
}

/// [`chat_screen`] of a program that takes edits, as omp's composer does.
fn editing_chat(turns: usize) -> stencil_term::Screen {
	let mut screen = surface_screen();
	screen.feed(b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"omp\",\"features\":[\"edit\",\"send\"]}\x1b\\");
	screen.feed(&chat_surface(turns));
	screen
}

/// An empty screen that draws surfaces.
fn surface_screen() -> stencil_term::Screen {
	let mut screen = stencil_term::Screen::with_config(80, 24, surface_config());
	screen.set_surface_env(stencil_term::SurfaceEnv {
		enabled: true,
		..stencil_term::SurfaceEnv::default()
	});
	screen
}

/// A pane's screen settings, without lenses.
fn surface_config() -> stencil_term::Config {
	let lenses = std::sync::Arc::new(tern_lens::Registry::default());
	crate::profile::config(stencil_term::Theme::default(), 1000, lenses)
}

#[test]
fn run_card_reveals_the_start_of_a_chat_and_an_earlier_command() {
	use crate::widgets::Placed;

	let settings = Settings { widgets: vec![Placed::new("run")], ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
		surfaces: true,
		..stencil_term::Config::default()
	});
	let inbox = stencil_term::Inbox::new();
	app.session.pane_mut(pane).unwrap().term =
		Some(stencil_term::Terminal::remote(screen, Played, &inbox));
	let click = |app: &mut Tern, selector: &str| {
		let node = app.ui.query_all(selector).unwrap()[0];
		assert!(app.ui.click(node));
		app.stage.reclaim_terms(&mut app.session);
		deliver(app);
	};

	// Leave a row before the first command so scrolling to the very top is
	// wrong.
	inbox.push(b"welcome\r\n$ earlier\r\n\x1b]133;C;cmdline=earlier\x07");
	inbox.push(&b"output\r\n".repeat(80));
	inbox.push(b"\x1b]133;D;0\x07");
	app.session.poll();
	inbox.push(b"$ omp\r\n\x1b]133;C;cmdline=omp\x07");
	inbox.push(&chat_surface(20));
	app.session.poll();
	let screen = app
		.session
		.focused()
		.unwrap()
		.term
		.as_ref()
		.unwrap()
		.screen();
	let (_, key) = screen.owning_anchor().unwrap();
	app.render();
	frame_at(&mut app, 0.0);
	let chat_top = |app: &Tern| {
		let grid = app.stage.grid(&app.ui, pane).unwrap();
		grid.block_view(key).unwrap().0
	};
	assert!(chat_top(&app) > 800.0, "the view starts deep in the chat");
	click(&mut app, "#widgetbar [data-widget='run']");
	click(&mut app, ".wgc-foot .wgc-btn");
	frame_at(&mut app, 100.0);
	// `block_view` clamps to (0, 0) for a block wholly below the viewport,
	// so the chat must also show.
	let (top, bottom) = app
		.stage
		.grid(&app.ui, pane)
		.unwrap()
		.block_view(key)
		.unwrap();
	assert!(top < 1.0 && bottom > 400.0, "Show output reveals the first turn: {top}..{bottom}");

	// Once omp exits its transcript stays in scrollback and the shell rows
	// around it can show again. Jump across it from the live end.
	app.stage.reclaim_terms(&mut app.session);
	inbox.push(b"\x1b_tsp;x;{\"id\":\"s1\",\"keep\":true}\x1b\\\x1b]133;D;0\x07");
	app.session.poll();
	app.render();
	frame_at(&mut app, 200.0);
	app.stage.reclaim_terms(&mut app.session);
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	let handle = app.stage.grid_handle(pane).unwrap();
	handle.with_grid(&mut app.ui, |grid, ui| grid.scroll_to_end(ui, term));
	assert!(chat_top(&app) > 800.0);
	click(&mut app, ".wgc-run-row.jumps");
	frame_at(&mut app, 300.0);
	app.stage.reclaim_terms(&mut app.session);
	let screen = app
		.session
		.focused()
		.unwrap()
		.term
		.as_ref()
		.unwrap()
		.screen();
	let top = screen.lines_pushed() - screen.display_offset() as u64;
	assert_eq!(top, 1, "the earlier command line");
}

/// The first frame of either chat must already show its latest reply
/// even if the other chat was scrolled back when the user switched.
#[test]
fn switching_agents_starts_at_the_bottom_without_replaying_messages() {
	use serde_json::json;

	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let feed = |app: &mut Tern, bytes: &[u8]| {
		app.stage.reclaim_terms(&mut app.session);
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		term.screen_mut().feed(bytes);
		app.render();
	};
	let scroll_back = |app: &mut Tern| {
		app.stage.reclaim_terms(&mut app.session);
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		let handle = app.stage.grid_handle(pane).unwrap();
		handle.with_grid(&mut app.ui, |grid, ui| {
			grid.scroll_by(ui, term, i32::MAX);
			assert!(!grid.follows());
		});
	};
	let check = |app: &Tern, last: &str| {
		let ui = &app.ui;
		let main = ui.query_all(".sf-main:not(.sf-hidden)").unwrap()[0];
		let dock = ui.query_all(".tv-dock").unwrap()[0];
		let reply = ui.query_all(&format!("[data-id='{last}']")).unwrap()[0];
		let end = ui.rect_now(main).raw().bottom();
		let top = ui.rect_now(dock).raw().y;
		assert!((end - top).abs() < 1.0, "{last}: transcript ends at {end}, dock at {top}");
		let last_y = ui.rect_now(reply).raw().bottom();
		assert!((0.0..80.0).contains(&(top - last_y)), "{last}: reply at {last_y}, dock at {top}");
		for el in [main, reply] {
			assert_eq!(ui.node(el).style().computed.number(Property::Opacity), Some(1.0), "{last}");
		}
	};
	let mut main = chat_surface(20);
	main.extend_from_slice(b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"w19.2\",{\"role\":\"omp.assistant\"}]]}\x1b\\");
	feed(&mut app, &main);
	for i in 1..=12 {
		frame_at(&mut app, f64::from(i) * 50.0);
	}

	let replies: Vec<_> = (0..80).map(|i| json!({
		"id": format!("a{i}"), "k": "text", "p": {"role": "omp.assistant", "text": format!("Reply {i}")},
	})).collect();
	let open = json!({"id": "sub", "mode": "screen", "inline": true, "role": "omp.session"});
	let frame = json!({"sf": "sub", "s": 1, "ops": [
		["add", "main", "sub", null, {"id": "main", "k": "col", "c": replies}],
		["add", "dock", "sub", null, {"id": "dock", "k": "col", "c": [
			{"id": "input", "k": "editor", "p": {"text": ""}},
		]}],
		["focus", "input"],
	]});
	let switch = format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\");
	// Once with Main's latest reply retained, then with it scrolled
	// out of the virtual window and mounted anew on return.
	for t in [700.0, 1000.0] {
		feed(&mut app, switch.as_bytes());
		frame_at(&mut app, t);
		check(&app, "a79");
		scroll_back(&mut app);
		frame_at(&mut app, t + 50.0);
		feed(&mut app, b"\x1b_tsp;x;{\"id\":\"sub\"}\x1b\\");
		frame_at(&mut app, t + 100.0);
		check(&app, "w19.2");
		scroll_back(&mut app);
		frame_at(&mut app, t + 150.0);
	}
}

/// A window of two tabs with daemon answers driven by the test,
/// the first tab shown and drawn: its pane
/// sleeps ([`Pane::hibernated`]) with what its daemon showed of it, a
/// chat surface of ten turns archived in chunks of two turns, the newest
/// chunk sent along.
pub(in crate::view) struct Asleep {
	pub app:     Tern,
	/// The sleeping pane, in the first tab.
	pub pane:    u64,
	/// The second tab's pane.
	pub other:   u64,
	/// Its surface's archive, as its daemon keeps it.
	pub archive: stencil_term::FrozenSurfaceArchive,
	pub client:  Client,
}

pub(in crate::view) fn asleep() -> Asleep {
	asleep_with_surface("s1")
}

fn asleep_with_surface(id: &str) -> Asleep {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let welcome = Welcome {
		ids:      1,
		layout:   None,
		identity: Identity { hops: Vec::new() },
		conn:     1,
		build:    None,
		version:  wire::VERSION,
		plugins:  None,
		window:   Some(String::new()),
	};
	let client = Client::replaying(wire::VERSION);
	app.session.attach(client.clone(), welcome);
	while app.session.tabs.len() < 2 {
		app.session.new_tab();
	}
	app.session.select_tab(1);
	let other = app.session.focus_id().expect("the second tab's pane");
	app.session.select_tab(0);
	let pane = app.session.focus_id().expect("the first tab's pane");

	let lenses = std::sync::Arc::new(tern_lens::Registry::default());
	let config = crate::profile::config(stencil_term::Theme::default(), 1000, lenses);
	let mut screen = stencil_term::Screen::with_config(80, 24, config.clone());
	screen.set_surface_env(stencil_term::SurfaceEnv {
		enabled: true,
		..stencil_term::SurfaceEnv::default()
	});
	screen.feed(&chat_surface(10));
	let surface = screen
		.surfaces()
		.iter()
		.rev()
		.find(|s| s.id() == "s1")
		.expect("the chat surface");
	let mut archive = stencil_term::FrozenSurfaceArchive::from_surface(
		surface,
		&std::collections::HashMap::<String, f32>::new(),
		6,
	)
	.expect("a main region");
	id.clone_into(&mut archive.header.surface_id);
	assert!(archive.header.chunks.len() > 1, "chunks stay out of the window");
	let newest = archive.header.chunks.last().expect("chunks").index;
	// As on the daemon, the saved terminal already contains the frozen
	// document. The window restores paging information, not a second copy.
	let mut tail = stencil_term::Screen::with_config(80, 24, config);
	tail.set_surface_env(stencil_term::SurfaceEnv {
		enabled: true,
		..stencil_term::SurfaceEnv::default()
	});
	tail.feed(b"\x1b[?1004h");
	tail.load_hibernated_surface(&archive.header, &[archive.decode_chunk(newest).unwrap()]);
	let meta = HibernatedMeta {
		title:            String::from("omp"),
		cwd:              String::new(),
		cols:             80,
		rows:             24,
		omp_session_file: None,
		header:           bytes::Bytes::from(archive.encode_header()),
		tail_screen:      tail.save().into(),
		loaded:           vec![newest],
		snapshot:         42,
		mirror_gen:       1,
		rebuilt:          false,
	};
	let p = app.session.pane_mut(pane).expect("the pane");
	p.term = None;
	p.ended = None;
	p.hibernated = true;
	p.waking = false;
	p.hibernate_meta = Some(meta);
	app.render();
	deliver(&mut app);
	frame_at(&mut app, 8.33);
	deliver(&mut app);
	Asleep { app, pane, other, archive, client }
}

/// A memory warning drops the views of the panes the last sync did not lay
/// out, but an awake one's whose composer holds text, which no keystroke
/// may lose; a sleeping pane's draft rides its wake, so it goes all the
/// same.
#[test]
fn a_memory_warning_sheds_panes_out_of_sight_but_unsent_input() {
	let held = |id, placed, asleep, unsent| Held { id, placed, mounted: true, asleep, unsent };
	let dropped = sheddable([
		held(1, true, false, false),
		held(2, false, false, false),
		held(3, false, false, true),
		held(4, false, true, true),
		held(5, true, true, false),
		Held { id: 6, placed: false, mounted: false, asleep: false, unsent: false },
	]);
	assert_eq!(dropped, [2, 4], "out of sight with views, and nothing unsent awake");
}

/// After a memory warning a pane out of sight has let go of its views and
/// kept its terminal, the pane in sight kept its own, and the first mounts
/// its transcript again from its program's screen once it shows.
#[test]
fn panes_shed_on_a_memory_warning_mount_again_as_they_show() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.new_tab();
	let away = app.session.focus_id().expect("the second tab's pane");
	app.session.select_tab(0);
	let shown = app.session.focus_id().expect("the first tab's pane");
	// No shell runs in them: its first prompt would end the chat.
	let inbox = stencil_term::Inbox::new();
	for pane in [shown, away] {
		app.session.pane_mut(pane).expect("the pane").term =
			Some(stencil_term::Terminal::remote(chat_screen(3), Played, &inbox));
	}
	// Each tab shown once, the second one left last.
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 8.33);
	deliver(&mut app);
	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, 16.66);
	deliver(&mut app);
	let mounted = |app: &Tern, pane| app.stage.surfaces(pane).is_some_and(|v| !v.is_empty());
	assert!(mounted(&app, shown) && mounted(&app, away), "out of sight, it keeps its views");

	app.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	assert!(mounted(&app, shown), "the pane in sight keeps its views");
	assert!(!mounted(&app, away), "the pane out of sight lets them go");
	assert!(
		app.session.pane(away).is_some_and(|p| p.term.is_some()),
		"awake, it keeps its program's screen"
	);

	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 25.0);
	deliver(&mut app);
	assert!(mounted(&app, away), "shown again, its transcript mounts");
}

/// The phone client, at any width, never warms up a tab it did not show: its
/// views, which would stay with their pictures, mount as the tab shows.
#[test]
fn a_phone_mounts_a_tab_only_as_it_shows() {
	// At 1024 px, as on a tablet, the client wears no phone shell.
	for (width, phone) in [(414.0, false), (414.0, true), (1024.0, true)] {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(width, 896.0, 2.0);
		if phone {
			crate::view::phone::Script::Phone(None)
				.run(&mut app)
				.unwrap();
		}
		app.session.new_tab();
		let away = app.session.focus_id().expect("the second tab's pane");
		app.session.select_tab(0);
		let shown = app.session.focus_id().expect("the first tab's pane");
		let inbox = stencil_term::Inbox::new();
		for pane in [shown, away] {
			app.session.pane_mut(pane).expect("the pane").term =
				Some(stencil_term::Terminal::remote(chat_screen(3), Played, &inbox));
		}
		app.render();
		assert_eq!(crate::view::phone::client(&app), phone);
		assert_eq!(crate::view::phone::on(&app), phone && width < 600.0);
		let mounted = |app: &Tern, pane| app.stage.surfaces(pane).is_some_and(|v| !v.is_empty());
		let mut t = 0.0;
		for _ in 0..240 {
			t += 8.33;
			frame_at(&mut app, t);
		}
		assert!(mounted(&app, shown));
		assert_eq!(mounted(&app, away), !phone, "warmed up at rest, {width} px, phone: {phone}");

		app.session.select_tab(1);
		app.render();
		frame_at(&mut app, t + 8.33);
		deliver(&mut app);
		assert!(mounted(&app, away), "it mounts as it shows");
	}
}

/// A phone whose host runs an omp chat in each of three tabs, the first in
/// front, and the panes (tagged ids).
struct PhoneHost {
	app:    Tern,
	client: Client,
	sent:   std::sync::Arc<parking_lot::Mutex<Vec<wire::Request>>>,
	panes:  Vec<u64>,
	seq:    u64,
}

impl PhoneHost {
	fn new() -> Self {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let (client, sent) = crate::daemon::client::recording_every(wire::VERSION);
		app.session.attach(client.clone(), Welcome {
			ids:      1,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  wire::VERSION,
			plugins:  None,
			window:   Some(String::new()),
		});
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(414.0, 896.0, 2.0);
		crate::view::phone::Script::Phone(None)
			.run(&mut app)
			.unwrap();
		app.session.new_tab();
		app.session.new_tab();
		let panes: Vec<u64> = app.session.tabs.iter().map(|t| t.focus).collect();
		app.session.select_tab(0);
		app.render();
		let mut host = Self { app, client, sent, panes, seq: 1 };
		host.client.hear(wire::Reply::Panes {
			epoch: 7,
			panes: host.panes.iter().map(|&p| Self::native(p)).collect(),
		});
		for at in 0..3 {
			host.send_screen(at);
		}
		host
	}

	const fn native(pane: u64) -> u64 {
		crate::session::hosts::native(pane)
	}

	/// The daemon answers a sync of tab `at`'s pane with its whole screen.
	fn send_screen(&mut self, at: usize) {
		let pane = Self::native(self.panes[at]);
		self.client.hear(wire::Reply::Snapshot {
			pane,
			cols: 80,
			rows: 24,
			exited: None,
			keep_open: false,
			screen: bytes::Bytes::from(editing_chat(60).save_live()),
			instance: 1,
			restart_id: 0,
		});
		self.client.hear(wire::Reply::Synced {
			pane,
			seq: self.seq,
			lines: 0,
			replayed: false,
			gone: false,
			generation: 0,
			child_pid: None,
		});
		for _ in 0..200 {
			self.app.stage.reclaim_terms(&mut self.app.session);
			self.app.session.poll();
			if !self.client.screen_waits(pane) {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
	}

	/// Shows tab `at` from `t` ms and draws its chat once its screen came.
	fn load(&mut self, at: usize, t: f64) {
		self.show(at, t);
		self.send_screen(at);
		self.app.render();
		frame_at(&mut self.app, t + 8.33);
		deliver(&mut self.app);
		assert!(self.mounted(at));
	}

	/// The program of tab `at`'s pane writes `bytes`.
	fn output(&mut self, at: usize, bytes: &'static [u8]) {
		self.seq += 1;
		self.client.hear(wire::Reply::Output {
			pane:   Self::native(self.panes[at]),
			seq:    self.seq,
			bytes:  bytes::Bytes::from_static(bytes),
			credit: 0,
		});
		self.app.stage.reclaim_terms(&mut self.app.session);
		self.app.session.poll();
	}

	/// Shows tab `at` on the frame at `t` ms.
	fn show(&mut self, at: usize, t: f64) {
		self.app.session.select_tab(at);
		self.app.render();
		frame_at(&mut self.app, t);
		deliver(&mut self.app);
	}

	fn outlined(&mut self) -> Vec<bool> {
		self.app.stage.reclaim_terms(&mut self.app.session);
		self
			.panes
			.iter()
			.map(|&p| self.app.session.pane(p).expect("a pane").outlined())
			.collect()
	}

	fn mounted(&self, at: usize) -> bool {
		self
			.app
			.stage
			.surfaces(self.panes[at])
			.is_some_and(|v| !v.is_empty())
	}

	/// Whether the window asked for tab `at`'s whole screen since last asked.
	fn asked(&self, at: usize) -> bool {
		let pane = Self::native(self.panes[at]);
		std::mem::take(&mut *self.sent.lock())
			.iter()
			.any(|r| matches!(r, wire::Request::Sync { pane: p, have: None, .. } if *p == pane))
	}
}

/// A phone holds the chat it shows; of the others it follows only who runs
/// there. One loads as its tab shows, stays for a quick way back, and goes
/// again once it was out of sight a while.
#[test]
fn a_phone_loads_a_chat_as_its_tab_shows_and_lets_it_go_again() {
	let mut phone = PhoneHost::new();
	assert_eq!(phone.outlined(), [false, true, true]);
	let away = phone.app.session.pane(phone.panes[1]).expect("a pane");
	assert!(away.is_agent() && away.chat_surface(), "a chat still, typed at a shell");

	phone.asked(1);
	phone.show(1, 100.0);
	assert!(phone.asked(1));
	assert!(!phone.mounted(1), "nothing of an outline is drawn as its chat");
	phone.send_screen(1);
	phone.app.render();
	frame_at(&mut phone.app, 108.33);
	deliver(&mut phone.app);
	assert!(phone.mounted(1));

	phone.show(0, 200.0);
	assert_eq!(phone.outlined(), [false, false, true], "a quick way back");
	assert!(!phone.asked(0), "the first tab's never went");
	outlast(&mut phone.app, 200.0);
	assert_eq!(phone.outlined(), [false, true, true]);
	assert!(!phone.mounted(1));
}

/// A memory warning takes the chats out of sight at once, not the one shown;
/// each loads again as it shows.
#[test]
fn a_memory_warning_on_a_phone_takes_the_chats_out_of_sight() {
	let mut phone = PhoneHost::new();
	phone.show(1, 100.0);
	phone.send_screen(1);
	phone.show(0, 200.0);
	assert_eq!(phone.outlined(), [false, false, true]);
	phone
		.app
		.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	assert_eq!(phone.outlined(), [false, true, true]);
	phone.asked(1);
	phone.show(1, 300.0);
	assert!(phone.asked(1));
}

/// Text typed into a chat that cannot read it yet stays with its view, out
/// of sight for however long and through a memory warning; an empty composer
/// keeps nothing.
#[test]
fn a_phone_keeps_a_chat_whose_program_has_not_read_what_was_typed() {
	let mut phone = PhoneHost::new();
	phone.load(1, 100.0);
	let chat = phone.panes[1];
	let holds = |phone: &PhoneHost| {
		let views = phone.app.stage.surfaces(chat).expect("its views");
		views.holds_input()
	};
	phone.app.stage.reclaim_terms(&mut phone.app.session);
	let term = phone.app.session.pane(chat).and_then(|p| p.term.as_ref());
	let composer = phone
		.app
		.stage
		.surfaces(chat)
		.and_then(|views| views.editing(term.expect("a terminal")));
	assert!(composer.is_some_and(|view| view.has_draft(&phone.app.ui)), "it takes edits");
	assert!(!holds(&phone), "an empty composer holds nothing");

	phone.output(
		1,
		b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"ed\",{\"typeahead\":true}]]}\x1b\\",
	);
	phone.app.render();
	frame_at(&mut phone.app, 150.0);
	deliver(&mut phone.app);
	// A tap on the composer raises the keyboard.
	let root = phone.app.stage.pane_root(chat).expect("its view");
	let ui = &mut phone.app.ui;
	let field = ui
		.query_all(".tv-input")
		.unwrap()
		.into_iter()
		.find(|&n| ui.ancestors(n).any(|a| a == root))
		.expect("its input field");
	ui.focus(field);
	assert!(crate::view::composer::insert(&mut phone.app, "half a thought"));
	assert!(holds(&phone), "typed, and kept from the program");

	phone.show(0, 200.0);
	outlast(&mut phone.app, 200.0);
	assert_eq!(phone.outlined(), [false, false, true]);
	phone
		.app
		.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	assert_eq!(phone.outlined(), [false, false, true]);
	assert!(holds(&phone));
}

/// A chat the user scrolled back in keeps its place out of sight, which a
/// fresh screen would not have, until memory runs short.
#[test]
fn a_phone_keeps_the_place_read_in_a_chat_until_memory_runs_short() {
	let mut phone = PhoneHost::new();
	phone.load(1, 100.0);
	let handle = phone.app.stage.grid_handle(phone.panes[1]).expect("a grid");
	phone.app.stage.reclaim_terms(&mut phone.app.session);
	let Tern { ui, session, .. } = &mut phone.app;
	let term = session
		.pane_mut(phone.panes[1])
		.and_then(|p| p.term.as_mut());
	handle.with_term(ui, term, |grid, ui, term| {
		grid.scroll_by(ui, term.expect("a terminal"), 20);
		assert!(!grid.follows());
	});

	phone.show(0, 200.0);
	outlast(&mut phone.app, 200.0);
	assert_eq!(phone.outlined(), [false, false, true], "its place is kept");
	phone
		.app
		.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	assert_eq!(phone.outlined(), [false, true, true]);
}

/// A chat out of sight that asks something loads, since the answers offered
/// come from what it shows, and stays through a memory warning until it is
/// answered. A turn ending there still counts.
#[test]
fn a_chat_asking_out_of_sight_loads_on_a_phone() {
	let mut phone = PhoneHost::new();
	let away = phone.panes[2];
	phone.asked(2);
	phone.output(2, b"\x1b]7501;state=blocked:kind=question:app=omp:msg=T2s/\x07");
	phone.app.render();
	phone.app.session.poll();
	assert!(phone.asked(2));
	phone.send_screen(2);
	phone.output(2, b"\x1b]7501;state=blocked:kind=question:app=omp:msg=T2s/\x07");
	assert_eq!(phone.outlined(), [false, true, false]);
	phone
		.app
		.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	assert_eq!(phone.outlined(), [false, true, false]);

	let turns =
		|phone: &PhoneHost, pane| phone.app.session.pane(pane).expect("a pane").signals.turns;
	let (before, outline) = (turns(&phone, phone.panes[1]), phone.panes[1]);
	phone.output(1, b"\x1b]7501;state=working:app=omp\x07\x1b]7501;state=done:app=omp\x07");
	assert_eq!(turns(&phone, outline), before + 1);
	assert!(phone.app.session.pane(away).is_some());
}

/// The touch client, `width` px wide, with one tab.
fn touch_client(width: f32) -> Tern {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(width, 896.0, 2.0);
	crate::view::phone::Script::Phone(None)
		.run(&mut app)
		.unwrap();
	play(&mut app);
	app
}

/// Puts a played program ([`feed`]) in place of the focused pane's shell and
/// returns the pane. The shell would echo the events Tern sends a surface's
/// program onto the surface's anchor row, which closes the surface.
fn play(app: &mut Tern) -> u64 {
	let pane = app.session.focus_id().expect("the tab's pane");
	app.stage.reclaim_terms(&mut app.session);
	app.session.pane_mut(pane).expect("the pane").term =
		Some(stencil_term::Terminal::remote(surface_screen(), Played, &stencil_term::Inbox::new()));
	pane
}

/// Pane `pane`'s program writes `bytes`.
fn feed(app: &mut Tern, pane: u64, bytes: &[u8]) {
	app.stage.reclaim_terms(&mut app.session);
	app.session
		.pane_mut(pane)
		.and_then(|p| p.term.as_mut())
		.expect("a terminal")
		.screen_mut()
		.feed(bytes);
}

/// The touch client, `width` px wide, its second tab's pane holding the chat
/// `bytes` draw, rested 2 s and then showing that tab for the first time: the
/// app on the frame that shows it, the pane, and that frame's time.
fn first_open(width: f32, bytes: &[u8]) -> (Tern, u64, f64) {
	let mut app = touch_client(width);
	app.session.new_tab();
	let pane = play(&mut app);
	feed(&mut app, pane, bytes);
	app.session.select_tab(0);
	app.render();
	let mut t = 0.0;
	for _ in 0..240 {
		t += 8.33;
		frame_at(&mut app, t);
	}
	assert!(app.stage.surfaces(pane).is_none_or(|v| v.is_empty()), "nothing mounts unopened");
	app.session.select_tab(1);
	app.render();
	t += 8.33;
	frame_at(&mut app, t);
	(app, pane, t)
}

/// The opacity `el` shows at: its own and its ancestors'.
fn opacity(ui: &stencil_ui::Document, el: NodeId) -> f32 {
	std::iter::once(el)
		.chain(ui.ancestors(el))
		.filter_map(|n| ui.node(n).style().computed.number(Property::Opacity))
		.product()
}

/// The golden omp chat, its surface left open (the recording ends closing
/// it), and its last frame's number.
fn open_chat() -> (Vec<u8>, u64) {
	let recording = std::fs::read_to_string("goldens/fixtures/omp-scrollback.jsonl").unwrap();
	let open = recording
		.lines()
		.filter(|line| !line.contains(r#""verb":"x""#))
		.collect::<Vec<_>>();
	let last = open
		.iter()
		.filter_map(|line| {
			serde_json::from_str::<serde_json::Value>(line).ok()?["body"]["s"].as_u64()
		})
		.max()
		.expect("a frame");
	(super::super::surface::recorded(&open.join("\n")), last)
}

/// The transcript's blocks in view, 896 px high: each one's text and opacity.
fn messages_in_view(app: &Tern) -> Vec<(String, f32)> {
	let ui = &app.ui;
	ui.query_all(".sf-main > [data-id]")
		.unwrap()
		.into_iter()
		.filter(|&el| {
			let r = ui.rect_now(el).raw();
			r.h > 0.0 && r.bottom() > 0.0 && r.y < 896.0
		})
		.map(|el| (ui.text_content(el), opacity(ui, el)))
		.collect()
}

/// A chat opened for the first time on a phone or a tablet shows the messages
/// in view on that very frame, none of them arriving.
#[test]
fn a_phone_shows_a_chat_at_once_as_it_first_opens() {
	let (bytes, _) = open_chat();
	for width in [414.0, 1024.0] {
		let (app, ..) = first_open(width, &bytes);
		let shown = messages_in_view(&app);
		for text in ["step 12", "Turn 12 done."] {
			assert!(shown.iter().any(|(t, _)| t.contains(text)), "{width}, {text}: {shown:?}");
		}
		assert!(shown.iter().all(|&(_, o)| o == 1.0), "{width}: messages arrive: {shown:?}");
	}
}

/// A message that comes a frame after a phone first opened its chat arrives
/// as any other, the ones before it staying as they were.
#[test]
fn a_message_right_after_a_chat_first_opens_still_arrives() {
	let (bytes, last) = open_chat();
	let (mut app, pane, t) = first_open(414.0, &bytes);
	let frame = serde_json::json!({"sf": "s:1", "s": last + 1, "ops": [
		["add", "late", "main", null, {"id": "late", "k": "col", "p": {"role": "omp.assistant"}, "c": [
			{"id": "late/t", "k": "md", "p": {"text": "A late reply."}},
		]}],
	]});
	feed(&mut app, pane, format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
	app.render();
	frame_at(&mut app, t + 8.33);
	let shown = messages_in_view(&app);
	let (late, before): (Vec<_>, Vec<_>) = shown
		.iter()
		.partition(|(text, _)| text.contains("A late reply."));
	assert!(matches!(late[..], [&(_, o)] if o < 1.0), "it arrives: {shown:?}");
	assert!(!before.is_empty() && before.iter().all(|&&(_, o)| o == 1.0), "{shown:?}");
}

/// A notice a chat raised before a phone first opened it is old news, also
/// when the transcript's lookahead only draws it some frames later.
#[test]
fn a_phone_first_opens_a_chat_without_its_old_notices() {
	let (bytes, _) = open_chat();
	let (mut app, _, mut t) = first_open(414.0, &bytes);
	for frame in 0..20 {
		deliver(&mut app);
		let ui = &app.ui;
		assert!(!ui.text_content(ui.root()).contains("Tool output expansion"), "frame {frame}");
		t += 8.33;
		frame_at(&mut app, t);
	}
}

/// The first `lines` messages of the golden omp chat: 4 open its surface and
/// add the welcome card, 12 its first prompt too.
fn chat_start(lines: usize) -> Vec<u8> {
	let recording = std::fs::read_to_string("goldens/fixtures/omp-scrollback.jsonl").unwrap();
	let start = recording.lines().take(lines).collect::<Vec<_>>();
	super::super::surface::recorded(&start.join("\n"))
}

/// The opacity the welcome's tip shows at.
fn tip_opacity(app: &Tern) -> f32 {
	let tips = app.ui.query_all("[data-role='omp.welcome.tip']").unwrap();
	opacity(&app.ui, *tips.first().expect("the welcome's tip"))
}

/// A chat that starts in the pane on screen, with a first prompt or without,
/// plays its opening: the welcome's tip fades in, stays to be read and fades
/// out.
#[test]
fn a_chat_started_in_sight_on_a_phone_shows_its_welcome_tip() {
	for (width, lines) in [(414.0, 4), (1024.0, 4), (414.0, 12)] {
		let mut app = touch_client(width);
		let pane = app.session.focus_id().expect("the tab's pane");
		app.render();
		let mut t = 8.33;
		frame_at(&mut app, t);
		feed(&mut app, pane, &chat_start(lines));
		app.render();
		let mut tip = Vec::new();
		for _ in 0..100 {
			t += 100.0;
			frame_at(&mut app, t);
			tip.push(tip_opacity(&app));
		}
		assert!(tip[0] < 0.1, "{width}: it fades in: {tip:?}");
		let read = tip.iter().filter(|&&o| o > 0.9).count();
		assert!(read > 40, "{width}: it stays some seconds: {tip:?}");
		assert!(tip[99] < 0.1, "{width}: it fades out: {tip:?}");
	}
}

/// A chat that started in a tab the user had left still shows its welcome tip
/// once the tab shows again, but not a notice it raised meanwhile.
#[test]
fn a_chat_started_in_a_tab_left_on_a_phone_shows_its_tip_without_its_old_notices() {
	let mut app = touch_client(414.0);
	app.session.new_tab();
	let pane = play(&mut app);
	app.render();
	frame_at(&mut app, 8.33);
	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, 16.66);
	let notice = serde_json::json!({"sf": "s:1", "s": 3, "ops": [
		["add", "old", "main", null, {"id": "old", "k": "toast", "p": {"text": "An old notice", "ttl": 60000}}],
	]});
	let mut bytes = chat_start(4);
	bytes.extend_from_slice(format!("\x1b_tsp;f;{notice}\x1b\\").as_bytes());
	feed(&mut app, pane, &bytes);
	app.session.select_tab(1);
	app.render();
	let mut t = 16.66;
	for frame in 0..30 {
		t += 100.0;
		frame_at(&mut app, t);
		deliver(&mut app);
		let ui = &app.ui;
		assert!(!ui.text_content(ui.root()).contains("An old notice"), "frame {frame}");
	}
	assert!(tip_opacity(&app) > 0.9, "3 s in, the tip can be read");
	let fresh = serde_json::json!({"sf": "s:1", "s": 4, "ops": [
		["add", "new", "main", null, {"id": "new", "k": "toast", "p": {"text": "A new notice", "ttl": 60000}}],
	]});
	feed(&mut app, pane, format!("\x1b_tsp;f;{fresh}\x1b\\").as_bytes());
	app.render();
	frame_at(&mut app, t + 8.33);
	deliver(&mut app);
	let ui = &app.ui;
	assert!(ui.text_content(ui.root()).contains("A new notice"), "a later notice shows");
}

/// Whether a notice saying `text` shows in the window.
fn notice_shows(app: &Tern, text: &str) -> bool {
	let ui = &app.ui;
	ui.query_all(".toast")
		.unwrap()
		.into_iter()
		.any(|el| ui.text_content(el).contains(text))
}

/// Frame `s` of surface `s1`, which adds notice `id` saying `text` to `main`.
fn notice(s: u64, id: &str, text: &str) -> Vec<u8> {
	let frame = serde_json::json!({"sf": "s1", "s": s, "ops": [
		["add", id, "main", null, {"id": id, "k": "toast", "p": {"text": text, "tone": "error"}}],
	]});
	format!("\x1b_tsp;f;{frame}\x1b\\").into_bytes()
}

/// A notice a program that is no chat raised in a tab never shown, on its
/// inline surface or on a page over the pane (a plugin's block), stays quiet
/// as a phone first opens the tab; one raised after that shows.
#[test]
fn a_phone_first_opens_any_surface_without_its_old_notices() {
	for (width, mode) in [(414.0, "inline"), (414.0, "screen"), (1024.0, "screen")] {
		let mut app = touch_client(width);
		app.session.new_tab();
		let pane = play(&mut app);
		app.session.select_tab(0);
		app.render();
		frame_at(&mut app, 8.33);
		let open = serde_json::json!({"id": "s1", "mode": mode});
		let frame = serde_json::json!({"sf": "s1", "s": 1, "ops": [
			["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
				{"id": "body", "k": "text", "p": {"text": "A plugin's view"}},
			]}],
		]});
		feed(&mut app, pane, format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		feed(&mut app, pane, &notice(2, "old", "An old notice"));
		app.session.select_tab(1);
		app.render();
		let mut t = 8.33;
		for frame in 0..10 {
			t += 8.33;
			frame_at(&mut app, t);
			deliver(&mut app);
			assert!(!notice_shows(&app, "An old notice"), "{width}, {mode}: frame {frame}");
		}
		let ui = &app.ui;
		assert!(ui.text_content(ui.root()).contains("A plugin's view"), "{width}, {mode}: it shows");
		feed(&mut app, pane, &notice(3, "new", "A new notice"));
		app.render();
		frame_at(&mut app, t + 8.33);
		assert!(notice_shows(&app, "A new notice"), "{width}, {mode}: a later notice shows");
	}
}

/// A notice that comes in one batch with a chat's earlier turns, to the pane
/// on show, is news: it shows, while the turns show settled. So whether the
/// program sent them (a chat resumed) or the screen the pane waited for held
/// them.
#[test]
fn a_notice_that_comes_with_a_chats_history_in_sight_on_a_phone_shows() {
	for (width, restored) in [(414.0, false), (414.0, true), (1024.0, false)] {
		let mut app = touch_client(width);
		let pane = app.session.focus_id().expect("the tab's pane");
		if restored {
			app.session.pane_mut(pane).expect("the pane").term = None;
		}
		app.render();
		frame_at(&mut app, 8.33);
		if restored {
			let saved = chat_screen(2).save();
			let screen = stencil_term::Screen::restore(&saved, surface_config()).expect("a snapshot");
			app.session.pane_mut(pane).expect("the pane").term =
				Some(stencil_term::Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
		} else {
			feed(&mut app, pane, &chat_surface(2));
		}
		feed(&mut app, pane, &notice(2, "live", "3 servers connected"));
		app.render();
		frame_at(&mut app, 16.66);
		let shown = messages_in_view(&app);
		assert!(shown.iter().any(|(text, _)| text.contains("Question 1")), "{width}: {shown:?}");
		assert!(shown.iter().all(|&(_, o)| o == 1.0), "{width}: messages arrive: {shown:?}");
		assert!(notice_shows(&app, "3 servers connected"), "{width}, restored: {restored}");
	}
}

/// A chat started elsewhere that comes with the screen the pane on show takes
/// from its daemon (a phone back online) shows at once, also while it holds
/// only its first prompt.
#[test]
fn a_chat_a_phone_catches_up_on_in_sight_shows_at_once() {
	let mut app = touch_client(414.0);
	let pane = app.session.focus_id().expect("the tab's pane");
	app.render();
	frame_at(&mut app, 8.33);
	feed(&mut app, pane, &chat_start(12));
	let term = &mut app.session.pane_mut(pane).expect("the pane").term;
	let saved = term.as_ref().expect("a terminal").screen().save();
	let screen = stencil_term::Screen::restore(&saved, surface_config()).expect("a snapshot");
	*term = Some(stencil_term::Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
	app.render();
	frame_at(&mut app, 16.66);
	let shown = messages_in_view(&app);
	assert!(shown.iter().any(|(text, _)| text.contains("step 0")), "{shown:?}");
	assert!(shown.iter().all(|&(_, o)| o == 1.0), "messages arrive: {shown:?}");
}

/// More messages in view than a frame's mount budget show at once too: the
/// first frame holds all of them, and only what is out of view fills in.
#[test]
fn a_phone_first_opens_a_dense_chat_with_every_message_in_view() {
	let (app, pane, _) = first_open(414.0, &chat_surface(60));
	let ui = &app.ui;
	let root = app.stage.pane_root(pane).expect("its view");
	assert!(!filling(ui, root), "the transcript waits unseen");
	let main = ui.query_all(".sf-main:not(.sf-hidden)").unwrap()[0];
	let (mounted, visible) = (ui.mounted_items(main), ui.visible_items(main));
	assert!(visible.len() > 12, "over the budget: {visible:?}");
	assert!(
		mounted.start <= visible.start && visible.end <= mounted.end,
		"{visible:?} of {mounted:?}"
	);
	assert!(mounted.len() < 240, "the rest fills in later: {mounted:?}");
	assert_eq!(opacity(ui, main), 1.0);
}

/// Opening a chat of long replies builds the few in view, not the screenful
/// of short ones their count would make before its own grid is measured.
#[test]
fn a_phone_first_opens_long_replies_building_only_those_in_view() {
	let text = "A line of a long reply that wraps on a phone.\n\n".repeat(30);
	let replies: Vec<_> = (0..40)
		.map(|i| {
			serde_json::json!({"id": format!("r{i}"), "k": "col", "p": {"role": "omp.assistant"}, "c": [
				{"id": format!("r{i}/t"), "k": "md", "p": {"text": text}},
			]})
		})
		.collect();
	let open = serde_json::json!({"id": "s1", "mode": "inline", "role": "omp.session"});
	let frame = serde_json::json!({"sf": "s1", "s": 1, "ops": [
		["add", "main", "s1", null, {"id": "main", "k": "col", "c": replies}],
	]});
	let bytes = format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\");
	let (app, ..) = first_open(414.0, bytes.as_bytes());
	let ui = &app.ui;
	let main = ui.query_all(".sf-main:not(.sf-hidden)").unwrap()[0];
	assert_eq!(ui.items_len(main), 40);
	let built = (0..40)
		.filter(|&i| ui.item_extent(main, i).epoch != 0)
		.count();
	assert!((1..=5).contains(&built), "built {built} for {:?} in view", ui.visible_items(main));
}

/// The daemon starts waking sleeping pane `id` of `app`.
fn wakes(app: &mut Tern, client: &Client, id: u64) {
	let native = crate::session::hosts::native(id);
	client.replay(wire::Reply::Waking { pane: native, instance: 1 });
	app.session.poll();
}

/// Waking pane `id` of `app` is back: its daemon sends its program's live
/// screen, the chat it showed asleep.
fn woke(app: &mut Tern, client: &Client, id: u64) {
	let mut live = surface_screen();
	live.seed_surfaces(2, &[]);
	live.feed(&chat_surface(10));
	woke_with(app, client, id, &live);
}

fn woke_with(app: &mut Tern, client: &Client, id: u64, live: &stencil_term::Screen) {
	client.replay(wire::Reply::Snapshot {
		pane:       crate::session::hosts::native(id),
		cols:       80,
		rows:       24,
		exited:     None,
		keep_open:  false,
		screen:     live.save().into(),
		instance:   1,
		restart_id: 0,
	});
	app.session.poll();
	app.render();
}

/// The circle in colour of the drain the grid of pane view `root` wears
/// now; `None` without one.
fn drained(app: &Tern, root: NodeId) -> Option<f32> {
	let grid = app
		.ui
		.query_all(".tv")
		.expect("a selector")
		.into_iter()
		.find(|&el| app.ui.ancestors(el).any(|a| a == root))
		.expect("its grid");
	match app
		.ui
		.node(grid)
		.style()
		.computed
		.get(stencil_ui::css::Property::Filter)
	{
		stencil_ui::css::Value::Filters(list) => match &list[..] {
			[stencil_ui::css::FilterFn::Registered { args, .. }] => match &args[..] {
				[stencil_ui::css::Value::Number(reveal)] => Some(*reveal),
				other => panic!("drain's args: {other:?}"),
			},
			[] => None,
			other => panic!("filters: {other:?}"),
		},
		_ => None,
	}
}

/// A sleeping pane drains to grey; woken, with what resumes named on its
/// card, a circle of it in colour grows from the middle; back, the circle
/// opens to the corners from where it stood.
#[test]
fn a_sleeping_pane_drains_to_grey_and_floods_back_as_it_wakes() {
	let Asleep { mut app, pane, client, .. } = asleep();
	frame_at(&mut app, 16.66);
	let root = app.stage.pane_root(pane).expect("its view");
	let has = |app: &Tern, class| app.ui.has_class(root, class);
	assert!(has(&app, "asleep") && !has(&app, "waking"), "asleep");
	assert_eq!(drained(&app, root), Some(0.0), "drained whole");
	wakes(&mut app, &client, pane);
	app.render();
	frame_at(&mut app, 33.33);
	assert!(has(&app, "waking") && !has(&app, "asleep"), "waking");
	frame_at(&mut app, 500.0);
	let early = drained(&app, root).expect("draining");
	assert!(early > 0.0, "growing: {early}");
	frame_at(&mut app, 2000.0);
	let grown = drained(&app, root).expect("draining");
	assert!(grown > early && grown < 0.7, "toward its hold: {grown}");
	woke(&mut app, &client, pane);
	frame_at(&mut app, 2016.66);
	assert!(!has(&app, "waking") && !has(&app, "asleep"), "awake");
	let opening = drained(&app, root).expect("opening");
	assert!(opening >= grown - 1e-3 && opening < 1.0, "opens from where it stood: {opening}");
	frame_at(&mut app, 2500.0);
	assert_eq!(drained(&app, root), None, "open");
}
/// Whether pane `id` wakes ([`Pane::waking`]).
fn waking(app: &Tern, id: u64) -> bool {
	app.session.pane(id).expect("the pane").waking
}

/// A sleeping pane on screen that wakes swaps its frozen transcript for
/// its program's live one in place: the transcript never empties to fill
/// in and fade back.
#[test]
fn a_woken_pane_keeps_its_transcript_on_screen() {
	let Asleep { mut app, pane, client, .. } = asleep();
	let mut t = 16.66;
	for _ in 0..30 {
		t += 8.33;
		frame_at(&mut app, t);
	}
	let root = app.stage.pane_root(pane).expect("its view");
	assert!(!filling(&app.ui, root), "asleep, the transcript shows");
	let blocks = |app: &Tern| {
		app.ui
			.query_all(".sf-main > [data-id]")
			.map_or(0, |els| els.len())
	};
	assert!(blocks(&app) > 0, "asleep, its blocks are mounted");
	wakes(&mut app, &client, pane);
	woke(&mut app, &client, pane);
	for n in 0..20 {
		t += 8.33;
		frame_at(&mut app, t);
		let p = app.session.pane(pane).expect("the pane");
		assert!(!p.hibernated, "the live screen installed");
		let root = app.stage.pane_root(pane).expect("its view");
		assert!(!filling(&app.ui, root), "frame {n} after the wake hid the transcript");
		assert!(blocks(&app) > 0, "frame {n} after the wake emptied the transcript");
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeChat {
	Adopt,
	Redraw,
	Renumber,
	FirstCopy,
	SecondCopy,
	Scrolled,
	Sleep,
	Long,
}

#[test]
fn wake_distinguishes_the_first_repeated_message() {
	wake_reading_chat(WakeChat::FirstCopy, false);
}

#[test]
fn wake_distinguishes_the_second_repeated_message() {
	wake_reading_chat(WakeChat::SecondCopy, false);
}

#[test]
fn wake_does_not_undo_a_scroll_before_the_reply_is_measured() {
	wake_reading_chat(WakeChat::Scrolled, false);
}

/// Unkeyed blocks take their position as id. A transient notice at the
/// start of the old chat is missing when the program rebuilds it.
fn numbered_chat(screen: &mut stencil_term::Screen, notice: bool) {
	screen.feed(&chat_surface(0));
	let ops = notice
		.then_some("Notice".to_owned())
		.into_iter()
		.chain((0..50).map(|i| format!("Message {}", if i == 17 { 16 } else { i })))
		.enumerate()
		.map(|(i, text)| {
			let id = format!("main/{i}");
			serde_json::json!(["add",id,"main",null,{"id":id,"k":"col","c":[
				{"id":format!("{id}/0"),"k":"text","p":{"text":text}}
			]}])
		})
		.collect::<Vec<_>>();
	let frame = serde_json::json!({"sf":"s1","s":2,"ops":ops});
	screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
}

fn long_chat(screen: &mut stencil_term::Screen) {
	screen.feed(&chat_surface(0));
	let text = (1..=150)
		.map(|n| format!("Line {n}"))
		.collect::<Vec<_>>()
		.join("\n\n");
	let frame = serde_json::json!({"sf":"s1","s":2,"ops":[
		["add","reply","main",null,{"id":"reply","k":"col","p":{"role":"omp.assistant"},"c":[
			{"id":"reply/t","k":"md","p":{"text":text}}
		]}]
	]});
	screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
}

fn wake_reading_chat(mode: WakeChat, follow: bool) {
	use stencil_termview::{Align, Target};

	let Asleep { mut app, pane, client, archive, .. } = asleep();
	app.ui.set_viewport(900.0, 400.0, 1.0);
	app.stage.reclaim_terms(&mut app.session);
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	let (_, cold) = term.screen().owning_anchor().unwrap();
	let chunks: Vec<_> = archive
		.header
		.chunks
		.iter()
		.map(|chunk| archive.decode_chunk(chunk.index).unwrap())
		.collect();
	// Start with the whole transcript in view's reach, without paging
	// away the message under test before we scroll to it.
	*term.screen_mut() = surface_screen();
	let numbered = matches!(mode, WakeChat::Renumber | WakeChat::FirstCopy | WakeChat::SecondCopy);
	let long = matches!(mode, WakeChat::Long | WakeChat::Scrolled);
	if numbered {
		numbered_chat(term.screen_mut(), true);
	} else if long {
		long_chat(term.screen_mut());
	} else {
		term.screen_mut().feed(&chat_surface(10));
	}
	if mode == WakeChat::Sleep {
		app.session.pane_mut(pane).unwrap().hibernated = false;
	} else {
		assert!(term.screen_mut().hibernate_live_surfaces());
	}
	app.render();
	// The original view can still have estimated paragraphs before the
	// one we read. The first replacement frame has to match it anyway.
	for i in 1..=12 {
		frame_at(&mut app, f64::from(i) * 50.0);
	}
	let message = match mode {
		WakeChat::Renumber => "main/12",
		WakeChat::FirstCopy => "main/17",
		WakeChat::SecondCopy => "main/18",
		WakeChat::Long | WakeChat::Scrolled => "reply",
		_ if follow => "w9.2",
		_ => "p4",
	};
	if !follow {
		app.stage.reclaim_terms(&mut app.session);
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		let surface = term.screen().surfaces().active_inline().unwrap();
		let view = app.stage.surfaces(pane).unwrap().editing(term).unwrap();
		let (top, h) = view.offset(&mut app.ui, surface, message).unwrap();
		let top = if long {
			let p = app.ui.query_all(".sf-md > .md > p").unwrap()[63];
			app.ui.offset_in(p, view.main_region())[1]
		} else {
			top
		};
		let handle = app.stage.grid_handle(pane).unwrap();
		handle.with_grid(&mut app.ui, |grid, ui| {
			grid.reveal(ui, term, Target::Block { key: cold, top: top + 5.0, h }, Align::Start);
		});
	}
	for i in 13..=18 {
		frame_at(&mut app, f64::from(i) * 50.0);
	}
	let position = |app: &Tern, key, frame: i32| {
		let grid = app.stage.grid(&app.ui, pane).unwrap();
		assert_eq!(grid.follows(), follow);
		let message = match mode {
			WakeChat::Renumber if key != cold => "main/11",
			WakeChat::FirstCopy if key != cold => "main/16",
			WakeChat::SecondCopy if key != cold => "main/17",
			_ => message,
		};
		let selector = format!(".sf-main:not(.sf-hidden) > [data-id='{message}']");
		let viewport = grid.block_view(key).unwrap();
		assert!(viewport.0 > 0.0, "frame {frame}: at the top, {viewport:?}");
		// A redraw also leaves the closed, frozen copy in history.
		let term = app.session.pane(pane).unwrap().term.as_ref().unwrap();
		let main = app
			.stage
			.surfaces(pane)
			.unwrap()
			.editing(term)
			.unwrap()
			.main_region();
		let el = app
			.ui
			.query_all(&selector)
			.unwrap()
			.into_iter()
			.find(|&el| app.ui.parent(el) == Some(main))
			.unwrap_or_else(|| panic!("frame {frame}: {message} missing from {viewport:?}"));
		if matches!(mode, WakeChat::FirstCopy | WakeChat::SecondCopy) {
			assert_eq!(app.ui.text_content(el), "Message 16");
		}
		let el = if long {
			app.ui
				.query_all(".sf-md > .md > p")
				.unwrap()
				.into_iter()
				.filter(|&p| app.ui.ancestors(p).any(|n| n == el))
				.nth(63)
				.unwrap()
		} else {
			el
		};
		app.ui.rect_now(el).raw().y - app.ui.rect_now(grid.root()).raw().y
	};
	let before = position(&app, cold, -1);
	assert!((-30.0..400.0).contains(&before), "asleep, {message} at {before}");
	if mode != WakeChat::Sleep {
		wakes(&mut app, &client, pane);
	}
	let mut live = surface_screen();
	if mode != WakeChat::Sleep {
		live.seed_surfaces(cold.get() + 1, &[]);
	}
	live.load_hibernated_surface(&archive.header, &chunks);
	if long {
		long_chat(&mut live);
	} else if numbered {
		numbered_chat(&mut live, false);
	} else if mode == WakeChat::Adopt {
		live.feed(b"\x1b_tsp;o;{\"id\":\"s1\",\"adopt\":true,\"chat\":true}\x1b\\");
		// Adoption keeps main, but the program draws its dock again.
		live.feed(b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[[\"add\",\"dock\",\"s1\",null,{\"id\":\"dock\",\"k\":\"col\",\"c\":[{\"id\":\"composer\",\"k\":\"col\",\"p\":{\"composerPart\":\"composer\"},\"c\":[{\"id\":\"ed\",\"k\":\"editor\",\"p\":{\"text\":\"\"}}]}]}],[\"focus\",\"ed\"]]}\x1b\\");
	} else if mode == WakeChat::Redraw {
		// New replies below the reader must not move the message they held.
		live.feed(&chat_surface(if follow { 10 } else { 12 }));
	}
	let key = live.owning_anchor().unwrap().1;
	if mode == WakeChat::Sleep {
		app.stage.reclaim_terms(&mut app.session);
		let owner = app.session.pane_mut(pane).unwrap();
		owner.hibernated = true;
		*owner.term.as_mut().unwrap().screen_mut() = live;
		app.render();
	} else {
		assert_ne!(key, cold);
		woke_with(&mut app, &client, pane, &live);
	}
	if mode == WakeChat::Scrolled {
		// The replacement has an estimated height but its reply has not
		// yet been fitted. A user scroll must beat the pending correction.
		app.ui.update(925.0);
		app.stage.reclaim_terms(&mut app.session);
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		let handle = app.stage.grid_handle(pane).unwrap();
		handle.with_grid(&mut app.ui, |grid, ui| {
			grid.draw(ui, term);
			assert!(grid.block_view(key).unwrap().0 > 0.0);
			grid.scroll_by(ui, term, i32::MAX);
			assert!(!grid.follows());
			assert_eq!(grid.block_view(key).unwrap().0, 0.0);
		});
	}
	for i in 0..12 {
		frame_at(&mut app, 950.0 + f64::from(i) * 16.0);
		if mode == WakeChat::Scrolled {
			let grid = app.stage.grid(&app.ui, pane).unwrap();
			assert_eq!(grid.block_view(key).unwrap().0, 0.0, "frame {i} undid the scroll");
			continue;
		}
		let after = position(&app, key, i);
		if follow {
			assert!((200.0..400.0).contains(&after), "frame {i}: last reply at {after}");
		} else {
			assert!(
				(before - after).abs() < 1.0,
				"frame {i}: {message} moved from {before} to {after}"
			);
		}
	}
}

#[test]
fn hibernating_keeps_the_message_read_in_a_live_chat() {
	wake_reading_chat(WakeChat::Sleep, false);
}

#[test]
fn wake_keeps_the_paragraph_read_in_a_long_markdown_reply() {
	wake_reading_chat(WakeChat::Long, false);
}

#[test]
fn wake_keeps_the_message_read_in_an_adopted_chat() {
	wake_reading_chat(WakeChat::Adopt, false);
}

#[test]
fn wake_keeps_the_message_read_in_a_redrawn_chat() {
	wake_reading_chat(WakeChat::Redraw, false);
}

#[test]
fn wake_keeps_the_message_when_a_missing_notice_renumbers_blocks() {
	wake_reading_chat(WakeChat::Renumber, false);
}

#[test]
fn wake_shows_the_tail_on_every_frame_when_following() {
	wake_reading_chat(WakeChat::Redraw, true);
	wake_reading_chat(WakeChat::Adopt, true);
}

/// A sleeping pane out of sight lets its terminal go and is never warmed
/// up; back in sight its tail and dock are rebuilt from what its daemon
/// showed, and a new size reflows it here without waking it.
#[test]
fn a_hibernated_pane_evicts_off_tab_skips_warming_and_reflows_without_waking() {
	let Asleep { mut app, pane, other, .. } = asleep();
	assert!(app.session.pane(pane).is_some_and(|p| p.term.is_some()), "shown, it is rebuilt");

	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	assert_eq!(app.session.focus_id(), Some(other));
	let t = outlast(&mut app, 16.66);
	let p = app.session.pane(pane).expect("the pane");
	assert!(p.hibernated, "it sleeps on");
	assert!(p.term.is_none(), "out of sight, its terminal is evicted");
	assert!(app.stage.surfaces(pane).is_none_or(|v| v.is_empty()), "and its views");
	assert_ne!(cold(&app), Some(pane), "a sleeping pane is never warmed up");

	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, t + 8.33);
	deliver(&mut app);
	let p = app.session.pane(pane).expect("the pane");
	assert!(!p.waking, "coming into sight does not wake it");
	let term = p.term.as_ref().expect("back in sight, its tail is rebuilt");
	assert_eq!(
		term
			.screen()
			.surfaces()
			.iter()
			.filter(|s| s.id() == "s1")
			.count(),
		1
	);
	let doc = term
		.screen()
		.surfaces()
		.hibernated()
		.expect("its frozen surface")
		.doc();
	assert!(doc.get("dock").is_some(), "its dock is back");
	assert!(doc.get("main").is_some(), "its transcript is back");
	assert!(app.stage.surfaces(pane).is_some_and(|v| !v.is_empty()), "its surface is mounted");
	let cols = term.screen().cols();

	app.ui.set_viewport(760.0, 600.0, 1.0);
	app.render();
	frame_at(&mut app, t + 16.66);
	frame_at(&mut app, t + 25.0);
	let p = app.session.pane(pane).expect("the pane");
	assert!(p.hibernated && !p.waking, "a resize never wakes it");
	let reflowed = p.term.as_ref().expect("its terminal").screen().cols();
	assert!(reflowed < cols, "it reflowed here to the narrower stage: {cols} -> {reflowed}");
}

/// The actual text drawn by the sleeping editor.
fn draft(app: &Tern, id: u64) -> Option<&str> {
	let term = app.session.pane(id)?.term.as_ref()?;
	Some(
		term
			.screen()
			.surfaces()
			.hibernated()?
			.doc()
			.get("ed")?
			.text(),
	)
}

/// Typing into a sleeping pane's composer edits its draft here at once.
/// Without Wake on type the pane sleeps on while drafting and Return
/// wakes it to send; with it the first keystroke wakes it.
#[test]
fn typing_in_a_hibernated_composer_updates_locally_and_respects_wake_on_type() {
	use super::super::composer;

	let Asleep { mut app, pane, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	assert_eq!(composer::focused_grid(&app), Some(pane), "its composer has the keys");
	assert!(composer::insert(&mut app, "hello"), "the composer takes the text");
	assert_eq!(draft(&app, pane), Some("hello"), "the draft is edited here");
	assert!(!waking(&app, pane), "drafting does not wake it");
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	let p = app.session.pane(pane).expect("the pane");
	assert_eq!(draft(&app, pane), Some(""), "the next key starts a new message");
	assert!(p.waking, "Return wakes it");

	let Asleep { mut app, pane, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = true;
	assert!(composer::insert(&mut app, "x"), "the composer takes the text");
	assert_eq!(draft(&app, pane), Some("x"), "the draft is edited here");
	assert!(waking(&app, pane), "the first keystroke wakes it");
}

#[test]
fn a_whitespace_return_keeps_the_acp_draft_editable_while_waking() {
	use super::super::composer;

	let Asleep { mut app, pane, .. } = asleep_with_surface("acp");
	app.session.settings.hibernate.wake_on_type = false;
	assert!(composer::insert(&mut app, " \u{2003}"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	assert!(waking(&app, pane));
	assert!(composer::insert(&mut app, "next"));
	assert_eq!(draft(&app, pane), Some(" \u{2003}next"));
	let held = app.session.pane_mut(pane).unwrap().wake_queue().take();
	assert!(matches!(&held[..], [crate::session::WakeInput::Draft { text, submit: false, .. }]
		if text == " \u{2003}next"));
}

/// Flipping away from a sleeping pane and back keeps its transcript mounted,
/// each visit counting its time out of sight anew.
#[test]
fn a_hibernated_pane_shown_again_soon_keeps_its_views() {
	let Asleep { mut app, pane, .. } = asleep();
	let transcript = |app: &Tern| {
		app.ui
			.query_all(".sf-main > [data-id]")
			.expect("a valid selector")
	};
	let mounted = transcript(&app);
	assert!(!mounted.is_empty(), "shown, its transcript is mounted");
	let mut t = 16.66;
	for _ in 0..3 {
		app.session.select_tab(1);
		app.render();
		frame_at(&mut app, t);
		t += LINGER_MS / 2.0;
		frame_at(&mut app, t);
		app.session.select_tab(0);
		app.render();
		t += 8.33;
		frame_at(&mut app, t);
		assert_eq!(transcript(&app), mounted, "the same elements");
	}
	outlast(&mut app, t);
	assert!(app.session.pane(pane).is_some_and(|p| p.term.is_some()), "in sight, it stays");
	assert_eq!(transcript(&app), mounted);
}

#[test]
fn sleeping_draft_survives_eviction_and_a_failed_return_is_editable_again() {
	use super::super::composer;
	let Asleep { mut app, pane, client, archive, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	assert!(composer::insert(&mut app, "résumé"));
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	let t = outlast(&mut app, 16.66);
	assert!(app.session.pane(pane).unwrap().term.is_none());
	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, t + 8.33);
	deliver(&mut app);
	assert_eq!(draft(&app, pane), Some("résumé"));
	assert!(composer::insert(&mut app, "!"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	assert!(composer::insert(&mut app, "second"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	assert!(composer::insert(&mut app, "draft"));
	let snapshot = held(&app, pane).snapshot;
	resend(&mut app, &client, pane, &archive, snapshot, Some("offline".into()));
	app.render();
	frame_at(&mut app, t + 16.66);
	assert_eq!(draft(&app, pane), Some("résumé!\nsecond\ndraft"));
	assert!(composer::insert(&mut app, "?"));
	assert_eq!(draft(&app, pane), Some("résumé!\nsecond\ndraft?"));
	assert!(!waking(&app, pane));
}

/// What the window keeps of sleeping pane `pane`.
fn held(app: &Tern, pane: u64) -> &HibernatedMeta {
	let pane = app.session.pane(pane).expect("the pane");
	pane.hibernate_meta.as_ref().expect("it sleeps")
}

/// Its daemon shows sleeping pane `pane` as the window already holds it, as
/// archive `snapshot`.
fn resend(
	app: &mut Tern,
	client: &Client,
	pane: u64,
	archive: &stencil_term::FrozenSurfaceArchive,
	snapshot: u64,
	wake_error: Option<String>,
) {
	let meta = held(app, pane);
	client.replay(wire::Reply::Hibernated {
		pane: crate::session::hosts::native(pane),
		snapshot,
		title: meta.title.clone(),
		cwd: meta.cwd.clone(),
		cols: meta.cols,
		rows: meta.rows,
		omp_session_file: None,
		keep_awake: false,
		header: meta.header.clone(),
		tail_screen: meta.tail_screen.clone(),
		tail_chunks: archive.header.chunks.len() as u32,
		loaded_chunks: meta.loaded.clone(),
		wake_error,
		instance: 1,
		history_lines: 0,
	});
	app.session.poll();
}

/// Back in sight after its eviction, a sleeping pane is rebuilt from what
/// the window kept; its daemon then answers the sync that eviction asked
/// for. The same archive leaves the mounted transcript alone, another one
/// replaces it.
#[test]
fn a_returning_hibernated_pane_is_rebuilt_once_for_the_same_archive() {
	let Asleep { mut app, pane, client, archive, .. } = asleep();
	let transcript = |app: &Tern| {
		app.ui
			.query_all(".sf-main > [data-id]")
			.expect("a valid selector")
	};
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	let t = outlast(&mut app, 16.66);
	assert!(app.session.pane(pane).unwrap().term.is_none());
	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, t + 8.33);
	deliver(&mut app);
	let mounted = transcript(&app);
	assert!(!mounted.is_empty(), "back in sight, its transcript is mounted");

	let snapshot = held(&app, pane).snapshot;
	resend(&mut app, &client, pane, &archive, snapshot, None);
	app.render();
	frame_at(&mut app, t + 16.66);
	deliver(&mut app);
	assert_eq!(transcript(&app), mounted, "the same archive keeps its elements");

	resend(&mut app, &client, pane, &archive, snapshot + 1, None);
	app.render();
	frame_at(&mut app, t + 25.0);
	deliver(&mut app);
	let replaced = transcript(&app);
	assert!(!replaced.is_empty(), "the new archive's transcript is mounted");
	assert!(replaced.iter().all(|el| !mounted.contains(el)), "another archive replaces them");
}

/// The replacement's first screen confirms an atomic restart.
pub(in crate::view) fn confirm_restart(app: &mut Tern, client: &Client, id: u64) {
	let restart_id = app.session.pane(id).and_then(|p| p.restart_id).unwrap_or(0);
	client.replay(wire::Reply::Snapshot {
		pane: crate::session::hosts::native(id),
		cols: 80,
		rows: 24,
		exited: None,
		keep_open: false,
		screen: stencil_term::Screen::new(80, 24).save().into(),
		instance: 1,
		restart_id,
	});
	app.session.poll();
}

#[test]
fn failed_atomic_restart_keeps_the_original_mirror_and_its_editable_draft() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	assert!(composer::insert(&mut app, "unsaved"));
	app.session.restart(pane);
	client.replay(wire::Reply::Failed {
		pane:       crate::session::hosts::native(pane),
		error:      "cannot start".to_owned(),
		terminal:   false,
		restart_id: app
			.session
			.pane(pane)
			.and_then(|p| p.restart_id)
			.unwrap_or(0),
	});
	app.session.poll();
	assert_eq!(draft(&app, pane), Some("unsaved"));
	assert!(app.session.pane(pane).unwrap().error.is_none());
	assert!(composer::insert(&mut app, "!"));
	assert_eq!(draft(&app, pane), Some("unsaved!"));
}

#[test]
fn failed_wake_recovers_forwarded_paste_and_return_as_editable_text() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	assert!(composer::insert(&mut app, "before "));
	app.paste_into(pane, "paste", Vec::new());
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term.write(b"\rnext");
	client.replay(wire::Reply::SleepAnswer {
		id:    0,
		pane:  crate::session::hosts::native(pane),
		error: Some("offline".into()),
		input: false,
	});
	app.session.poll();
	app.render();
	frame_at(&mut app, 16.66);
	assert_eq!(draft(&app, pane), Some("before paste\nnext"));
	assert!(composer::insert(&mut app, "!"));
	assert_eq!(draft(&app, pane), Some("before paste\nnext!"));
	let retries = app
		.session
		.pane(pane)
		.unwrap()
		.wake_input
		.as_ref()
		.unwrap()
		.take();
	assert!(matches!(&retries[..], [crate::session::WakeInput::Draft { text, submit: false, .. }]
		if text == "before paste\nnext!"));
}

#[test]
fn restart_retires_the_frozen_screen_and_input_even_after_switching_tabs() {
	let Asleep { mut app, pane, client, .. } = asleep();
	assert!(super::super::composer::insert(&mut app, "abandoned"));
	app.session.restart(pane);
	confirm_restart(&mut app, &client, pane);
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	let p = app.session.pane(pane).unwrap();
	assert!(!p.hibernated && !p.waking && p.hibernate_meta.is_none());
	assert!(p.wake_input.is_none());
	assert!(
		p.term
			.as_ref()
			.is_some_and(|term| term.screen().surfaces().hibernated().is_none())
	);
}

#[test]
fn off_tab_agent_prompt_requests_wake_and_only_the_daemon_confirms_a_pin() {
	let Asleep { mut app, pane, client, .. } = asleep();
	client.replay(wire::Reply::SleepState {
		pane:       crate::session::hosts::native(pane),
		can_sleep:  true,
		keep_awake: false,
	});
	app.session.poll();
	app.session.set_keep_awake(pane, true);
	assert!(!app.session.pane(pane).unwrap().keep_awake);
	client.replay(wire::Reply::SleepState {
		pane:       crate::session::hosts::native(pane),
		can_sleep:  true,
		keep_awake: true,
	});
	app.session.poll();
	assert!(app.session.pane(pane).unwrap().keep_awake);
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	outlast(&mut app, 16.66);
	assert!(app.session.pane(pane).unwrap().term.is_none());
	crate::plugins::ops::agents::ask(&mut app, pane, "review", true).unwrap();
	assert!(waking(&app, pane));
	client.replay(wire::Reply::SleepAnswer {
		id:    0,
		pane:  crate::session::hosts::native(pane),
		error: Some("offline".into()),
		input: false,
	});
	app.session.poll();
	let agent = &app.session.pane(pane).unwrap().agent;
	assert_eq!(agent.error.as_deref(), Some("offline"));
	assert!(!agent.pending && !agent.carly_turn && agent.prompt.is_none());
	crate::plugins::ops::agents::submit(&mut app, pane, "try again").unwrap();
	assert!(waking(&app, pane));
	let agent = &app.session.pane(pane).unwrap().agent;
	assert_eq!(agent.prompt.as_ref().map(|p| p.text()), Some("try again"));
	assert!(agent.error.is_none());
}

#[test]
fn sleeping_focus_reports_stay_local() {
	let Asleep { mut app, pane, .. } = asleep();
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	assert!(!term.focus(false));
	assert!(!term.focus(true));
}

/// A program whose received keys, pastes and surface events are observable.
fn capture_terminal(
	screen: stencil_term::Screen,
) -> (stencil_term::Terminal, flume::Receiver<Vec<u8>>) {
	struct Input(flume::Sender<Vec<u8>>);
	impl stencil_term::Link for Input {
		fn write(&mut self, bytes: &[u8]) {
			self.0.send(bytes.to_vec()).unwrap();
		}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
			self.write(text.as_bytes());
		}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	let (tx, rx) = flume::unbounded();
	let mut term = stencil_term::Terminal::remote(screen, Input(tx), &stencil_term::Inbox::new());
	term.respond(|_| {});
	rx.drain().for_each(drop);
	(term, rx)
}

/// A chat that hands its pane to a sign-in closes its surface, then adopts
/// it over a new connection, counting its frames from 1 again. The window
/// acknowledges those it draws although it drew as many before: left
/// waiting, the chat would hold back its next frame (an approval, say) until
/// the pane was hidden (#167).
#[test]
fn a_shown_chat_that_adopts_its_surface_keeps_its_frame_credits() {
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let (term, rx) = capture_terminal(chat_screen(1));
	app.session.pane_mut(pane).unwrap().term = Some(term);
	let mut t = 0.0;
	let mut draw = |app: &mut Tern, bytes: &[u8]| -> Vec<u64> {
		app.stage.reclaim_terms(&mut app.session);
		app.session
			.pane_mut(pane)
			.and_then(|p| p.term.as_mut())
			.expect("a terminal")
			.screen_mut()
			.feed(bytes);
		app.render();
		t += 100.0;
		frame_at(app, t);
		let written: Vec<u8> = rx.drain().flatten().collect();
		captured_events(&written)
			.into_iter()
			.filter(|event| event["ev"] == "ack")
			.filter_map(|event| event["s"].as_u64())
			.collect()
	};
	let frame = |seq: u64| {
		let ops = serde_json::json!([["set", "main", {"gap": if seq == 1 { "sm" } else { "md" }}]]);
		let frame = serde_json::json!({"sf": "s1", "s": seq, "ops": ops});
		format!("\x1b_tsp;f;{frame}\x1b\\")
	};
	assert_eq!(draw(&mut app, b""), [1]);
	assert_eq!(draw(&mut app, frame(2).as_bytes()), [2]);

	let close = serde_json::json!({"id": "s1", "keep": true});
	let adopt = serde_json::json!({"id": "s1", "adopt": true, "chat": true});
	let again = format!("\x1b_tsp;x;{close}\x1b\\\x1b_tsp;o;{adopt}\x1b\\{}{}", frame(1), frame(2));
	assert_eq!(draw(&mut app, again.as_bytes()), [2], "as many frames as before");
	assert_eq!(draw(&mut app, frame(3).as_bytes()), [3]);
	assert!(draw(&mut app, b"").is_empty(), "each is acknowledged once");
}

/// A link that is lost while its flag is set.
struct Lossy(flume::Sender<Vec<u8>>, Arc<AtomicBool>);

impl stencil_term::Link for Lossy {
	fn write(&mut self, bytes: &[u8]) {
		self.0.send(bytes.to_vec()).unwrap();
	}

	fn holds_input(&self) -> bool {
		self.1.load(Ordering::Relaxed)
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// Text typed just before its tab was left, which the program had not shown
/// as the link was lost, survives a memory warning.
#[test]
fn typing_on_its_way_from_a_hidden_chat_outlives_a_lost_link_and_a_memory_warning() {
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let (tx, _rx) = flume::unbounded();
	let lost = Arc::new(AtomicBool::new(false));
	app.session.pane_mut(pane).unwrap().term = Some(stencil_term::Terminal::remote(
		editing_chat(1),
		Lossy(tx, Arc::clone(&lost)),
		&stencil_term::Inbox::new(),
	));
	app.render();
	frame_at(&mut app, 0.0);
	deliver(&mut app);
	focus_grid(&mut app);
	app.stage.lend_terms(&mut app.session);
	app.ui
		.handle_input(InputEvent::Text(String::from("half a thought")));
	app.stage.reclaim_terms(&mut app.session);
	deliver(&mut app);

	app.session.new_tab();
	app.render();
	frame_at(&mut app, 8.33);
	lost.store(true, Ordering::Relaxed);
	app.render();
	frame_at(&mut app, 16.67);
	app.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	let kept = app
		.stage
		.surfaces(pane)
		.is_some_and(super::super::surface::Views::holds_input);
	assert!(kept, "the typing is a draft for the link to be back");
}

/// Send pressed while the link to a remote chat is lost reaches the agent
/// once, when the link is back; a confirmation pressed meanwhile never does.
#[test]
fn send_pressed_while_the_link_is_lost_goes_once_when_it_is_back() {
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let mut screen = chat_screen(1);
	let frame = serde_json::json!({"sf": "s1", "s": 2, "ops": [
		["set", "ed", {"text": "hello"}],
		["add", "send", "composer", null, {"id": "send", "k": "kbd", "p": {
			"role": "omp.composer.send", "keys": ["enter"], "actions": {"click": "send"},
		}}],
		["add", "allow", "dock", null, {"id": "allow", "k": "button", "p": {
			"role": "test.allow", "text": "Allow", "actions": {"click": "allow"},
		}}],
	]});
	screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
	let (tx, rx) = flume::unbounded();
	let lost = Arc::new(AtomicBool::new(false));
	app.session.pane_mut(pane).unwrap().term = Some(stencil_term::Terminal::remote(
		screen,
		Lossy(tx, Arc::clone(&lost)),
		&stencil_term::Inbox::new(),
	));
	app.render();
	frame_at(&mut app, 0.0);
	deliver(&mut app);
	let actions = || {
		let bytes: Vec<u8> = rx.drain().flatten().collect();
		captured_events(&bytes)
			.into_iter()
			.filter(|event| event["ev"] == "action")
			.map(|event| event["id"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>()
	};
	assert!(actions().is_empty());

	lost.store(true, Ordering::Relaxed);
	let mut t = 100.0;
	for role in ["omp.composer.send", "test.allow", "omp.composer.send"] {
		let node = app.ui.query_all(&format!("[data-role='{role}']")).unwrap()[0];
		assert!(app.ui.click(node));
		app.stage.reclaim_terms(&mut app.session);
		deliver(&mut app);
		app.render();
		frame_at(&mut app, t);
		t += 100.0;
	}
	assert!(actions().is_empty(), "nothing goes while the link is lost");

	// Nor does it go missing with the pane out of sight and memory short.
	app.session.new_tab();
	app.render();
	frame_at(&mut app, t);
	app.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
	app.session.select_tab(0);
	app.render();
	frame_at(&mut app, t + 50.0);
	deliver(&mut app);
	t += 100.0;
	assert!(actions().is_empty(), "the link is still lost");

	lost.store(false, Ordering::Relaxed);
	for _ in 0..2 {
		app.render();
		frame_at(&mut app, t);
		t += 100.0;
	}
	assert_eq!(actions(), ["send"]);
}

fn captured_events(bytes: &[u8]) -> Vec<serde_json::Value> {
	std::str::from_utf8(bytes)
		.unwrap()
		.split("\x1b_tsp;e;")
		.skip(1)
		.map(|s| serde_json::from_str(s.split_once("\x1b\\").unwrap().0).unwrap())
		.collect()
}

#[test]
fn a_failed_plugin_restart_does_not_leave_an_interactive_looking_mirror() {
	let Asleep { mut app, other, client, .. } = asleep();
	let block = app.session.pane_mut(other).unwrap();
	block.plugin = Some(crate::session::PluginPane {
		kind:       String::from("hello.counter"),
		args:       Vec::new(),
		title:      String::from("Counter"),
		icon:       String::from("puzzle"),
		fullscreen: false,
	});
	let (term, _rx) = capture_terminal(stencil_term::Screen::new(80, 24));
	block.term = Some(term);
	app.session.restart(other);
	client.replay(wire::Reply::Failed {
		pane:       crate::session::hosts::native(other),
		error:      String::from("plugin unavailable"),
		terminal:   true,
		restart_id: app
			.session
			.pane(other)
			.and_then(|p| p.restart_id)
			.unwrap_or(0),
	});
	app.session.poll();
	let block = app.session.pane(other).unwrap();
	assert!(block.term.is_none() && block.ended.is_none());
	assert_eq!(block.error.as_deref(), Some("plugin unavailable"));
}

/// The replacement announces its actual session independently of its composer
/// id.
fn replacement_chat(file: &str) -> stencil_term::Screen {
	let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
		surfaces: true,
		..stencil_term::Config::default()
	});
	open_replacement_chat(&mut screen, file);
	screen
}

fn open_replacement_chat(screen: &mut stencil_term::Screen, file: &str) {
	use stencil_encoding::base64::{Engine as _, STANDARD};
	screen.feed(
		format!("\x1b]1337;SetUserVar=omp_session_file={}\x07", STANDARD.encode(file.as_bytes()))
			.as_bytes(),
	);
	screen.feed(b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"omp\",\"features\":[\"edit\",\"send\",\"undo\"]}\x1b\\");
	screen.feed(&chat_surface(1));
	screen.feed(
		b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"ed\",{\"sendable\":true}]]}\x1b\\",
	);
}

/// Makes sleeping pane `pane` an omp chat resuming `original.jsonl`, whose
/// path it returns.
fn omp_chat(app: &mut Tern, pane: u64) -> String {
	let file = std::env::temp_dir()
		.join("original.jsonl")
		.to_string_lossy()
		.into_owned();
	let owner = app.session.pane_mut(pane).unwrap();
	owner.agent.command = Some(format!("omp --resume {file}"));
	owner.hibernate_meta.as_mut().unwrap().omp_session_file = Some(file.clone());
	file
}

#[test]
fn restart_drafts_are_never_delivered_to_an_unrelated_chat() {
	use super::super::{composer, draft as editor};
	for shell in [true, false] {
		let Asleep { mut app, pane, client, .. } = asleep();
		omp_chat(&mut app, pane);
		if shell {
			// The chat was entered as a command, not an agent block.
			app.session.pane_mut(pane).unwrap().agent.command = None;
		}
		app.session.restart(pane);
		assert!(composer::insert(&mut app, "private prompt"));
		assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
		confirm_restart(&mut app, &client, pane);
		if shell {
			assert_eq!(app.session.pane(pane).unwrap().unsent.as_deref(), Some("private prompt"));
		}
		let other = std::env::temp_dir().join("unrelated.jsonl");
		let (term, rx) = capture_terminal(replacement_chat(&other.to_string_lossy()));
		app.session.pane_mut(pane).unwrap().install_mirror(term);
		app.session.poll();
		app.render();
		frame_at(&mut app, 16.66);
		deliver(&mut app);
		assert_eq!(editor::state(&mut app)["text"], "private prompt");
		assert!(editor::close(&mut app));
		assert!(editor::open(&mut app, pane));
		assert_eq!(editor::state(&mut app)["text"], "private prompt");
		assert!(editor::close(&mut app));
		let bytes: Vec<u8> = rx.drain().flatten().collect();
		assert!(
			!captured_events(&bytes)
				.iter()
				.any(|e| e["ev"] == "edit" || e["ev"] == "send")
		);
		assert!(!String::from_utf8_lossy(&bytes).contains("private prompt"));
	}
}

#[test]
fn failed_agent_startup_releases_the_terminal_and_recovers_held_typing() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	omp_chat(&mut app, pane);
	app.session.restart(pane);
	assert!(composer::insert(&mut app, "waiting"));
	confirm_restart(&mut app, &client, pane);
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term.write(b" for startup");
	// A shell reporting its prompt again is definitive; a diagnostic alone
	// isn't.
	term
		.screen_mut()
		.feed(b"startup failed\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
	app.session.poll();
	let p = app.session.pane(pane).unwrap();
	assert!(!p.term.as_ref().unwrap().deferring_input());
	assert_eq!(p.unsent.as_deref(), Some("waiting for startup"));
}

#[test]
fn terminal_only_startup_recovers_input_at_the_deadline() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	omp_chat(&mut app, pane);
	app.session.restart(pane);
	assert!(composer::insert(&mut app, "waiting"));
	confirm_restart(&mut app, &client, pane);
	let p = app.session.pane_mut(pane).unwrap();
	let term = p.term.as_mut().unwrap();
	term.write(b" for startup");
	term.screen_mut().feed(b"\x1b[?2026hterminal\x1b[?2026l");
	app.session.poll();
	let p = app.session.pane_mut(pane).unwrap();
	p.watch_startup(1_000.0);
	assert!(!p.expire_startup(999.0));
	assert!(p.term.as_ref().unwrap().deferring_input());
	assert!(p.expire_startup(1_000.0));
	assert!(!p.term.as_ref().unwrap().deferring_input());
	assert_eq!(p.unsent.as_deref(), Some("waiting for startup"));
}

#[test]
fn a_startup_deadline_that_passes_during_a_failed_restart_is_armed_again() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	omp_chat(&mut app, pane);
	app.session.restart(pane);
	assert!(composer::insert(&mut app, "waiting"));
	confirm_restart(&mut app, &client, pane);
	let p = app.session.pane_mut(pane).unwrap();
	p.term.as_mut().unwrap().screen_mut().feed(b"terminal");
	app.session.poll();
	assert!(app.session.pane_mut(pane).unwrap().watch_startup(1_000.0));

	// The deadline passes while a second restart is pending, then that
	// restart fails: the surviving program gets a fresh wait, not none.
	app.session.restart(pane);
	assert!(!app.session.pane_mut(pane).unwrap().expire_startup(1_000.0));
	client.replay(wire::Reply::Failed {
		pane:       crate::session::hosts::native(pane),
		error:      "cannot start".to_owned(),
		terminal:   false,
		restart_id: app
			.session
			.pane(pane)
			.and_then(|p| p.restart_id)
			.unwrap_or(0),
	});
	app.session.poll();
	let p = app.session.pane_mut(pane).unwrap();
	assert!(p.watch_startup(2_000.0));
	assert!(p.expire_startup(2_000.0));
	assert_eq!(p.unsent.as_deref(), Some("waiting"));
}

#[test]
fn launcher_banner_before_the_same_chat_keeps_the_prompt_and_later_input_in_order() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let original = omp_chat(&mut app, pane);
	app.session.restart(pane);
	assert!(composer::insert(&mut app, "first message"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	confirm_restart(&mut app, &client, pane);

	let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
		surfaces: true,
		..stencil_term::Config::default()
	});
	let (mut term, rx) = capture_terminal(screen);
	term
		.screen_mut()
		.feed(b"Launcher: checking for updates...\r\n");
	app.session.pane_mut(pane).unwrap().install_mirror(term);
	app.session.poll();
	let p = app.session.pane_mut(pane).unwrap();
	assert!(p.unsent.is_none());
	p.term.as_mut().unwrap().write(b"second-");
	app.session.paste_into(pane, "message", Vec::new());
	let before: Vec<u8> = rx.drain().flatten().collect();
	assert!(!String::from_utf8_lossy(&before).contains("message"));

	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	open_replacement_chat(term.screen_mut(), &original);
	app.session.poll();
	let bytes: Vec<u8> = rx.drain().flatten().collect();
	let events = captured_events(&bytes);
	let messages: Vec<_> = events
		.iter()
		.filter(|e| e["ev"] == "send")
		.map(|e| e["text"].as_str().unwrap())
		.collect();
	assert_eq!(messages, ["first message"]);
	let received = std::str::from_utf8(&bytes).unwrap();
	assert!(received.rfind("first message").unwrap() < received.find("second-message").unwrap());
}

#[test]
fn restart_preserves_typing_after_the_request_but_retires_previous_submissions() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let original = omp_chat(&mut app, pane);
	let enter = KeyPress::new(Key::Enter, Modifiers::default());
	assert!(composer::insert(&mut app, "old prompt"));
	assert!(composer::key(&mut app, &enter));
	app.session.restart(pane);
	assert!(composer::insert(&mut app, "new prompt"));
	assert!(composer::key(&mut app, &enter));
	assert!(composer::insert(&mut app, "unfinished"));
	confirm_restart(&mut app, &client, pane);

	// The daemon announces a blank terminal before the agent opens its
	// composer. Typing and paste in this gap must follow the previous draft.
	app.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.write(b"later-");
	app.session.paste_into(pane, "paste", Vec::new());
	let (term, rx) = capture_terminal(replacement_chat(&original));
	app.session.pane_mut(pane).unwrap().install_mirror(term);
	app.session.poll();
	let bytes: Vec<u8> = rx.drain().flatten().collect();
	let events = captured_events(&bytes);
	let prompts: Vec<_> = events
		.iter()
		.filter(|e| e["ev"] == "send")
		.map(|e| e["text"].as_str().unwrap())
		.collect();
	assert_eq!(prompts, ["new prompt"]);
	let draft = events.iter().rev().find(|e| e["ev"] == "edit").unwrap();
	assert_eq!(draft["text"], "unfinished");
	let received = std::str::from_utf8(&bytes).unwrap();
	assert!(received.find("unfinished").unwrap() < received.find("later-paste").unwrap());
}

/// A woken chat reaches the window as a checkpoint, after the output in
/// which it reported its session: the draft typed asleep still goes to it,
/// never to the draft editor as if another chat had taken the pane.
#[test]
fn wake_sends_the_draft_to_its_chat_restored_from_a_checkpoint() {
	use super::super::composer;
	let Asleep { mut app, pane, .. } = asleep();
	let file = omp_chat(&mut app, pane);
	assert!(composer::insert(&mut app, "hello"));
	let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
	let checkpoint = replacement_chat(&file).save_live();
	let restored = stencil_term::Screen::restore(&checkpoint, config).expect("restores");
	let (term, rx) = capture_terminal(restored);
	let p = app.session.pane_mut(pane).unwrap();
	p.waking = false;
	p.hibernated = false;
	p.hibernate_meta = None;
	p.install_mirror(term);
	app.session.poll();
	let bytes: Vec<u8> = rx.drain().flatten().collect();
	let edits: Vec<_> = captured_events(&bytes)
		.into_iter()
		.filter(|e| e["ev"] == "edit")
		.map(|e| e["text"].clone())
		.collect();
	assert_eq!(edits, ["hello"]);
	assert!(app.session.pane(pane).unwrap().unsent.is_none());
}

fn wake_with_edit(app: &mut Tern, pane: u64, client: &Client) -> flume::Receiver<Vec<u8>> {
	use super::super::composer;

	let file = omp_chat(app, pane);
	assert!(composer::insert(app, "old!"));
	wakes(app, client, pane);
	assert!(composer::key(app, &KeyPress::new(Key::Left, Modifiers::default())));
	assert!(composer::insert(app, " word"));
	frame_at(app, 16.66);
	check_editor(app, pane, "old word!", 8);
	install_wake_editor(app, pane, &file, "old!", true)
}

fn install_wake_editor(
	app: &mut Tern,
	pane: u64,
	file: &str,
	saved: &str,
	ready: bool,
) -> flume::Receiver<Vec<u8>> {
	app.stage.reclaim_terms(&mut app.session);
	let mut live = surface_screen();
	live.seed_surfaces(2, &[]);
	open_replacement_chat(&mut live, file);
	let props =
		serde_json::json!({"text":saved,"cursor":saved.encode_utf16().count(),"sendable":ready});
	let frame = serde_json::json!({"sf":"s1","s":3,"ops":[["set","ed",props]]});
	live.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
	let (term, rx) = capture_terminal(live);
	let p = app.session.pane_mut(pane).unwrap();
	assert_ne!(p.term.as_ref().unwrap().screen().owning_anchor(), term.screen().owning_anchor());
	p.install_mirror(term);
	p.waking = false;
	p.hibernated = false;
	p.hibernate_meta = None;
	app.session.poll();
	app.render();
	rx
}

#[track_caller]
fn check_editor(app: &Tern, pane: u64, text: &str, cursor: usize) {
	let el = app.ui.query_all(".tv-dock .sf-ed-text").unwrap()[0];
	assert_eq!(app.ui.text_content(el), text);
	let term = app.session.pane(pane).unwrap().term.as_ref().unwrap();
	let view = app.stage.surfaces(pane).unwrap().editing(term).unwrap();
	let draft = view.local_draft(&app.ui).unwrap();
	assert_eq!((draft.text.as_str(), draft.cursor), (text, cursor));
}

#[test]
fn wake_keeps_the_draft_and_caret_until_echo_even_when_typing_on() {
	let Asleep { mut app, pane, client, .. } = asleep();
	let rx = wake_with_edit(&mut app, pane, &client);
	for t in [33.0, 50.0, 100.0] {
		frame_at(&mut app, t);
		check_editor(&app, pane, "old word!", 8);
	}
	focus_grid(&mut app);
	app.stage.lend_terms(&mut app.session);
	app.ui.handle_input(InputEvent::Text(String::from("s")));
	app.stage.reclaim_terms(&mut app.session);
	deliver(&mut app);
	frame_at(&mut app, 116.0);
	check_editor(&app, pane, "old words!", 9);
	for (n, text, cursor) in [(4, "old word!", 8), (5, "old words!", 9)] {
		let frame =
			serde_json::json!({"sf":"s1","s":n,"ops":[["set","ed",{"text":text,"cursor":cursor}]]});
		feed(&mut app, pane, format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		app.render();
		frame_at(&mut app, 120.0 + f64::from(n) * 16.0);
		check_editor(&app, pane, "old words!", 9);
	}
	let bytes = rx.drain().flatten().collect::<Vec<_>>();
	let events = captured_events(&bytes);
	let edits = events
		.iter()
		.filter(|e| e["ev"] == "edit")
		.collect::<Vec<_>>();
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0]["len"], 4);
	assert_eq!(edits[0]["text"], "old word!");
	assert_eq!(edits[0]["cursor"], 8);
}

#[test]
fn wake_yields_to_the_program_if_it_rejects_the_draft() {
	let Asleep { mut app, pane, client, .. } = asleep();
	let _rx = wake_with_edit(&mut app, pane, &client);
	frame_at(&mut app, 33.0);
	check_editor(&app, pane, "old word!", 8);
	feed(&mut app, pane, b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":4,\"ops\":[[\"set\",\"ed\",{\"text\":\"other\",\"cursor\":2}]]}\x1b\\");
	app.render();
	frame_at(&mut app, 50.0);
	check_editor(&app, pane, "other", 2);
}

#[test]
fn wake_yields_when_the_program_leaves_the_old_draft_unchanged() {
	let Asleep { mut app, pane, client, .. } = asleep();
	let _rx = wake_with_edit(&mut app, pane, &client);
	frame_at(&mut app, 33.0);
	check_editor(&app, pane, "old word!", 8);
	feed(
		&mut app,
		pane,
		b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":4,\"ops\":[[\"set\",\"ed\",{\"text\":\"old!\"}]]}\x1b\\",
	);
	app.render();
	frame_at(&mut app, 50.0);
	frame_at(&mut app, 6000.0);
	check_editor(&app, pane, "old!", 4);
}

#[test]
fn wake_draws_the_draft_before_the_composer_accepts_input() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let file = omp_chat(&mut app, pane);
	assert!(composer::insert(&mut app, "not yet!"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Left, Modifiers::default())));
	wakes(&mut app, &client, pane);
	let rx = install_wake_editor(&mut app, pane, &file, "", false);
	frame_at(&mut app, 33.0);
	check_editor(&app, pane, "not yet!", 7);
	focus_grid(&mut app);
	app.stage.lend_terms(&mut app.session);
	app.ui.handle_input(InputEvent::Text(String::from("é")));
	app.stage.reclaim_terms(&mut app.session);
	deliver(&mut app);
	frame_at(&mut app, 50.0);
	check_editor(&app, pane, "not yeté!", 9);
	app.session.paste_into(pane, "more", Vec::new());
	for t in [66.0, 75.0] {
		frame_at(&mut app, t);
		assert!(app.session.pane(pane).unwrap().handing_over());
		check_editor(&app, pane, "not yetémore!", 13);
	}
	let events = captured_events(&rx.drain().flatten().collect::<Vec<_>>());
	assert!(!events.iter().any(|e| e["ev"] == "edit"));
	feed(&mut app, pane, b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":4,\"ops\":[[\"set\",\"ed\",{\"text\":\"old\",\"sendable\":true}]]}\x1b\\");
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	check_editor(&app, pane, "not yetémore!", 13);
	let bytes = rx.drain().flatten().collect::<Vec<_>>();
	let events = captured_events(&bytes);
	let edits: Vec<_> = events.iter().filter(|e| e["ev"] == "edit").collect();
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0]["len"], 3);
	assert_eq!(edits[0]["text"], "not yet!");
	let wire = std::str::from_utf8(&bytes).unwrap();
	assert!(wire.find("not yet!").unwrap() < wire.find('é').unwrap());
	assert!(wire.find('é').unwrap() < wire.find("more").unwrap());
	// The program can acknowledge the replacement and each subsequent
	// write separately. None of those frames should undo the paste.
	for (n, text, cursor) in [(5, "not yet!", 7), (6, "not yeté!", 8), (7, "not yetémore!", 12)] {
		let frame =
			serde_json::json!({"sf":"s1","s":n,"ops":[["set","ed",{"text":text,"cursor":cursor}]]});
		feed(&mut app, pane, format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		app.render();
		frame_at(&mut app, 100.0 + f64::from(n) * 16.0);
		check_editor(&app, pane, "not yetémore!", 13);
	}
}

fn wake_after_send(input: crate::session::WakeInput) {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let file = omp_chat(&mut app, pane);
	assert!(composer::insert(&mut app, "already sent"));
	wakes(&mut app, &client, pane);
	app.session.pane_mut(pane).unwrap().wake_queue().push(input);
	let _rx = install_wake_editor(&mut app, pane, &file, "", true);
	frame_at(&mut app, 33.0);
	let term = app.session.pane(pane).unwrap().term.as_ref().unwrap();
	let view = app
		.stage
		.surfaces_only_mut(pane)
		.unwrap()
		.editing_mut(term)
		.unwrap();
	view.set_offline(true, app.ui.now);
	assert!(!view.unsent(), "a lost link must not re-arm the sent prompt");
	check_editor(&app, pane, "", 0);
}

#[test]
fn wake_does_not_restore_a_draft_followed_by_move_or_rich_paste() {
	wake_after_send(crate::session::WakeInput::Move("next".to_owned()));
	wake_after_send(crate::session::WakeInput::Paste("more".to_owned(), vec![(
		"image/png".into(),
		vec![1],
	)]));
}

#[test]
fn wake_does_not_restore_a_draft_followed_by_send() {
	wake_after_send(crate::session::WakeInput::Action(serde_json::json!({
		"ev":"action","id":"composer","act":"send"
	})));
}

#[test]
fn wake_does_not_restore_a_draft_followed_by_forwarded_return() {
	wake_after_send(crate::session::WakeInput::Bytes(b"\r".to_vec()));
}

#[test]
fn wake_keeps_the_editor_empty_after_return_over_a_saved_draft() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let file = omp_chat(&mut app, pane);
	assert!(composer::insert(&mut app, "old! now sent"));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	wakes(&mut app, &client, pane);
	let rx = install_wake_editor(&mut app, pane, &file, "old!", true);
	frame_at(&mut app, 33.0);
	check_editor(&app, pane, "", 0);
	rx.drain().for_each(drop);
	let term = app.session.pane(pane).unwrap().term.as_ref().unwrap();
	let view = app
		.stage
		.surfaces_only_mut(pane)
		.unwrap()
		.editing_mut(term)
		.unwrap();
	view.set_offline(true, app.ui.now);
	view.set_offline(false, app.ui.now);
	app.render();
	frame_at(&mut app, 50.0);
	let events = captured_events(&rx.drain().flatten().collect::<Vec<_>>());
	assert!(!events.iter().any(|e| e["ev"] == "edit"), "reconnect erased the draft: {events:?}");
}

#[test]
fn wake_drops_the_prediction_on_undo_before_echo() {
	let Asleep { mut app, pane, client, .. } = asleep();
	let _rx = wake_with_edit(&mut app, pane, &client);
	frame_at(&mut app, 33.0);
	assert!(super::super::composer::run(&mut app, stencil_ui::EditCommand::Undo));
	frame_at(&mut app, 50.0);
	check_editor(&app, pane, "old!", 4);
}

#[test]
fn wake_preserves_a_multiline_draft_and_non_ascii_caret() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	let file = omp_chat(&mut app, pane);
	let text = "一\n𐐀é!";
	assert!(composer::insert(&mut app, text));
	assert!(composer::key(&mut app, &KeyPress::new(Key::Left, Modifiers::default())));
	wakes(&mut app, &client, pane);
	let rx = install_wake_editor(&mut app, pane, &file, "", true);
	frame_at(&mut app, 33.0);
	check_editor(&app, pane, text, text.len() - 1);
	let events = captured_events(&rx.drain().flatten().collect::<Vec<_>>());
	let edit = events.iter().find(|e| e["ev"] == "edit").unwrap();
	assert_eq!(edit["cursor"], 5);
	assert_eq!(edit["text"], text);
}

#[test]
fn wake_replays_each_return_and_the_remaining_draft_off_tab_once_ready() {
	use super::super::composer;
	let Asleep { mut app, pane, .. } = asleep();
	for prompt in ["first", "second"] {
		assert!(composer::insert(&mut app, prompt));
		assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	}
	assert!(composer::insert(&mut app, "third"));
	app.session.select_tab(1);
	app.render();
	frame_at(&mut app, 16.66);
	let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
		surfaces: true,
		..stencil_term::Config::default()
	});
	screen.feed(b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"omp\",\"features\":[\"edit\",\"send\"]}\x1b\\");
	let chat = String::from_utf8(chat_surface(1))
		.unwrap()
		.replace("\"ed\"", "\"renamed\"");
	screen.feed(chat.as_bytes());
	screen.feed(b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"renamed\",{\"text\":\"saved\",\"sendable\":false}]]}\x1b\\");
	let (term, rx) = capture_terminal(screen);
	let p = app.session.pane_mut(pane).unwrap();
	p.waking = false;
	p.hibernated = false;
	p.hibernate_meta = None;
	p.install_mirror(term);
	app.session.poll();
	// A paste ordinarily releases held grid keys. While the program starts
	// both must instead follow the draft, even if the tab is hidden.
	app.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.write(b"typed-before-");
	app.paste_into(pane, "pasted-", Vec::new());
	app.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.write(b"typed-after");
	// Hiding a pane acknowledges its frames, but never submits the prompt.
	let before: Vec<u8> = rx.drain().flatten().collect();
	assert!(!before.contains(&b'\r'));
	assert!(!String::from_utf8_lossy(&before).contains("typed-"));
	assert!(!String::from_utf8_lossy(&before).contains("pasted-"));
	assert!(
		!captured_events(&before)
			.iter()
			.any(|e| e["ev"] == "edit" || e["ev"] == "send")
	);
	// Authentication can appear after the first frame. A docked sign-in
	// dialog owns input even before it focuses a text field.
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term.screen_mut().feed(b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":3,\"ops\":[[\"add\",\"auth\",\"dock\",null,{\"id\":\"auth\",\"k\":\"col\",\"p\":{\"role\":\"omp.dock.dialog\"}}]]}\x1b\\");
	app.session.poll();
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term.write(b"choice");
	app.paste_into(pane, "response", Vec::new());
	let login: Vec<u8> = rx.drain().flatten().collect();
	assert!(
		std::str::from_utf8(&login)
			.unwrap()
			.contains("choiceresponse")
	);
	assert!(
		!captured_events(&login)
			.iter()
			.any(|e| e["ev"] == "edit" || e["ev"] == "send")
	);
	// A terminal-based login closes the surface and runs a foreground
	// command. None of the command's input belongs in the pending draft.
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term
		.screen_mut()
		.feed(b"\x1b_tsp;x;{\"id\":\"s1\",\"keep\":false}\x1b\\");
	app.session.poll();
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	assert!(term.screen().surfaces().live().is_none());
	term.write(b"terminal-");
	app.paste_into(pane, "login", Vec::new());
	let login: Vec<u8> = rx.drain().flatten().collect();
	assert!(
		std::str::from_utf8(&login)
			.unwrap()
			.contains("terminal-login")
	);
	assert!(
		!captured_events(&login)
			.iter()
			.any(|e| e["ev"] == "edit" || e["ev"] == "send")
	);

	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	let screen = term.screen_mut();
	screen.feed(b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"omp\",\"features\":[\"edit\",\"send\"]}\x1b\\");
	screen.feed(chat.as_bytes());
	screen.feed(b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"renamed\",{\"text\":\"saved\",\"sendable\":true}]]}\x1b\\");
	app.session.poll();
	app.session.poll();
	let bytes: Vec<u8> = rx.drain().flatten().collect();
	let events = captured_events(&bytes);
	let edits: Vec<_> = events
		.iter()
		.filter(|e| e["ev"] == "edit" || e["ev"] == "send")
		.collect();
	let messages: Vec<_> = edits
		.iter()
		.map(|e| (e["ev"].as_str().unwrap(), e["text"].as_str().unwrap()))
		.collect();
	assert_eq!(messages, [
		("edit", "first"),
		("send", "first"),
		("edit", "second"),
		("send", "second"),
		("edit", "third"),
	]);
	assert!(edits.iter().all(|e| e["id"] == "renamed"));
	assert_eq!(edits[0]["len"], 5, "replace the program's restored draft");
	assert_eq!(edits[2]["len"], 0);
	assert_eq!(edits[4]["len"], 0, "after Return the previous draft has gone");
	let received = std::str::from_utf8(&bytes).unwrap();
	assert!(
		!received.contains("choice")
			&& !received.contains("response")
			&& !received.contains("terminal-login")
	);
	assert!(
		received.find("third").unwrap() < received.find("typed-before-pasted-typed-after").unwrap()
	);
}

/// Paging through a sleeping pane reads what it shows, never waking it.
#[test]
fn scrolling_a_hibernated_pane_never_wakes_it() {
	let Asleep { mut app, pane, .. } = asleep();
	for mods in [Modifiers::default(), Modifiers { shift: true, ..Modifiers::default() }] {
		app.ui.handle_input(InputEvent::KeyDown {
			key: Key::PageUp,
			mods,
			repeat: false,
			physical: Default::default(),
		});
		app.drain_deferred();
		deliver(&mut app);
		frame_at(&mut app, 16.66);
	}
	let p = app.session.pane(pane).expect("the pane");
	assert!(p.hibernated && !p.waking, "scrolling does not wake it");
	assert!(!p.wake_input.as_ref().is_some_and(|q| q.pending()), "nothing waits for a wake");
}

/// A window with the native canvas Lua `code` opens (run as Carly), drawn,
/// and that canvas's pane.
#[cfg(desktop)]
fn canvas(code: &str) -> (Tern, u64) {
	use tern_plugins::catalog::CANVAS;

	use crate::view::carly::{lua, tools::Outcome};

	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let call = tern_carly::Call {
		id:     String::from("canvas"),
		name:   String::from("lua"),
		origin: tern_carly::Origin::User,
		args:   serde_json::json!({ "code": code }),
	};
	let mut outcome = lua::run(&mut app, &call);
	// A hang guard: a loaded run can take seconds.
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
	loop {
		assert!(std::time::Instant::now() < deadline, "canvas Lua call settles");
		match outcome {
			Outcome::Now(answer) => {
				assert!(!answer.error, "{}", answer.text);
				break;
			},
			Outcome::Wait(mut pending) => {
				app.poll();
				if let Some(answer) = pending.step(&mut app, std::time::Instant::now()) {
					assert!(!answer.error, "{}", answer.text);
					break;
				}
				outcome = Outcome::Wait(pending);
				std::thread::sleep(std::time::Duration::from_millis(1));
			},
		}
	}
	let pane = app
		.session
		.panes
		.iter()
		.find(|p| p.plugin.as_ref().is_some_and(|p| p.kind == CANVAS))
		.expect("Lua opened a native canvas")
		.id;
	// The call answers once the canvas is queued; its worker draws it after.
	let drawn = |app: &Tern| {
		let term = app.session.pane(pane).and_then(|p| p.term.as_ref());
		term.is_some_and(|term| {
			term.screen().surfaces().iter().any(|sf| {
				sf.role() == Some("plugin.tern.canvas")
					&& sf
						.doc()
						.get("main")
						.is_some_and(|main| main.children().len() > 1)
			})
		})
	};
	while !drawn(&app) {
		assert!(std::time::Instant::now() < deadline, "the canvas is drawn");
		app.poll();
		std::thread::sleep(std::time::Duration::from_millis(1));
	}
	app.render();
	app.ui.update(0.0);
	fit(&mut app);
	app.ui.update(1000.0);
	deliver(&mut app);
	(app, pane)
}

#[cfg(desktop)]
#[test]
fn canvas_actions_are_delivered_without_a_layout_pass() {
	let (mut app, pane) = canvas(
		r#"
			return cx.canvas:open {
				title = "CI", about = "Retry checks CI status.",
				view = tern.ui.node("badge", {text = "Retry", actions = {click = "retry"}}),
			}
		"#,
	);
	assert_eq!(
		crate::plugins::cx::canvas::metadata(&app.session, pane)
			.expect("native replica has metadata")
			.owner,
		"carly",
	);
	let badge = app
		.ui
		.query_all("[data-surface='plugin.tern.canvas'] .sf-badge")
		.unwrap()[0];
	let r = app.ui.rect(badge).raw();
	let c = r.center();
	let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
	app.ui
		.handle_input(InputEvent::PointerMove { x: c.x, y: c.y, pointer, mods });
	app.drain_deferred();
	app.ui.dispatch_pending();
	stencil_window::Doc::tick(&mut app, 1000.0);
	app.ui.update(1000.0);
	stencil_window::Doc::fit(&mut app, 1000.0);
	app.ui.update(1000.0);
	app.ui.handle_input(InputEvent::PointerDown {
		x: c.x,
		y: c.y,
		button,
		clicks: 1,
		pointer,
		mods,
	});
	app.drain_deferred();
	app.ui.dispatch_pending();
	app.ui
		.handle_input(InputEvent::PointerUp { x: c.x, y: c.y, button, pointer, mods });
	app.drain_deferred();
	deliver(&mut app);
	// Only the input-frame update follows: no later tick or terminal wake.
	stencil_window::update(&mut app, 1000.0);
	let action = app
		.carly
		.last
		.as_ref()
		.expect("the Action fallback was queued");
	assert!(action.text.contains("[canvas action]"));
	assert!(action.text.contains("Retry checks CI status."));
}

/// A canvas opened as a glimpse takes the keys, and Esc closes it, as its
/// footer says and as it closes a file glimpse.
#[cfg(desktop)]
#[test]
fn escape_closes_a_canvas_glimpse() {
	let (mut app, pane) = canvas(
		r#"
			return cx.canvas:open {
				title = "Test", how = "glimpse",
				view = tern.ui.node("badge", {text = "Retry"}),
			}
		"#,
	);
	app.render();
	deliver(&mut app);
	assert_eq!(app.session.glimpse().map(|g| g.pane), Some(pane), "the canvas is a glimpse");
	assert_eq!(app.session.focus_id(), Some(pane), "the glimpse has the keys");
	let owner = app.session.glimpse().expect("glimpse").owner;
	let Tern { ui, stage, .. } = &mut app;
	assert!(stage.grid(ui, pane).is_some_and(|g| g.focused(ui)), "its grid reads the keys");
	assert!(
		stage.grid(ui, owner).is_some_and(|g| !g.focused(ui)),
		"the pane behind reads none, so Esc cannot reach its program"
	);
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Escape,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	app.drain_deferred();
	deliver(&mut app);
	assert!(app.session.glimpse().is_none(), "Esc closed the glimpse");
	assert_eq!(app.session.focus_id(), Some(owner), "the keys went back to the pane behind");
}

#[test]
fn a_sync_leaves_the_keys_in_an_open_popover() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	let pane = app.session.focus_id().expect("the first tab's pane");
	let Tern { ui, stage, .. } = &mut app;
	assert!(stage.grid(ui, pane).is_some_and(|g| g.focused(ui)), "the grid takes the keys");

	// A select's options open under `<body>`, outside every pane; a sync
	// (pane output re-renders the stage) must not take the keys back,
	// which would close them.
	let body = app.ui.body();
	let select = Select::<u8>::default()
		.option(0, "Code")
		.option(1, "Markdown")
		.value(0)
		.mount_in(&mut app.ui, body);
	app.ui.focus(select.root());
	select.open(&mut app.ui);
	deliver(&mut app);
	app.render();
	deliver(&mut app);
	assert!(select.is_open(&app.ui), "the options stay open");
}

#[test]
fn a_crashed_pane_gives_its_runner_the_keys() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	let pane = app.session.focus_id().expect("the first tab's pane");
	crash_pane(&mut app, pane, "test drawing failure").expect("the pane crashes");
	let runner = app.ui.query_all(".sf-dino").expect("parses")[0];
	// Pane output re-renders the stage: the keys stay with the runner
	// rather than going back to the covered grid.
	app.render();
	deliver(&mut app);
	assert_eq!(app.ui.focused(), Some(runner), "the runner has the keys");
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Space,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	app.drain_deferred();
	app.ui.dispatch_pending();
	let Tern { ui, stage, .. } = &mut app;
	let cover = stage.panes.iter_mut().find_map(|v| v.crash.as_mut());
	let now = ui.now;
	assert!(cover.expect("the cover").view.tick(ui, now).is_some(), "Space starts the run");
}

#[test]
fn a_render_while_new_tab_is_pressed_keeps_the_new_tab() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	app.ui.update(0.0);
	deliver(&mut app);
	let add = app.ui.query_all(".tb-add").expect("parses")[0];
	let r = app.ui.rect(add).raw();
	let c = r.center();
	let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());

	// The press focuses ＋; pane output re-renders before the release (a
	// wake: no frame delivers its events), handing the keys back to the
	// first tab's grid; the click then opens a tab whose grid takes them.
	let press = InputEvent::PointerDown { x: c.x, y: c.y, button, clicks: 1, pointer, mods };
	app.ui.handle_input(press);
	app.drain_deferred();
	deliver(&mut app);
	app.render();
	app.ui
		.handle_input(InputEvent::PointerUp { x: c.x, y: c.y, button, pointer, mods });
	app.drain_deferred();
	deliver(&mut app);
	assert_eq!(app.session.nav.active, 1, "the new tab shows");
	let pane = app.session.focus_id().expect("the new tab's pane");
	let Tern { ui, stage, .. } = &mut app;
	assert!(stage.grid(ui, pane).is_some_and(|g| g.focused(ui)), "its grid has the keys");
	// The first tab's stale Focus took nothing back: no refocus queued the
	// next one, the two tabs trading focus every frame.
	assert!(!app.ui.dispatch_pending(), "focus settled");
}

#[test]
fn shrinking_grid_resizes_once_when_the_split_lands() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	frame_at(&mut app, 0.0);
	frame_at(&mut app, 1000.0);
	let id = app.session.focus_id().unwrap();
	let cols = |app: &Tern| {
		app.session
			.pane(id)
			.unwrap()
			.term
			.as_ref()
			.unwrap()
			.screen()
			.cols()
	};
	let initial = cols(&app);
	app.session.split(crate::layout::Axis::Row);
	app.render();
	let mut widths = vec![initial];
	for n in 1..=90 {
		frame_at(&mut app, 1000.0 + f64::from(n) * 16.7);
		let width = cols(&app);
		if widths.last() != Some(&width) {
			widths.push(width);
		}
	}
	assert!(cols(&app) < initial);
	assert_eq!(widths, [initial, cols(&app)]);
}

fn install_full_screen_terminal(app: &mut Tern, id: u64) {
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"\x1b[?1049h");
	let (term, _rx) = capture_terminal(screen);
	app.session.pane_mut(id).unwrap().term = Some(term);
}

/// The right edge of the program's grid stays within one cell of the
/// pane's visible edge, even while the pane is still moving.
fn fitted_full_screen_columns(app: &Tern, id: u64) -> u16 {
	let handle = app.stage.grid_handle(id).unwrap();
	let cell = handle.get(&app.ui).unwrap().cell().unwrap().size().w;
	let width = app.ui.box_size(handle.root()).w - 2.0 * app.session.settings.padding().w;
	let cols = app
		.session
		.pane(id)
		.unwrap()
		.term
		.as_ref()
		.unwrap()
		.screen()
		.cols();
	assert!(
		(f32::from(cols)..f32::from(cols) + 1.0).contains(&(width / cell)),
		"the grid has {cols} columns, but the visible width fits {}",
		width / cell
	);
	cols
}

#[test]
fn a_full_screen_grid_follows_split_close_and_zoom() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let id = app.session.focus_id().unwrap();
	install_full_screen_terminal(&mut app, id);
	app.render();
	frame_at(&mut app, 0.0);
	frame_at(&mut app, 1000.0);
	let wide = fitted_full_screen_columns(&app, id);

	app.session.split(crate::layout::Axis::Row);
	let neighbor = app.session.focus_id().unwrap();
	app.render();
	frame_at(&mut app, 1050.0);
	let splitting = fitted_full_screen_columns(&app, id);
	frame_at(&mut app, 2000.0);
	let narrow = fitted_full_screen_columns(&app, id);
	assert!(narrow < splitting && splitting < wide);

	app.session.focus(id);
	app.session.toggle_zoom();
	app.render();
	frame_at(&mut app, 2080.0);
	let zooming = fitted_full_screen_columns(&app, id);
	assert!(narrow < zooming && zooming < wide);
	frame_at(&mut app, 3000.0);
	app.session.toggle_zoom();
	app.render();
	frame_at(&mut app, 3080.0);
	let unzooming = fitted_full_screen_columns(&app, id);
	assert!(narrow < unzooming && unzooming < wide);
	frame_at(&mut app, 4000.0);

	app.session.focus(neighbor);
	app.session.close_focused();
	app.render();
	frame_at(&mut app, 4050.0);
	let closing = fitted_full_screen_columns(&app, id);
	assert!(narrow < closing && closing < wide);
	frame_at(&mut app, 5000.0);
	assert_eq!(fitted_full_screen_columns(&app, id), wide);
}

/// A program drawing at the far edge must not see a width that the pane
/// hasn't reached (or has already moved past) while Files slides.
#[test]
fn a_full_screen_terminal_fits_the_visible_width_while_files_slides() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let dir = tempfile::tempdir().unwrap();
	let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.split(crate::layout::Axis::Row);
	let id = app.session.focus_id().unwrap();
	install_full_screen_terminal(&mut app, id);
	app.render();
	frame_at(&mut app, 0.0);
	frame_at(&mut app, 1000.0);

	let fitted = |app: &Tern| fitted_full_screen_columns(app, id);
	let wide = fitted(&app);
	super::super::files::toggle(&mut app);
	frame_at(&mut app, 1080.0);
	let shrinking = fitted(&app);
	frame_at(&mut app, 2000.0);
	let narrow = fitted(&app);
	assert!(narrow < shrinking && shrinking < wide);

	super::super::files::toggle(&mut app);
	frame_at(&mut app, 2080.0);
	let growing = fitted(&app);
	assert!(narrow < growing && growing < wide);
	frame_at(&mut app, 3000.0);
	assert_eq!(fitted(&app), wide);
}

/// Moving the keys from one chat to another opens the new one's composer at
/// once and folds the old one's in the next frame: no frame restyles both. Back
/// before that frame, the first never folds.
#[test]
fn a_focus_move_folds_the_old_composer_a_frame_after_the_new_one_opens() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.ui.set_viewport(1400.0, 800.0, 1.0);
	let old = app.session.focus_id().unwrap();
	app.session.split(crate::layout::Axis::Row);
	let new = app.session.focus_id().unwrap();
	for id in [old, new] {
		app.session.pane_mut(id).unwrap().term = Some(super::super::surface::omp_chat(
			serde_json::json!({}),
			crate::session::tests::Played,
		));
	}
	let dock = |app: &Tern, id: u64, class: &str| {
		let root = app.stage.pane(id).expect("mounted").root;
		let docks = app.ui.query_all(".sf-dock").expect("a valid selector");
		docks
			.into_iter()
			.filter(|&d| app.ui.ancestors(d).any(|a| a == root))
			.any(|d| app.ui.has_class(d, class))
	};
	let folded = |app: &Tern| [old, new].map(|id| dock(app, id, "sf-folded"));
	app.session.focus(old);
	app.render();
	let mut t = 0.0;
	for _ in 0..60 {
		frame_at(&mut app, t);
		t += 16.7;
	}
	assert_eq!(folded(&app), [false, true], "only the chat without the keys is folded");

	app.session.focus(new);
	app.render();
	frame_at(&mut app, t);
	assert_eq!(folded(&app), [false, false], "the new one opens first");
	assert!(dock(&app, old, "sf-unfocused"), "the old one has lost the keys all the same");
	frame_at(&mut app, t + 8.3);
	assert_eq!(folded(&app), [true, false], "the old one folds in the next frame");

	t += 1000.0;
	frame_at(&mut app, t);
	app.session.focus(old);
	app.render();
	app.session.focus(new);
	app.render();
	for n in 0..4 {
		frame_at(&mut app, t + f64::from(n) * 8.3);
		assert_eq!(folded(&app), [true, false], "a move and back changes neither");
	}
}

/// Of two stacked panes only the lower one reaches the stage's foot
/// (`.foot`): the dock layout runs that pane's wash on down under the dock,
/// which a pane ending at a divider would paint over the pane below it.
#[test]
fn only_a_pane_at_the_stages_foot_is_marked_so() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	app.session.split(crate::layout::Axis::Column);
	app.render();
	app.ui.update(0.0);
	let mut panes = app
		.ui
		.query_all(".tn-stage > .tn-pane:not(.off)")
		.expect("parses");
	panes.sort_by(|&a, &b| app.ui.rect(a).raw().y.total_cmp(&app.ui.rect(b).raw().y));
	let at_foot: Vec<bool> = panes
		.iter()
		.map(|&pane| app.ui.has_class(pane, "foot"))
		.collect();
	assert_eq!(at_foot, [false, true]);
}

#[test]
fn failed_wake_recovery_does_not_duplicate_unsubmitted_draft_across_action() {
	use super::super::composer;
	let Asleep { mut app, pane, client, .. } = asleep();
	assert!(composer::insert(&mut app, "a"));
	app.session
		.pane_mut(pane)
		.unwrap()
		.wake_queue()
		.push(crate::session::WakeInput::Action(serde_json::json!({"ev": "action", "id": "btn"})));
	assert!(composer::insert(&mut app, "b"));
	client.replay(wire::Reply::SleepAnswer {
		id:    0,
		pane:  crate::session::hosts::native(pane),
		error: Some("offline".into()),
		input: false,
	});
	app.session.poll();
	app.render();
	frame_at(&mut app, 16.66);
	assert_eq!(draft(&app, pane), Some("ab"));
}

#[test]
fn expanded_draft_is_preserved_when_sleeping_pane_tab_hides() {
	use super::super::{composer, draft as draft_editor};
	let Asleep { mut app, pane, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	assert!(composer::insert(&mut app, "hello"));
	assert!(draft_editor::open(&mut app, pane));
	// Switch to a new tab so `pane` leaves the stage and, later, is evicted.
	app.session.new_tab();
	app.render();
	frame_at(&mut app, 16.66);
	assert!(!draft_editor::is_open(&app));
	let t = outlast(&mut app, 16.66);
	assert!(app.session.pane(pane).unwrap().term.is_none());
	// Return to the sleeping pane's tab: its draft must still be intact.
	app.session.focus(pane);
	app.render();
	frame_at(&mut app, t + 8.33);
	assert_eq!(draft(&app, pane), Some("hello"));
}

#[test]
fn moving_a_sleeping_panes_session_wakes_it_with_a_queued_move() {
	let dir = tempfile::tempdir().expect("temp dir");
	let target = dir.path().to_path_buf();
	let Asleep { mut app, pane, .. } = asleep();
	app.session.pane_mut(pane).unwrap().dir.path = target.clone();
	super::super::picker::open_browse(&mut app, super::super::picker::Browse::MoveSession);
	super::super::picker::choose_selected(&mut app, false);
	assert!(waking(&app, pane), "picking a folder wakes the sleeping pane");
	let queued = app.session.pane_mut(pane).unwrap().wake_queue().take();
	assert_eq!(queued.len(), 1);
	match &queued[0] {
		crate::session::WakeInput::Move(dir) => {
			assert_eq!(dir, target.to_string_lossy().as_ref());
		},
		_ => panic!("expected queued session move"),
	}
}

#[test]
fn sleeping_session_move_waits_for_ready_composer_and_targets_the_woken_composer() {
	use stencil_encoding::base64::{Engine as _, STANDARD};

	let dir = tempfile::tempdir().expect("temp dir");
	let target = dir.path().to_path_buf();
	let Asleep { mut app, pane, .. } = asleep();
	let session_var =
		format!("\x1b]1337;SetUserVar=tern_acp_session={}\x07", STANDARD.encode(b"claude:s1"));
	{
		let p = app.session.pane_mut(pane).unwrap();
		p.dir.path = target.clone();
		p.term
			.as_mut()
			.unwrap()
			.screen_mut()
			.feed(session_var.as_bytes());
	}

	super::super::picker::open_browse(&mut app, super::super::picker::Browse::MoveSession);
	super::super::picker::choose_selected(&mut app, false);
	assert!(waking(&app, pane));

	let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
		surfaces: true,
		..stencil_term::Config::default()
	});
	// First frame: dock and composer exist (readonly, not yet sendable) before
	// focus or `tern_acp_session` arrives.
	screen.feed(
		b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"claude\",\"features\":[\"edit\",\"send\"]}\x1b\\",
	);
	screen.feed(b"\x1b_tsp;o;{\"id\":\"acp\",\"mode\":\"inline\",\"role\":\"omp.session\"}\x1b\\");
	screen.feed(
		b"\x1b_tsp;f;{\"sf\":\"acp\",\"s\":1,\"ops\":[\
			[\"add\",\"dock\",\"acp\",null,{\"id\":\"dock\",\"k\":\"col\",\"c\":[\
				{\"id\":\"dock.composer.editor\",\"k\":\"col\",\"p\":{\"composerPart\":\"composer\"},\"c\":[\
					{\"id\":\"dock.composer.editor.line.input\",\"k\":\"editor\",\"p\":{\"text\":\"\",\"readonly\":true,\"sendable\":false}}\
				]}\
			]}]\
		]}\x1b\\",
	);
	let (term, rx) = capture_terminal(screen);
	{
		let p = app.session.pane_mut(pane).unwrap();
		p.hibernated = false;
		p.waking = false;
		p.install_mirror(term);
	}

	// Frame 1 (no focus, no tern_acp_session): must wait instead of failing
	// target verification and canceling the queued move.
	app.session.poll();
	let p = app.session.pane(pane).unwrap();
	assert!(p.wake_error.is_none());
	assert!(p.handing_over());
	assert!(captured_events(&rx.drain().flatten().collect::<Vec<u8>>()).is_empty());

	// Frame 2 (focused, still readonly / unsendable): still waits.
	app.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.screen_mut()
		.feed(
			b"\x1b_tsp;f;{\"sf\":\"acp\",\"s\":2,\"ops\":[[\"focus\",\"dock.composer.editor.line.input\"]]}\x1b\\",
		);
	app.session.poll();
	let p = app.session.pane(pane).unwrap();
	assert!(p.wake_error.is_none());
	assert!(p.handing_over());
	assert!(captured_events(&rx.drain().flatten().collect::<Vec<u8>>()).is_empty());

	// Session adopted: `tern_acp_session` is announced and composer becomes
	// writable and sendable; the queued `session.move` replays against the
	// woken surface's composer node.
	let screen = app
		.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.screen_mut();
	screen.feed(session_var.as_bytes());
	screen.feed(
		b"\x1b_tsp;f;{\"sf\":\"acp\",\"s\":3,\"ops\":[[\"set\",\"dock.composer.editor.line.input\",{\"readonly\":false,\"sendable\":true}]]}\x1b\\",
	);
	app.session.poll();
	let p = app.session.pane(pane).unwrap();
	assert!(p.wake_error.is_none());
	assert!(!p.handing_over());
	let bytes: Vec<u8> = rx.drain().flatten().collect();
	let events = captured_events(&bytes);
	assert_eq!(events.len(), 1);
	assert_eq!(events[0]["ev"], "action");
	assert_eq!(events[0]["sf"], "acp");
	assert_eq!(events[0]["id"], "dock.composer.editor");
	assert_eq!(events[0]["act"], "session.move");
	assert_eq!(events[0]["value"], target.to_string_lossy().as_ref());
}

#[test]
fn unchanged_pane_header_does_not_repatch_dom_on_repeat_render() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.split(crate::layout::Axis::Row);
	app.render();
	let pane = app.session.focus_id().expect("focused pane");
	let root = app.stage.pane_root(pane).expect("pane root");
	let bar = resolve(&app.ui, root, Slot::Header).expect("pane header");
	let title_before = app
		.ui
		.query_all_in(bar, ".tn-title")
		.expect("parses")
		.first()
		.copied()
		.expect("title node");

	// A repeat render with identical pane state must hit the header memo
	// and keep the DOM generation unchanged across the stage sync.
	let gen_before = app.ui.generation();
	app.render_screens();
	assert_eq!(app.ui.generation(), gen_before);
	let title_after = app
		.ui
		.query_all_in(bar, ".tn-title")
		.expect("parses")
		.first()
		.copied()
		.expect("title node");
	assert_eq!(title_before, title_after);
}

/// The composer's folder chip is the only control that moves a session to
/// another directory: read-only pane headers and the Directory widget must
/// not take it away.
#[test]
fn the_composer_keeps_its_folder_chip_when_headers_or_the_directory_widget_name_it() {
	use crate::{settings::PaneHeaders, widgets::Placed};

	let cases = [
		(
			"headers always",
			Settings { pane_headers: PaneHeaders::Always, ..Settings::default() },
			false,
		),
		(
			"headers when split",
			Settings { pane_headers: PaneHeaders::Split, ..Settings::default() },
			true,
		),
		(
			"directory widget",
			Settings { widgets: vec![Placed::new("cwd")], ..Settings::default() },
			false,
		),
	];
	for (case, settings, split) in cases {
		let settings = Settings { shell: String::from("/bin/sh"), ..settings };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		if split {
			app.session.split(crate::layout::Axis::Row);
		}
		let pane = app.session.focus_id().expect("the pane");
		app.session.pane_mut(pane).expect("the pane").term = Some(super::super::surface::omp_chat(
			serde_json::json!({}),
			crate::session::tests::Played,
		));
		app.render();
		deliver(&mut app);
		frame_at(&mut app, 8.33);
		deliver(&mut app);
		let root = app.stage.pane_root(pane).expect("the pane view");
		let chip = app
			.ui
			.query_all(".sf-place")
			.expect("a selector")
			.into_iter()
			.find(|&el| app.ui.ancestors(el).any(|at| at == root));
		assert!(chip.is_some(), "{case}: the composer keeps its folder chip");
		if app.session.settings.pane_headers == PaneHeaders::Always {
			// Rewind covers the chat without removing its dock.
			let cwd = app.ui.query_all_in(root, ".tn-head .tn-cwd").unwrap()[0];
			let grid = app.stage.grid_handle(pane).expect("the grid");
			grid.with_grid(&mut app.ui, |g, ui| g.set_cover(ui, stencil_termview::Cover::On));
			app.ui.update(50.0);
			assert!(
				app.ui.node(cwd).layout().has_box,
				"a covered chip leaves the folder in the header"
			);
		}
	}
}

#[test]
fn desktop_termlinks_sync_does_not_touch_dom_without_phone_marks() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	for _ in 0..4 {
		app.session.new_tab();
	}
	app.render();
	let gen_before = app.ui.generation();
	super::super::termlinks::sync(&mut app);
	assert_eq!(app.ui.generation(), gen_before);
}

#[test]
fn copy_working_directory_uses_the_pane_not_the_prompt_label() {
	use crate::{layout::Axis, settings::Binding};

	let temp = tempfile::tempdir().unwrap();
	let left_dir = temp.path().join("first worktree");
	let right_dir = temp.path().join("second worktree");
	let mut app = Tern::new(Session::new(Settings::default(), left_dir.clone(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let left = app.session.focus_id().unwrap();
	app.session.split_in(Axis::Row, right_dir.clone());
	let right = app.session.focus_id().unwrap();

	let prompt = |abbreviated| {
		let bar = serde_json::json!({"v": 1, "left": [
			{"k": "dir", "t": [{"t": abbreviated, "s": "anchor"}]}
		]});
		format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07")
	};
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(prompt("~/old").as_bytes());
	screen.feed(b"cd ~/short\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
	screen.feed(prompt("~/short").as_bytes());
	let pane = app.session.pane_mut(left).unwrap();
	pane.dir.host = Some(String::from("remote.example"));
	pane.term = Some(stencil_term::Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
	app.session.pane_mut(right).unwrap().term = Some(stencil_term::Terminal::remote(
		stencil_term::Screen::new(80, 24),
		Played,
		&stencil_term::Inbox::new(),
	));

	app.render();
	frame_at(&mut app, 0.0);
	frame_at(&mut app, 1000.0);
	deliver(&mut app);
	let click = |app: &mut Tern, node| {
		let c = app.ui.rect(node).raw().center();
		let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
		app.ui.handle_input(InputEvent::PointerDown {
			x: c.x,
			y: c.y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		deliver(app);
		app.ui
			.handle_input(InputEvent::PointerUp { x: c.x, y: c.y, button, pointer, mods });
		deliver(app);
	};
	let press = |app: &mut Tern, key| {
		app.ui.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		deliver(app);
	};

	let left_root = app.stage.pane_root(left).unwrap();
	let past = app
		.ui
		.query_all_in(left_root, ".tv-pb.past:not(.gone) .k-dir")
		.unwrap()[0];
	click(&mut app, past);
	assert_eq!(app.ui.copied(), None, "a historical directory must not copy today's path");

	app.session.focus(right);
	app.render();
	deliver(&mut app);
	let live = app
		.ui
		.query_all_in(left_root, ".tv-pb:not(.past):not(.gone) .k-dir")
		.unwrap()[0];
	click(&mut app, live);
	assert_eq!(app.ui.copied(), left_dir.to_str(), "the live prompt copies the clicked pane");

	app.session.focus(right);
	app.render();
	deliver(&mut app);
	super::super::palette::open_commands(&mut app);
	super::super::palette::set_query(&mut app, "Copy working directory");
	press(&mut app, Key::Enter);
	assert_eq!(app.ui.copied(), right_dir.to_str(), "the palette follows focus");

	frame_at(&mut app, 1250.0);
	super::super::menus::pane_menu(&mut app, left, stencil_termview::GridMenu {
		x: 100.0,
		y: 200.0,
		..Default::default()
	});
	frame_at(&mut app, 1500.0);
	let menu = app.menus.root().expect("the terminal pane menu");
	let row = app
		.ui
		.query_all_in(menu, ".mi")
		.unwrap()
		.into_iter()
		.find(|&row| app.ui.text_content(row).contains("Copy working directory"))
		.expect("the pane menu's copy directory item");
	app.ui.click(row);
	deliver(&mut app);
	assert_eq!(app.ui.copied(), left_dir.to_str(), "the menu follows the clicked pane");

	let updated_dir = left_dir.join("nested");
	app.session
		.pane_mut(left)
		.unwrap()
		.dir
		.path
		.clone_from(&updated_dir);
	app.session
		.settings
		.keybinds
		.insert("f6".into(), Binding::One("copy_working_directory".into()));
	super::super::keys::apply(&mut app);
	app.render();
	frame_at(&mut app, 1750.0);
	press(&mut app, Key::F(6));
	assert_eq!(app.ui.copied(), updated_dir.to_str(), "the shortcut uses the current directory");
}

#[test]
fn grid_style_wires_windows_right_click_setting() {
	let paste = Settings::default();
	assert_eq!(
		GridStyle::of(&paste, false).options.right_click,
		stencil_termview::RightClick::Paste
	);

	let menu =
		Settings { right_click: crate::settings::RightClick::ContextMenu, ..Settings::default() };
	assert_eq!(GridStyle::of(&menu, false).options.right_click, stencil_termview::RightClick::Menu);
}

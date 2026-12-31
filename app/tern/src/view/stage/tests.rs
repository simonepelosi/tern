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
mod middle;
mod select;

/// Two panes first sampled on different frames share a wake. A driver
/// delivering it a few ms late must not halve their rate on the next tick.
#[test]
fn background_panes_keep_the_motion_grid_after_a_late_frame() {
	for first in [3.0, 19.0] {
		let mut ui = Document::new();
		let mut pace = PanePace { capped: true, ..PanePace::default() };
		assert!(pace.sample(first, 1, true));
		assert!(!pace.sample(28.0, 2, true));
		pace.wake(&mut ui);
		assert_eq!(ui.app_wake(), Some(1000.0 / 30.0));
		assert!(pace.sample(39.0, 3, true));
		assert!(!pace.sample(55.0, 4, true));
		assert!(pace.sample(1000.0 / 15.0, 5, true));
	}
}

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

	let (meta, archive) = frozen(id, &chat_surface(10), b"", 1);
	fall_asleep(&mut app, pane, meta);
	Asleep { app, pane, other, archive, client }
}

/// What a daemon shows of a sleeping pane, and its surface's archive: what
/// `drawn` put in surface `s1`, named `id` and archived in chunks of two
/// turns, below the text `above`, with the newest `sent` chunks along.
fn frozen(
	id: &str,
	drawn: &[u8],
	above: &[u8],
	sent: usize,
) -> (HibernatedMeta, stencil_term::FrozenSurfaceArchive) {
	let mut screen = surface_screen();
	screen.feed(drawn);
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
	assert!(archive.header.chunks.len() > 1, "the transcript is paged");
	let cold = archive.header.chunks.len().saturating_sub(sent);
	let loaded: Vec<u32> = archive.header.chunks[cold..]
		.iter()
		.map(|chunk| chunk.index)
		.collect();
	let chunks: Vec<_> = loaded
		.iter()
		.map(|&at| archive.decode_chunk(at).unwrap())
		.collect();
	// As on the daemon, the saved terminal already contains the frozen
	// document. The window restores paging information, not a second copy.
	let mut tail = surface_screen();
	tail.feed(b"\x1b[?1004h");
	tail.feed(above);
	tail.load_hibernated_surface(&archive.header, &chunks);
	let meta = HibernatedMeta {
		title: String::from("omp"),
		cwd: String::new(),
		cols: 80,
		rows: 24,
		omp_session_file: None,
		header: bytes::Bytes::from(archive.encode_header()),
		tail_screen: tail.save().into(),
		loaded,
		snapshot: 42,
		mirror_gen: 1,
		rebuilt: false,
	};
	(meta, archive)
}

/// Shows `pane` asleep, as its daemon says with `meta`.
fn fall_asleep(app: &mut Tern, pane: u64, meta: HibernatedMeta) {
	let p = app.session.pane_mut(pane).expect("the pane");
	p.term = None;
	p.ended = None;
	p.hibernated = true;
	p.waking = false;
	p.hibernate_meta = Some(meta);
	app.render();
	deliver(app);
	frame_at(app, 8.33);
	deliver(app);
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
/// card, a circle of it in colour grows from the middle; back, it is whole
/// in the next frame, its card gone, with no motion left to sit through.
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
	assert_eq!(drained(&app, root), None, "whole at once");
	let card = app
		.ui
		.query_all(".tn-resume")
		.expect("a selector")
		.into_iter()
		.find(|&el| app.ui.ancestors(el).any(|a| a == root))
		.expect("its card");
	let shown = app
		.ui
		.node(card)
		.style()
		.computed
		.get(stencil_ui::css::Property::Opacity);
	assert_eq!(*shown, stencil_ui::css::Value::Number(0.0), "no card over the chat");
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

/// With Wake on focus a sleeping pane wakes once it has stayed in sight, not
/// when passed through, behind an unfocused window, put to sleep in sight or
/// after a failed wake; without it, staying never wakes it.
#[test]
fn a_hibernated_pane_wakes_on_focus_only_after_a_stay() {
	let Asleep { mut app, pane, .. } = asleep();
	let show = |app: &mut Tern, tab: usize, at: f64| {
		app.session.select_tab(tab);
		app.render();
		frame_at(app, at);
	};
	frame_at(&mut app, 1_500.0);
	assert!(!waking(&app, pane), "off by default");

	app.session.settings.hibernate.wake_on_focus = true;
	show(&mut app, 1, 1_600.0);
	show(&mut app, 0, 1_700.0);
	frame_at(&mut app, 2_500.0);
	show(&mut app, 1, 2_600.0);
	frame_at(&mut app, 4_000.0);
	assert!(!waking(&app, pane), "passing through leaves it asleep");

	show(&mut app, 0, 4_100.0);
	stencil_window::Doc::window_focus(&mut app, false);
	frame_at(&mut app, 6_000.0);
	assert!(!waking(&app, pane), "a window in the background does not count");

	stencil_window::Doc::window_focus(&mut app, true);
	frame_at(&mut app, 6_100.0);
	assert!(!waking(&app, pane), "coming back starts the wait over");
	frame_at(&mut app, 7_200.0);
	assert!(waking(&app, pane), "a stay wakes it");

	let sleeps = |app: &mut Tern, asleep: bool, error: Option<String>| {
		let p = app.session.pane_mut(pane).expect("the pane");
		(p.instance, p.hibernated, p.waking, p.wake_error) = (1, asleep, false, error);
	};
	show(&mut app, 1, 7_300.0);
	sleeps(&mut app, true, Some(String::from("gone")));
	show(&mut app, 0, 7_400.0);
	frame_at(&mut app, 8_600.0);
	assert!(!waking(&app, pane), "a failed wake is not tried again");

	show(&mut app, 1, 8_700.0);
	sleeps(&mut app, false, None);
	show(&mut app, 0, 8_800.0);
	sleeps(&mut app, true, None);
	frame_at(&mut app, 10_000.0);
	assert!(!waking(&app, pane), "put to sleep in sight, it stays asleep");
}

#[test]
fn shift_return_in_a_hibernated_composer_continues_a_numbered_list() {
	use super::super::composer;

	let Asleep { mut app, pane, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	let shift_return = KeyPress::new(Key::Enter, Modifiers { shift: true, ..Modifiers::default() });
	assert!(composer::insert(&mut app, "Do:"));
	assert!(composer::key(&mut app, &shift_return));
	assert!(composer::insert(&mut app, "1. one"));
	assert!(composer::key(&mut app, &shift_return));
	assert_eq!(draft(&app, pane), Some("Do:\n1. one\n2. "));
	assert!(composer::key(&mut app, &shift_return));
	assert_eq!(draft(&app, pane), Some("Do:\n1. one\n"));

	// ⌥⏎ breaks the line and no more.
	let option_return = KeyPress::new(Key::Enter, Modifiers { alt: true, ..Modifiers::default() });
	assert!(composer::insert(&mut app, "1. two"));
	assert!(composer::key(&mut app, &option_return));
	assert_eq!(draft(&app, pane), Some("Do:\n1. one\n1. two\n"));
}

/// A user's ⇧⏎ keybind runs in a sleeping pane too, leaving its draft alone.
#[test]
fn a_shift_return_keybind_runs_over_a_hibernated_composer() {
	use super::super::{composer, keymap, keys};
	use crate::settings::Binding;

	let Asleep { mut app, pane, .. } = asleep();
	app.session.settings.hibernate.wake_on_type = false;
	assert!(composer::insert(&mut app, "1. one"));
	let action = Binding::One("new_tab".into());
	app.session
		.settings
		.keybinds
		.insert("shift+enter".into(), action);
	let errors = keymap::apply(&app.session.settings, app.plugins.keys());
	assert!(errors.is_empty(), "{errors:?}");
	keys::publish(&mut app);
	let tabs = app.session.tabs.len();
	app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers { shift: true, ..Modifiers::default() },
		physical: Default::default(),
		repeat:   false,
	});
	app.stage.reclaim_terms(&mut app.session);
	app.drain_deferred();
	assert_eq!(app.session.tabs.len(), tabs + 1, "the keybind's action ran");
	assert_eq!(draft(&app, pane), Some("1. one"));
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

/// A plugin's block.
fn counter_block() -> crate::session::PluginPane {
	crate::session::PluginPane {
		kind:       String::from("hello.counter"),
		args:       Vec::new(),
		title:      String::from("Counter"),
		icon:       String::from("puzzle"),
		fullscreen: false,
	}
}

#[test]
fn a_failed_plugin_restart_does_not_leave_an_interactive_looking_mirror() {
	let Asleep { mut app, other, client, .. } = asleep();
	let block = app.session.pane_mut(other).unwrap();
	block.plugin = Some(counter_block());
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

/// A caption held with its picture while the chat wakes is bracketed as the
/// woken program asks, never a second paste event.
#[test]
fn wake_types_a_held_caption_as_its_program_takes_it() {
	use super::super::composer;
	for (modes, caption) in [("\x1b[?2004h\x1b[?5522h", "\x1b[200~look\x1b[201~"), ("", "look")] {
		let Asleep { mut app, pane, .. } = asleep();
		let file = omp_chat(&mut app, pane);
		assert!(composer::insert(&mut app, "unfinished"));
		app.session
			.paste_into(pane, "", vec![("image/png".into(), vec![0x89, b'P'])]);
		app.session.paste_caption(pane, "look");
		let mut screen = replacement_chat(&file);
		screen.feed(modes.as_bytes());
		let (term, rx) = capture_terminal(screen);
		let p = app.session.pane_mut(pane).unwrap();
		p.waking = false;
		p.hibernated = false;
		p.hibernate_meta = None;
		p.install_mirror(term);
		app.session.poll();
		let bytes: Vec<u8> = rx.drain().flatten().collect();
		let received = std::str::from_utf8(&bytes).unwrap();
		let draft = received.find("unfinished");
		assert!(draft.is_some() && draft < received.find(caption), "{received:?}");
		assert_eq!(received.contains("\x1b[200~"), !modes.is_empty(), "{received:?}");
	}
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

/// A window `size` large with a terminal that the software keyboard slides
/// over, and what its program is told.
struct Slide {
	app:  Tern,
	id:   u64,
	told: flume::Receiver<u16>,
	now:  f64,
}

impl Slide {
	/// `drawn`: what the program wrote so far.
	fn new(size: [f32; 2], drawn: &[u8]) -> Self {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(size[0], size[1], 1.0);
		let (id, told) = Self::program(&mut app, drawn);
		let mut slide = Self { app, id, told, now: 0.0 };
		slide.rest();
		slide
	}

	/// Runs a program that wrote `drawn` in the focused pane, its terminal as
	/// large as another device left it: the pane, and the rows it is told.
	fn program(app: &mut Tern, drawn: &[u8]) -> (u64, flume::Receiver<u16>) {
		struct Program(flume::Sender<u16>);
		impl stencil_term::Link for Program {
			fn write(&mut self, _: &[u8]) {}

			fn resize(&mut self, _: u16, rows: u16, _: u16, _: u16) {
				let _ = self.0.send(rows);
			}

			fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}

		let id = app.session.focus_id().unwrap();
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(drawn);
		let (tx, told) = flume::unbounded();
		let inbox = stencil_term::Inbox::new();
		let term = stencil_term::Terminal::remote(screen, Program(tx), &inbox);
		app.session.pane_mut(id).unwrap().term = Some(term);
		(id, told)
	}

	fn frame(&mut self, ms: f64) -> u16 {
		self.app.render();
		self.now += ms;
		frame_at(&mut self.app, self.now);
		let pane = self.app.session.pane(self.id).unwrap();
		pane.term.as_ref().unwrap().screen().rows()
	}

	/// Lets everything in motion land; the terminal's rows.
	fn rest(&mut self) -> u16 {
		for _ in 0..4 {
			self.frame(1000.0);
		}
		self.frame(1000.0)
	}

	/// The terminal's height (px).
	fn height(&self) -> f32 {
		let handle = self.app.stage.grid_handle(self.id).unwrap();
		self.app.ui.box_size(handle.root()).h
	}

	/// The terminal's rows in windows of `heights`, a frame each, and once
	/// the keyboard has landed; then the rows its program was told.
	fn through<const N: usize>(&mut self, heights: [f32; N]) -> (Vec<u16>, Vec<u16>) {
		self.told.drain().for_each(drop);
		let width = self.app.ui.viewport.w;
		self.app.stage.follow_keyboard(true);
		let mut rows = Vec::new();
		for height in heights {
			self.app.ui.set_viewport(width, height, 1.0);
			rows.push(self.frame(8.0));
		}
		self.app.stage.follow_keyboard(false);
		self.frame(8.0);
		rows.push(self.frame(8.0));
		(rows, self.told.drain().collect())
	}
}

/// As the keyboard slides, every size lasts a frame. A terminal keeps its own
/// until the last one, and that is the one its program hears of: at once, or
/// for a shell at its prompt once it has held.
#[test]
fn a_program_hears_of_one_size_as_the_keyboard_slides() {
	let prompt = b"\x1b]133;A\x07$ \x1b]133;B\x07".as_slice();
	for (drawn, holds) in [(b"output".as_slice(), false), (b"\x1b[?1049h", false), (prompt, true)] {
		let [tall, mid, short] = [800.0, 700.0, 500.0].map(|h| Slide::new([1280.0, h], drawn).rest());
		let mut slide = Slide::new([1280.0, 800.0], drawn);
		let mut told = |from: u16, heights: [f32; 4], to: u16| {
			let (rows, mut told) = slide.through(heights);
			assert_eq!(rows, [from, from, from, from, to]);
			if holds {
				assert_eq!(told, [0; 0], "told before the size held");
				slide.frame(200.0);
				told = slide.told.drain().collect();
			}
			told
		};
		assert_eq!(told(tall, [800.0, 700.0, 600.0, 700.0], mid), [mid]);
		assert_eq!(told(mid, [700.0, 600.0, 550.0, 500.0], short), [short]);
		// Turned around on the way.
		assert_eq!(told(short, [500.0, 600.0, 550.0, 500.0], short), [0; 0]);
		assert_eq!(told(short, [500.0, 600.0, 700.0, 800.0], tall), [tall]);
	}
}

/// A terminal floating in a corner keeps its height as the window's changes,
/// and so its rows.
#[test]
fn a_sliding_keyboard_leaves_a_floating_terminal_alone() {
	let mut slide = Slide::new([1280.0, 800.0], b"");
	slide.app.session.split(crate::layout::Axis::Row);
	let corner = Some(crate::layout::Corner::TopRight);
	assert!(slide.app.session.float(slide.id, None, corner));
	let (rows, height) = (slide.rest(), slide.height());
	for heights in [[800.0, 750.0, 700.0, 650.0], [650.0, 700.0, 750.0, 800.0]] {
		assert_eq!(slide.through(heights), (vec![rows; 5], vec![]));
		assert_eq!(slide.height(), height, "it changed with the window");
	}
}

/// One as tall as its share of the window allows gets shorter with it, once
/// the stage has fitted. Its program hears of the last height alone, also when
/// that one comes as the keyboard lands.
#[test]
fn a_landing_keyboard_gives_a_tall_floating_terminal_one_size() {
	let mut slide = Slide::new([1280.0, 800.0], b"");
	slide.app.session.split(crate::layout::Axis::Row);
	let corner = Some(crate::layout::Corner::TopRight);
	assert!(slide.app.session.float(slide.id, None, corner));
	let tab = slide.app.session.tab_of(slide.id).unwrap();
	slide.app.session.tabs[tab].pips[0].size.h = 2000.0;
	let tall = slide.rest();
	slide.told.drain().for_each(drop);
	slide.app.stage.follow_keyboard(true);
	for height in [800.0, 700.0, 600.0] {
		slide.app.ui.set_viewport(1280.0, height, 1.0);
		assert_eq!(slide.frame(8.0), tall);
	}
	slide.app.stage.follow_keyboard(false);
	slide.app.ui.set_viewport(1280.0, 500.0, 1.0);
	let short = slide.rest();
	assert!(short < tall, "the window's height did not reach it");
	assert_eq!(slide.told.drain().collect::<Vec<_>>(), [short]);
}

/// Below 520 px, as the keyboard leaves a phone, the title bar slims by 8 px:
/// the terminal does not lose or gain what the window does.
#[test]
fn a_program_hears_of_one_size_as_the_phones_title_bar_slims() {
	// One of three heights 6 px apart has a row's edge within those 8 px.
	for full in [700.0, 706.0, 712.0] {
		let mut slide = Slide::new([390.0, full], b"");
		crate::view::phone::Script::Phone(None)
			.run(&mut slide.app)
			.unwrap();
		let (tall, height) = (slide.rest(), slide.height());
		let (rows, told) = slide.through([full, 600.0, 519.0, 440.0]);
		assert_eq!(told, [rows[4]]);
		assert_eq!(slide.rest(), rows[4]);
		assert_eq!(height - slide.height(), full - 440.0 - 8.0);
		let (rows, told) = slide.through([440.0, 519.0, 600.0, full]);
		assert_eq!((rows[4], told), (tall, vec![tall]));
		assert_eq!((slide.rest(), slide.height()), (tall, height));
	}
}

/// A terminal first shown as the keyboard slides has no size to keep. Its grid
/// has no cell yet, or one from when the corner card showed it, with the
/// terminal still as large as another device left it. It takes the window's
/// size in its first frame, and then the one the keyboard lands at.
#[test]
fn a_terminal_first_shown_as_the_keyboard_slides_takes_a_size_at_once() {
	let phone = |height: f32| {
		let mut slide = Slide::new([390.0, height], b"");
		crate::view::phone::Script::Phone(None)
			.run(&mut slide.app)
			.unwrap();
		slide.app.session.new_tab();
		(slide.id, slide.told) = Slide::program(&mut slide.app, b"");
		slide
	};
	let [first, last] = [700.0, 540.0].map(|height| phone(height).rest());
	for watched in [false, true] {
		let mut slide = phone(800.0);
		slide.app.session.select_tab(0);
		slide.rest();
		if watched {
			crate::view::phone_watch::watch(&mut slide.app, slide.id);
			slide.rest();
		}
		let cell = slide
			.app
			.stage
			.grid(&slide.app.ui, slide.id)
			.unwrap()
			.cell();
		assert_eq!(cell.is_some(), watched, "the grid's cell before it shows");
		slide.app.session.select_tab(1);
		let (rows, told) = slide.through([700.0, 650.0, 600.0, 540.0]);
		assert_eq!(rows, [first, first, first, first, last], "watched before: {watched}");
		assert_eq!(told, [first, last], "watched before: {watched}");
	}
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

	let copy =
		Settings { right_click: crate::settings::RightClick::CopyOrPaste, ..Settings::default() };
	assert_eq!(
		GridStyle::of(&copy, false).options.right_click,
		stencil_termview::RightClick::CopyOrPaste
	);
}

#[test]
fn grid_style_wires_terminal_bidi_setting() {
	let auto = Settings::default();
	assert_eq!(GridStyle::of(&auto, false).options.bidi, stencil_termview::BidiMode::Auto);
	let off = Settings { terminal_bidi: crate::settings::TerminalBidi::Off, ..Settings::default() };
	assert_eq!(GridStyle::of(&off, false).options.bidi, stencil_termview::BidiMode::Off);
}

/// A window drawing a remote host's pane, whose program left `screen`; the
/// host's client, the pane and what reaches its program.
#[cfg(desktop)]
fn remote_pane(screen: stencil_term::Screen) -> (Tern, Client, u64, flume::Receiver<Vec<u8>>) {
	remote_pane_at("me@desk", screen)
}

/// [`remote_pane`] of the host at `address`.
#[cfg(desktop)]
fn remote_pane_at(
	address: &str,
	screen: stencil_term::Screen,
) -> (Tern, Client, u64, flume::Receiver<Vec<u8>>) {
	let (client, _) = crate::daemon::client::recording(wire::VERSION, None);
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let welcome = Welcome {
		ids:      1,
		layout:   None,
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  wire::VERSION,
		plugins:  None,
		window:   Some(String::new()),
	};
	app.session
		.attach_client(address, client.clone(), welcome)
		.expect("attaches");
	let pane = app.session.focus_id().expect("its pane");
	let (term, rx) = capture_terminal(screen);
	app.session.pane_mut(pane).unwrap().term = Some(term);
	app.render();
	frame_at(&mut app, 0.0);
	rx.drain().for_each(drop);
	(app, client, pane, rx)
}

/// A screen of 200 numbered lines and "needle".
fn numbered_screen() -> stencil_term::Screen {
	let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
	for n in 0..200 {
		screen.feed(format!("line {n}\r\n").as_bytes());
	}
	screen.feed(b"needle");
	screen
}

/// A lost host's text scrolls, selects, copies and is searched; keys and
/// pastes reach nothing, and a Restart leaves it.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_text_scrolls_and_copies_and_takes_no_input() {
	let mut screen = numbered_screen();
	// The program tracked the mouse and focus.
	screen.feed(b"\x1b[?1000h\x1b[?1004h");
	let (mut app, client, pane, rx) = remote_pane(screen);
	let rows = |app: &Tern| {
		let pane = app.session.pane(pane).unwrap();
		let term = pane.term.as_ref().or(pane.ended.as_ref());
		term.expect("a screen").screen().rows()
	};
	let live = rows(&app);

	client.lose();
	app.session.poll();
	let kept = app.session.pane(pane).unwrap().ended.as_ref();
	let text = kept.map_or_default(|term| term.screen().scrollback_text());
	assert!(
		text.contains("line 0\n") && text.contains("needle"),
		"the lost host's text stays: {text:?}"
	);
	app.render();
	frame_at(&mut app, 100.0);
	let shown = |app: &Tern| {
		let pane = app.session.pane(pane).unwrap();
		assert!(pane.term.is_none() && !pane.alive() && pane.exited.is_none(), "no live one");
		pane
			.ended
			.as_ref()
			.expect("its text stays")
			.screen()
			.display_offset()
	};
	assert_eq!(shown(&app), 0);
	let root = app.stage.pane_root(pane).expect("its view");
	assert!(app.ui.has_class(root, "kept"));
	frame_at(&mut app, 150.0);
	let kept = rows(&app);
	assert!(kept < live, "its last rows stay in sight below the card: {kept} of {live}");

	Command::ScrollTop.run(&mut app);
	frame_at(&mut app, 200.0);
	let top = shown(&app);
	assert!(top > 100, "it scrolls: {top}");

	// The grid's own handlers borrow it as well.
	app.stage.lend_terms(&mut app.session);
	app.stage.reclaim_terms(&mut app.session);
	assert_eq!(shown(&app), top);

	let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
	kept.write(b"typed");
	kept.paste("pasted", Vec::new());
	let _ = kept.focus(true);
	assert!(!kept.screen().mouse_reporting(), "a drag selects");
	assert!(kept.screen_mut().select_all());
	let text = kept.screen().selection_text().expect("selected");
	assert!(text.contains("line 0\n") && text.contains("needle"), "{text}");
	assert!(crate::view::keys::copy(&mut app, pane), "it copies");
	let sent: Vec<u8> = rx.drain().flatten().collect();
	assert!(!sent.windows(5).any(|w| w == b"typed" || w == b"paste"), "input goes nowhere");

	crate::view::find::open(&mut app);
	crate::view::find::set_query(&mut app, "needle");
	let missed = |app: &Tern| !app.ui.query_all(".tn-find.none").unwrap().is_empty();
	assert!(!missed(&app), "it is found");
	crate::view::find::set_query(&mut app, "nowhere to be found");
	assert!(missed(&app));
	crate::view::find::close(&mut app);

	app.session.restart(pane);
	shown(&app);
}

/// Presses `key` where focus is, as a window's turn does.
fn press_in_window(app: &mut Tern, key: Key, mods: Modifiers) {
	super::super::keys::publish(app);
	app.stage.lend_terms(&mut app.session);
	app.ui.handle_input(InputEvent::KeyDown {
		key,
		mods,
		repeat: false,
		physical: Default::default(),
	});
	app.stage.reclaim_terms(&mut app.session);
	deliver(app);
}

/// ↵ in a lost host's text connects the host again, as its card's Retry says;
/// any other key leaves the host lost.
#[cfg(desktop)]
#[test]
fn enter_in_a_lost_hosts_text_connects_the_host_again() {
	use crate::session::hosts::{HostState, host_of};

	let config = tempfile::tempdir().expect("config dir");
	// SAFETY: nextest runs each test in its own process.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, config.path()) };
	// Nothing listens there.
	let (mut app, client, pane, _rx) = remote_pane_at("me@127.0.0.1:1", numbered_screen());
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	let input = app.stage.grid(&app.ui, pane).unwrap().input();
	app.ui.focus(input);
	let state_after = |app: &mut Tern, key| {
		press_in_window(app, key, Modifiers::default());
		app.session.host(host_of(pane)).unwrap().link.state.clone()
	};
	let typed = state_after(&mut app, Key::Char('z'));
	assert!(matches!(typed, HostState::Failed(_)), "{typed:?}");
	assert_eq!(state_after(&mut app, Key::Enter), HostState::Connecting);
	assert!(app.session.pane(pane).unwrap().ended.is_some(), "its text stays meanwhile");
}

/// ↵ in the find bar over a lost host's text only steps through the matches,
/// as ⌘G does; once the bar is closed, ↵ in the pane connects the host again.
#[cfg(desktop)]
#[test]
fn enter_in_find_steps_a_lost_hosts_text_and_leaves_the_host_lost() {
	use crate::{
		session::hosts::{HostState, host_of},
		view::find,
	};

	let config = tempfile::tempdir().expect("config dir");
	// SAFETY: nextest runs each test in its own process.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, config.path()) };
	// Nothing listens there.
	let (mut app, client, pane, _rx) = remote_pane_at("me@127.0.0.1:1", numbered_screen());
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	let state = |app: &Tern| app.session.host(host_of(pane)).unwrap().link.state.clone();
	let current = |app: &Tern| find::state(app).expect("find is open").2.expect("a match");

	find::open(&mut app);
	find::set_query(&mut app, "line 1");
	assert!(find::has_focus(&app));
	let first = current(&app);
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	let second = current(&app);
	assert_ne!(second, first, "↵ steps");
	assert!(matches!(state(&app), HostState::Failed(_)), "{:?}", state(&app));
	press_in_window(&mut app, Key::Char('g'), Modifiers { primary: true, ..Modifiers::default() });
	assert_ne!(current(&app), second, "⌘G steps");
	assert!(matches!(state(&app), HostState::Failed(_)), "{:?}", state(&app));

	find::close(&mut app);
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert_eq!(state(&app), HostState::Connecting);
}

/// ↵ in the find bar or another text field leaves an exited shell as it is;
/// back in the pane, it restarts the shell.
#[test]
fn enter_in_a_field_leaves_an_exited_shell() {
	use crate::view::find;

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.render();
	let id = app.session.focus_id().expect("a pane");
	let (term, _rx) = capture_terminal(numbered_screen());
	app.session.pane_mut(id).unwrap().term = Some(term);
	app.render();
	frame_at(&mut app, 0.0);
	let pane = app.session.pane_mut(id).unwrap();
	pane.ended = pane.term.take();
	pane.exited = Some(1);
	app.render();
	let exited = |app: &Tern| app.session.pane(id).unwrap().exited;

	find::open(&mut app);
	find::set_query(&mut app, "needle");
	assert!(find::has_focus(&app));
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert_eq!(exited(&app), Some(1), "find keeps ↵");
	find::close(&mut app);

	let field = app.ui.create(stencil_ui::Tag::Input);
	let body = app.ui.body();
	app.ui.append(body, field);
	app.ui.focus(field);
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert_eq!(exited(&app), Some(1), "a field keeps ↵");

	// Tern's code and Markdown editors are no form fields.
	let editor = app.ui.create(stencil_ui::Tag::Div);
	app.ui.set_attr(editor, "tabindex", "0");
	app.ui.append(body, editor);
	let context = stencil_ui::EditContext { multiline: true, read_only: false };
	app.ui.set_edit_context(editor, Some(context));
	app.ui.focus(editor);
	assert_eq!(app.ui.focused(), Some(editor));
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert_eq!(exited(&app), Some(1), "an editor keeps ↵");
	app.ui.remove(editor);
	app.ui.focus(field);

	// Its ↵ closes the field, which gives the pane focus before the window
	// runs the key.
	app.ui
		.on_event(field, stencil_ui::EventKind::KeyDown, move |doc, _| {
			crate::view::defer(doc, move |app| {
				app.ui.remove(field);
				focus_grid(app);
			});
		});
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert!(!app.ui.contains(field));
	assert_eq!(exited(&app), Some(1), "a closed field's ↵ is not the pane's");

	press_in_window(&mut app, Key::Enter, Modifiers::default());
	assert_eq!(exited(&app), None, "↵ in the pane restarts it");
}

/// The room the card takes and a window made smaller cut nothing of a lost
/// host's full-screen program: its rows scroll and rewrap.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_full_screen_program_keeps_its_last_rows() {
	let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
	let (mut app, client, pane, _rx) = remote_pane(screen);
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	let screen = term.screen_mut();
	let (cols, rows) = (screen.cols(), screen.rows());
	screen.feed(b"\x1b[?1049h");
	for row in 1..rows {
		screen.feed(format!("\x1b[{row};1Hrow {row}.").as_bytes());
	}
	let status = format!("status{:->1$}", "end", usize::from(cols) - "status".len());
	screen.feed(format!("\x1b[{rows};1H{status}").as_bytes());

	client.lose();
	app.session.poll();
	let mut t = 100.0;
	for (w, h) in [(1280.0, 800.0), (800.0, 500.0)] {
		app.ui.set_viewport(w, h, 1.0);
		app.render();
		for _ in 0..3 {
			frame_at(&mut app, t);
			t += 100.0;
		}
		let kept = app.session.pane(pane).unwrap().ended.as_ref().unwrap();
		assert!(kept.screen().rows() < rows, "the text has less room");
		let text = kept.screen().scrollback_text();
		assert!(text.contains("row 1.\n") && text.contains(&status), "{w}x{h}: {text}");
	}
	let screen = |app: &Tern| {
		let ended = app.session.pane(pane).unwrap().ended.as_ref();
		(ended.unwrap().screen().cols(), ended.unwrap().screen().display_offset())
	};
	assert!(screen(&app).0 < cols, "it is narrower");
	Command::ScrollTop.run(&mut app);
	assert!(screen(&app).1 > 0, "its first rows are in reach");
}

/// Commands and find leave the last screen of a program that exited alone,
/// as its grid does.
#[test]
fn an_exited_programs_screen_does_not_scroll_or_search() {
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let id = app.session.focus_id().expect("a pane");
	let (term, _rx) = capture_terminal(numbered_screen());
	app.session.pane_mut(id).unwrap().term = Some(term);
	app.render();
	frame_at(&mut app, 0.0);
	let pane = app.session.pane_mut(id).unwrap();
	pane.ended = pane.term.take();
	pane.exited = Some(1);
	app.render();
	frame_at(&mut app, 100.0);

	Command::ScrollTop.run(&mut app);
	let ended = app.session.pane(id).unwrap().ended.as_ref().unwrap();
	assert_eq!(ended.screen().display_offset(), 0);
	crate::view::find::open(&mut app);
	crate::view::find::set_query(&mut app, "needle");
	assert!(!app.ui.query_all(".tn-find.none").unwrap().is_empty());
}

/// A lost host's app that drew a full-screen surface stays: it is in sight,
/// scrolls with the shell's text, copies and is searched.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_full_screen_surface_keeps_its_text() {
	for alt in [false, true] {
		let (mut app, client, pane, _rx) = remote_pane(surface_screen());
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		term.screen_mut().feed(b"$ deploys\r\n");
		if alt {
			term.screen_mut().feed(b"\x1b[?1049h");
		}
		let open = serde_json::json!({"id": "app", "mode": "screen"});
		let frame = serde_json::json!({"sf": "app", "s": 1, "ops": [
			["add", "main", "app", null, {"id": "main", "k": "col", "c": [
				{"id": "row", "k": "text", "p": {"text": "needle is healthy"}}]}],
			["add", "dock", "app", null, {"id": "dock", "k": "col", "c": [
				{"id": "foot", "k": "text", "p": {"text": "q quits"}}]}],
		]});
		term
			.screen_mut()
			.feed(format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		app.render();
		frame_at(&mut app, 100.0);

		client.lose();
		app.session.poll();
		app.render();
		for t in 2..8 {
			frame_at(&mut app, f64::from(t) * 100.0);
		}
		let root = app.stage.pane_root(pane).expect("its view");
		let pane_box = app.ui.rect(root).raw();
		for id in ["row", "foot"] {
			let nodes = app
				.ui
				.query_all(&format!(".tn-pane.kept [data-id='{id}']"))
				.unwrap();
			assert_eq!(nodes.len(), 1, "{id} is drawn once, alt={alt}");
			let at = app.ui.rect(nodes[0]).raw();
			assert!(
				at.h > 0.0 && at.y >= pane_box.y && at.bottom() <= pane_box.bottom(),
				"{id}: {at:?}"
			);
		}
		crate::view::find::open(&mut app);
		crate::view::find::set_query(&mut app, "needle");
		assert!(app.ui.query_all(".tn-find.none").unwrap().is_empty(), "it is found");
		crate::view::find::close(&mut app);
		let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
		assert!(kept.screen_mut().select_all());
		let text = kept.screen().selection_text().expect("selected");
		assert!(
			text.contains("$ deploys\n") && text.contains("needle is healthy\nq quits"),
			"{text}"
		);
	}
}

/// A sleeping chat on screen when its host is lost is text like any other: its
/// controls ask nothing of the program for when the host is back, and
/// scrolling through it loses none of it.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_sleeping_chat_keeps_its_text_and_takes_no_clicks() {
	let (mut app, client, pane, _rx) = remote_pane(surface_screen());
	// So tall that asleep it holds its whole transcript.
	app.ui.set_viewport(1280.0, 1600.0, 1.0);
	let button = serde_json::json!({"sf": "s1", "s": 2, "ops": [
		["add", "go", "main", null, {"id": "go", "k": "button", "p": {"label": "Go"}}]]});
	let mut drawn = chat_surface(20);
	drawn.extend_from_slice(format!("\x1b_tsp;f;{button}\x1b\\").as_bytes());
	let (meta, _) = frozen("s1", &drawn, b"$ omp\r\n", usize::MAX);
	fall_asleep(&mut app, pane, meta);
	assert!(app.session.pane(pane).unwrap().term.is_some(), "it is on screen");

	client.lose();
	app.session.poll();
	app.ui.set_viewport(1280.0, 500.0, 1.0);
	app.render();
	let mut t = 100.0;
	let mut play = |app: &mut Tern| {
		for _ in 0..6 {
			frame_at(app, t);
			deliver(app);
			t += 100.0;
		}
	};
	play(&mut app);
	let go = app.ui.query_all(".tn-pane.kept [data-id='go']").unwrap()[0];
	app.ui.click(go);
	play(&mut app);
	let kept = app.session.pane(pane).unwrap();
	assert!(!kept.wake_input.as_ref().is_some_and(|q| q.pending()), "no click waits for the host");

	Command::ScrollTop.run(&mut app);
	play(&mut app);
	let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
	assert!(kept.screen_mut().select_all());
	let text = kept.screen().selection_text().expect("selected");
	assert!(text.starts_with("$ omp\nQuestion 0\n"), "{text}");
	assert!(text.contains("Answer 19 part 2 Needle"), "{text}");
}

/// The pane's host is back: its program shows a chat again, in the view that
/// showed the kept text. What reaches that program.
#[cfg(desktop)]
fn host_back(app: &mut Tern, pane: u64, screen: stencil_term::Screen) -> flume::Receiver<Vec<u8>> {
	let (term, rx) = capture_terminal(screen);
	let p = app.session.pane_mut(pane).unwrap();
	p.ended = None;
	p.error = None;
	p.install_mirror(term);
	rx
}

/// [`chat_surface`]'s program takes `edit` events, and its composer has a
/// button `go`.
#[cfg(desktop)]
fn composer_screen() -> stencil_term::Screen {
	let mut screen = surface_screen();
	screen.feed(
		b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"omp\",\"features\":[\"edit\"]}\x1b\\",
	);
	screen.feed(&chat_surface(1));
	let button = serde_json::json!({"sf": "s1", "s": 2, "ops": [
		["add", "go", "composer", null, {"id": "go", "k": "button", "p": {"label": "Go"}}]]});
	screen.feed(format!("\x1b_tsp;f;{button}\x1b\\").as_bytes());
	screen
}

/// A click on a lost chat's composer is no input for the program that runs
/// once the host is back.
#[cfg(desktop)]
#[test]
fn a_click_in_a_lost_chats_composer_never_reaches_a_program() {
	let (mut app, client, pane, _rx) = remote_pane(composer_screen());
	client.lose();
	app.session.poll();
	let mut t = 100.0;
	let mut play = |app: &mut Tern| {
		for _ in 0..4 {
			app.render();
			frame_at(app, t);
			deliver(app);
			t += 100.0;
		}
	};
	play(&mut app);
	let go = app.ui.query_all(".tn-pane.kept [data-id='go']").unwrap()[0];
	assert!(app.ui.click(go));
	play(&mut app);
	let kept = app.session.pane(pane).unwrap();
	assert!(!kept.wake_input.as_ref().is_some_and(|q| q.pending()), "no click waits for the host");

	let rx = host_back(&mut app, pane, composer_screen());
	app.session.poll();
	play(&mut app);
	let heard: Vec<u8> = rx.drain().flatten().collect();
	assert!(
		captured_events(&heard)
			.iter()
			.all(|event| event["ev"] != "action"),
		"{heard:?}"
	);
}

/// A prompt sent and a button clicked in a sleeping chat wait for its wake. The
/// host lost meanwhile, asleep still or with the woken program yet to draw, the
/// prompt is an unsent draft, and the program hears neither once the host is
/// back.
#[cfg(desktop)]
#[test]
fn input_waiting_for_a_wake_goes_with_its_lost_host() {
	use super::super::{composer, draft as editor};

	for woken in [false, true] {
		let (mut app, client, pane, _rx) = remote_pane(surface_screen());
		// So tall that the whole transcript is in sight.
		app.ui.set_viewport(1280.0, 1600.0, 1.0);
		let button = serde_json::json!({"sf": "s1", "s": 2, "ops": [
			["add", "go", "main", null, {"id": "go", "k": "button", "p": {"label": "Go"}}]]});
		let mut drawn = chat_surface(4);
		drawn.extend_from_slice(format!("\x1b_tsp;f;{button}\x1b\\").as_bytes());
		let (mut meta, _) = frozen("s1", &drawn, b"", usize::MAX);
		let file = std::env::temp_dir()
			.join("original.jsonl")
			.to_string_lossy()
			.into_owned();
		meta.omp_session_file = Some(file.clone());
		fall_asleep(&mut app, pane, meta);
		let mut t = 100.0;
		let mut play = |app: &mut Tern| {
			for _ in 0..4 {
				app.render();
				frame_at(app, t);
				deliver(app);
				t += 100.0;
			}
		};
		play(&mut app);
		let go = app.ui.query_all(".tn-pane [data-id='go']").unwrap()[0];
		assert!(app.ui.click(go));
		play(&mut app);
		let waits = |app: &Tern| {
			let queue = app.session.pane(pane).unwrap().wake_input.as_ref();
			queue.is_some_and(|q| q.pending())
		};
		assert!(waits(&app), "the click waits for the wake");
		assert!(composer::insert(&mut app, "deploy it"));
		assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
		assert_eq!(draft(&app, pane), Some(""), "sent, as far as the screen shows");
		if woken {
			let p = app.session.pane_mut(pane).unwrap();
			(p.hibernated, p.waking, p.hibernate_meta) = (false, false, None);
			host_back(&mut app, pane, surface_screen());
			app.session.poll();
			assert!(waits(&app), "its program has drawn no composer yet");
		}

		client.lose();
		app.session.poll();
		play(&mut app);
		assert!(app.session.pane(pane).unwrap().ended.is_some());
		let rx = host_back(&mut app, pane, replacement_chat(&file));
		app.session.poll();
		play(&mut app);
		let heard: Vec<u8> = rx.drain().flatten().collect();
		let events = captured_events(&heard);
		assert!(!events.is_empty(), "the program hears its window, woken={woken}");
		let input = |ev: &serde_json::Value| ev == "edit" || ev == "send" || ev == "action";
		assert!(!events.iter().any(|e| input(&e["ev"])), "woken={woken}: {events:?}");
		assert!(!heard.contains(&b'\r'), "no Return, woken={woken}");
		assert_eq!(editor::state(&mut app)["text"], "deploy it", "woken={woken}");
	}

	// Typed on in the program's own composer, before it took the prompt.
	for (sent, more) in [(false, " now"), (true, "next")] {
		let (mut app, client, pane, _rx) = remote_pane(surface_screen());
		app.ui.set_viewport(1280.0, 1600.0, 1.0);
		let (meta, _) = frozen("s1", &chat_surface(4), b"", usize::MAX);
		fall_asleep(&mut app, pane, meta);
		let mut t = 100.0;
		let mut play = |app: &mut Tern| {
			for _ in 0..4 {
				app.render();
				frame_at(app, t);
				deliver(app);
				t += 100.0;
			}
		};
		play(&mut app);
		assert!(composer::insert(&mut app, "deploy it"));
		if sent {
			assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
		}
		let mut screen = editing_chat(1);
		screen.feed(
			b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"ed\",{\"sendable\":false}]]}\x1b\\",
		);
		let p = app.session.pane_mut(pane).unwrap();
		(p.hibernated, p.waking, p.hibernate_meta) = (false, false, None);
		let _rx = host_back(&mut app, pane, screen);
		app.session.poll();
		play(&mut app);
		super::super::keys::publish(&mut app);
		app.stage.lend_terms(&mut app.session);
		app.ui.handle_input(InputEvent::Text(more.to_owned()));
		app.stage.reclaim_terms(&mut app.session);
		play(&mut app);
		let field = app.ui.query_all(".tn-pane [data-id='ed']").unwrap()[0];
		let shown = app.ui.text_content(field);
		// The held draft with the typing in it, once; a sent one left the field.
		let held = if sent { "next" } else { "deploy it now" };
		assert!(shown.contains(held), "{shown:?} lacks {held:?}");
		assert_eq!(shown.matches(more).count(), 1, "{shown:?}, sent={sent}");
		assert_eq!(shown.contains("deploy"), !sent, "{shown:?}");

		client.lose();
		app.session.poll();
		play(&mut app);
		let draft = app.session.pane(pane).unwrap().unsent.clone();
		let draft = draft.expect("a recovered draft");
		assert!(draft.starts_with("deploy it") && draft.ends_with(more), "{draft:?}, sent={sent}");
		let field = app.ui.query_all(".tn-pane.kept [data-id='ed']").unwrap()[0];
		let shown = app.ui.text_content(field);
		assert!(shown.contains(&draft), "{shown:?} lacks {draft:?}, sent={sent}");
	}
}

/// The phone's bar over a remote pane that ended says what it does: with the
/// host there, it starts a program in place of the text; with the host lost,
/// it calls the host.
#[cfg(desktop)]
#[test]
fn a_phone_offers_reconnect_only_while_the_host_is_lost() {
	let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
	app.ui.set_viewport(390.0, 844.0, 3.0);
	crate::view::phone::Script::Phone(None)
		.run(&mut app)
		.unwrap();
	let offered = |app: &mut Tern, t: f64| {
		app.render();
		frame_at(app, t);
		let button = app.ui.query_all(".ta-exit .ta-primary").unwrap()[0];
		app.ui.text_content(button)
	};
	let p = app.session.pane_mut(pane).unwrap();
	p.term = None;
	p.error = Some(String::from("The session is gone"));
	assert_eq!(offered(&mut app, 100.0), "Retry");
	client.lose();
	app.session.poll();
	assert_eq!(offered(&mut app, 200.0), "Reconnect");
}

/// The link of a program that exited, with its status.
#[cfg(desktop)]
struct Exited(Option<i32>);

#[cfg(desktop)]
impl stencil_term::Link for Exited {
	fn write(&mut self, bytes: &[u8]) {
		panic!("{bytes:?} for a program that exited");
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
		panic!("{text:?} for a program that exited");
	}

	fn exit_status(&mut self) -> Option<i32> {
		self.0
	}

	fn clear(&mut self) {}
}

/// What the user does with a recovered draft while its host is lost.
#[cfg(desktop)]
#[derive(Clone, Copy, Debug)]
enum Look {
	Never,
	Edit(&'static str),
	Discard,
}

/// What was typed into a sleeping chat, sent or not, shows as a draft in the
/// text of its lost host. The draft editor waits until a program is back.
#[cfg(desktop)]
#[test]
fn a_sleeping_chats_draft_waits_in_the_text_of_its_lost_host() {
	draft_waits(false, "original.jsonl", None, Look::Never);
	draft_waits(true, "original.jsonl", None, Look::Never);
}

/// That draft is never sent to another chat, and shows also over a program that
/// has exited.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_draft_opens_over_another_chat_or_an_exited_one() {
	draft_waits(true, "unrelated.jsonl", None, Look::Never);
	draft_waits(true, "original.jsonl", Some(2), Look::Never);
}

/// The draft editor, closed over a lost host's text, opens again once the text
/// is gone, and the text shows the draft as the user edited it.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_text_shows_its_draft_as_edited() {
	draft_waits(true, "original.jsonl", None, Look::Edit("deploy it tomorrow"));
}

/// A draft emptied or discarded over a lost host's text is gone from the text
/// too, and the editor stays closed.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_text_drops_an_emptied_or_discarded_draft() {
	draft_waits(true, "original.jsonl", None, Look::Edit(""));
	draft_waits(true, "original.jsonl", None, Look::Discard);
}

/// Types "deploy it" into a sleeping chat, `sent` or not, loses its host, does
/// `look` with the draft and has the host come back with chat `back`, whose
/// program has `exited` or runs. The draft is seen throughout and never sent.
#[cfg(desktop)]
fn draft_waits(sent: bool, back: &str, exited: Option<i32>, look: Look) {
	use stencil_ui::EditCommand;

	use super::super::{composer, draft as editor};

	let chat = |name: &str| {
		std::env::temp_dir()
			.join(name)
			.to_string_lossy()
			.into_owned()
	};
	let case = format!("sent={sent} back={back} exited={exited:?} {look:?}");
	let (mut app, client, pane, _rx) = remote_pane(surface_screen());
	let (mut meta, _) = frozen("s1", &chat_surface(4), b"", usize::MAX);
	meta.omp_session_file = Some(chat("original.jsonl"));
	fall_asleep(&mut app, pane, meta);
	let mut t = 100.0;
	let mut play = |app: &mut Tern| {
		for _ in 0..4 {
			app.render();
			frame_at(app, t);
			deliver(app);
			t += 100.0;
		}
	};
	play(&mut app);
	assert!(composer::insert(&mut app, "deploy it"));
	if sent {
		assert!(composer::key(&mut app, &KeyPress::new(Key::Enter, Modifiers::default())));
	}
	play(&mut app);

	client.lose();
	app.session.poll();
	play(&mut app);
	assert!(!editor::is_open(&app), "the host may still come back, {case}");
	let field = app.ui.query_all(".tn-pane.kept [data-id='ed']").unwrap()[0];
	let shown = app.ui.text_content(field);
	assert!(shown.contains("deploy it"), "{shown:?}, {case}");
	assert!(editor::available(&app), "it opens when asked for, {case}");

	let left = match look {
		Look::Never => "deploy it",
		Look::Edit(text) => text,
		Look::Discard => "",
	};
	if !matches!(look, Look::Never) {
		assert!(editor::open(&mut app, pane));
		play(&mut app);
		if let Look::Edit(text) = look {
			app.ui
				.handle_input(InputEvent::Command(EditCommand::SelectAll));
			app.ui
				.handle_input(InputEvent::Command(EditCommand::DeleteBackward));
			app.ui.handle_input(InputEvent::Text(text.to_owned()));
			play(&mut app);
			assert_eq!(editor::state(&mut app)["text"], text, "{case}");
		}
		if matches!(look, Look::Discard) {
			let discard = app.ui.query_all(".tn-draft-discard").unwrap()[0];
			assert!(app.ui.click(discard));
		} else {
			assert!(editor::close(&mut app));
		}
		play(&mut app);
		assert!(!editor::is_open(&app), "it stays closed, {case}");
		let kept = app.session.pane(pane).unwrap().ended.as_ref().unwrap();
		let mut surfaces = kept.screen().surfaces().iter();
		let field = surfaces.find_map(|s| s.doc().get("ed")).unwrap();
		assert_eq!(field.text(), left, "{case}");
		let field = app.ui.query_all(".tn-pane.kept [data-id='ed']").unwrap()[0];
		let shown = app.ui.text_content(field);
		assert_eq!(shown.contains("deploy it"), !left.is_empty(), "{shown:?}, {case}");
		assert!(shown.contains(left), "{shown:?}, {case}");
		assert_eq!(editor::available(&app), !left.is_empty(), "{case}");
	}

	let rx = host_back(&mut app, pane, replacement_chat(&chat(back)));
	if exited.is_some() {
		let p = app.session.pane_mut(pane).unwrap();
		p.term = Some(stencil_term::Terminal::remote(
			replacement_chat(&chat(back)),
			Exited(exited),
			&stencil_term::Inbox::new(),
		));
	}
	app.session.poll();
	play(&mut app);
	assert_eq!(app.session.pane(pane).unwrap().exited, exited, "{case}");
	let heard: Vec<u8> = rx.drain().flatten().collect();
	assert!(exited.is_some() || !heard.is_empty(), "the program hears its window, {case}");
	assert!(!String::from_utf8_lossy(&heard).contains("deploy it"), "{case}");
	assert!(!heard.contains(&b'\r'), "no Return, {case}");
	if left.is_empty() {
		assert!(!editor::is_open(&app), "nothing is left to send, {case}");
		return;
	}
	assert_eq!(editor::state(&mut app)["text"], left, "{case}");
	let hint = app.ui.query_all(".tn-draft-hint").unwrap()[0];
	let hint = app.ui.text_content(hint);
	assert_eq!(hint, tr!("stage.draft.unsent_lost_hint"), "{case}");
}

/// A chat whose agent ran a tool and a subagent as its host was lost stands
/// still on a Workplane and among the parked panes: nothing says that it works
/// or waits on them.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_chat_does_not_look_at_work_on_its_cards() {
	let mut screen = chat_screen(1);
	let running = serde_json::json!({"sf": "s1", "s": 2, "ops": [
		["add", "sub", "main", null, {"id": "sub", "k": "agent", "p": {
			"name": "Map", "status": "running"}}],
		["add", "run", "main", null, {"id": "run", "k": "tool", "p": {
			"name": "bash", "title": "Bash", "status": "running"}}]]});
	screen.feed(format!("\x1b_tsp;f;{running}\x1b\\").as_bytes());
	let (mut app, client, pane, _rx) = remote_pane(screen);
	let mut t = 100.0;
	let mut play = |app: &mut Tern| {
		for _ in 0..4 {
			app.render();
			frame_at(app, t);
			deliver(app);
			t += 100.0;
		}
	};
	let count = |app: &Tern, selector: &str| app.ui.query_all(selector).unwrap().len();
	let does = |app: &Tern| {
		let act = app.ui.query_all(".wp-sheet .wp-foot .act").unwrap()[0];
		app.ui.text_content(act)
	};

	let plane = app.session.new_workplane();
	assert!(app.session.lay(pane, plane, None));
	play(&mut app);
	assert_eq!(count(&app, ".wp-sheet.live"), 1, "it waits on its subagent");
	let waits = does(&app);

	let parked = |app: &mut Tern, play: &mut dyn FnMut(&mut Tern)| {
		assert!(app.session.park_pane(pane));
		super::super::park::raise(app);
		play(app);
		assert_eq!(count(app, ".pk-hc .pk-ticks i"), 1, "its tool call");
		let now = count(app, ".pk-hc .pk-ticks .now");
		super::super::park::close_now(app);
		assert!(app.session.lay(pane, plane, None));
		play(app);
		now
	};
	assert_eq!(parked(&mut app, &mut play), 1, "its tool runs");

	client.lose();
	app.session.poll();
	play(&mut app);
	assert!(app.session.pane(pane).unwrap().ended.is_some());
	assert_eq!(count(&app, ".wp-sheet"), 1);
	assert_eq!(count(&app, ".wp-sheet.live"), 0, "no program works");
	assert_ne!(does(&app), waits);
	assert_eq!(parked(&mut app, &mut play), 0, "no tool runs");
}

/// The link of a program whose host is reconnecting.
#[cfg(desktop)]
struct Down;
impl stencil_term::Link for Down {
	fn write(&mut self, _: &[u8]) {}

	fn holds_input(&self) -> bool {
		true
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// [`composer_screen`] with a Send button.
#[cfg(desktop)]
fn send_screen() -> stencil_term::Screen {
	let mut screen = composer_screen();
	let send = serde_json::json!({"sf": "s1", "s": 3, "ops": [
	["add", "send", "composer", null, {"id": "send", "k": "kbd", "p": {
		"role": "omp.composer.send", "keys": ["enter"], "actions": {"click": "send"},
	}}]]});
	screen.feed(format!("\x1b_tsp;f;{send}\x1b\\").as_bytes());
	screen
}

/// What was pressed while the link was lost goes with the host, also when its
/// tab is out of sight until the host is back: a Send, a click no frame drew
/// after, and a Return behind the draft it would send. So does a Send in a
/// tmux pane drawn over its client.
#[cfg(desktop)]
#[test]
fn a_send_waiting_in_a_hidden_tab_never_reaches_a_later_program() {
	use crate::{
		daemon::wire::{TmuxOverlay, TmuxView},
		session::tmux::{Mirror, Tmux},
	};

	let down = || stencil_term::Terminal::remote(send_screen(), Down, &stencil_term::Inbox::new());
	for tmux in [false, true] {
		let (mut app, client, pane, _rx) = remote_pane(surface_screen());
		let mirror = pane + 1000;
		let screen = app
			.session
			.pane(pane)
			.unwrap()
			.term
			.as_ref()
			.unwrap()
			.screen();
		let (cols, rows) = (screen.cols(), screen.rows());
		let shows = |app: &mut Tern, term| {
			let p = app.session.pane_mut(pane).unwrap();
			let at = TmuxOverlay { pane: mirror, col: 0, row: 0, cols, rows, active: true };
			let view = TmuxView {
				cols,
				rows,
				overlays: vec![at],
				mirrors: vec![mirror],
				..TmuxView::default()
			};
			p.tmux = Some(Tmux { view, mirrors: vec![Mirror { id: mirror, term: Some(term) }] });
		};
		if tmux {
			shows(&mut app, down());
		} else {
			app.session.pane_mut(pane).unwrap().term = Some(down());
		}
		let mut t = 100.0;
		let mut play = |app: &mut Tern| {
			for _ in 0..4 {
				app.render();
				frame_at(app, t);
				deliver(app);
				t += 100.0;
			}
		};
		let click = |app: &mut Tern, id: &str| {
			let node = app
				.ui
				.query_all(&format!(".tn-pane [data-id='{id}']"))
				.unwrap()[0];
			assert!(app.ui.click(node));
			app.stage.reclaim_terms(&mut app.session);
			deliver(app);
		};
		play(&mut app);
		if !tmux {
			let Tern { ui, session, stage, .. } = &mut app;
			let term = session.pane(pane).unwrap().term.as_ref().unwrap();
			let views = stage.surfaces_only_mut(pane).unwrap();
			let view = views.live_mut(term).unwrap();
			view.sent(ui, tern_surface::EditSent::Text("my draft"));
			play(&mut app);
			let input = app.stage.grid(&app.ui, pane).unwrap().input();
			app.ui.focus(input);
			press_in_window(&mut app, Key::Enter, Modifiers::default());
		}
		click(&mut app, "send");
		play(&mut app);
		// No frame draws between this click and the switch.
		click(&mut app, "go");
		app.session.new_tab();
		play(&mut app);
		let hidden = |app: &Tern| {
			let root = app.stage.pane_root(pane).expect("its view");
			app.ui.has_class(root, "off")
		};
		assert!(hidden(&app));

		client.lose();
		app.session.poll();
		play(&mut app);
		assert!(app.session.pane(pane).unwrap().ended.is_some() && hidden(&app));
		let rx = if tmux {
			let (term, rx) = capture_terminal(send_screen());
			host_back(&mut app, pane, surface_screen());
			shows(&mut app, term);
			rx
		} else {
			host_back(&mut app, pane, send_screen())
		};
		app.session.poll();
		play(&mut app);
		app.session.focus(pane);
		play(&mut app);
		assert!(!hidden(&app));
		let heard: Vec<u8> = rx.drain().flatten().collect();
		let events = captured_events(&heard);
		assert!(!events.is_empty(), "the program hears its window, tmux={tmux}");
		assert!(events.iter().all(|event| event["ev"] != "action"), "tmux={tmux}: {events:?}");
		assert!(!heard.contains(&b'\r'), "no Return");
	}
}

/// What was typed into a chat out of sight as its host is lost, a draft or
/// text its program could not read yet, joins the kept text: it outlives a
/// memory warning that takes the chat's views, and reaches no later program,
/// shown before the host is back or not.
#[cfg(desktop)]
#[test]
fn typing_in_a_hidden_chat_joins_its_lost_hosts_text() {
	for (typeahead, read) in [(false, false), (false, true), (true, false), (true, true)] {
		let (mut app, client, pane, _rx) = remote_pane(surface_screen());
		let mut screen = composer_screen();
		if typeahead {
			let set = serde_json::json!({"sf": "s1", "s": 3, "ops": [
				["set", "ed", {"typeahead": true}]]});
			screen.feed(format!("\x1b_tsp;f;{set}\x1b\\").as_bytes());
		}
		app.session.pane_mut(pane).unwrap().term =
			Some(stencil_term::Terminal::remote(screen, Down, &stencil_term::Inbox::new()));
		let mut t = 100.0;
		let mut play = |app: &mut Tern| {
			for _ in 0..4 {
				app.render();
				frame_at(app, t);
				deliver(app);
				t += 100.0;
			}
		};
		play(&mut app);
		let input = app.stage.grid(&app.ui, pane).unwrap().input();
		app.ui.focus(input);
		assert!(crate::view::composer::insert(&mut app, "my draft"));
		app.session.new_tab();
		play(&mut app);

		client.lose();
		app.session.poll();
		play(&mut app);
		if read {
			app.system_event(&SystemEvent::Power(PowerEvent::LowMemory));
			assert!(app.stage.surfaces(pane).unwrap().is_empty(), "nothing holds its views");
			app.session.focus(pane);
			play(&mut app);
			let editor = app.ui.query_all(".tn-pane.kept [data-id='ed']").unwrap()[0];
			let shown = app.ui.text_content(editor);
			assert_eq!(shown.matches("my draft").count(), 1, "typeahead={typeahead}: {shown}");
			let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
			assert!(kept.screen_mut().select_all());
			let text = kept.screen().selection_text().expect("selected");
			assert!(text.contains("Answer 0 part 2 Needle") && text.contains("my draft"), "{text}");
		}

		let rx = host_back(&mut app, pane, composer_screen());
		app.session.poll();
		play(&mut app);
		app.session.focus(pane);
		play(&mut app);
		let heard = String::from_utf8(rx.drain().flatten().collect()).unwrap();
		assert!(!heard.is_empty(), "the program hears its window");
		assert!(!heard.contains("my draft"), "typeahead={typeahead}, read={read}: {heard:?}");
	}
}

/// A chat a phone had not loaded as its host is lost leaves no text: the
/// shell's cells under it are not the chat's. A shell's own rows stay.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_unloaded_chat_does_not_pass_the_shell_off_as_its_text() {
	for kept in [false, true] {
		let screen = if kept {
			numbered_screen()
		} else {
			chat_screen(1)
		};
		let (mut app, client, pane, _rx) = remote_pane(screen);
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		term.screen_mut().outline();
		client.lose();
		app.session.poll();
		let pane = app.session.pane(pane).unwrap();
		assert!(!pane.alive());
		assert_eq!(pane.ended.is_some(), kept);
		if let Some(term) = pane.ended.as_ref() {
			assert!(term.screen().scrollback_text().contains("needle"));
		}
	}
}

/// What was typed into a chat still loading on a phone goes with its lost
/// host, the Returns behind the text too.
#[cfg(desktop)]
#[test]
fn typing_in_a_loading_chat_goes_with_its_lost_host() {
	let (mut app, client, pane, _rx) = remote_pane(chat_screen(1));
	let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
	term.screen_mut().outline();
	let input = app.stage.grid(&app.ui, pane).unwrap().input();
	app.ui.focus(input);
	super::super::keys::publish(&mut app);
	app.stage.lend_terms(&mut app.session);
	app.ui
		.handle_input(InputEvent::Text(String::from("half a thought")));
	app.stage.reclaim_terms(&mut app.session);
	// More than the frames until the host is back.
	for _ in 0..20 {
		press_in_window(&mut app, Key::Enter, Modifiers::default());
	}
	assert!(app.stage.grid(&app.ui, pane).unwrap().holds(), "all wait for the composer");

	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	crate::view::composer::release(&mut app);
	deliver(&mut app);

	let rx = host_back(&mut app, pane, composer_screen());
	app.session.poll();
	for n in 2..6 {
		app.render();
		frame_at(&mut app, f64::from(n) * 100.0);
		crate::view::composer::release(&mut app);
		deliver(&mut app);
	}
	let heard: Vec<u8> = rx.drain().flatten().collect();
	assert!(!heard.is_empty(), "the program hears its window");
	assert!(!heard.contains(&b'\r'), "{heard:?}");
	assert!(!String::from_utf8_lossy(&heard).contains("half a thought"), "{heard:?}");
}

/// ↵ in the draft editor over a lost host's chat is a new line in the draft.
#[cfg(desktop)]
#[test]
fn enter_in_the_draft_editor_leaves_the_host_lost() {
	use super::super::draft as editor;
	use crate::session::hosts::{HostState, host_of};

	let config = tempfile::tempdir().expect("config dir");
	// SAFETY: nextest runs each test in its own process.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, config.path()) };
	// Nothing listens there.
	let (mut app, client, pane, _rx) = remote_pane_at("me@127.0.0.1:1", composer_screen());
	assert!(editor::open(&mut app, pane));
	frame_at(&mut app, 100.0);
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 200.0);
	assert_eq!(editor::state(&mut app)["focused"], true);

	super::super::keys::publish(&mut app);
	let enter = KeyPress::new(Key::Enter, Modifiers::default());
	assert!(!super::super::keys::claims(&app.ui, &enter), "the editor gets it");
	press_in_window(&mut app, Key::Enter, Modifiers::default());
	let state = &app.session.host(host_of(pane)).unwrap().link.state;
	assert!(matches!(state, HostState::Failed(_)), "{state:?}");
	assert!(editor::is_open(&app));
}

/// The Scrollback widget's card, open as the host is lost, stays to find and
/// scroll in the kept text and has nothing to clear.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_scrollback_card_offers_no_clear() {
	let (mut app, client, _, _rx) = remote_pane(numbered_screen());
	app.session.settings.widgets = vec![crate::widgets::Placed::new("lines")];
	app.render();
	frame_at(&mut app, 50.0);
	crate::view::widgets::Script::Card(Some(String::from("lines")))
		.run(&mut app)
		.expect("the Scrollback card");
	let count = |app: &Tern, selector: &str| app.ui.query_all(selector).unwrap().len();
	assert_eq!(count(&app, ".wgc-lines-clear"), 1, "a running shell's clears");
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	assert_eq!(count(&app, ".wgc-lines-find"), 1, "the card stays");
	assert_eq!(count(&app, ".wgc-lines-clear"), 0);
}

/// The menus over a lost host's text, its composer's and a touch selection's
/// included, offer what works on text and nothing for a program.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_menus_offer_nothing_for_a_program() {
	type Draw = fn() -> stencil_term::Screen;

	let open = |app: &mut Tern, pane: u64, selector: &str| {
		let node = app.ui.query_all(selector).unwrap()[0];
		let at = app.ui.rect(node).raw().center();
		super::super::menus::pane_menu(app, pane, stencil_termview::GridMenu {
			x: at.x,
			y: at.y,
			..Default::default()
		});
		let menu = app.menus.root().expect("a menu");
		let rows = app.ui.query_all_in(menu, ".mi").unwrap();
		let rows: Vec<String> = rows.iter().map(|&row| app.ui.text_content(row)).collect();
		super::super::menus::close(app);
		move |command: Command| rows.iter().any(|row| row.starts_with(&*command.label()))
	};
	let screens: [(Draw, &str); 2] = [
		(numbered_screen, ".tn-pane .tn-body > .tv"),
		(composer_screen, ".tn-pane [data-id='ed'] .sf-ed-scroll"),
	];
	for (screen, selector) in screens {
		let (mut app, client, pane, _rx) = remote_pane(screen());
		client.lose();
		app.session.poll();
		app.render();
		frame_at(&mut app, 100.0);
		frame_at(&mut app, 200.0);
		let offers = open(&mut app, pane, selector);
		for command in [Command::SelectAll, Command::Find, Command::OpenScrollback] {
			assert!(offers(command), "{selector}: {command:?}");
		}
		for command in [Command::Paste, Command::Clear, Command::Restart] {
			assert!(!offers(command), "{selector}: {command:?}");
		}
	}

	// Floating, and on the phone.
	let (mut app, client, _, _rx) = remote_pane(numbered_screen());
	app.session.split(crate::layout::Axis::Column);
	let pane = app.session.focus_id().expect("the new pane");
	let (term, _rx) = capture_terminal(numbered_screen());
	app.session.pane_mut(pane).unwrap().term = Some(term);
	assert!(app.session.float(pane, None, None));
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	let offers = open(&mut app, pane, ".tn-pane");
	assert!(offers(Command::Find));
	for command in [Command::Paste, Command::Clear, Command::Restart] {
		assert!(!offers(command), "floating: {command:?}");
	}

	let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
	for _ in 0..2 {
		screen.feed(b"\x1b]133;A\x07$ ls\r\n\x1b]133;C\x07needle\r\n\x1b]133;D;0\x07");
	}
	screen.feed(b"\x1b]133;A\x07$ ");
	let (mut app, client, pane, _rx) = remote_pane(screen);
	app.ui.set_viewport(393.0, 852.0, 1.0);
	crate::view::phone::Script::Phone(None)
		.run(&mut app)
		.expect("the phone client");
	// A resize drops the selection: the layout comes to rest first.
	let mut t = 0.0;
	let mut play = |app: &mut Tern| {
		for _ in 0..6 {
			t += 100.0;
			frame_at(app, t);
			deliver(app);
		}
	};
	play(&mut app);
	// The touch selection's menu, open as the host is lost and opened after.
	let shown = |app: &Tern, selector: &str| {
		let items = app.ui.query_all(selector).unwrap();
		items.iter().any(|&item| app.ui.node(item).layout().has_box)
	};
	assert!(super::super::term_select::select_output(&mut app, pane));
	play(&mut app);
	assert!(shown(&app, ".ts-paste"), "a running shell takes a paste");
	client.lose();
	app.session.poll();
	app.render();
	play(&mut app);
	assert!(!shown(&app, ".ts-paste"), "the open menu");
	assert!(super::super::term_select::select_output(&mut app, pane));
	play(&mut app);
	assert!(shown(&app, ".ts-copy"));
	assert!(!shown(&app, ".ts-paste"), "a new menu");
	let disabled = |app: &Tern, key: &str| {
		let row = app.ui.query_all(&format!("[data-key='{key}']")).unwrap()[0];
		app.ui.attr(row, "disabled").is_some()
	};
	super::super::term_actions::open(&mut app, pane);
	for key in ["paste", "insert-path", "clear", "restart"] {
		assert!(disabled(&app, key), "{key}");
	}
	assert!(!disabled(&app, "find") && !disabled(&app, "open-scrollback"));
	super::super::phone_actions::open(&mut app);
	assert!(disabled(&app, "restart"));
}

/// A draft typed while the link was lost stays drawn once the host is lost for
/// good. A Return that waited for the draft and what is typed after the loss
/// reach no program.
#[cfg(desktop)]
#[test]
fn a_draft_typed_before_the_host_was_lost_stays_on_screen() {
	let (mut app, client, pane, _rx) = remote_pane(surface_screen());
	app.session.pane_mut(pane).unwrap().term =
		Some(stencil_term::Terminal::remote(composer_screen(), Down, &stencil_term::Inbox::new()));
	let mut t = 100.0;
	let mut play = |app: &mut Tern, ms: f64| {
		for _ in 0..4 {
			t += ms;
			app.render();
			frame_at(app, t);
			deliver(app);
		}
	};
	play(&mut app, 100.0);
	{
		let Tern { ui, session, stage, .. } = &mut app;
		let term = session.pane(pane).unwrap().term.as_ref().unwrap();
		let view = stage
			.surfaces_only_mut(pane)
			.unwrap()
			.live_mut(term)
			.unwrap();
		view.sent(ui, tern_surface::EditSent::Text("my draft"));
	}
	play(&mut app, 100.0);
	let shown = |app: &Tern| {
		let editor = app.ui.query_all(".tn-pane [data-id='ed']").unwrap()[0];
		app.ui.text_content(editor)
	};
	assert!(shown(&app).contains("my draft"), "{}", shown(&app));
	let press = |app: &mut Tern, key| {
		let input = app.stage.grid(&app.ui, pane).unwrap().input();
		app.ui.focus(input);
		super::super::keys::publish(app);
		app.stage.lend_terms(&mut app.session);
		app.ui.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		app.stage.reclaim_terms(&mut app.session);
		deliver(app);
	};
	press(&mut app, Key::Enter);

	client.lose();
	app.session.poll();
	play(&mut app, 100.0);
	press(&mut app, Key::Char('z'));
	play(&mut app, 3_000.0);
	assert!(shown(&app).contains("my draft"), "{}", shown(&app));
	let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
	assert!(kept.screen_mut().select_all());
	let text = kept.screen().selection_text().expect("selected");
	assert!(text.contains("my draft"), "it copies with the rest: {text}");

	let rx = host_back(&mut app, pane, composer_screen());
	app.session.poll();
	play(&mut app, 3_000.0);
	let heard = String::from_utf8(rx.drain().flatten().collect()).unwrap();
	let keys: String = heard
		.split("\x1b_")
		.map(|part| part.split_once("\x1b\\").map_or(part, |(_, keys)| keys))
		.collect();
	assert!(!keys.contains(['\r', 'z']), "{heard:?}");
}

/// The page keys, a key bound to an end of the scrollback and the pane's menus
/// read a lost host's text as they do a running program's.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_text_answers_page_keys_and_menus() {
	use crate::settings::ScrollbackTarget;

	let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
	app.session.settings.pane_headers = crate::settings::PaneHeaders::Always;
	app.session
		.settings
		.keybinds
		.insert("f6".into(), crate::settings::Binding::One("scroll_top_at_shell".into()));
	super::super::keys::apply(&mut app);
	app.render();
	frame_at(&mut app, 50.0);
	client.lose();
	app.session.poll();
	app.render();
	frame_at(&mut app, 100.0);
	frame_at(&mut app, 200.0);

	let input = app.stage.grid(&app.ui, pane).unwrap().input();
	app.ui.focus(input);
	let press = |app: &mut Tern, key| {
		super::super::keys::publish(app);
		app.stage.lend_terms(&mut app.session);
		app.ui.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		app.stage.reclaim_terms(&mut app.session);
		deliver(app);
		let screen = app
			.session
			.pane(pane)
			.unwrap()
			.ended
			.as_ref()
			.unwrap()
			.screen();
		(screen.display_offset(), screen.history_len())
	};
	Command::PageUp.run(&mut app);
	let from = app.session.pane(pane).unwrap().ended.as_ref().unwrap();
	let from = from.screen().display_offset();
	let (up, _) = press(&mut app, Key::PageUp);
	assert!(from > 0 && up > from, "Page Up goes on up: {from} to {up}");
	let (down, _) = press(&mut app, Key::PageDown);
	assert_eq!(down, from, "and Page Down back");
	let (top, all) = press(&mut app, Key::F(6));
	assert_eq!(top, all, "the bound key goes to the top");

	let status = super::super::widgets::status(&app.session);
	assert_eq!(status.lines, all, "the Scrollback widget counts its lines");

	let kept = app.session.pane_mut(pane).unwrap().ended.as_mut().unwrap();
	kept.screen_mut().select((0, 0), (0, 5));
	let root = app.stage.pane_root(pane).unwrap();
	let head = app.ui.query_all_in(root, ".tn-head").unwrap()[0];
	let at = app.ui.rect(head).raw().center();
	app.ui.handle_input(InputEvent::PointerDown {
		x:       at.x,
		y:       at.y,
		button:  PointerButton::Secondary,
		clicks:  1,
		pointer: Pointer::MOUSE,
		mods:    Modifiers::default(),
	});
	deliver(&mut app);
	frame_at(&mut app, 300.0);
	let menu = app.menus.root().expect("the header's menu");
	let copy = app
		.ui
		.query_all_in(menu, ".mi")
		.unwrap()
		.into_iter()
		.find(|&row| {
			let text = app.ui.text_content(row);
			text
				.strip_prefix("Copy")
				.is_some_and(|rest| !rest.starts_with(' '))
		})
		.expect("it offers Copy");
	app.ui.click(copy);
	deliver(&mut app);
	assert_eq!(app.ui.copied(), Some("line 0"));

	app.session.settings.git.external_editor.clear();
	let mut t = 300.0;
	for target in [ScrollbackTarget::External, ScrollbackTarget::Tern] {
		app.session.settings.scrollback_target = target;
		app.session.focus(pane);
		Command::OpenScrollback.run(&mut app);
		// Written on a thread of its own: a hang guard, not a timing.
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		let path = loop {
			t += 16.0;
			frame_at(&mut app, t);
			deliver(&mut app);
			let opened = match target {
				ScrollbackTarget::Tern => app
					.session
					.panes
					.iter()
					.find_map(|p| Some(p.file()?.file.path.clone())),
				ScrollbackTarget::External => app.system.json()["log"]
					.as_array()
					.unwrap()
					.iter()
					.find(|call| call["op"] == "open-path")
					.map(|call| std::path::PathBuf::from(call["path"].as_str().unwrap())),
			};
			if let Some(path) = opened {
				break path;
			}
			assert!(std::time::Instant::now() < deadline, "the scrollback opens, {target:?}");
			std::thread::sleep(std::time::Duration::from_millis(1));
		};
		let written = std::fs::read_to_string(&path).expect("its snapshot");
		std::fs::remove_file(&path).unwrap();
		assert!(written.starts_with("line 0\n") && written.contains("needle"), "{written}");
	}
}

/// The card over the text pane `id` keeps is titled `why`, which stays in sight
/// however short the pane.
#[cfg(desktop)]
#[track_caller]
fn assert_card_says(app: &mut Tern, id: u64, why: &str) {
	let mut t = 1000.0;
	for (h, short) in [(800.0, false), (240.0, true)] {
		app.ui.set_viewport(1280.0, h, 1.0);
		for _ in 0..3 {
			app.render();
			frame_at(app, t);
			t += 400.0;
		}
		let root = app.stage.pane_root(id).expect("its view");
		assert!(app.ui.has_class(root, "kept"));
		let [card, icon, title] = [".tn-card", ".tn-card-ic", ".tn-card-t"]
			.map(|sel| app.ui.query_all_in(root, sel).unwrap()[0]);
		let icon = app.ui.rect(icon).raw();
		assert_eq!(icon.h == 0.0, short, "the one-row card only in a short pane, {h}");
		assert_eq!(app.ui.text_content(title), why, "{h}");
		let (title, card) = (app.ui.rect(title).raw(), app.ui.rect(card).raw());
		assert!(title.w > 0.0 && title.h > 0.0, "{h}: {title:?}");
		assert!(title.y >= card.y - 0.5 && title.bottom() <= card.bottom() + 0.5, "{h}");
		let detail = app.ui.query_all_in(root, ".tn-card-s").unwrap();
		assert!(detail.is_empty(), "said once, {h}");
	}
}

/// Nothing failed to start in a pane whose host was lost: its card names the
/// loss.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_card_is_titled_with_the_loss() {
	let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
	client.lose();
	app.session.poll();
	let why = app.session.pane(pane).unwrap().error.clone().unwrap();
	assert_card_says(&mut app, pane, &why);
}

/// Has the daemon of `client` run pane `pane`, whose screen the window takes if
/// `shown`, and then, after the link dropped, answer that it runs it no more.
#[cfg(desktop)]
fn goes(app: &mut Tern, client: &Client, pane: u64, shown: bool) {
	let native = crate::session::hosts::native(pane);
	let synced = |gone| wire::Reply::Synced {
		pane: native,
		seq: 0,
		lines: 0,
		replayed: false,
		gone,
		generation: 0,
		child_pid: None,
	};
	client.hear(wire::Reply::Panes { epoch: 7, panes: vec![native] });
	client.hear(wire::Reply::Snapshot {
		pane:       native,
		cols:       80,
		rows:       24,
		exited:     None,
		keep_open:  true,
		screen:     bytes::Bytes::from(numbered_screen().save()),
		instance:   1,
		restart_id: 0,
	});
	client.hear(synced(false));
	for _ in 0..if shown { 200 } else { 0 } {
		app.session.poll();
		if !client.screen_waits(native) {
			break;
		}
		std::thread::sleep(std::time::Duration::from_millis(5));
	}
	client.drops();
	client.reconnects(wire::VERSION);
	client.hear(wire::Reply::Panes { epoch: 8, panes: Vec::new() });
	client.hear(synced(true));
	app.session.poll();
}

/// Nor in one its daemon no longer runs: its card says that the session is
/// gone.
#[cfg(desktop)]
#[test]
fn a_gone_panes_card_is_titled_with_the_reason() {
	let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
	goes(&mut app, &client, pane, true);
	assert!(app.session.pane(pane).unwrap().keeps_text());
	assert_card_says(&mut app, pane, &tr!("stage.session_link.the_session_is_gone"));

	// A Retry that fails is a failed start, though the text stays.
	client.hear(wire::Reply::Failed {
		pane:       crate::session::hosts::native(pane),
		error:      String::from("no such program"),
		terminal:   false,
		restart_id: 0,
	});
	app.session.poll();
	assert!(app.session.pane(pane).unwrap().keeps_text());
	let title = tr!("stage.stage.could_not_start_shell").into_owned();
	assert_eq!(card_texts(&mut app, pane), (title, Some(String::from("no such program"))));
}

/// Also in one without text: a plugin's block, or a pane whose screen never
/// came.
#[cfg(desktop)]
#[test]
fn a_gone_panes_card_names_the_reason_without_text_too() {
	for block in [true, false] {
		let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
		let p = app.session.pane_mut(pane).unwrap();
		if block {
			p.plugin = Some(counter_block());
		} else {
			p.term = None;
		}
		goes(&mut app, &client, pane, block);
		assert!(!app.session.pane(pane).unwrap().keeps_text());
		let why = tr!("stage.session_link.the_session_is_gone").into_owned();
		assert_eq!(card_texts(&mut app, pane), (why, None), "block: {block}");
	}
}

/// What the card over pane `id` says: its title, and its detail if it has one.
#[cfg(desktop)]
fn card_texts(app: &mut Tern, id: u64) -> (String, Option<String>) {
	app.render();
	frame_at(app, 1000.0);
	let root = app.stage.pane_root(id).expect("its view");
	let text = |sel: &str| {
		let node = app.ui.query_all_in(root, sel).unwrap().first().copied()?;
		Some(app.ui.text_content(node))
	};
	(text(".tn-card-t").expect("its card"), text(".tn-card-s"))
}

/// Nor in one that has no text to keep: a plugin's block, or a chat that slept
/// without a terminal here.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_card_names_the_loss_without_text_too() {
	for block in [true, false] {
		let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
		let p = app.session.pane_mut(pane).unwrap();
		if block {
			p.plugin = Some(counter_block());
		} else {
			p.term = None;
			p.hibernated = true;
		}
		client.lose();
		app.session.poll();
		let p = app.session.pane(pane).unwrap();
		assert!(p.ended.is_none());
		let why = p.error.clone().expect("it was lost");
		assert_eq!(card_texts(&mut app, pane), (why, None), "block: {block}");
	}
}

/// A program that could not start says so, and why.
#[cfg(desktop)]
#[test]
fn a_failed_starts_card_says_that_it_could_not_start() {
	for block in [true, false] {
		let (mut app, client, pane, _rx) = remote_pane(numbered_screen());
		if block {
			app.session.pane_mut(pane).unwrap().plugin = Some(counter_block());
		}
		client.hear(wire::Reply::Failed {
			pane:       crate::session::hosts::native(pane),
			error:      String::from("no such program"),
			terminal:   true,
			restart_id: 0,
		});
		app.session.poll();
		let title = if block {
			tr!("stage.stage.could_not_start_block")
		} else {
			tr!("stage.stage.could_not_start_shell")
		};
		let why = Some(String::from("no such program"));
		assert_eq!(card_texts(&mut app, pane), (title.into_owned(), why));
	}
}

/// On the phone, the end of a lost host's text can be read above the recover
/// bar: a shell's last line, and a chat's composer.
#[cfg(desktop)]
#[test]
fn a_phone_shows_the_end_of_a_lost_hosts_text_above_its_bar() {
	use crate::view::phone::Script;

	for chat in [false, true] {
		let screen = if chat {
			composer_screen()
		} else {
			numbered_screen()
		};
		let (mut app, client, pane, _rx) = remote_pane(screen);
		Script::Phone(None).run(&mut app).unwrap();
		// Lying down, only an unfolded phone is wide enough to keep the shell.
		Script::Unfolded(None).run(&mut app).unwrap();
		client.lose();
		app.session.poll();
		let mut t = 1000.0;
		for (w, h, home) in [(390.0, 844.0, 34.0), (320.0, 480.0, 0.0), (844.0, 390.0, 21.0)] {
			for font in [13, 24] {
				let at = format!("chat {chat}, {w}x{h}, font {font}");
				app.session.settings.font_size = font;
				app.session.settings.ui_font_size = Some(font);
				app.ui.set_viewport(w, h, 3.0);
				crate::view::window::set_home_indicator(&mut app, home);
				// The new size settles before the text scrolls.
				for to in [None, Some(Command::ScrollTop), Some(Command::ScrollBottom)] {
					if let Some(to) = to {
						to.run(&mut app);
					}
					app.render();
					for _ in 0..4 {
						frame_at(&mut app, t);
						t += 400.0;
					}
				}
				let root = app.stage.pane_root(pane).expect("its view");
				assert!(app.ui.has_class(root, "kept"));
				let bar = app.ui.query_all_in(root, ".ta-exit").unwrap()[0];
				let bar = app.ui.rect(bar).raw();
				let end = if chat {
					let field = app.ui.query_all_in(root, "[data-id='ed']").unwrap()[0];
					app.ui.rect(field).raw()
				} else {
					let screen = app
						.session
						.pane(pane)
						.unwrap()
						.ended
						.as_ref()
						.unwrap()
						.screen();
					let last = (0..screen.rows())
						.rev()
						.find(|&row| {
							screen
								.runs(row)
								.iter()
								.any(|run| run.text.contains("needle"))
						})
						.unwrap_or_else(|| panic!("{at}: the last line is on the screen"));
					let grid = app.stage.grid(&app.ui, pane).unwrap();
					grid.cell_rect(&app.ui, last, 0, 1).unwrap()
				};
				let body = app.ui.query_all_in(root, ".tn-body").unwrap()[0];
				let body = app.ui.rect(body).raw();
				assert!(end.h > 0.0 && end.y >= body.y - 0.5, "{at}: {end:?} in {body:?}");
				assert!(end.bottom() <= bar.y + 0.5, "{at}: {end:?} above {bar:?}");
			}
		}
	}
}

/// However short its pane, a lost host's text shows a whole row clear of the
/// card, whose buttons stay inside the pane.
#[cfg(desktop)]
#[test]
fn a_lost_hosts_card_leaves_room_in_stacked_panes() {
	let (mut app, client, first, rx) = remote_pane(numbered_screen());
	let mut panes = vec![(first, rx)];
	for _ in 0..3 {
		app.session.split(crate::layout::Axis::Column);
		let id = app.session.focus_id().expect("the new pane");
		let (term, rx) = capture_terminal(numbered_screen());
		app.session.pane_mut(id).unwrap().term = Some(term);
		panes.push((id, rx));
	}
	app.render();
	frame_at(&mut app, 50.0);
	client.lose();
	app.session.poll();
	// Either side of the card's thresholds in stage.css: 260 and 70 px high, 320
	// and 180 px wide. The others are the shortest and the narrowest panes, with
	// the smallest and the largest fonts.
	let default: &[(f32, f32)] = &[
		(1280.0, 580.0),
		(1280.0, 550.0),
		(1280.0, 655.0),
		(1280.0, 625.0),
		(330.0, 800.0),
		(310.0, 800.0),
		(190.0, 240.0),
		(174.0, 240.0),
	];
	let extreme: &[(f32, f32)] = &[(1280.0, 240.0), (420.0, 1600.0), (110.0, 240.0)];
	let mut t = 100.0;
	let (mut shortest, mut forms) = (f32::MAX, std::collections::BTreeSet::new());
	for (font, ui, pad, sizes) in
		[(13, 13, 10, default), (9, 28, 40, extreme), (28, 9, 40, extreme), (28, 28, 0, extreme)]
	{
		app.session.settings.font_size = font;
		app.session.settings.ui_font_size = Some(ui);
		app.session.settings.padding_y = pad;
		for &(w, h) in sizes {
			let at = format!("{w}x{h}, fonts {font}/{ui}");
			app.ui.set_viewport(w, h, 1.0);
			app.render();
			for _ in 0..4 {
				frame_at(&mut app, t);
				t += 400.0;
			}
			for &(id, _) in &panes {
				let root = app.stage.pane_root(id).expect("its view");
				assert!(app.ui.has_class(root, "kept"));
				let mut find = |sel: &str| {
					let mut nodes = app.ui.query_all(sel).unwrap();
					nodes.retain(|&n| app.ui.ancestors(n).any(|a| a == root));
					nodes
						.into_iter()
						.map(|n| app.ui.rect(n).raw())
						.collect::<Vec<_>>()
				};
				let body = find(".tn-body")[0];
				let (grid, card) = (find(".tn-body > .tv")[0], find(".tn-card")[0]);
				forms.insert((find(".tn-card-ic")[0].h > 0.0, find(".tn-card-t")[0].h > 0.0));
				let buttons = find(".tn-card .btn");
				assert_eq!(buttons.len(), 2);
				for b in buttons {
					assert!(
						b.y >= body.y - 0.5
							&& b.bottom() <= body.bottom() + 0.5
							&& b.x >= body.x - 0.5
							&& b.right() <= body.right() + 0.5,
						"{at}: button {b:?} in {body:?}"
					);
				}
				let screen = app
					.session
					.pane(id)
					.unwrap()
					.ended
					.as_ref()
					.unwrap()
					.screen();
				let line = screen.text_area_px().1 as f32 / f32::from(screen.rows());
				// All the padding that a lost host's text keeps.
				let pad = app.session.settings.padding().h.min(2.0);
				assert!(card.bottom() <= grid.y + 0.5, "{at}: {card:?} covers {grid:?}");
				// A window too small for its panes' least rows squeezes them
				// further.
				if body.h < MIN_ROWS * line {
					continue;
				}
				assert!(grid.h >= pad + line - 0.5, "{at}: {grid:?}, line {line}");
				let shown: String = (0..screen.rows())
					.flat_map(|row| screen.runs(row))
					.map(|run| run.text.trim_end().to_owned())
					.collect();
				// A narrow pane wraps the last line, and may show only its end.
				let last = shown.ends_with("needle") || "needle".ends_with(&shown);
				assert!(last && !shown.is_empty(), "{at}: the last line is in sight: {shown}");
				shortest = shortest.min(body.h);
			}
		}
	}
	assert!(shortest < 70.0, "the shortest layout was reached: {shortest}");
	let all = [(false, false), (false, true), (true, true)];
	assert!(forms.iter().eq(&all), "the buttons, the row and the full card: {forms:?}");
}

#[test]
fn pane_meta_refreshes_caption_state_after_failure_acknowledgement() {
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut session = Session::new(settings, std::env::temp_dir(), true);
	session.set_wake(stencil_thread::Wake::Noop);
	let id = session.focus_id().expect("a pane");
	{
		let pane = session.pane_mut(id).expect("pane");
		pane.signals.alert = Some(crate::session::Alert::Failed);
		pane.signals.failure_seen = false;
	}
	let version_before = session.version;
	let mut meta = PaneMeta::default();
	assert!(meta.refresh(&session, id));
	assert_eq!(meta.state, Some(tern_surface::CaptionState::Failed));

	// Simulate `Session::seen` / `Session::mark_read`: clears alert and sets
	// `failure_seen` without touching `session.version` or the terminal screen.
	{
		let pane = session.pane_mut(id).expect("pane");
		pane.signals.alert = None;
		pane.signals.failure_seen = true;
	}
	assert_eq!(session.version, version_before);
	assert!(meta.refresh(&session, id));
	assert_eq!(
		meta.state,
		Some(tern_surface::CaptionState::Idle),
		"acknowledged failed pane must drop stale Failed caption state"
	);
}

use std::sync::Arc;

use super::*;

/// A session whose shells never start (no wake).
fn session() -> Session {
	Session::new(Settings::default(), PathBuf::from("/tmp"), true)
}

#[test]
fn new_blocks_skip_a_directory_another_machine_reported() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let p = s.pane_mut(id).expect("the pane");
	(p.dir.path, p.dir.host) = (PathBuf::from("/srv/app"), None);
	assert_eq!(s.start_dir(), PathBuf::from("/srv/app"));
	// An ssh in the pane reported /root on its target.
	let p = s.pane_mut(id).expect("the pane");
	(p.dir.path, p.dir.host) = (PathBuf::from("/root"), Some(String::from("far.invalid")));
	assert_eq!(s.start_dir(), PathBuf::from("/tmp"));
}

#[test]
fn an_agent_guards_closing_only_mid_turn() {
	let running = |line: &str| Some(Running { line: line.into(), started: Instant::now() });
	let said = |report: &[u8]| {
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(report);
		Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()))
	};
	let mut omp = Pane::new(1, PathBuf::from("/tmp"), Some(String::from("omp")));
	omp.commands.running = running("omp");
	assert!(!omp.runs_program(), "omp between turns, before any report");
	omp.term = said(b"\x1b]7501;state=working:app=omp\x07");
	assert!(omp.runs_program(), "omp mid-turn");
	omp.term = said(b"\x1b]7501;state=done:app=omp\x07");
	assert!(!omp.runs_program(), "omp done with its turn");

	let mut build = Pane::new(2, PathBuf::from("/tmp"), None);
	build.commands.running = running("sleep 100");
	assert!(build.runs_program(), "a command that never reports");
	build.commands.reports = true;
	assert!(!build.runs_program(), "a reporting command with its progress cleared");
}

/// What an agent reported stays while another program is in front of it.
#[test]
fn a_status_report_takes_prose_only_where_the_front_names_nothing() {
	use crate::program::Program;

	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"\x1b]7501;state=working:app=claude\x07");
	let mut pane = Pane::new(1, PathBuf::from("/tmp"), None);
	pane.term = Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
	assert!(Program::prompts_in_prose(&pane), "before the daemon answered");
	for (front, prose) in [
		(Program::Claude, true),
		(Program::Ssh, true),
		(Program::Tmux, true),
		(Program::Other, true),
		(Program::Vim, false),
		(Program::Shell, false),
	] {
		pane.front.known = Some((pane.commands.generation, front));
		assert_eq!(Program::prompts_in_prose(&pane), prose, "{front:?}");
	}
}

#[test]
fn a_starting_omp_holds_typing_until_it_shows_a_surface_or_draws_in_the_cells() {
	let output = |bytes: &str| {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		screen.feed(bytes.as_bytes());
		Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()))
	};
	let mut omp = Pane::new(1, PathBuf::from("/tmp"), None);
	omp.commands.running = Some(Running { line: "omp".into(), started: Instant::now() });
	omp.term = output("\x1b]133;C\x07");
	assert!(omp.starting_chat(), "launched, nothing shown yet");
	omp.term = output("\x1b]133;C\x07\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\"}\x1b\\");
	assert!(!omp.starting_chat(), "its surface shows");
	omp.term = output("\x1b]133;C\x07\x1b[?2026h\x1b[H> \x1b[?2026l");
	assert!(!omp.starting_chat(), "its terminal interface draws in the cells");
	omp.term = output("\x1b[?2026h$ \x1b[?2026l\x1b]133;C\x07");
	assert!(omp.starting_chat(), "a frame the shell drew before the command started");
	omp.term = output("\x1b]133;C\x07Welcome to Hermes\r\n> ");
	assert!(!omp.starting_chat(), "a program that prints before any hello is no surface's");
}

#[test]
fn a_plugin_block_is_an_agent_only_as_a_chat_and_guards_closing_only_mid_work() {
	let shown = |frames: &[&str]| {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		for frame in frames {
			screen.feed(frame.as_bytes());
		}
		Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()))
	};
	let mut block = Pane::new(1, PathBuf::from("/tmp"), None);
	block.plugin = Some(PluginPane {
		kind:       String::from("demo.chat"),
		args:       Vec::new(),
		title:      String::from("Chat"),
		icon:       String::from("puzzle"),
		fullscreen: false,
	});
	block.term = shown(&["\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\"}\x1b\\"]);
	assert!(!block.is_agent(), "a block whose surface is no chat");
	block.term = shown(&["\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\",\"chat\":true}\x1b\\"]);
	assert!(block.is_agent(), "a chat block");
	assert!(!block.runs_program(), "a block that reported nothing");
	block.term = shown(&[
		"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\",\"chat\":true}\x1b\\",
		"\x1b]7501;state=working\x07",
	]);
	assert!(block.runs_program(), "a block mid-work");
	block.term = shown(&[
		"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\",\"chat\":true}\x1b\\",
		"\x1b]7501;state=done\x07",
	]);
	assert!(!block.runs_program(), "a block done with its work");
}

#[test]
fn an_omp_chat_is_known_by_its_surfaces_role() {
	let shown = |app: &str, surface: &str| {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		let hello = format!(r#"{{"q":"hello","v":[1],"app":"{app}"}}"#);
		screen.feed(format!("\x1b_tsp;q;{hello}\x1b\\").as_bytes());
		let open = format!(r#"{{"id":"s1","mode":"screen",{surface}}}"#);
		screen.feed(format!("\x1b_tsp;o;{open}\x1b\\").as_bytes());
		let mut pane = Pane::new(1, PathBuf::from("/tmp"), None);
		pane.term = Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
		assert!(pane.shows_chat() || surface.contains("rewind"), "{app} {surface}");
		pane.shows_omp()
	};
	assert!(!shown("omp", r#""chat":true"#), "a chat without omp's role");
	assert!(shown("omp", r#""role":"omp.session""#));
	assert!(shown("fork", r#""role":"omp.session""#), "whatever its program's name");
	assert!(shown("omp", r#""role":"omp.rewind""#), "no chat, but omp's");
}

#[test]
fn a_closable_surface_lets_its_pane_close_without_asking() {
	let opened = |body: &str| {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		screen.feed(format!("\x1b_tsp;o;{body}\x1b\\").as_bytes());
		Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()))
	};
	let mut app = Pane::new(1, PathBuf::from("/tmp"), None);
	app.commands.running = Some(Running { line: "viewer".into(), started: Instant::now() });
	app.term = opened(r#"{"id":"s1","mode":"screen"}"#);
	assert!(app.runs_program(), "a surface program guards closing by default");
	app.term = opened(r#"{"id":"s1","mode":"screen","closable":true}"#);
	assert!(!app.runs_program(), "closable:true closes without asking");
	let term = app.term.as_mut().expect("a terminal");
	term.screen_mut().feed(b"\x1b_tsp;x;{\"id\":\"s1\"}\x1b\\");
	assert!(app.runs_program(), "the program guards again once that surface closes");
}

#[test]
fn splits_focus_the_new_pane_and_close_back_to_the_previous() {
	let mut s = session();
	let first = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let second = s.focus_id().expect("a pane");
	assert_ne!(first, second);
	s.split(Axis::Column);
	let third = s.focus_id().expect("a pane");
	assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![first, second, third]));
	assert!(s.focus_dir(Dir::Left));
	assert_eq!(s.focus_id(), Some(first));
	s.focus(third);
	s.close_focused();
	assert_eq!(s.focus_id(), Some(second));
	assert_eq!(s.panes.len(), 2);
}

#[test]
fn focus_left_then_right_returns_to_the_pane_it_left_at_a_t_junction() {
	let mut s = session();
	let left = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let top = s.focus_id().expect("a pane");
	s.split(Axis::Column);
	let bottom = s.focus_id().expect("a pane");
	assert!(s.focus_dir(Dir::Left));
	assert_eq!(s.focus_id(), Some(left));
	assert!(s.focus_dir(Dir::Right));
	assert_eq!(s.focus_id(), Some(bottom));
	s.focus(top);
	assert!(s.focus_dir(Dir::Left));
	assert!(s.focus_dir(Dir::Right));
	assert_eq!(s.focus_id(), Some(top));
}

#[test]
fn crossing_tabs_lands_on_the_block_along_the_edge_it_enters() {
	let mut s = session();
	assert!(!s.cross_tab(Dir::Right), "a lone tab has nowhere to go");
	let left = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let right = s.focus_id().expect("a pane");
	s.new_tab();
	let first = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	s.split(Axis::Column);
	s.select_tab(0);
	s.focus(left);
	assert!(s.cross_tab(Dir::Right));
	assert_eq!(s.focus_id(), Some(first), "the next tab's block along its left edge");
	assert!(s.cross_tab(Dir::Left));
	assert_eq!(s.focus_id(), Some(right), "the edge it comes in from, not the tab's focus");
	assert!(!s.cross_tab(Dir::Left), "stops at the first tab");
	assert_eq!(s.nav.active, 0);
	assert!(s.cross_tab(Dir::Right));
	assert!(!s.cross_tab(Dir::Right), "stops at the last tab");
	assert_eq!(s.nav.active, 1);
}

#[test]
fn wrapping_focus_stays_in_the_same_row_or_column() {
	let mut s = session();
	let top_left = s.focus_id().expect("a pane");
	s.split(Axis::Column);
	let bottom_left = s.focus_id().expect("a pane");
	s.focus(top_left);
	s.split(Axis::Row);
	let top_right = s.focus_id().expect("a pane");
	s.focus(bottom_left);
	s.split(Axis::Row);
	let bottom_right = s.focus_id().expect("a pane");

	s.focus(top_left);
	assert!(s.focus_wrap(Dir::Left, 0.5));
	assert_eq!(s.focus_id(), Some(top_right));
	assert!(s.focus_wrap(Dir::Up, 0.5));
	assert_eq!(s.focus_id(), Some(bottom_right));
	assert!(s.focus_wrap(Dir::Right, 0.5));
	assert_eq!(s.focus_id(), Some(bottom_left));
	assert!(s.focus_wrap(Dir::Down, 0.5));
	assert_eq!(s.focus_id(), Some(top_left));
}

#[test]
fn wrapping_focus_lands_on_the_pane_nearest_the_caret_when_edges_are_uneven() {
	let mut s = session();
	let top_left = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let right = s.focus_id().expect("a pane");
	s.focus(top_left);
	s.split(Axis::Column);
	let bottom_left = s.focus_id().expect("a pane");

	s.focus(right);
	assert!(s.focus_wrap(Dir::Right, 0.2));
	assert_eq!(s.focus_id(), Some(top_left), "a caret near the top");
	s.focus(right);
	assert!(s.focus_wrap(Dir::Right, 0.8));
	assert_eq!(s.focus_id(), Some(bottom_left), "a caret near the bottom");

	s.focus(top_left);
	assert!(s.focus_wrap(Dir::Left, 0.9));
	assert_eq!(s.focus_id(), Some(right), "the only pane on that edge");
}

#[test]
fn new_tabs_and_splits_open_the_chosen_kind_and_explicit_blocks_keep_theirs() {
	let settings = Settings { new_blocks: crate::settings::NewBlocks::Agent, ..Settings::default() };
	let mut s = Session::new(settings, PathBuf::from("/tmp"), true);
	let command = |s: &Session| s.focused().and_then(|p| p.agent.command.clone());
	let agent = Some(String::from(crate::settings::DEFAULT_AGENT));
	assert_eq!(command(&s), agent, "the first tab");
	s.new_tab();
	assert_eq!(command(&s), agent);
	s.split(Axis::Column);
	assert_eq!(command(&s), agent);
	s.new_block(BlockKind::Shell);
	assert_eq!(command(&s), None, "New shell block ignores the setting");
	// A blank agent command leaves new tabs to the shell.
	s.settings.agent_command = String::from("  ");
	s.new_tab();
	assert_eq!(command(&s), None);
}

#[test]
fn panes_with_nothing_to_inherit_start_in_the_start_folder() {
	let tmp = tempfile::tempdir().expect("tmp");
	let code = tmp.path().join("code");
	let project = tmp.path().join("project");
	std::fs::create_dir(&code).expect("code");
	std::fs::create_dir(&project).expect("project");
	let settings =
		Settings { start_folder: code.to_string_lossy().into_owned(), ..Settings::default() };
	let mut s = Session::new(settings, PathBuf::from("/tmp"), true);
	let cwd = |s: &Session| s.focused().map(|p| p.dir.path.clone());
	// A new session's first tab has no pane to inherit from.
	s.new_space(None);
	assert_eq!(cwd(&s), Some(code.clone()));
	// ⌘T and splits keep the focused pane's folder.
	let focus = s.focus_id().expect("a pane");
	s.pane_mut(focus)
		.expect("pane")
		.dir
		.path
		.clone_from(&project);
	s.new_tab();
	assert_eq!(cwd(&s), Some(project.clone()));
	s.split(Axis::Row);
	assert_eq!(cwd(&s), Some(project));
	// New tabs set to the start folder go there whatever is focused.
	s.settings.new_tabs = TabDir::Home;
	s.new_tab();
	assert_eq!(cwd(&s), Some(code.clone()));
	// Only a default launch uses the override, never an explicit or inherited
	// folder.
	s.set_session_start_folder(s.space, &tmp.path().to_string_lossy());
	s.new_tab();
	assert_eq!(cwd(&s).as_deref(), Some(tmp.path()));
	s.new_tab_in(code.clone());
	assert_eq!(cwd(&s), Some(code.clone()));
	s.settings.new_tabs = TabDir::Focused;
	s.new_tab();
	assert_eq!(cwd(&s), Some(code));
	s.pane_mut(s.focus_id().unwrap()).unwrap().dir.host = Some("nested.ssh".into());
	s.new_tab();
	assert_eq!(cwd(&s).as_deref(), Some(tmp.path()));
	s.settings.new_tabs = TabDir::Home;
	s.set_session_start_folder(s.space, " \t ");
	s.settings.start_folder = tmp.path().join("project").to_string_lossy().into_owned();
	s.new_tab();
	assert_eq!(cwd(&s), Some(tmp.path().join("project")));
	// A start folder that is gone starts at home.
	s.settings.start_folder = tmp.path().join("gone").to_string_lossy().into_owned();
	s.new_space(None);
	assert_eq!(cwd(&s), Some(home_dir()));
	// None set: where the window started, as before.
	s.settings.start_folder.clear();
	s.new_space(None);
	assert_eq!(cwd(&s), Some(PathBuf::from("/tmp")));
}

#[test]
fn background_plugin_uses_the_focus_before_the_target_sessions_default() {
	use file::Where;
	use tern_plugins::catalog::CANVAS;

	let project = tempfile::tempdir().unwrap();
	let current = tempfile::tempdir().unwrap();
	let explicit = tempfile::tempdir().unwrap();
	for (override_set, nested, cwd, expected) in [
		(false, false, None, current.path()),
		(true, false, None, current.path()),
		(true, true, None, project.path()),
		(true, true, Some(explicit.path()), explicit.path()),
	] {
		for over in [false, true] {
			let mut s = session();
			let target = s.focus_id().unwrap();
			if override_set {
				s.set_session_start_folder(s.space, &project.path().to_string_lossy());
			}
			s.new_space(None);
			s.new_tab_in(current.path().to_owned());
			if nested {
				s.pane_mut(s.focus_id().unwrap()).unwrap().dir.host = Some("ssh".into());
			}
			let how = if over {
				Where::Over(target)
			} else {
				Where::Split(target, Dir::Right)
			};
			let id = s
				.new_plugin_block(hosts::LOCAL, CANVAS, vec![], cwd.map(Path::to_owned), how)
				.unwrap();
			assert_eq!(s.pane(id).unwrap().dir.path, expected, "over={over}, nested={nested}");
		}
	}
}

#[cfg(desktop)]
#[test]
fn remote_session_start_folders_use_host_session_ids_and_require_peer_support() {
	use crate::daemon::{
		client::{self, Welcome},
		identity::Identity,
		wire::{Request, SESSION_START_FOLDER_LEVEL},
	};

	let (client, sent) = client::recording(SESSION_START_FOLDER_LEVEL, None);
	let mut s = session();
	s.settings.new_tabs = TabDir::Home;
	s.settings.new_blocks = crate::settings::NewBlocks::Shell;
	let host = s
		.attach_client("test@folder.invalid", client.clone(), Welcome {
			ids:      1 << 20,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  SESSION_START_FOLDER_LEVEL,
			plugins:  None,
			window:   Some(String::new()),
		})
		.expect("a remote host");
	s.set_wake(Wake::Noop);
	let space = s.space;
	let spawned_dir = || {
		sent.lock().drain(..).find_map(|request| match request {
			Request::Spawn(spawn) | Request::RestartPane { spawn, .. } => {
				Some((spawn.cwd, spawn.folder_of))
			},
			_ => None,
		})
	};

	client.pretend_level(SESSION_START_FOLDER_LEVEL - 1);
	sent.lock().clear();
	// Bare ~ is the daemon's configured default, not the user's home.
	s.new_tab();
	assert_eq!(spawned_dir(), Some(("~".into(), None)));
	assert!(!s.set_session_start_folder(space, "~"));

	client.pretend_level(SESSION_START_FOLDER_LEVEL);
	// The same text is raw in a saved layout, but an explicit launch path
	// still follows the client's normal platform conversion.
	let raw = r"/srv/one\two";
	s.set_session_start_folder(space, raw);
	assert!(sent.lock().iter().any(|r| match r {
		Request::SwapLayout { json, .. } => {
			let layout: serde_json::Value = serde_json::from_str(json).unwrap();
			layout["spaces"][0]["start_folder"] == raw
		},
		_ => false,
	}));
	s.settings.new_blocks = NewBlocks::Ask;
	s.new_tab_terminal();
	assert_eq!(spawned_dir(), Some(("~".into(), Some(hosts::native(space)))));
	s.new_tab_with(Launch { cwd: Some(PathBuf::from(raw)), ..Launch::default() });
	let expected = if cfg!(windows) { "/srv/one/two" } else { raw };
	assert_eq!(spawned_dir(), Some((expected.into(), None)));

	s.new_tab();
	let chooser = s.focus_id().unwrap();
	let saved = attach::SavedPane::of(s.pane(chooser).unwrap(), hosts::native(chooser));
	let saved: attach::SavedPane =
		serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
	*s.pane_mut(chooser).unwrap() = saved.pane(host, chooser);
	s.await_choice(chooser);
	s.new_block(BlockKind::Shell);
	assert_eq!(spawned_dir(), Some(("~".into(), Some(hosts::native(space)))));
	s.settings.new_blocks = crate::settings::NewBlocks::Shell;

	let fallback = || Some(("~".into(), Some(hosts::native(space))));
	let agent = s
		.new_tab_with(Launch { command: Some("echo agent".into()), ..Launch::default() })
		.unwrap();
	assert_eq!(spawned_dir(), fallback());
	let other = s.new_space_on(host, Some("Other".into()));
	sent.lock().clear();
	s.split_at(agent, Dir::Right, Launch::default()).unwrap();
	assert_eq!(spawned_dir(), fallback(), "split uses the target, not the active Session");
	s.restart(agent);
	assert_eq!(spawned_dir(), fallback(), "restart uses the target's Session");
	s.new_tab();
	assert_eq!(spawned_dir(), Some(("~".into(), Some(hosts::native(other)))));

	s.switch_space(space);
	s.focus(agent);
	s.settings.new_tabs = TabDir::Focused;
	s.new_tab();
	assert_eq!(spawned_dir(), fallback(), "Current directory falls back for an agent");
	let workplane = s.new_workplane();
	s.split_at(workplane, Dir::Right, Launch::default())
		.unwrap();
	assert_eq!(spawned_dir(), fallback(), "non-program blocks also carry unresolved cwd");
	for (cwd, expected) in [("~", fallback()), ("~/project", Some(("~/project".into(), None)))] {
		s.new_tab_in(PathBuf::from(cwd));
		assert_eq!(spawned_dir(), expected, "explicit cwd {cwd}");
	}
	let dir = &mut s.pane_mut(agent).unwrap().dir;
	dir.path = PathBuf::from("/srv/reported");
	dir.reported = true;
	s.restart(agent);
	assert_eq!(spawned_dir(), Some(("/srv/reported".into(), None)));
	s.split_at(agent, Dir::Right, Launch::default()).unwrap();
	assert_eq!(spawned_dir(), Some(("/srv/reported".into(), None)));
	s.settings.new_tabs = TabDir::Home;

	client.pretend_level(SESSION_START_FOLDER_LEVEL - 1);
	s.out.toasts.clear();
	s.new_tab();
	assert_eq!(spawned_dir(), None);
	assert!(
		s.out
			.toasts
			.iter()
			.any(|notice| notice.level == ToastLevel::Error)
	);
	s.new_tab_with(Launch { command: Some("echo blocked".into()), ..Launch::default() });
	assert_eq!(spawned_dir(), None, "an implicit command directory must not bypass the override");
	let blocked = s.focus_id().unwrap();
	client.pretend_level(SESSION_START_FOLDER_LEVEL);
	s.retry(blocked);
	assert_eq!(spawned_dir(), fallback(), "retry after a host upgrade");
	client.pretend_level(SESSION_START_FOLDER_LEVEL - 1);

	s.new_tab_in(PathBuf::from("an explicitly requested folder"));
	assert_eq!(spawned_dir(), Some(("an explicitly requested folder".into(), None)));
}

#[test]
fn empty_sessions_reopen_in_their_own_last_folder() {
	let mut s = session();
	s.settings.close_empty_sessions = false;
	let first = s.space;
	let a = tempfile::tempdir().expect("first folder");
	let b = tempfile::tempdir().expect("second folder");
	let project = tempfile::tempdir().expect("session start folder");
	assert!(s.set_session_start_folder(first, &project.path().to_string_lossy()));
	let pane = s.focus_id().expect("first pane");
	s.pane_mut(pane).expect("pane").dir.path = a.path().to_owned();
	s.close_pane(pane);

	let second = s.new_space(None);
	let pane = s.focus_id().expect("second pane");
	s.pane_mut(pane).expect("pane").dir.path = b.path().to_owned();
	s.close_tab(s.nav.active);

	for (space, folder) in [(first, a.path()), (second, b.path())] {
		s.switch_space(space);
		assert!(s.focused().is_none());
		s.new_tab();
		assert_eq!(s.focused().expect("new pane").dir.path, folder);
	}
}

#[test]
fn closing_a_background_terminal_does_not_change_the_sessions_last_folder() {
	let mut s = session();
	let space = s.space;
	let first = s.nav.active;
	let project = tempfile::tempdir().expect("project");
	s.new_tab_in(project.path().to_owned());
	let recent = s.nav.active;
	s.new_space(None);
	s.close_tab(recent);
	s.close_tab(first);
	s.switch_space(space);
	s.new_tab();
	assert_eq!(s.focused().expect("new pane").dir.path, project.path());
}

#[test]
fn home_overrides_an_empty_sessions_last_folder() {
	let mut s = session();
	let project = tempfile::tempdir().expect("project");
	let start = tempfile::tempdir().expect("session start folder");
	assert!(s.set_session_start_folder(s.space, &start.path().to_string_lossy()));
	let pane = s.focus_id().expect("a pane");
	s.pane_mut(pane).expect("pane").dir.path = project.path().to_owned();
	s.close_tab(s.nav.active);
	s.settings.new_tabs = TabDir::Home;
	s.new_tab();
	assert_eq!(s.focused().expect("new pane").dir.path, start.path());
}

#[test]
fn stay_holds_presses_on_other_sessions_tabs_only() {
	let mut s = session();
	let here = s.nav.active;
	s.new_space(None);
	let there = s.nav.active;
	s.new_tab();
	let beside = s.nav.active;
	let current = s.space;
	// Back in the first session, its tab and the other session's.
	s.select_tab(here);
	assert!(!s.holds_press(there), "Switch, the default, never holds");
	s.settings.cross_session_click = CrossSessionClick::Stay;
	assert!(s.holds_press(there));
	assert!(!s.holds_press(here), "the current session's tabs still select");
	assert!(!s.holds_press(usize::MAX));
	// A deliberate choice still switches, and the session it lands in
	// is the current one: its tabs select again.
	s.select_tab(there);
	assert_eq!(s.space, current);
	assert!(!s.holds_press(beside));
	assert!(s.holds_press(here));
}

/// A shell session whose agent blocks open by `placement`.
fn placing(placement: AgentPlacement) -> Session {
	let settings = Settings { agent_placement: placement, ..Settings::default() };
	Session::new(settings, PathBuf::from("/tmp"), true)
}

#[test]
fn split_placement_opens_the_agent_beside_the_focused_pane() {
	let mut s = placing(AgentPlacement::Split);
	let shell = s.focus_id().expect("a pane");
	s.new_block(BlockKind::Agent);
	let agent = s.focus_id().expect("a pane");
	assert_eq!(s.tabs.len(), 1);
	assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![shell, agent]));
	assert!(s.focused().is_some_and(|p| p.agent.command.is_some()));
}

#[test]
fn new_tab_placement_opens_the_agent_in_a_tab_of_its_own() {
	let mut s = placing(AgentPlacement::NewTab);
	let shell = s.focus_id().expect("a pane");
	s.new_block(BlockKind::Agent);
	let agent = s.focus_id().expect("a pane");
	assert_eq!(s.tabs.len(), 2);
	assert_eq!(s.nav.active, 1);
	assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![agent]));
	assert_eq!(s.tabs[0].root.leaves(), vec![shell]);
	// A shell block still splits.
	s.new_block(BlockKind::Shell);
	assert_eq!(s.tabs.len(), 2);
}

/// Gives pane `id` a terminal that has shown `output` (its far end
/// discards input).
fn showing(s: &mut Session, id: u64, output: &str) {
	let inbox = stencil_term::Inbox::new();
	let screen = stencil_term::Screen::with_config(
		80,
		24,
		profile::config(
			stencil_term::Theme::default(),
			profile::SCROLLBACK_LINES,
			Arc::new(tern_lens::Registry::default()),
		),
	);
	s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &inbox));
	inbox.push(output.as_bytes());
	s.poll();
}

#[test]
fn replace_placement_takes_an_idle_lone_shells_place_and_splits_otherwise() {
	/// A prompt shell integration marked.
	const PROMPT: &str = "\x1b]133;A\x07$ ";
	// After an agent opens in a session whose lone shell showed
	// `output`: the tab's panes, the shell, the agent, and whether the
	// shell is gone.
	let open = |output: &str| {
		let mut s = placing(AgentPlacement::ReplaceIfAlone);
		let shell = s.focus_id().expect("a pane");
		showing(&mut s, shell, output);
		s.new_block(BlockKind::Agent);
		let agent = s.focus_id().expect("a pane");
		assert!(s.focused().is_some_and(|p| p.agent.command.is_some()), "the agent has focus");
		(s.tab().map(|t| t.root.leaves()), shell, agent, s.pane(shell).is_none())
	};

	let (leaves, _, agent, ended) = open(PROMPT);
	assert_eq!(leaves, Some(vec![agent]));
	assert!(ended, "the idle shell ended");

	// A shell running a command is never replaced…
	let (leaves, shell, agent, ended) = open(&format!("{PROMPT}\x1b]133;C;cmdline=vim\x07"));
	assert_eq!(leaves, Some(vec![shell, agent]));
	assert!(!ended);
	// …nor one without shell integration, which never says it runs one.
	let (leaves, shell, agent, ended) = open("$ ");
	assert_eq!(leaves, Some(vec![shell, agent]));
	assert!(!ended);

	// Nor is an idle shell sharing its tab.
	let mut s = placing(AgentPlacement::ReplaceIfAlone);
	s.split(Axis::Row);
	let before = s.tab().map_or_default(|t| t.root.leaves());
	for &id in &before {
		showing(&mut s, id, PROMPT);
	}
	s.new_block(BlockKind::Agent);
	let after = s.tab().map_or_default(|t| t.root.leaves());
	assert_eq!(after.len(), before.len() + 1);
	assert!(before.iter().all(|id| after.contains(id)));
}

#[test]
fn closing_the_last_pane_closes_its_tab_and_keeps_a_valid_active_index() {
	let mut s = session();
	s.new_tab();
	s.new_tab();
	assert_eq!(s.nav.active, 2);
	s.close_focused();
	assert_eq!((s.tabs.len(), s.nav.active), (2, 1));
	s.select_tab(0);
	s.close_focused();
	assert_eq!((s.tabs.len(), s.nav.active), (1, 0));
	s.close_focused();
	assert!(s.tabs.is_empty());
	assert!(s.panes.is_empty());
	assert!(s.focused().is_none());
	// Splitting with nothing open opens a tab instead.
	s.split(Axis::Row);
	assert_eq!(s.tabs.len(), 1);
}

#[test]
fn a_new_tab_opens_right_of_the_active_one_and_the_plus_buttons_last() {
	let mut s = session();
	let home = s.space;
	s.new_tab();
	s.new_space(None);
	let ids = |s: &Session| s.tabs.iter().map(|t| t.id).collect::<Vec<_>>();
	let [first, second, theirs] = ids(&s)[..] else {
		panic!("three tabs");
	};
	s.switch_space(home);
	s.select_tab(0);
	s.new_tab();
	let new = s.tab().expect("the new tab").id;
	assert_eq!(ids(&s), [first, new, second, theirs]);
	assert_eq!(s.nav.active, 1);

	s.select_tab(0);
	s.nav.landing = Landing::Tab;
	s.new_tab();
	s.nav.landing = Landing::Beside;
	let plus = s.tab().expect("the + tab").id;
	assert_eq!(ids(&s), [first, new, second, theirs, plus]);
	assert_eq!(s.nav.active, 4);
}

#[test]
fn a_tab_wider_than_tall_splits_left_to_right_first_whatever_the_room() {
	let mut s = session();
	s.stage_size = stencil_math::Size::new(900.0, 700.0);
	let shell = s.focus_id().expect("a pane");
	let beside = s.new_browser("", file::Where::Beside);
	assert_eq!(s.tab().expect("a tab").root.layout(layout::FULL).0, [
		(shell, layout::Rect { x: 0.0, y: 0.0, w: 0.5, h: 1.0 }),
		(beside, layout::Rect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 }),
	]);
}

#[test]
fn blocks_beside_go_where_the_tab_has_room_at_the_interface_zoom() {
	let mut s = session();
	s.stage_size = stencil_math::Size::new(1400.0, 1500.0);
	let shell = s.focus_id().expect("a pane");
	let rect = |x, y, w, h| layout::Rect { x, y, w, h };
	let panes = |s: &Session| s.tab().expect("a tab").root.layout(layout::FULL).0;
	// A tab taller than wide: 700px halves are too narrow at the default font:
	// below.
	let below = s.new_browser("", file::Where::Beside);
	assert_eq!(panes(&s), [(shell, rect(0.0, 0.0, 1.0, 0.5)), (below, rect(0.0, 0.5, 1.0, 0.5))]);
	// A smaller interface font asks less room: beside the focused one.
	s.settings.ui_font_size = Some(10);
	let right = s.new_browser("", file::Where::Beside);
	assert_eq!(panes(&s), [
		(shell, rect(0.0, 0.0, 1.0, 0.5)),
		(below, rect(0.0, 0.5, 0.5, 0.5)),
		(right, rect(0.5, 0.5, 0.5, 0.5)),
	]);
}

#[test]
fn blocks_beside_go_the_side_place_new_blocks_picks_whatever_the_room() {
	let mut s = session();
	s.stage_size = stencil_math::Size::new(1400.0, 1500.0);
	let shell = s.focus_id().expect("a pane");
	let rect = |x, y, w, h| layout::Rect { x, y, w, h };
	let panes = |s: &Session| s.tab().expect("a tab").root.layout(layout::FULL).0;
	// Too narrow for halves side by side: Where they fit would go below.
	s.settings.new_splits = SplitDir::Right;
	let right = s.new_browser("", file::Where::Beside);
	assert_eq!(panes(&s), [(shell, rect(0.0, 0.0, 0.5, 1.0)), (right, rect(0.5, 0.0, 0.5, 1.0))]);
	s.settings.new_splits = SplitDir::Below;
	let below = s.new_browser("", file::Where::Beside);
	assert_eq!(panes(&s), [
		(shell, rect(0.0, 0.0, 0.5, 1.0)),
		(right, rect(0.5, 0.0, 0.5, 0.5)),
		(below, rect(0.5, 0.5, 0.5, 0.5)),
	]);
}

#[test]
fn what_a_program_says_it_does_marks_it_out_of_sight_in_place_of_its_notices() {
	/// A completion notification (OSC 99, its type `completion`
	/// base64-encoded as kitty's protocol has it).
	const COMPLETE: &str = "\x1b]99;t=Y29tcGxldGlvbg==;Complete\x1b\\";
	let mut s = session();
	let agent = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let other = s.focus_id().expect("a pane");
	let mut feeds = Vec::new();
	for id in [agent, other] {
		let feed = stencil_term::Inbox::new();
		let screen = stencil_term::Screen::new(80, 24);
		s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &feed));
		feeds.push(feed);
	}
	let play = |s: &mut Session, pane: usize, output: &str| {
		feeds[pane].push(output.as_bytes());
		s.poll();
	};
	// omp on the left reports its status (OSC 7501); the program on the
	// right only its progress (OSC 9;4).
	play(&mut s, 0, "\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07");
	play(&mut s, 1, "\x1b]133;A\x07$ \x1b]133;C;cmdline=claude\x07");
	s.focus(agent);
	let turns = |s: &Session| s.pane(agent).map_or_default(|p| p.signals.turns);
	let entries = |s: &Session| {
		s.inbox
			.entries()
			.iter()
			.map(|e| (e.pane, e.alert, e.detail.clone()))
			.collect::<Vec<_>>()
	};
	// In sight, finished work counts but marks nothing.
	play(&mut s, 0, "\x1b]7501;state=working:app=omp\x07");
	assert!(s.pane(agent).is_some_and(Pane::busy));
	play(&mut s, 0, &format!("\x1b]7501;state=done:app=omp\x07{COMPLETE}"));
	assert_eq!((turns(&s), s.inbox.len()), (1, 0));
	let toasted = |s: &Session, pane: u64| s.out.toasts.iter().any(|t| t.pane == Some(pane));
	assert!(!toasted(&s, agent), "a program reporting its status does not toast its notices");
	assert!(!s.pane(agent).is_some_and(Pane::busy), "done is not running");
	// Out of sight (the window in the background) each state it enters
	// marks it with its message; its notices add nothing.
	s.set_window_focused(false);
	play(&mut s, 0, "\x1b]7501;state=working:app=omp\x07");
	play(&mut s, 0, "\x1b]7501;state=blocked:kind=permission:app=omp:msg=QWxsb3cgZWRpdD8=\x07");
	play(&mut s, 0, &format!("\x1b]7501;state=error:app=omp:msg=QnVpbGQgZmFpbGVk\x07{COMPLETE}"));
	assert_eq!(turns(&s), 1, "failing is not finishing");
	assert_eq!(s.tabs.first().and_then(|t| s.tab_alert(t)), Some(Alert::Failed));
	assert_eq!(entries(&s), [(agent, Alert::Failed, String::from("Build failed"))]);
	// Progress standing in for a status never says it finished; the
	// program's notice is what waits.
	play(&mut s, 1, "\x1b]9;4;3\x07");
	assert!(s.pane(other).is_some_and(Pane::working));
	play(&mut s, 1, &format!("\x1b]9;4;0\x07{COMPLETE}"));
	assert_eq!(s.pane(other).map(|p| p.signals.turns), Some(0));
	assert_eq!(entries(&s).first(), Some(&(other, Alert::Waiting, String::from("Complete"))));
	assert!(!toasted(&s, agent) && toasted(&s, other));
}

#[test]
fn background_status_waits_expire_without_consuming_program_notifications() {
	const BLOCKED: &[u8] = b"\x1b]7501;state=blocked:kind=auth\x07";
	const IDLE: &[u8] = b"\x1b]7501;state=idle\x07";
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let feed = stencil_term::Inbox::new();
	s.pane_mut(id).expect("the pane").term =
		Some(Terminal::remote(stencil_term::Screen::new(80, 24), Played, &feed));
	s.new_tab();
	let play = |s: &mut Session, output: &[u8]| {
		feed.push(output);
		s.poll();
	};
	let tab_alert = |s: &Session| s.tabs.first().and_then(|tab| s.tab_alert(tab));
	play(&mut s, BLOCKED);
	assert_eq!((s.inbox.len(), tab_alert(&s)), (1, Some(Alert::Waiting)));
	play(&mut s, IDLE);
	assert_eq!((s.inbox.len(), tab_alert(&s)), (0, None));

	play(&mut s, b"\x1b]7501;state=blocked:kind=auth\x07\x1b]7501;state=idle\x07");
	assert_eq!((s.inbox.len(), tab_alert(&s)), (0, None), "both reports in one read");

	play(&mut s, b"\x1b]7501;state=clear\x07\x1b]133;A\x07");
	play(&mut s, b"\x1b]777;notify;Build ready;Check the output\x07");
	let notice = s.inbox.entries()[0].clone();
	play(&mut s, BLOCKED);
	play(&mut s, b"\x1b]7501;state=blocked:id=child:kind=question\x07");
	play(&mut s, b"\x1b]7501;state=clear:id=child\x07");
	assert_eq!((s.inbox.len(), tab_alert(&s)), (2, Some(Alert::Waiting)), "root still blocked");
	play(&mut s, IDLE);
	assert_eq!(s.inbox.entries(), &[notice]);
	assert_eq!(tab_alert(&s), Some(Alert::Waiting), "the ordinary notice is still unread");

	play(&mut s, BLOCKED);
	let taken = s.take_entries(&[s.inbox.entries()[0].seq]);
	play(&mut s, b"\x1b]7501;state=clear\x07");
	s.restore_entries(taken);
	assert_eq!(s.inbox.len(), 1, "Undo does not revive a resolved status wait");
}

#[test]
fn program_status_refreshes_attention_and_progress_without_repeating_completion() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let feed = stencil_term::Inbox::new();
	s.pane_mut(id).expect("the pane").term =
		Some(Terminal::remote(stencil_term::Screen::new(80, 24), Played, &feed));
	s.set_window_focused(false);
	let play = |s: &mut Session, report: &str| {
		feed.push(format!("\x1b]7501;{report}\x07").as_bytes());
		s.poll();
	};
	play(&mut s, "state=working:app=terraform:progress=25");
	assert_eq!(s.pane(id).and_then(Pane::progress), Some((ProgressState::Set, 25)));
	feed.push(b"\x1b]9;4;1;95\x07");
	s.poll();
	assert_eq!(s.pane(id).and_then(Pane::progress), Some((ProgressState::Set, 25)));
	play(&mut s, "state=working:app=terraform");
	assert_eq!(s.pane(id).and_then(Pane::progress), Some((ProgressState::Indeterminate, 0)));
	play(&mut s, "state=blocked:kind=permission:app=terraform:progress=60:msg=QWxsb3cgZWRpdD8=");
	let first = s.inbox.entries()[0].seq;
	play(&mut s, "state=blocked:kind=question:app=terraform:progress=75:msg=QWxsb3cgcnVuPw==");
	let entry = &s.inbox.entries()[0];
	assert_eq!((entry.seq, entry.count, entry.detail.as_str()), (first, 1, "Allow run?"));
	assert_eq!(s.pane(id).and_then(Pane::progress), Some((ProgressState::Paused, 75)));
	play(&mut s, "state=blocked:id=build/test:title=VGVzdHM=:msg=UmV0cnk/");
	assert_eq!(program::Program::of(s.pane(id).expect("the pane")), program::Program::Terraform);
	assert_eq!(
		(s.inbox.entries()[0].count, s.inbox.entries()[0].detail.as_str()),
		(2, "Tests: Retry?")
	);
	play(&mut s, "state=clear:id=build");
	assert_eq!(
		(s.inbox.entries()[0].count, s.inbox.entries()[0].detail.as_str()),
		(3, "Allow run?")
	);
	play(&mut s, "state=done:msg=UmVhZHk=");
	let first = s.inbox.entries()[0].seq;
	play(&mut s, "state=done:msg=UmVhZHkgdG8gcmV2aWV3");
	let entry = &s.inbox.entries()[0];
	assert_eq!((entry.seq, entry.count, entry.detail.as_str()), (first, 1, "Ready to review"));
	assert_eq!(s.pane(id).map(|p| p.signals.turns), Some(1));
	assert_eq!(s.pane(id).and_then(Pane::progress), None);
	play(&mut s, "state=clear");
	assert_eq!(s.pane(id).and_then(Pane::progress), None, "legacy progress stays superseded");
	feed.push(b"\x1b]7501;state=blocked:msg=Rmlyc3Q/\x07\x1b]7501;state=blocked:msg=TmV4dD8=\x07");
	s.poll();
	let entry = &s.inbox.entries()[0];
	assert_eq!(entry.detail, "Next?", "one output batch keeps the latest question");
}

/// While tabs show what agents say, a record other than the current one
/// changing is news too: the tab may have been showing it.
#[test]
fn a_record_behind_the_current_one_changing_is_news_while_tabs_show_it() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let feed = stencil_term::Inbox::new();
	s.pane_mut(id).expect("the pane").term =
		Some(Terminal::remote(stencil_term::Screen::new(80, 24), Played, &feed));
	let play = |s: &mut Session, output: &[u8]| {
		feed.push(output);
		s.poll()
	};
	const WORKING: &[u8] =
		b"\x1b]7501;state=working:msg=TWFpbg==\x07\x1b]7501;state=working:id=job\x07";
	const DONE: &[u8] = b"\x1b]7501;state=done\x07";
	play(&mut s, WORKING);
	assert_ne!(play(&mut s, DONE), Polled::State);
	s.settings.tab_activity = true;
	play(&mut s, WORKING);
	assert_eq!(play(&mut s, DONE), Polled::State);
	assert_ne!(play(&mut s, b"text"), Polled::State);

	// Jobs behind a blocked agent: only what a line reads is news.
	play(&mut s, b"\x1b]7501;state=working:id=a\x07\x1b]7501;state=blocked:msg=T2s/\x07");
	let tokens =
		b"\x1b]7501;state=working:id=job:tokens=5\x07\x1b]7501;state=working:id=a:progress=9\x07";
	assert_ne!(play(&mut s, tokens), Polled::State);
	assert_eq!(play(&mut s, b"\x1b]7501;state=working:id=a:msg=TWFpbg==\x07"), Polled::State);

	// The agent rests while its job works on: its step gives way to the job's
	// text, though the current record is the job's throughout.
	play(&mut s, b"\x1b]7501;state=clear\x07\x1b]7501;state=working\x07");
	play(&mut s, b"\x1b]7501;state=working:id=a:msg=TWFpbg==\x07");
	assert_eq!(play(&mut s, b"\x1b]7501;state=idle\x07"), Polled::State);
}

#[test]
fn plugins_hear_each_agent_exit_once() {
	struct Exited;
	impl stencil_term::Link for Exited {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			Some(0)
		}

		fn clear(&mut self) {}
	}

	let mut s = session();
	let shell = s.focus_id().expect("shell");
	s.split(Axis::Row);
	let chat = s.focus_id().expect("chat");
	s.split(Axis::Row);
	let agent = s.focus_id().expect("agent");
	s.split(Axis::Row);
	let other = s.focus_id().expect("other");
	s.pane_mut(chat).expect("chat").plugin = Some(PluginPane {
		kind:       String::from("demo.chat"),
		args:       Vec::new(),
		title:      String::from("Chat"),
		icon:       String::from("puzzle"),
		fullscreen: false,
	});
	s.pane_mut(agent).expect("agent").agent.command = Some("omp".into());
	for (id, output) in [
		(shell, "\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07"),
		(chat, "\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\",\"chat\":true}\x1b\\"),
		(agent, ""),
		(other, "\x1b]133;A\x07$ \x1b]133;C;cmdline=make\x07"),
	] {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let screen = stencil_term::Screen::with_config(80, 24, config);
		let feed = stencil_term::Inbox::new();
		feed.push(output.as_bytes());
		s.pane_mut(id).expect("pane").term = Some(Terminal::remote(screen, Exited, &feed));
	}
	s.poll();
	s.poll();
	let mut ends: Vec<_> = s
		.plugin
		.events
		.iter()
		.filter_map(|event| match event {
			crate::plugins::Event::AgentFinished { pane, end } => Some((*pane, *end)),
			_ => None,
		})
		.collect();
	ends.sort_by_key(|&(pane, _)| pane);
	assert_eq!(ends, [shell, chat, agent].map(|id| (id, TurnEnd::Exited)));
}

/// The prompt after a failed agent's command is news while tabs show what
/// agents say: a failure already seen ends with it, its record staying.
#[test]
fn the_prompt_ending_a_seen_failure_is_news_while_tabs_show_it() {
	let mut s = session();
	s.settings.tab_activity = true;
	let id = s.focus_id().expect("a pane");
	let feed = stencil_term::Inbox::new();
	s.pane_mut(id).expect("the pane").term =
		Some(Terminal::remote(stencil_term::Screen::new(80, 24), Played, &feed));
	let play = |s: &mut Session, output: &[u8]| {
		feed.push(output);
		s.poll()
	};
	play(&mut s, b"\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07");
	play(&mut s, b"\x1b]7501;state=error:app=omp\x07");
	assert!(s.inbox.is_empty(), "seen");
	play(&mut s, b"\x1b]133;D;1\x07");
	assert_eq!(play(&mut s, b"\x1b]133;A\x07$ "), Polled::State);
	assert_eq!(s.pane(id).and_then(Pane::state), Some(State::Error), "its record stays");
}

#[test]
fn plugins_hear_each_status_a_program_reports_and_what_a_new_screen_holds() {
	use AttentionState::{Failed, Finished, Idle, Waiting, Working};

	struct Exiting;
	impl stencil_term::Link for Exiting {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			Some(1)
		}

		fn clear(&mut self) {}
	}

	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let feed = stencil_term::Inbox::new();
	let screen = stencil_term::Screen::new(80, 24);
	s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &feed));
	let told = |s: &mut Session| -> Vec<AttentionState> {
		s.poll();
		s.plugin
			.events
			.drain(..)
			.filter_map(|event| match event {
				crate::plugins::Event::StatusChanged { pane, state } => {
					assert_eq!(pane, id);
					Some(state)
				},
				_ => None,
			})
			.collect()
	};
	// A screen that comes from the daemon with its records in place, as
	// after a reconnect.
	let attach = |s: &mut Session, output: &str| {
		let mut held = stencil_term::Screen::new(80, 24);
		held.feed(output.as_bytes());
		let screen = stencil_term::Screen::restore(&held.save(), Default::default()).unwrap();
		s.pane_mut(id).expect("the pane").term =
			Some(Terminal::remote(screen, Played, &stencil_term::Inbox::new()));
	};
	assert_eq!(told(&mut s), []);
	feed.push(b"\x1b]7501;state=working\x07\x1b]7501;state=blocked\x07\x1b]7501;state=done\x07");
	assert_eq!(told(&mut s), [Working, Waiting, Finished], "a whole turn in one batch");
	// The most urgent record counts: another one, a message or a bell in the
	// same state is no news.
	feed.push(b"\x1b]7501;state=blocked:id=a\x07");
	assert_eq!(told(&mut s), [Waiting]);
	feed.push(b"\x1b]7501;state=blocked:id=b\x07\x1b]7501;state=blocked:id=b:msg=TmV4dD8=\x07\x07");
	feed.push(b"\x1b]7501;state=working:id=c\x07");
	assert_eq!(told(&mut s), []);
	feed.push(b"\x1b]7501;state=clear\x07");
	assert_eq!(told(&mut s), [Idle]);

	attach(&mut s, "\x1b]7501;state=blocked\x07");
	assert_eq!(told(&mut s), [Waiting], "it asked while the window was away");
	attach(&mut s, "\x1b]7501;state=blocked\x07");
	assert_eq!(told(&mut s), [], "nothing changed meanwhile");

	// Asleep, on screen or out of sight, no program works or waits.
	s.pane_mut(id).expect("the pane").hibernated = true;
	assert_eq!(told(&mut s), [Idle]);
	s.pane_mut(id).expect("the pane").hibernated = false;
	assert_eq!(told(&mut s), [Waiting]);
	let pane = s.pane_mut(id).expect("the pane");
	pane.hibernated = true;
	pane.term = None;
	assert_eq!(told(&mut s), [Idle]);
	attach(&mut s, "\x1b]7501;state=error\x07");
	assert_eq!(told(&mut s), [Failed]);
	s.pane_mut(id).expect("the pane").term = None;
	assert_eq!(told(&mut s), [], "how it ended stays");

	// The program exits mid-work, in a pane that stays open.
	let pane = s.pane_mut(id).expect("the pane");
	pane.hibernated = false;
	let feed = stencil_term::Inbox::new();
	feed.push(b"\x1b]7501;state=working\x07");
	pane.term = Some(Terminal::remote(stencil_term::Screen::new(80, 24), Exiting, &feed));
	assert_eq!(told(&mut s), [Working, Idle]);
	assert_eq!(s.pane(id).map(|p| p.signals.status), Some(Idle));
}

#[test]
fn an_agent_turn_ends_for_plugins_unless_a_prompt_waits_for_it() {
	let mut s = session();
	let agent = s.focus_id().expect("a pane");
	s.split(Axis::Row);
	let other = s.focus_id().expect("a pane");
	let mut feeds = Vec::new();
	for id in [agent, other] {
		let feed = stencil_term::Inbox::new();
		let screen = stencil_term::Screen::new(80, 24);
		s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &feed));
		feeds.push(feed);
	}
	let play = |s: &mut Session, pane: usize, output: &str| {
		feeds[pane].push(output.as_bytes());
		s.poll();
	};
	let ended = |s: &mut Session| -> Vec<(u64, TurnEnd)> {
		s.plugin
			.events
			.drain(..)
			.filter_map(|event| match event {
				crate::plugins::Event::AgentFinished { pane, end } => Some((pane, end)),
				_ => None,
			})
			.collect()
	};
	play(&mut s, 0, "\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07");
	play(&mut s, 1, "\x1b]133;A\x07$ \x1b]133;C;cmdline=make\x07");
	play(&mut s, 0, "\x1b]7501;state=working:app=omp\x07");
	play(&mut s, 0, "\x1b]7501;state=done:app=omp\x07");
	assert_eq!(ended(&mut s), [(agent, TurnEnd::Done)]);
	// Other programs report their status too.
	play(&mut s, 1, "\x1b]7501;state=working\x07");
	play(&mut s, 1, "\x1b]7501;state=done\x07");
	assert_eq!(ended(&mut s), []);
	// Asked again mid-turn: the turn under way ends before the agent
	// takes the prompt up, which is no answer to it.
	play(&mut s, 0, "\x1b]7501;state=working:app=omp\x07");
	s.pane_mut(agent).expect("the agent").agent.pending = true;
	play(&mut s, 0, "\x1b]7501;state=done:app=omp\x07");
	assert_eq!(ended(&mut s), []);
	play(&mut s, 0, "\x1b]7501;state=working:app=omp\x07");
	play(&mut s, 0, "\x1b]7501;state=error:app=omp\x07");
	assert_eq!(ended(&mut s), [(agent, TurnEnd::Failed)]);
	s.close_pane(agent);
	assert_eq!(ended(&mut s), [(agent, TurnEnd::Closed)]);
}

#[test]
fn zoom_needs_several_panes_and_ends_when_focus_moves() {
	let mut s = session();
	s.toggle_zoom();
	assert!(!s.tab().is_some_and(|t| t.zoomed));
	s.split(Axis::Row);
	s.toggle_zoom();
	assert_eq!(s.tab().map(Tab::visible).map(|v| v.len()), Some(1));
	s.focus_cycle(1);
	assert!(!s.tab().is_some_and(|t| t.zoomed));
}

#[test]
fn focusing_a_pane_switches_to_its_tab_and_seeing_it_clears_its_alert() {
	let mut s = session();
	let first = s.focus_id().expect("a pane");
	s.new_tab();
	if let Some(p) = s.pane_mut(first) {
		p.signals.alert = Some(Alert::Bell);
	}
	assert_eq!(s.tabs.first().and_then(|t| s.tab_alert(t)), Some(Alert::Bell));
	s.focus(first);
	assert_eq!(s.nav.active, 0);
	assert_eq!(s.pane(first).and_then(|p| p.signals.alert), Some(Alert::Bell), "a hop keeps it");
	s.seen();
	assert_eq!(s.pane(first).and_then(|p| p.signals.alert), None);
}

#[test]
fn moving_a_tabs_only_pane_into_another_tab_closes_the_empty_tab() {
	let mut s = session();
	let first = s.focus_id().expect("a pane");
	s.new_tab();
	s.split(Axis::Row);
	let moved = s.focus_id().expect("a pane");
	// A split pane breaks out into a tab of its own, then goes back.
	assert!(s.move_pane_to_new_tab(moved));
	assert_eq!(s.tabs.len(), 3);
	assert!(!s.move_pane_to_new_tab(moved));
	assert!(s.move_pane_to_tab(first, 2));
	s.focus(first);
	assert_eq!(s.tabs.len(), 2);
	assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![moved, first]));
	assert_eq!(s.focus_id(), Some(first));
	assert_eq!(s.panes.len(), 3);
	assert!(!s.move_pane(first, first, Place::Swap));
}
#[test]
fn a_block_parked_moved_out_or_floated_relayouts_the_blocks_left_as_one_closed() {
	let rect = |x, y, w, h| layout::Rect { x, y, w, h };
	// A tab of 1|(2/3): the pane that leaves is the left one, p1.
	let fresh = || {
		let mut s = session();
		s.stage_size = stencil_math::Size::new(2560.0, 1440.0);
		s.settings.relayout_on_close = 4;
		let p1 = s.focus_id().expect("a pane");
		let p2 = s.new_browser("", file::Where::Beside);
		let p3 = s.new_browser("", file::Where::Beside);
		(s, [p1, p2, p3])
	};
	let side_by_side = |s: &Session, p2: u64, p3: u64| {
		s.tabs[0].root.layout(layout::FULL).0
			== [(p2, rect(0.0, 0.0, 0.5, 1.0)), (p3, rect(0.5, 0.0, 0.5, 1.0))]
	};

	let (mut s, [p1, p2, p3]) = fresh();
	assert!(s.park_pane(p1));
	assert!(side_by_side(&s, p2, p3), "parked");

	let (mut s, [p1, p2, p3]) = fresh();
	assert!(s.move_pane_to_new_tab(p1));
	assert_eq!(s.tabs.len(), 2);
	assert!(side_by_side(&s, p2, p3), "moved to a new tab");

	let (mut s, [p1, p2, p3]) = fresh();
	assert!(s.float(p1, None, None));
	assert!(side_by_side(&s, p2, p3), "floated");

	// Off (0): the two left stay stacked.
	let (mut s, [p1, p2, p3]) = fresh();
	s.settings.relayout_on_close = 0;
	assert!(s.park_pane(p1));
	assert_eq!(s.tabs[0].root.layout(layout::FULL).0, [
		(p2, rect(0.0, 0.0, 1.0, 0.5)),
		(p3, rect(0.0, 0.5, 1.0, 0.5))
	]);
}

#[test]
fn closing_a_pane_relayouts_only_while_fewer_than_relayout_on_close_remain() {
	let rect = |x, y, w, h| layout::Rect { x, y, w, h };
	let panes = |s: &Session| s.tab().expect("a tab").root.layout(layout::FULL).0;

	// Default (0 = never): closing the left pane of 1|(2/3) leaves 2/3 stacked.
	let mut s = session();
	s.stage_size = stencil_math::Size::new(2560.0, 1440.0);
	assert_eq!(s.settings.relayout_on_close, 0);
	let a = s.focus_id().expect("a pane");
	let b = s.new_browser("", file::Where::Beside);
	let c = s.new_browser("", file::Where::Beside);
	s.close_pane(a);
	assert_eq!(panes(&s), [(b, rect(0.0, 0.0, 1.0, 0.5)), (c, rect(0.0, 0.5, 1.0, 0.5))]);

	// Threshold 4: 5 -> 4 does not relayout (4 is not < 4), 4 -> 3 and 3 -> 2
	// do.
	let mut s = session();
	s.stage_size = stencil_math::Size::new(2560.0, 1440.0);
	s.settings.relayout_on_close = 4;
	let p1 = s.focus_id().expect("a pane");
	for _ in 0..4 {
		s.new_browser("", file::Where::Beside);
	}

	// 5 -> 4: closing p1 leaves 4 panes in 3 columns, untouched.
	s.close_pane(p1);
	assert_eq!(panes(&s).len(), 4);
	assert!((panes(&s)[0].1.w - 1.0 / 3.0).abs() < 1e-4, "4 panes should not relayout");

	// Fresh 4-pane 2x2: closing top-right p2 leaves 3 (< 4) -> main + stack.
	let mut s = session();
	s.stage_size = stencil_math::Size::new(2560.0, 1440.0);
	s.settings.relayout_on_close = 4;
	let p1 = s.focus_id().expect("a pane");
	let p2 = s.new_browser("", file::Where::Beside);
	let p3 = s.new_browser("", file::Where::Beside);
	let p4 = s.new_browser("", file::Where::Beside);
	s.close_pane(p2);
	assert_eq!(panes(&s), [
		(p1, rect(0.0, 0.0, 0.5, 1.0)),
		(p3, rect(0.5, 0.0, 0.5, 0.5)),
		(p4, rect(0.5, 0.5, 0.5, 0.5)),
	]);

	// 3 -> 2: closing left p1 leaves 2 (< 4) -> side by side instead of stacked.
	s.close_pane(p1);
	assert_eq!(panes(&s), [(p3, rect(0.0, 0.0, 0.5, 1.0)), (p4, rect(0.5, 0.0, 0.5, 1.0))]);
	assert!(s.focus_id().is_some_and(|f| f == p3 || f == p4));
}

#[test]
fn panes_moved_into_a_tab_fill_it_evenly_like_new_blocks() {
	let mut s = session();
	s.stage_size = stencil_math::Size::new(2560.0, 1440.0);
	let first = s.focus_id().expect("a pane");
	let moved: Vec<u64> = (0..3)
		.map(|_| {
			s.new_tab();
			s.focus_id().expect("a pane")
		})
		.collect();
	// Each dropped onto the first tab, which it then focuses, as a drag does.
	for &pane in &moved {
		assert!(s.move_pane_to_tab(pane, 0));
		s.focus(pane);
	}
	let rect = |x, y| layout::Rect { x, y, w: 0.5, h: 0.5 };
	assert_eq!(s.tabs.len(), 1);
	assert_eq!(s.tabs[0].root.layout(layout::FULL).0, [
		(first, rect(0.0, 0.0)),
		(moved[2], rect(0.0, 0.5)),
		(moved[0], rect(0.5, 0.0)),
		(moved[1], rect(0.5, 0.5)),
	]);
}

#[test]
fn panes_move_into_other_sessions_on_their_host_only() {
	let mut s = session();
	let home = s.space;
	s.split(Axis::Row);
	let moved = s.focus_id().expect("a pane");
	let other = s.new_space(Some(String::from("other")));
	let theirs = s.focus_id().expect("a pane");
	s.switch_space(home);
	// A split pane breaks out into a new last tab of the other session.
	assert!(s.move_pane_to_space(moved, other));
	assert_eq!(s.space, home, "core move does not reveal");
	s.focus(moved);
	assert_eq!(s.space, other);
	assert_eq!(s.focus_id(), Some(moved));
	assert_eq!(s.space_tabs(other).len(), 2);
	assert_eq!(s.space_tabs(home).len(), 1);
	// A tab's only pane takes its tab (name and all) back home.
	let index = s.nav.active;
	s.tabs[index].name = Some(String::from("named"));
	assert!(s.move_pane_to_space(moved, home));
	assert_eq!(s.space, other, "core move does not reveal");
	s.focus(moved);
	assert_eq!(s.space, home);
	assert_eq!(s.tab().and_then(|t| t.name.as_deref()), Some("named"));
	assert_eq!(s.space_tabs(other).len(), 1);
	assert!(!s.move_pane_to_space(moved, home), "already its tab in that session");
	// Switching back shows the other session's own tab, not the one gone.
	s.switch_space(other);
	assert_eq!(s.focus_id(), Some(theirs));
	// Another host's session and tabs refuse it, with a toast.
	let remote = hosts::tagged(1, 50);
	s.spaces.push(Space {
		id:           remote,
		name:         String::from("far"),
		color:        None,
		shared_tab:   None,
		key:          webdata::space_key(),
		start_folder: None,
		locked:       false,
		protected:    Vec::new(),
		folded:       false,
		note:         None,
		park:         Park::default(),
	});
	s.tabs
		.push(Tab::alone(hosts::tagged(1, 51), remote, hosts::tagged(1, 52)));
	let before = s.tabs.len();
	s.out.toasts.clear();
	assert!(!s.move_pane_to_space(theirs, remote));
	assert!(!s.move_pane_to_tab(theirs, before - 1));
	assert_eq!(s.tabs.len(), before);
	assert_eq!(s.focus_id(), Some(theirs));
	assert_eq!(s.out.toasts.len(), 2);
}

#[test]
fn show_previous_tab_toggles_between_the_last_two() {
	let mut s = session();
	s.new_tab();
	s.new_tab();
	s.select_tab(0);
	assert!(s.show_previous_tab());
	assert_eq!(s.nav.active, 2);
	assert!(s.show_previous_tab());
	assert_eq!(s.nav.active, 0);
	s.close_tab(2);
	assert!(!s.show_previous_tab());
}

#[test]
fn moving_a_tab_wraps_and_keeps_it_active() {
	let mut s = session();
	s.new_tab();
	s.new_tab();
	let ids = |s: &Session| s.tabs.iter().map(|t| t.id).collect::<Vec<_>>();
	let before = ids(&s);
	s.move_tab(1);
	assert_eq!(ids(&s), [before[2], before[0], before[1]]);
	assert_eq!(s.nav.active, 0);
	s.move_tab(-1);
	assert_eq!(ids(&s), before);
	assert_eq!(s.nav.active, 2);
}

#[test]
fn moving_a_tab_to_a_place_steps_over_its_own_session_only_and_keeps_the_active_tab() {
	let mut s = session();
	let first = s.space;
	s.new_tab();
	let second = s.new_space(Some(String::from("api")));
	s.new_tab();
	s.switch_space(first);
	// Its third tab comes after the other session's in `tabs`.
	s.new_tab();
	let ids = |s: &Session, space: u64| {
		s.space_tabs(space)
			.iter()
			.map(|&i| s.tabs[i].id)
			.collect::<Vec<_>>()
	};
	let (a, b) = (ids(&s, first), ids(&s, second));
	let others: Vec<usize> = s.space_tabs(second);
	s.select_numbered_tab(1);
	s.move_tab_to(a[0], 2);
	assert_eq!(ids(&s, first), [a[1], a[2], a[0]]);
	assert_eq!(ids(&s, second), b);
	assert_eq!(s.space_tabs(second), others);
	assert_eq!(s.tab().map(|t| t.id), Some(a[1]));
	s.move_tab_to(a[0], 0);
	assert_eq!(ids(&s, first), a);
	// Past the end lands last.
	s.move_tab_to(a[1], 9);
	assert_eq!(ids(&s, first), [a[0], a[2], a[1]]);
	assert_eq!(s.tab().map(|t| t.id), Some(a[1]));
}

#[test]
fn moving_a_whole_tab_keeps_its_panes_and_the_other_active_tab() {
	let mut s = session();
	let source = s.space;
	s.split(Axis::Row);
	let floating = s.focus_id().unwrap();
	assert!(s.float(floating, None, None));
	s.split(Axis::Column);
	s.rename_tab(Some("server"));
	let id = s.tab().unwrap().id;
	s.color_tab(id, Some(TabColor::Teal));
	let mut moved = s.tab().unwrap().clone();
	let destination = s.new_space(Some(String::from("website")));
	let active = s.tab().unwrap().id;
	moved.space = destination;

	assert!(s.move_tab_to_space(id, destination));
	assert_eq!(s.tab().unwrap().id, active);
	assert_eq!(s.tabs.last(), Some(&moved));
	for pane in moved.blocks() {
		assert_eq!(s.pane_space(pane), Some(destination));
		assert!(s.pane(pane).is_some());
	}
	s.switch_space(source);
	assert!(s.tab().is_none(), "the emptied session must not recall the moved tab");
	s.switch_space(destination);
	assert_eq!(s.tab().unwrap().id, active);
}

#[test]
fn moving_the_active_tab_selects_a_source_neighbor_or_leaves_it_empty() {
	let mut s = session();
	let source = s.space;
	let first = s.tab().unwrap().id;
	s.new_tab();
	let second = s.tab().unwrap().id;
	s.new_tab();
	let third = s.tab().unwrap().id;
	let destination = s.new_space(None);
	s.switch_space(source);
	s.select_numbered_tab(1);

	assert!(s.move_tab_to_space(second, destination));
	assert_eq!(s.space, source);
	assert_eq!(s.tab().unwrap().id, third, "prefer the next source tab");
	assert!(s.move_tab_to_space(third, destination));
	assert_eq!(s.tab().unwrap().id, first, "fall back to the previous source tab");
	assert!(s.move_tab_to_space(first, destination));
	assert_eq!(s.space, source);
	assert!(s.tab().is_none());
}

#[test]
fn moving_a_tab_into_the_current_empty_session_shows_it() {
	let mut s = session();
	s.new_tab();
	let id = s.tab().unwrap().id;
	let empty = s.new_space(None);
	s.close_tab(s.nav.active);
	assert_eq!((s.space, s.tab()), (empty, None));

	assert!(s.move_tab_to_space(id, empty));
	assert_eq!(s.tab().map(|t| t.id), Some(id));
}

#[test]
fn empty_sessions_close_once_asked_but_locked_parked_and_last_ones_stay() {
	let mut s = session();
	s.settings.close_empty_sessions = false;
	let ids = |s: &Session| s.spaces.iter().map(|sp| sp.id).collect::<Vec<_>>();
	let first = s.space;
	let locked = s.new_space(Some(String::from("locked")));
	s.set_locked(locked, true);
	s.close_tab(s.nav.active);
	let parked = s.new_space(Some(String::from("parked")));
	let pane = s.focus_id().unwrap();
	assert!(s.park_pane(pane));
	let shown = s.new_space(Some(String::from("shown")));
	s.close_tab(s.nav.active);
	s.close_empty_spaces();
	assert_eq!(ids(&s), [first, locked, parked, shown], "kept while off");

	s.settings.close_empty_sessions = true;
	s.close_empty_spaces();
	assert_eq!(ids(&s), [first, locked, parked]);
	assert_eq!(s.space, parked, "back to the session shown before");

	// Of sessions all empty, the one shown stays.
	s.set_locked(locked, false);
	s.close_pane(pane);
	s.switch_space(first);
	s.close_tab(s.nav.active);
	s.close_empty_spaces();
	assert_eq!((ids(&s), s.space), (vec![first], first));
}

#[test]
fn moving_a_tab_rejects_missing_same_and_cross_host_destinations() {
	let mut s = session();
	let id = s.tab().unwrap().id;
	let remote = hosts::tagged(1, 50);
	s.spaces.push(Space {
		id:           remote,
		name:         String::from("remote"),
		color:        None,
		shared_tab:   None,
		key:          webdata::space_key(),
		start_folder: None,
		locked:       false,
		protected:    Vec::new(),
		folded:       false,
		note:         None,
		park:         Park::default(),
	});
	let before = s.tabs.clone();
	assert!(!s.move_tab_to_space(id, s.space));
	assert!(!s.move_tab_to_space(id, u64::MAX));
	assert!(!s.move_tab_to_space(u64::MAX, remote));
	assert!(!s.move_tab_to_space(id, remote));
	assert_eq!(s.tabs, before);
	assert_eq!(s.tab().unwrap().id, id);
}

#[test]
fn tab_titles_prefer_the_name_then_the_pane() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let title = |s: &Session| s.tab().map_or_default(|t| s.tab_title(t));
	assert_eq!(title(&s), DEFAULT_SPACE);
	s.rename_tab(None);
	assert_eq!(title(&s), "tmp");
	if let Some(p) = s.pane_mut(id) {
		p.title = String::from("vim notes.md");
	}
	assert_eq!(title(&s), "vim notes.md");
	s.rename_tab(Some("  build "));
	assert_eq!(title(&s), "build");
	s.rename_tab(Some(" "));
	assert_eq!(title(&s), "vim notes.md");
}

#[test]
fn first_tab_names_the_project_until_the_session_gets_an_independent_name() {
	let mut s = session();
	let tab = s.tab().unwrap().id;
	let space = s.space;
	let title = |s: &Session| s.tab_title(s.tab_by_id(tab).unwrap());
	s.name_tab(tab, Some("  🦞 Lobster  "));
	assert_eq!(s.current_space().name, "🦞 Lobster");
	assert_eq!(title(&s), "🦞 Lobster");

	s.rename_space(space, "Projects".into());
	assert_eq!(title(&s), "🦞 Lobster", "the override keeps the old tab title");
	s.name_tab(tab, Some("Build"));
	assert_eq!(s.current_space().name, "Projects");
	assert_eq!(title(&s), "Build");
}

#[test]
fn first_tab_shares_its_initial_name_but_renames_independently_with_siblings() {
	let mut s = session();
	let space = s.new_space(Some("Expenses".into()));
	let first = s.tab().unwrap().id;
	s.new_tab();
	let second = s.tab().unwrap().id;
	s.name_tab(second, Some("Receipts"));
	assert_eq!(s.tab_title(s.tab_by_id(first).unwrap()), "Expenses");
	assert_eq!(s.space_of(space).unwrap().name, "Expenses");
	s.name_tab(first, Some("Ledger"));
	assert_eq!(s.space_of(space).unwrap().name, "Expenses");

	s.close_tab(s.tab_index(second).unwrap());
	s.name_tab(first, Some("Review"));
	assert_eq!(s.space_of(space).unwrap().name, "Expenses");
	assert_eq!(s.tab_title(s.tab_by_id(first).unwrap()), "Review");
}

#[test]
fn a_renamed_shared_first_tab_keeps_its_name_when_it_moves_or_reopens() {
	let mut s = session();
	let home = s.space;
	let title = |s: &Session, id: u64| s.tab_title(s.tab_by_id(id).unwrap());
	let moved_from = s.new_space(Some("Expenses".into()));
	let moved = s.tab().unwrap().id;
	s.name_tab(moved, Some("Receipts"));
	s.name_tab(moved, Some("Ledger"));
	assert_eq!(s.space_of(moved_from).unwrap().name, "Ledger");
	assert!(s.move_tab_to_space(moved, home));
	assert_eq!(title(&s, moved), "Ledger");
	s.name_tab(moved, Some("Review"));
	assert_eq!(s.space_of(moved_from).unwrap().name, "Ledger");

	let project = s.new_space(Some("Projects".into()));
	let closed = s.tab().unwrap().id;
	s.name_tab(closed, Some("Lobster"));
	s.close_tab(s.tab_index(closed).unwrap());
	assert!(s.reopen_closed_tab(None));
	let reopened = s.tab().unwrap().id;
	assert_eq!(s.space, project);
	assert_eq!(title(&s, reopened), "Lobster");
}

#[test]
fn a_linked_tab_goes_by_its_sessions_name_whatever_it_has_stored() {
	let mut s = session();
	let tab = s.tab().unwrap().id;
	let space = s.space;
	let title = |s: &Session| s.tab_title(s.tab_by_id(tab).unwrap());
	s.name_tab(tab, Some("Lobster"));
	// As a script that edits only the session's name leaves it.
	s.spaces[0].name = "Harbor".into();
	assert_eq!(title(&s), "Harbor");
	assert_eq!(s.shared_name_tab(space), Some(tab));
	s.rename_space(space, "Projects".into());
	assert_eq!(title(&s), "Harbor", "the override keeps the title it showed");
}

#[test]
fn shell_titles_that_restate_the_directory_fall_back_to_its_name() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let label = |s: &mut Session, title: &str| {
		let p = s.pane_mut(id).expect("the pane");
		p.title = title.to_owned();
		p.label()
	};
	// The shell on studio reported /tmp.
	s.pane_mut(id).expect("the pane").dir.host = Some(String::from("studio.lan"));
	assert_eq!(label(&mut s, "can@studio:/tmp"), "tmp");
	assert_eq!(label(&mut s, "can@studio: /tmp"), "tmp");
	assert_eq!(label(&mut s, "/tmp"), "tmp");
	assert_eq!(label(&mut s, "tmp"), "tmp");
	assert_eq!(label(&mut s, "can@studio:/tmp/other"), "can@studio:/tmp/other");
	assert_eq!(label(&mut s, "vim: notes.md"), "vim: notes.md");
	// Another machine's /tmp is another directory.
	assert_eq!(label(&mut s, "can@build:/tmp"), "can@build:/tmp");
	// An ssh that reports no directory: its `~` isn't this machine's home.
	let p = s.pane_mut(id).expect("the pane");
	(p.dir.path, p.dir.host) = (home_dir(), None);
	assert_eq!(label(&mut s, "can@far.invalid: ~"), "can@far.invalid: ~");
	// This machine's home: the shell it runs names it (the Shell setting's,
	// not the login shell), not a lone `~`.
	s.pane_mut(id).expect("the pane").shell = String::from("/usr/bin/fish");
	if let Some(me) = stencil_os::user::host_name() {
		assert_eq!(label(&mut s, &format!("can@{me}: ~")), "fish");
	}
	assert_eq!(label(&mut s, ""), "fish");
}

/// The far end of a pane whose output the test plays (here, and in the
/// view's tests): input goes nowhere.
pub struct Played;

impl stencil_term::Link for Played {
	fn write(&mut self, _: &[u8]) {}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// A pane's far end that keeps what the window writes to its program (here,
/// and in the view's tests).
pub struct Heard(pub Arc<parking_lot::Mutex<Vec<u8>>>);

impl stencil_term::Link for Heard {
	fn write(&mut self, bytes: &[u8]) {
		self.0.lock().extend_from_slice(bytes);
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// A window out of sight (covered, minimized, on another Space) draws no
/// frame, so its panes acknowledge program frames as they apply them: the
/// program's credits never run out.
#[test]
fn a_window_out_of_sight_acknowledges_its_panes_frames() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let (inbox, written) = heard_pane(&mut s, id);
	let frame = |seq: u64| tsp("f", serde_json::json!({"sf": "s:1", "s": seq, "ops": []}));
	let acks = || -> Vec<u64> {
		heard(&written, "ack")
			.iter()
			.filter_map(|event| event["s"].as_u64())
			.collect()
	};
	let open = tsp("o", serde_json::json!({"id": "s:1"}));
	inbox.push(format!("{open}{}", frame(1)).as_bytes());
	s.poll();
	assert!(acks().is_empty(), "shown: the frame waits for its draw");
	s.set_window_shown(false);
	s.poll();
	assert_eq!(acks(), [1], "out of sight: the frame no draw will take");
	for seq in 2..=4 {
		inbox.push(frame(seq).as_bytes());
		s.poll();
		assert_eq!(acks(), [seq], "out of sight: frame {seq} as it applies");
	}
}

/// A window out of sight tells the program of a pane it alone shows that
/// the pane is hidden, once, and that it shows again when the window is
/// back.
#[test]
fn a_window_out_of_sight_tells_its_panes_programs() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let (inbox, written) = heard_pane(&mut s, id);
	let visible = || -> Vec<bool> {
		heard(&written, "visible")
			.iter()
			.filter_map(|event| event["visible"].as_bool())
			.collect()
	};
	inbox.push(tsp("o", serde_json::json!({"id": "s:1"})).as_bytes());
	s.poll();
	assert!(visible().is_empty(), "shown");
	s.set_window_shown(false);
	s.poll();
	assert_eq!(visible(), [false], "out of sight");
	s.set_window_shown(false);
	s.poll();
	assert!(visible().is_empty(), "told once");
	s.set_window_shown(true);
	s.poll();
	assert_eq!(visible(), [true], "back");
}

/// One TSP message.
fn tsp(verb: &str, body: serde_json::Value) -> String {
	format!("\x1b_tsp;{verb};{body}\x1b\\")
}

/// Puts a program in pane `id` of `s`: the test plays its output into the
/// inbox returned, with what the window writes to the program.
pub(crate) fn heard_pane(
	s: &mut Session,
	id: u64,
) -> (stencil_term::Inbox, Arc<parking_lot::Mutex<Vec<u8>>>) {
	let inbox = stencil_term::Inbox::new();
	let screen = stencil_term::Screen::with_config(
		80,
		24,
		profile::config(
			stencil_term::Theme::default(),
			profile::SCROLLBACK_LINES,
			Arc::new(tern_lens::Registry::default()),
		),
	);
	let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
	let link = Heard(Arc::clone(&written));
	s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, link, &inbox));
	(inbox, written)
}

/// The TSP events `ev` the window wrote to the program since the last call.
fn heard(written: &parking_lot::Mutex<Vec<u8>>, ev: &str) -> Vec<serde_json::Value> {
	let bytes = std::mem::take(&mut *written.lock());
	String::from_utf8_lossy(&bytes)
		.split("\x1b_tsp;e;")
		.filter_map(|m| serde_json::from_str::<serde_json::Value>(m.split("\x1b\\").next()?).ok())
		.filter(|event| event["ev"] == ev)
		.collect()
}

#[test]
fn a_surface_program_is_not_named_after_the_command_line_that_started_it() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let inbox = stencil_term::Inbox::new();
	let screen = stencil_term::Screen::with_config(
		80,
		24,
		profile::config(
			stencil_term::Theme::default(),
			profile::SCROLLBACK_LINES,
			Arc::new(tern_lens::Registry::default()),
		),
	);
	s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &inbox));
	let play = |s: &mut Session, output: &str| {
		inbox.push(output.as_bytes());
		s.poll();
		s.pane(id).map_or_default(Pane::label)
	};
	let tsp = |verb: &str, body: serde_json::Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
	let open = |id: &str| tsp("o", serde_json::json!({"id": id, "mode": "inline", "title": "omp"}));
	let close = tsp("x", serde_json::json!({"id": "s:1", "keep": true}));
	// zsh's preexec: the command starts and the shell titles the pane
	// with its line.
	let preexec = "\x1b]133;C;cmdline=bun\\ cli.ts\x07\x1b]2;bun cli.ts\x07";
	assert_eq!(play(&mut s, preexec), "bun cli.ts");
	// omp opens its surface before it titles the session: the
	// surface's title stands in.
	assert_eq!(play(&mut s, &open("s:1")), "omp");
	assert_eq!(play(&mut s, "\x1b]0;Ack path refactor\x07"), "Ack path refactor");
	// A stop/start cycle in the same command (an external editor)
	// keeps the program's title, even one set just before its surface
	// is adopted.
	let stop = format!("{close}\x1b]0;π > Ack path refactor\x07");
	assert_eq!(play(&mut s, &stop), "π > Ack path refactor");
	let adopt = tsp("o", serde_json::json!({"id": "s:1", "mode": "inline", "adopt": true}));
	let resume = format!("\x1b]0;Ack path refactor\x07{adopt}");
	assert_eq!(play(&mut s, &resume), "Ack path refactor");
	// The next command's first surface drops its shell title again.
	let exit = format!("{close}\x1b]133;D;0\x07\x1b]2;/tmp\x07");
	assert_eq!(play(&mut s, &exit), "tmp");
	assert_eq!(play(&mut s, preexec), "bun cli.ts");
	assert_eq!(play(&mut s, &open("s:2")), "omp");
}

#[test]
fn a_chats_tab_is_offered_its_whole_title() {
	const TITLE: &str = "PI: Launch pilot and recon of the parser";
	let mut s = session();
	s.rename_tab(None);
	let id = s.focus_id().expect("a pane");
	let tidy = |s: &Session| s.tidy_name(s.tab().expect("a tab").id);

	// Typed at a shell: the command line runs while the chat shows.
	let omp = tsp("o", serde_json::json!({"id": "s:1", "mode": "inline", "role": "omp.session"}));
	let start = format!("\x1b]133;C;cmdline=omp\x07{omp}\x1b]0;{TITLE}\x07");
	showing(&mut s, id, &start);
	assert_eq!(tidy(&s), None, "the tab shows it already");
	s.rename_tab(Some("mine"));
	assert_eq!(tidy(&s).as_deref(), Some(TITLE));

	// Asleep, no surface of it is live and no command line runs.
	let pane = s.pane_mut(id).expect("the pane");
	pane.term = None;
	pane.commands.running = None;
	pane.hibernate_meta = Some(HibernatedMeta {
		snapshot:         1,
		mirror_gen:       1,
		title:            TITLE.to_owned(),
		cwd:              String::from("/tmp"),
		cols:             80,
		rows:             24,
		omp_session_file: Some(String::from("/tmp/s.jsonl")),
		header:           bytes::Bytes::new(),
		tail_screen:      bytes::Bytes::new(),
		loaded:           Vec::new(),
		rebuilt:          false,
	});
	assert_eq!(tidy(&s).as_deref(), Some(TITLE));
}

#[test]
fn a_streamed_surface_frame_changes_the_pane_screen_not_the_session() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let inbox = stencil_term::Inbox::new();
	let screen = stencil_term::Screen::with_config(
		80,
		24,
		profile::config(
			stencil_term::Theme::default(),
			profile::SCROLLBACK_LINES,
			Arc::new(tern_lens::Registry::default()),
		),
	);
	s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Played, &inbox));
	let play = |s: &mut Session, output: &str| {
		inbox.push(output.as_bytes());
		s.poll()
	};
	let tsp = |verb: &str, body: serde_json::Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
	let frame = |seq: u64, ops: serde_json::Value| {
		tsp("f", serde_json::json!({"sf": "s:1", "s": seq, "ops": ops}))
	};
	play(&mut s, "\x1b]133;C;cmdline=omp\x07");
	let open = tsp("o", serde_json::json!({"id": "s:1", "mode": "inline", "title": "omp"}));
	assert_eq!(play(&mut s, &open), Polled::State, "the command's first surface");
	let add = serde_json::json!([["add", "main", "s:1", null,
		{"id": "main", "k": "col", "c": [{"id": "t", "k": "text", "p": {"text": "a"}}]}]]);
	assert_eq!(play(&mut s, &frame(1, add)), Polled::State, "what the views read is noted");
	let version = s.version;
	let set = |text: &str| serde_json::json!([["set", "t", {"text": text}]]);
	for (seq, text) in [(2, "b"), (3, "c")] {
		assert_eq!(play(&mut s, &frame(seq, set(text))), Polled::Screens, "frame {seq}");
	}
	assert_eq!(s.version, version, "a streamed frame publishes nothing");
	// Another event in the same poll is state.
	let rang = format!("{}\x07", frame(4, set("d")));
	assert_eq!(play(&mut s, &rang), Polled::State);
}

/// A frame that changes the step on omp's working row is state while the
/// tabs show it, and the pane's screen alone while they do not.
#[test]
fn a_new_step_on_the_working_row_is_state_only_while_tabs_show_it() {
	let mut s = session();
	let id = s.focus_id().expect("a pane");
	let (inbox, _written) = heard_pane(&mut s, id);
	let play = |s: &mut Session, output: &str| {
		inbox.push(output.as_bytes());
		s.poll()
	};
	let frame = |seq: u64, ops: serde_json::Value| {
		tsp("f", serde_json::json!({"sf": "s:1", "s": seq, "ops": ops}))
	};
	let set = |id: &str, text: &str| serde_json::json!([["set", id, {"text": text}]]);
	play(&mut s, "\x1b]133;C;cmdline=omp\x07\x1b]7501;state=working:app=omp\x07");
	play(
		&mut s,
		&tsp("o", serde_json::json!({"id": "s:1", "mode": "inline", "role": "omp.session"})),
	);
	let add = serde_json::json!([
		["add", "main", "s:1", null, {"id": "main", "k": "text", "p": {"text": "a"}}],
		["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": [
			{"id": "label", "k": "shimmer", "p": {"role": "omp.working.label", "text": "Reading"}},
		]}],
	]);
	play(&mut s, &frame(1, add));
	assert_eq!(play(&mut s, &frame(2, set("label", "Editing"))), Polled::Screens, "not shown");
	s.settings.tab_activity = true;
	assert_eq!(play(&mut s, &frame(3, set("label", "Testing"))), Polled::State);
	assert_eq!(play(&mut s, &frame(4, set("main", "b"))), Polled::Screens, "the same step");
	assert_eq!(play(&mut s, &frame(5, set("label", "Linting"))), Polled::State);

	// Enabling the setting shows the current step without a surface frame.
	// The very next frame can clear it rather than supply another step.
	s.settings.tab_activity = false;
	play(&mut s, &frame(6, set("label", "Building")));
	s.settings.tab_activity = true;
	assert_eq!(s.pane(id).expect("pane").step().as_deref(), Some("Building"));
	assert_eq!(play(&mut s, &frame(7, set("label", "Working…"))), Polled::State);
	assert!(s.pane(id).expect("pane").step().is_none());
	assert_eq!(play(&mut s, &frame(8, set("main", "c"))), Polled::Screens);
}

#[test]
fn tab_navigation_stays_inside_the_current_space() {
	let mut s = session();
	s.new_tab();
	let first_space = s.space;
	let first_tabs: Vec<u64> = s
		.space_tabs(first_space)
		.iter()
		.map(|&i| s.tabs[i].id)
		.collect();
	let second = s.new_space(Some(String::from("api")));
	s.new_tab();
	s.new_tab();
	let second_tabs: Vec<u64> = s.space_tabs(second).iter().map(|&i| s.tabs[i].id).collect();
	assert_eq!(second_tabs.len(), 3);
	let active_id = |s: &Session| s.tab().map(|t| t.id);
	// Cycling wraps within the space, never into the other one.
	for _ in 0..4 {
		step_tab(&mut s, 1);
		assert!(second_tabs.contains(&active_id(&s).expect("a tab")));
	}
	s.select_numbered_tab(0);
	assert_eq!(active_id(&s), Some(second_tabs[0]));
	s.select_numbered_tab(5);
	assert_eq!(active_id(&s), Some(second_tabs[0]));
	// Moving a tab reorders only its space's tabs.
	s.move_tab(-1);
	let moved: Vec<u64> = s.space_tabs(second).iter().map(|&i| s.tabs[i].id).collect();
	assert_eq!(moved, [second_tabs[1], second_tabs[2], second_tabs[0]]);
	assert_eq!(active_id(&s), Some(second_tabs[0]));
	// Switching back lands on the tab the space showed last.
	s.switch_space(first_space);
	assert_eq!(active_id(&s), Some(first_tabs[1]));
	s.select_numbered_tab(0);
	s.switch_space(second);
	assert_eq!(active_id(&s), Some(second_tabs[0]));
	// Selecting another space's tab by index switches to its space.
	let other = s.space_tabs(first_space)[0];
	s.select_tab(other);
	assert_eq!(s.space, first_space);
}

fn step_tab(s: &mut Session, step: isize) {
	s.select_tab(s.cycled_tab(step).expect("a tab"));
}

fn step_across(s: &mut Session, step: isize) {
	s.select_tab(s.cycled_tab_across(step).expect("a tab"));
}

#[test]
fn tab_navigation_across_sessions_runs_on_into_the_next_and_wraps() {
	let mut s = session();
	s.new_tab();
	let first = s.space;
	let second = s.new_space(Some(String::from("api")));
	s.new_tab();
	let ids = |s: &Session, space: u64| -> Vec<u64> {
		s.space_tabs(space).iter().map(|&i| s.tabs[i].id).collect()
	};
	let (a, b) = (ids(&s, first), ids(&s, second));
	let all: Vec<u64> = a.iter().chain(&b).copied().collect();
	assert_eq!(all.len(), 4);
	s.select_tab(s.space_tabs(first)[0]);
	let active = |s: &Session| (s.space, s.tab().map(|t| t.id));
	// Forwards: through the first session, on into the second, back round.
	for step in 1..=4 {
		step_across(&mut s, 1);
		let id = all[step % 4];
		let space = if a.contains(&id) { first } else { second };
		assert_eq!(active(&s), (space, Some(id)), "step {step}");
	}
	// Backwards from the first tab: the last session's last tab.
	step_across(&mut s, -1);
	assert_eq!(active(&s), (second, Some(b[1])));
	step_across(&mut s, -1);
	step_across(&mut s, -1);
	assert_eq!(active(&s), (first, Some(a[1])));
}

#[test]
#[cfg(native)]
fn vertical_tab_navigation_across_sessions_follows_host_grouping_order() {
	let mut s = Session::new(
		Settings { tabs: TabOrientation::Vertical, global_tab_numbers: true, ..Settings::default() },
		PathBuf::from("/tmp"),
		true,
	);
	let local_a = s.space;
	s.new_tab();
	let host_a = s.stage_host("me@alpha").expect("first remote host");
	let host_b = s.stage_host("me@beta").expect("second remote host");
	// Create sessions out of host order: local_a, remote_b, remote_a, local_b.
	let remote_b = s.new_space_on(host_b, Some(String::from("beta")));
	let remote_a = s.new_space_on(host_a, Some(String::from("alpha")));
	s.new_tab();
	let local_b = s.new_space_on(hosts::LOCAL, Some(String::from("local-2")));

	let space_ids: Vec<u64> = s.spaces.iter().map(|sp| sp.id).collect();
	assert_eq!(space_ids, [local_a, remote_b, remote_a, local_b]);
	let listed_ids: Vec<u64> = s.listed_spaces().into_iter().map(|sp| sp.id).collect();
	assert_eq!(listed_ids, [local_a, local_b, remote_a, remote_b]);

	let expected_vertical = s.numbered_tabs();
	assert_eq!(expected_vertical.len(), 6);
	let tab_ids = |s: &Session, indices: &[usize]| -> Vec<(u64, u64)> {
		indices
			.iter()
			.map(|&i| (s.tabs[i].space, s.tabs[i].id))
			.collect()
	};
	let expected_v_pairs = tab_ids(&s, &expected_vertical);

	// Vertical mode cycles in host-grouped order, matching numbered_tabs().
	s.select_tab(expected_vertical[0]);
	let active = |s: &Session| (s.space, s.tab().expect("active tab").id);
	for step in 1..=expected_v_pairs.len() {
		step_across(&mut s, 1);
		assert_eq!(
			active(&s),
			expected_v_pairs[step % expected_v_pairs.len()],
			"vertical forward step {step}"
		);
	}
	for step in 1..=expected_v_pairs.len() {
		step_across(&mut s, -1);
		let idx = expected_v_pairs.len() - (step % expected_v_pairs.len());
		let idx = if idx == expected_v_pairs.len() {
			0
		} else {
			idx
		};
		assert_eq!(active(&s), expected_v_pairs[idx], "vertical backward step {step}");
	}

	// Host grouping still governs vertical cycling when global tab numbers are
	// off.
	s.settings.global_tab_numbers = false;
	s.select_tab(expected_vertical[1]);
	assert_eq!(s.cycled_tab_across(1), Some(expected_vertical[2]));
	assert_eq!(s.cycled_tab_across(-1), Some(expected_vertical[0]));

	// Horizontal mode keeps raw switcher order (self.spaces).
	s.settings.tabs = TabOrientation::Horizontal;
	let expected_horizontal: Vec<usize> =
		s.spaces.iter().flat_map(|sp| s.space_tabs(sp.id)).collect();
	let expected_h_pairs = tab_ids(&s, &expected_horizontal);
	assert_ne!(expected_h_pairs, expected_v_pairs);
	s.select_tab(expected_horizontal[0]);
	for step in 1..=expected_h_pairs.len() {
		step_across(&mut s, 1);
		assert_eq!(
			active(&s),
			expected_h_pairs[step % expected_h_pairs.len()],
			"horizontal forward step {step}"
		);
	}
}

#[test]
fn closing_the_current_space_moves_to_its_neighbor_and_ends_its_panes() {
	let mut s = session();
	let default = s.space;
	let a = s.new_space(Some(String::from("a")));
	let b = s.new_space(Some(String::from("b")));
	s.split(Axis::Row);
	let panes = s.panes.len();
	s.switch_space(a);
	s.close_space(a);
	assert_eq!(s.space, b, "the next space takes over");
	assert!(s.tab().is_some_and(|t| t.space == b));
	assert_eq!(s.panes.len(), panes - 1);
	s.close_space(b);
	assert_eq!(s.space, default, "the last one falls back to the previous");
	assert!(s.tab().is_some_and(|t| t.space == default));
	s.close_space(default);
	assert_eq!(s.spaces.len(), 1, "the only space stays, empty");
	assert!(s.tabs.is_empty() && s.panes.is_empty() && s.tab().is_none());
	s.rename_space(default, String::from("  "));
	assert_eq!(s.current_space().name, DEFAULT_SPACE);
	s.rename_space(default, String::from(" work "));
	assert_eq!(s.current_space().name, "work");
}

#[test]
fn moving_a_space_reorders_the_switcher_and_keeps_the_current_one() {
	let mut s = session();
	let first = s.space;
	let a = s.new_space(Some(String::from("a")));
	let b = s.new_space(Some(String::from("b")));
	let order = |s: &Session| s.spaces.iter().map(|sp| sp.id).collect::<Vec<_>>();
	s.move_space_to(b, 0);
	assert_eq!(order(&s), [b, first, a]);
	assert_eq!(s.space, b, "the current session stays current");
	// Past the end lands last.
	s.move_space_to(b, 9);
	assert_eq!(order(&s), [first, a, b]);
	s.move_space(first, -1);
	assert_eq!(order(&s), [a, b, first], "up from the top wraps to the bottom");
	s.move_space(a, 1);
	assert_eq!(order(&s), [b, a, first]);
	let version = s.version;
	s.move_space_to(a, 1);
	assert_eq!(s.version, version, "staying put changes nothing");
}

#[test]
fn only_closing_the_shown_space_powers_the_window_off() {
	let mut s = session();
	let shown = s.space;
	let other = s.new_space(Some(String::from("other")));
	s.switch_space(shown);
	s.close_space(other);
	assert!(!s.power_off, "a space out of sight closes in place");
	assert_eq!(s.space, shown);
	s.close_space(shown);
	assert!(s.power_off);
}

/// The `session_ended` events since the last look: (session, shown).
fn ended(s: &mut Session) -> Vec<(u64, bool)> {
	s.plugin
		.events
		.drain(..)
		.filter_map(|e| match e {
			crate::plugins::Event::SessionEnded { session, shown, .. } => Some((session, shown)),
			_ => None,
		})
		.collect()
}

#[test]
fn switchers_list_spaces_most_recently_shown_first() {
	let mut s = session();
	let a = s.new_space(Some(String::from("a")));
	let b = s.new_space(Some(String::from("b")));
	let c = s.new_space(Some(String::from("c")));
	s.switch_space(a);
	s.switch_space(b);
	s.switch_space(c);
	let mut ids: Vec<u64> = s.spaces.iter().map(|x| x.id).collect();
	ids.sort_by_key(|&id| s.switcher_rank(id));
	assert_eq!(ids[..4], [b, c, a, ids[3]], "previous, current, then older");
	assert_ne!(ids[3], c);
}

#[test]
fn closing_the_shown_space_goes_back_to_the_one_shown_before_it() {
	let mut s = session();
	let first = s.space;
	let a = s.new_space(Some(String::from("a")));
	let b = s.new_space(Some(String::from("b")));
	let c = s.new_space(Some(String::from("c")));
	s.switch_space(a);
	s.switch_space(c);
	ended(&mut s);
	s.close_space(c);
	assert_eq!(s.space, a, "back where the user came from, not c's neighbour b");
	assert!(s.tab().is_some_and(|t| t.space == a));
	assert_eq!(ended(&mut s), [(c, true)]);
	s.switch_space(first);
	s.switch_space(b);
	s.close_space(first);
	assert_eq!(s.space, b, "a space out of sight goes without a switch");
	assert_eq!(ended(&mut s), [(first, false)]);
	// The space shown before b is gone: the one before that.
	s.close_space(b);
	assert_eq!(s.space, a);
	assert_eq!(ended(&mut s), [(b, true)]);
	// The only space stays, empty: it did not end.
	s.close_space(a);
	assert_eq!(s.spaces.len(), 1);
	assert!(ended(&mut s).is_empty());
}

#[test]
fn a_block_ending_on_success_ends_its_session_only_when_it_succeeds() {
	let mut s = session();
	let home = s.space;
	let other = s.new_space(Some(String::from("other")));
	let work = s.new_space(Some(String::from("work")));
	let run = s.focus_id().expect("work's first block");
	s.pane_mut(run).expect("the block").end_on_success = true;
	s.split(Axis::Row);
	let beside = s.focus_id().expect("the split");
	s.switch_space(home);
	s.switch_space(work);
	ended(&mut s);
	assert!(!s.end_session_on_success(run, 1), "a failure leaves the session");
	assert!(!s.end_session_on_success(run, 130), "so does a signal");
	assert!(!s.end_session_on_success(beside, 0), "only the marked block ends it");
	s.set_locked(work, true);
	assert!(!s.end_session_on_success(run, 0), "a locked session stays");
	s.set_locked(work, false);
	assert!(s.space_of(work).is_some() && s.pane(run).is_some());
	assert!(ended(&mut s).is_empty());
	assert!(s.end_session_on_success(run, 0));
	assert!(s.space_of(work).is_none());
	assert!(s.pane(run).is_none() && s.pane(beside).is_none(), "its blocks end with it");
	assert_eq!(s.space, home, "back to the session shown before, not its neighbour");
	assert!(s.space_of(other).is_some());
	assert_eq!(ended(&mut s), [(work, true)]);
}

#[test]
fn random_space_names_are_two_words_distinct_and_fixed_when_ephemeral() {
	let names = |s: &mut Session| {
		(0..6)
			.map(|_| {
				let id = s.new_space(None);
				s.space_of(id).map_or_default(|x| x.name.clone())
			})
			.collect::<Vec<_>>()
	};
	let first = names(&mut session());
	assert_eq!(first, names(&mut session()), "headless sessions name spaces alike");
	assert_eq!(session().current_space().name, DEFAULT_SPACE);
	for (i, name) in first.iter().enumerate() {
		assert_eq!(name.split(' ').count(), 2, "{name}");
		assert!(!first[..i].contains(name), "{name} repeats");
	}
}

#[cfg(desktop)]
#[test]
fn daemons_get_the_resolved_plugin_locale_on_attachment_and_on_changes() {
	use stencil_i18n::Locale;

	use crate::daemon::{
		client::{self, Welcome},
		identity::Identity,
		wire::{PLUGIN_LOCALE_LEVEL, Request},
	};

	let attach = |session: &mut Session, level| {
		let (client, sent) = client::recording(level, None);
		session.attach(client, Welcome {
			ids:      1 << 20,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  level,
			plugins:  None,
			window:   Some(String::new()),
		});
		sent
	};
	let locales = |sent: &parking_lot::Mutex<Vec<Request>>| {
		sent
			.lock()
			.iter()
			.filter_map(|request| match request {
				Request::PluginLocale(locale) => Some(locale.clone()),
				_ => None,
			})
			.collect::<Vec<_>>()
	};
	let mut s = session();
	s.set_plugin_locale(&Locale::EN_XA);
	let sent = attach(&mut s, PLUGIN_LOCALE_LEVEL);
	assert_eq!(locales(&sent), [Locale::EN_XA]);
	s.set_plugin_locale(&Locale::AR_XB);
	s.set_plugin_locale(&Locale::AR_XB);
	assert_eq!(locales(&sent), [Locale::EN_XA, Locale::AR_XB]);
	assert_eq!(locales(&attach(&mut s, PLUGIN_LOCALE_LEVEL)), [Locale::AR_XB]);

	let sent = attach(&mut s, PLUGIN_LOCALE_LEVEL - 1);
	s.set_plugin_locale(&Locale::EN);
	assert!(locales(&sent).is_empty());
}

/// A limited tab's programs start in its sandbox: its restarted pane
/// and a split into it do, a new tab's pane doesn't, and lifting the
/// limits restarts them unconfined. The restarted ones reopen themselves,
/// so their chats go on. A daemon that would ignore the limits starts
/// nothing there and the pane says why.
#[cfg(desktop)]
#[test]
fn a_limited_tabs_panes_start_in_its_sandbox() {
	use std::num::{NonZeroU16, NonZeroU32};

	use crate::daemon::{
		client::{self, Welcome},
		identity::Identity,
		wire::{LIMITS_LEVEL, Request},
	};

	let attached = |level| {
		let room = Room { cpus: 8, memory_mib: 16_384 };
		let (client, sent) = client::recording(level, Some(room));
		let welcome = Welcome {
			ids:      1 << 20,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  level,
			plugins:  None,
			window:   Some(String::new()),
		};
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		s.attach(client, welcome);
		s.set_wake(Wake::Noop);
		(s, sent)
	};
	type Started = (u64, Option<TabLimits>, Option<u64>);
	let spawns = |sent: &parking_lot::Mutex<Vec<Request>>| -> Vec<Started> {
		let sent = sent.lock();
		let spawns = sent.iter().filter_map(|r| match r {
			Request::Spawn(spawn) => Some((spawn.pane, spawn.limits, spawn.reopens)),
			_ => None,
		});
		spawns.collect()
	};
	let limits = Limits { cpus: NonZeroU16::new(2), memory_mib: NonZeroU32::new(4096) };

	let (mut s, sent) = attached(LIMITS_LEVEL);
	let (tab, first) = s.tab().map(|t| (t.id, t.focus)).expect("a tab");
	assert_eq!(s.limits_room(tab), Ok(Room { cpus: 8, memory_mib: 16_384 }));
	sent.lock().clear();
	s.limit_tab(tab, limits);
	s.split(Axis::Row);
	let split = s.focus_id().expect("a split");
	s.new_tab_in(std::env::temp_dir());
	let other = s.focus_id().expect("a new tab's pane");
	let confined = Some(TabLimits { tab: hosts::native(tab), limits });
	let [first, split, other] = [first, split, other].map(hosts::native);
	assert_eq!(spawns(&sent), [
		(first, confined, Some(first)),
		(split, confined, None),
		(other, None, None),
	]);
	sent.lock().clear();
	s.limit_tab(tab, Limits::NONE);
	assert_eq!(spawns(&sent), [(first, None, Some(first)), (split, None, Some(split))]);

	let (mut s, sent) = attached(LIMITS_LEVEL - 1);
	let (tab, first) = s.tab().map(|t| (t.id, t.focus)).expect("a tab");
	assert!(s.limits_room(tab).is_err(), "an older daemon has no room to give");
	sent.lock().clear();
	s.limit_tab(tab, limits);
	assert!(spawns(&sent).is_empty(), "nothing starts unconfined");
	assert!(s.pane(first).is_some_and(|p| p.error.is_some()), "the pane says why");
}

/// A daemon of the pull level sends no screen with its welcome: a
/// window launching against it (a relaunch, Tern's restart) takes the
/// panes its structure names for the programs it runs, never for panes
/// to start (a `Spawn` of a running pane's id hung up every agent in
/// them once). Each takes its screen as it comes; one the daemon runs
/// no more starts, as at a launch against a daemon that pushes.
#[cfg(desktop)]
#[test]
fn a_launch_never_starts_the_panes_its_daemon_runs() {
	use bytes::Bytes;

	use crate::daemon::{
		client::{self, Client, Welcome},
		identity::Identity,
		wire::{CHILD_PID_LEVEL, PULL_LEVEL, Reply, Request},
	};

	// The structure the daemon kept: a tab with one shell.
	let kept = session();
	let pane = kept.focus_id().expect("a pane");
	let native = hosts::native(pane);
	let layout = serde_json::to_string(&kept.structure(hosts::LOCAL)).expect("a structure");
	let launch = |level| -> (Session, Client, Arc<parking_lot::Mutex<Vec<Request>>>) {
		let (client, sent) = client::recording(level, None);
		let welcome = Welcome {
			ids:      1 << 20,
			layout:   Some(layout.clone()),
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  level,
			plugins:  None,
			window:   Some(String::new()),
		};
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		s.attach(client.clone(), welcome);
		s.set_wake(Wake::Noop);
		(s, client, sent)
	};
	let started = |sent: &parking_lot::Mutex<Vec<Request>>| {
		sent
			.lock()
			.iter()
			.any(|r| matches!(r, Request::Spawn(spawn) if spawn.pane == native))
	};
	let synced = |gone, child_pid| Reply::Synced {
		pane: native,
		seq: 0,
		lines: 0,
		replayed: false,
		gone,
		generation: 0,
		child_pid,
	};

	// It runs there: its screen is asked for and shows.
	let (mut s, client, sent) = launch(CHILD_PID_LEVEL);
	assert!(!started(&sent), "the running pane is not started again");
	assert!(s.pane(pane).is_some_and(|p| p.term.is_none() && p.alive()), "it waits");
	assert_eq!(s.pane(pane).and_then(|p| s.local_child_pid(p)), None);
	client.hear(Reply::Panes { epoch: 1, panes: vec![native] });
	s.poll();
	let asked = sent
		.lock()
		.iter()
		.any(|r| matches!(r, Request::Sync { pane: p, .. } if *p == native));
	assert!(asked, "its screen is asked for");
	let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
	client.hear(Reply::Snapshot {
		pane:       native,
		cols:       80,
		rows:       24,
		exited:     None,
		keep_open:  false,
		screen:     Bytes::from(screen.save()),
		instance:   0,
		restart_id: 0,
	});
	client.hear(synced(false, Some(12345)));
	s.poll();
	assert!(s.pane(pane).is_some_and(|p| p.term.is_some()), "it shows its screen");
	assert_eq!(s.pane(pane).and_then(|p| s.local_child_pid(p)), Some(12345));
	assert!(!started(&sent));

	// The program in front is the one its daemon last named; none once the
	// pane's program exited.
	let front = |s: &Session| s.pane(pane).and_then(|p| s.foreground_program(p));
	assert_eq!(front(&s), None, "not told yet");
	client.hear(Reply::Foreground { pane: native, program: Some(String::from("nvim")) });
	assert_eq!(front(&s).as_deref(), Some("nvim"));
	client.hear(Reply::Foreground { pane: native, program: None });
	assert_eq!(front(&s), None, "it cannot be told");
	client.hear(Reply::Foreground { pane: native, program: Some(String::from("sh")) });
	client.hear(Reply::Exited { pane: native, status: 0 });
	assert_eq!(front(&s), None, "nothing runs");

	// The daemon lists the panes it runs without it: it starts here.
	let (mut s, client, sent) = launch(PULL_LEVEL);
	client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
	s.poll();
	assert!(started(&sent), "a pane the daemon doesn't run starts");

	// Gone as its screen is asked for: it starts here.
	let (mut s, client, sent) = launch(PULL_LEVEL);
	client.hear(Reply::Panes { epoch: 1, panes: vec![native] });
	s.poll();
	assert!(!started(&sent));
	client.hear(synced(true, None));
	s.poll();
	assert!(started(&sent), "a pane the daemon found gone starts");

	// A daemon that pushes sent its screens with the welcome: none came
	// for the pane, so it runs no such pane and the pane starts.
	let (_, _, sent) = launch(PULL_LEVEL - 1);
	assert!(started(&sent));
}

#[test]
fn durations_read_at_every_scale() {
	assert_eq!(duration(Duration::from_millis(850)), "850ms");
	assert_eq!(duration(Duration::from_millis(12_340)), "12.3s");
	assert_eq!(duration(Duration::from_secs(245)), "4m 05s");
	assert_eq!(duration(Duration::from_mins(62)), "1h 02m");
}

/// Exercise the window, writer and disk together, with the config directory
/// private to this test process.
#[cfg(native)]
#[test]
fn window_saves_keep_external_preferences() {
	let dir = tempfile::tempdir().unwrap();
	// SAFETY: nextest runs each test in its own process. No settings
	// worker has started here yet.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	let file = dir.path().join("settings.json");
	let read = || {
		crate::settings::flush();
		serde_json::from_slice::<serde_json::Value>(&std::fs::read(&file).unwrap()).unwrap()
	};
	std::fs::write(&file, br#"{"font_size":10,"hibernate":{"idle_minutes":5}}"#).unwrap();
	let mut window = Session::new(Settings::load(), dir.path().to_owned(), true);
	window.ephemeral = false;
	let updated = br#"{"font_size":10,"hibernate":{"idle_minutes":120,"visible_idle_minutes":120},"share_sessions":false}"#;
	std::fs::write(&file, updated).unwrap();
	window.zoom_font(11);
	let saved = read();
	assert_eq!(saved["font_size"], 11);
	assert_eq!(saved["hibernate"]["idle_minutes"], 120);
	assert_eq!(saved["hibernate"]["visible_idle_minutes"], 120);
	assert_eq!(saved["share_sessions"], false);

	// A device-local change alone must not touch the synced file.
	std::fs::write(&file, updated).unwrap();
	window.settings.tabs_width = Some(294);
	window.save_settings();
	crate::settings::flush();
	assert_eq!(std::fs::read(&file).unwrap(), updated);
	assert_eq!(Settings::load().tabs_width, Some(294));

	// A reload establishes a new baseline, even for a value this window
	// had before reloading. A deliberate edit can still reset a preference.
	window.reload_settings();
	window.settings.hibernate.idle_minutes = 5;
	window.save_settings();
	assert_eq!(read()["hibernate"]["idle_minutes"], 5);
	window.settings.hibernate.idle_minutes = Settings::default().hibernate.idle_minutes;
	window.save_settings();
	assert_eq!(read()["hibernate"], serde_json::json!({"visible_idle_minutes":120}));

	// The daemon or tray may have read its own copy before the window
	// saved. Its synchronous save must keep the window's edits too.
	let mut tray = Settings::load();
	let previous = crate::settings::Preferences::from(&tray);
	window.zoom_font(15);
	window.zoom_font(16);
	tray.share_sessions = true;
	tray.save_now(previous).unwrap();
	let saved = Settings::load();
	assert!(saved.share_sessions);
	assert_eq!(saved.font_size, 16);

	// A failed write must not get replayed over the user's repair, even
	// if the next save is an unrelated edit.
	std::fs::write(&file, b"{").unwrap();
	window.zoom_font(17);
	crate::settings::flush();
	assert!(crate::settings::save_failure().is_some());
	assert_eq!(std::fs::read(&file).unwrap(), b"{");
	std::fs::write(&file, br#"{"font_size":18}"#).unwrap();
	window.reload_settings();
	window.toggle_copy_on_select();
	assert_eq!(read()["font_size"], 18);

	for empty in ["", "  \n"] {
		std::fs::write(&file, empty).unwrap();
		window.reload_settings();
		window.zoom_font(19);
		assert_eq!(read()["font_size"], 19);
	}
}

/// A window takes on the settings another window of the process saved, so
/// a save of its own keeps them: the widget bar one window set up survives
/// another window's later save.
#[test]
#[cfg(native)]
fn a_save_in_one_window_keeps_what_another_saved() {
	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	let window = || {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		s.ephemeral = false;
		s
	};
	let (mut a, mut b) = (window(), window());
	let widgets = vec![crate::widgets::Placed::new("cpu")];
	a.set_widgets(widgets.clone());
	assert!(a.follow_saved().is_none(), "its own save");
	assert!(b.follow_saved().is_some_and(|old| old.widgets.is_empty()));
	assert!(b.follow_saved().is_none(), "taken on once");
	b.toggle_copy_on_select();
	assert!(a.follow_saved().is_some_and(|old| !old.copy_on_select));
	let saved = Settings::load();
	assert_eq!(saved.widgets, widgets);
	assert!(saved.copy_on_select);
	// The adopted widget list, not b's startup defaults, is the baseline
	// for this reset.
	b.set_widgets(Vec::new());
	assert!(Settings::load().widgets.is_empty());
}

/// A window over the config directory `dir`, saving there and following its
/// relay switch.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn relay_window(dir: &std::path::Path) -> Session {
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir) };
	let mut window = Session::new(Settings::load(), PathBuf::from("/tmp"), true);
	window.ephemeral = false;
	window
}

/// The file's relay switch once the window's saves are on disk.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn relay_on_disk(dir: &std::path::Path) -> bool {
	crate::settings::flush();
	Settings::saved_relay_in(dir)
}

/// A save writes the relay switch only when this window turned it: one that
/// has not seen another writer turn it off does not turn it on, whether the
/// file then reads, is broken, or a symlink was moved under it.
#[test]
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn a_save_leaves_the_relay_to_the_file_unless_the_window_switched_it() {
	let dir = tempfile::tempdir().expect("a config directory");
	let file = dir.path().join("settings.json");
	let mut window = relay_window(dir.path());
	assert!(window.settings.relay);
	std::fs::write(&file, r#"{"relay":false}"#).expect("another writer");
	window.toggle_copy_on_select();
	assert!(!relay_on_disk(dir.path()));
	assert!(Settings::load().copy_on_select, "the save itself landed");
	std::fs::write(&file, "half a fi").expect("broken");
	window.toggle_copy_on_select();
	assert!(!relay_on_disk(dir.path()), "what cannot tell stays off");
	// The window's own switch is saved: off, then on again.
	std::fs::write(&file, "{}").expect("on");
	window.settings.relay = false;
	window.save_settings();
	assert!(!relay_on_disk(dir.path()));
	window.settings.relay = true;
	window.save_settings();
	assert!(relay_on_disk(dir.path()));
	// A dotfile setup: the file is a symlink, its target or the link swapped.
	#[cfg(unix)]
	{
		let dots = tempfile::tempdir().expect("dotfiles");
		let target = dots.path().join("settings.json");
		std::fs::write(&target, "{}").expect("target");
		std::fs::remove_file(&file).expect("removed");
		std::os::unix::fs::symlink(&target, &file).expect("linked");
		let next = dots.path().join("next");
		std::fs::write(&next, r#"{"relay":false}"#).expect("next");
		std::fs::rename(&next, &target).expect("replaced at the target");
		window.toggle_copy_on_select();
		assert!(!relay_on_disk(dir.path()));
		std::fs::remove_file(&file).expect("unlinked");
		std::os::unix::fs::symlink(dots.path().join("gone"), &file).expect("linked to nothing");
		window.toggle_copy_on_select();
		assert!(!relay_on_disk(dir.path()), "a link to nothing tells nothing");
	}
}

/// An open window's relay switch follows the file, and only that setting;
/// a value that is no boolean reads as off and turning it on sticks.
#[test]
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn a_windows_relay_switch_follows_the_file() {
	let dir = tempfile::tempdir().expect("a config directory");
	let file = dir.path().join("settings.json");
	std::fs::write(&file, "{}").expect("settings");
	let mut window = relay_window(dir.path());
	// Changed after the window loaded it, before the watch.
	std::fs::write(&file, r#"{"relay":false}"#).expect("off");
	window.watch_relay_switch();
	let shows = |window: &mut Session, on: bool| {
		let deadline = Instant::now() + Duration::from_secs(20);
		while window.settings.relay != on {
			assert!(Instant::now() < deadline, "the window still shows relay {}", !on);
			window.follow_relay_switch();
			std::thread::sleep(Duration::from_millis(20));
		}
	};
	shows(&mut window, false);
	std::fs::write(&file, "{}").expect("on");
	shows(&mut window, true);
	std::fs::write(&file, r#"{"relay":false,"copy_on_select":true}"#).expect("off");
	shows(&mut window, false);
	assert!(!window.settings.copy_on_select, "nothing else is reloaded");
	std::fs::write(&file, r#"{"relay":"false"}"#).expect("no boolean");
	window.settings.relay = true;
	window.save_settings();
	assert!(relay_on_disk(dir.path()), "turning it on sticks");
	#[cfg(unix)]
	{
		let dots = tempfile::tempdir().expect("dotfiles");
		let target = dots.path().join("settings.json");
		let next = dots.path().join("next");
		std::fs::write(&target, "{}").expect("target");
		std::fs::remove_file(&file).expect("removed");
		std::os::unix::fs::symlink(&target, &file).expect("linked");
		shows(&mut window, true);
		// Nothing says when the watch has taken up the link: replace again
		// until it has.
		let deadline = Instant::now() + Duration::from_secs(20);
		while window.settings.relay {
			assert!(Instant::now() < deadline, "the target is not followed");
			std::fs::write(&next, r#"{"relay":false}"#).expect("next");
			std::fs::rename(&next, &target).expect("replaced at the target");
			std::thread::sleep(Duration::from_millis(100));
			window.follow_relay_switch();
		}
		let other = dots.path().join("other.json");
		std::fs::write(&other, "{}").expect("other");
		std::fs::remove_file(&file).expect("unlinked");
		std::os::unix::fs::symlink(&other, &file).expect("linked anew");
		shows(&mut window, true);
	}
}

/// A write that fails says so and leaves the switch to the next one.
#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn a_relay_switch_that_could_not_be_saved_goes_with_the_next_save() {
	use std::os::unix::fs::PermissionsExt as _;

	let dir = tempfile::tempdir().expect("a config directory");
	std::fs::write(dir.path().join("settings.json"), "{}").expect("settings");
	let mut window = relay_window(dir.path());
	let writable = |on: bool| {
		let set = |path: &std::path::Path, mode: u32| {
			std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
				.expect("permissions");
		};
		set(&dir.path().join("settings.json"), if on { 0o600 } else { 0o400 });
		set(dir.path(), if on { 0o700 } else { 0o500 });
	};
	writable(false);
	window.settings.relay = false;
	window.save_settings();
	assert!(relay_on_disk(dir.path()), "the write failed");
	writable(true);
	window.settings.copy_on_select = !window.settings.copy_on_select;
	window.save_settings();
	assert!(!relay_on_disk(dir.path()), "the switch is not lost");
}

/// A read of the file as it was before the window's own switch, its write
/// not landed, does not turn the switch back: here a write that failed, and
/// the watch's first read.
#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn a_read_of_the_file_before_the_windows_switch_landed_is_not_followed() {
	use std::os::unix::fs::PermissionsExt as _;

	let dir = tempfile::tempdir().expect("a config directory");
	std::fs::write(dir.path().join("settings.json"), "{}").expect("settings");
	let mut window = relay_window(dir.path());
	let writable = |on: bool| {
		let set = |path: &std::path::Path, mode: u32| {
			std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
				.expect("permissions");
		};
		set(&dir.path().join("settings.json"), if on { 0o600 } else { 0o400 });
		set(dir.path(), if on { 0o700 } else { 0o500 });
	};
	// The write cannot land: the file goes on saying on.
	writable(false);
	window.settings.relay = false;
	window.save_settings();
	assert!(relay_on_disk(dir.path()), "the write failed");
	let (read_tx, read_rx) = flume::unbounded();
	window.wakes.wake = stencil_thread::Wake::Channel(read_tx);
	window.watch_relay_switch();
	read_rx
		.recv_timeout(Duration::from_secs(20))
		.expect("the file is read");
	window.follow_relay_switch();
	assert!(!window.settings.relay, "the window shows its own switch");
	writable(true);
}

#[test]
fn command_words_skip_assignments_and_env() {
	assert_eq!(command_word_of("FOO=1 agy -i"), Some("agy"));
	assert_eq!(command_word_of("env A=1 tern plain agy -i"), Some("agy"));
	assert_eq!(command_word_of("env A=b _x=1 /usr/bin/omp"), Some("/usr/bin/omp"));
	assert_eq!(command_word_of("nvim a=b"), Some("nvim"));
	assert_eq!(command_word_of("A=1"), None);
}

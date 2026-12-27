//! Restart shell in the phone's pane & tab sheet (⋯ in the top bar) asks
//! before it ends a program.
#![cfg(all(unix, hosts))]

use std::{
	path::Path,
	thread,
	time::{Duration, Instant},
};

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::{
	session::hosts::{LOCAL, host_of},
	view::Tern,
};

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn phone(dir: &tempfile::TempDir) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 393.0, height: 852.0, scale: 1.0 };
	session
		.open("phone-restart", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "phone");
	run(&mut session, "ready");
	session
}

/// Opens the top bar's sheet, dragged up to show Restart shell.
fn open_sheet(session: &mut Session<Tern>) {
	for line in [
		"click .ph-more",
		"wait 700",
		"down 200 792",
		"move 200 652",
		"move 200 60",
		"up 200 60",
		"wait 900",
	] {
		run(session, line);
	}
}

/// Taps Restart shell in the open sheet.
fn tap_restart(session: &mut Session<Tern>) {
	run(session, "click [data-key=restart]");
	run(session, "wait 700");
}

/// Presses Restart shell in the top bar's sheet.
fn press_restart(session: &mut Session<Tern>) {
	open_sheet(session);
	tap_restart(session);
}

/// Runs `sleep 300` in the shell, with a focused agent block beside it whose
/// program succeeds once `done` exists: the shell and the block.
fn block_beside_a_running_shell(session: &mut Session<Tern>, done: &Path) -> (u64, u64) {
	run(session, r#"run "sleep 300""#);
	let shell = session.app().session.focus_id().expect("a shell");
	let block = session
		.app()
		.session
		.new_agent_block(format!("until [ -e '{}' ]; do sleep 0.05; done", done.display()));
	run(session, "wait 1200");
	assert_eq!(session.app().session.focus_id(), Some(block));
	(shell, block)
}

/// Lets the block's program succeed, and waits until its pane closed and the
/// shell has focus.
fn end_block(session: &mut Session<Tern>, done: &Path, (shell, block): (u64, u64)) {
	std::fs::write(done, "").expect("the block's cue");
	let deadline = Instant::now() + Duration::from_secs(10);
	while session.app().session.pane(block).is_some() {
		assert!(Instant::now() < deadline, "the block's pane stays open");
		thread::sleep(Duration::from_millis(20));
		run(session, "wait 50");
	}
	assert_eq!(session.app().session.focus_id(), Some(shell));
	assert_eq!(running(session).as_deref(), Some("sleep 300"));
}

/// What the open question says, if one is up.
fn question(session: &mut Session<Tern>) -> Option<String> {
	let ui = &session.app().ui;
	let asked = ui.query_all(".ta-cf-m").unwrap();
	asked.first().map(|&node| ui.text_content(node))
}

/// Lines in the focused pane's scrollback. Between frames the pane's grid
/// borrows its terminal; reading the state hands it back.
fn scrollback(session: &mut Session<Tern>) -> usize {
	run(session, "state");
	let panes = &session.app().session;
	let pane = panes.focus_id().and_then(|id| panes.pane(id));
	let term = pane.and_then(|p| p.term.as_ref()).expect("a terminal");
	term.screen().history_len()
}

/// The command line running in the focused pane.
fn running(session: &mut Session<Tern>) -> Option<String> {
	let state = run(session, "state").expect("state");
	state["focused"]["running"].as_str().map(str::to_owned)
}

#[test]
fn restart_shell_ends_a_running_program_only_after_the_answer() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	run(&mut session, r#"run "sleep 300""#);
	press_restart(&mut session);
	let asked = question(&mut session).expect("it asks first");
	assert!(asked.contains("sleep 300"), "it names the program: {asked}");
	assert_eq!(running(&mut session).as_deref(), Some("sleep 300"));

	run(&mut session, "click .ta-cf-cancel");
	run(&mut session, "wait 700");
	assert_eq!(question(&mut session), None);
	assert_eq!(running(&mut session).as_deref(), Some("sleep 300"), "Cancel keeps it");

	press_restart(&mut session);
	assert!(question(&mut session).is_some(), "it asks again");
	run(&mut session, "click .ta-cf-act");
	run(&mut session, "ready");
	assert_eq!(running(&mut session), None, "a fresh shell is at its prompt");
}

/// Restarts the focused pane, whose program runs under a scrollback that is
/// still there when the question comes up.
fn restart_over_scrollback(session: &mut Session<Tern>) {
	press_restart(session);
	assert!(question(session).is_some(), "it asks first");
	assert!(scrollback(session) > 0, "there are lines to lose");
	run(session, "click .ta-cf-act");
}

/// Restarts the focused shell under a program and 500 lines: both go.
fn restart_clears_the_shell(session: &mut Session<Tern>) {
	run(session, r#"run "seq 500""#);
	run(session, r#"run "sleep 300""#);
	restart_over_scrollback(session);
	// `ready` would also wait for the prompt to be drawn again for the size
	// the pane settled on, which a remote shell that is just starting can miss.
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		let state = run(session, "state").expect("state");
		if state["focused"]["running"].is_null() && state["focused"]["prompt"] == true {
			break;
		}
		assert!(Instant::now() < deadline, "no fresh shell came to its prompt");
		thread::sleep(Duration::from_millis(20));
		run(session, "wait 50");
	}
	assert_eq!(scrollback(session), 0, "the old lines are gone");
}

#[test]
fn restart_shell_clears_the_scrollback() {
	let dir = tempfile::tempdir().expect("shots");
	restart_clears_the_shell(&mut phone(&dir));
}

#[test]
fn restart_shell_clears_the_scrollback_of_a_remote_hosts_shell() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	run(&mut session, "remote loopback me@devbox");
	let panes = &session.app().session;
	assert_ne!(panes.focus_id().map(host_of), Some(LOCAL), "the host's shell has focus");
	restart_clears_the_shell(&mut session);
}

#[test]
fn restart_shell_clears_the_scrollback_of_an_agent_block() {
	let dir = tempfile::tempdir().expect("shots");
	let ran = dir.path().join("ran");
	let mut session = phone(&dir);
	// Only its first run prints lines.
	session.app().session.new_agent_block(format!(
		"if [ -e '{0}' ]; then echo again; else touch '{0}'; seq 500; echo once; fi; sleep 300",
		ran.display()
	));
	run(&mut session, r#"expect "once""#);
	restart_over_scrollback(&mut session);
	run(&mut session, r#"expect "again""#);
	assert_eq!(scrollback(&mut session), 0, "the old lines are gone");
}

#[test]
fn restart_shell_asks_before_it_ends_an_agent_blocks_program() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	let block = session
		.app()
		.session
		.new_agent_block(String::from("sleep 300"));
	run(&mut session, "wait 1200");
	assert_eq!(session.app().session.focus_id(), Some(block));
	press_restart(&mut session);
	let asked = question(&mut session).expect("it asks first");
	assert!(asked.contains("sleep 300"), "it names the program: {asked}");
}

#[test]
fn restart_shell_names_a_blocks_program_past_its_variables() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	session
		.app()
		.session
		.new_agent_block(String::from("FOO=1 sleep 300"));
	run(&mut session, "wait 1200");
	press_restart(&mut session);
	let ui = &session.app().ui;
	let action = ui.text_content(ui.query_all(".ta-cf-act").unwrap()[0]);
	assert!(action.contains("sleep") && !action.contains("FOO"), "it names the program: {action}");
}

#[test]
fn restart_shell_confirmed_after_its_pane_closed_spares_the_next_pane() {
	let dir = tempfile::tempdir().expect("shots");
	let done = dir.path().join("done");
	let mut session = phone(&dir);
	let panes = block_beside_a_running_shell(&mut session, &done);
	press_restart(&mut session);
	assert!(question(&mut session).is_some(), "it asks about the block");
	end_block(&mut session, &done, panes);
	run(&mut session, "click .ta-cf-act");
	run(&mut session, "wait 700");
	assert_eq!(question(&mut session), None);
	assert_eq!(running(&mut session).as_deref(), Some("sleep 300"), "the shell's program runs on");
}

#[test]
fn restart_shell_tapped_after_its_pane_closed_spares_the_next_pane() {
	let dir = tempfile::tempdir().expect("shots");
	let done = dir.path().join("done");
	let mut session = phone(&dir);
	let panes = block_beside_a_running_shell(&mut session, &done);
	open_sheet(&mut session);
	end_block(&mut session, &done, panes);
	tap_restart(&mut session);
	assert_eq!(question(&mut session), None);
	assert_eq!(running(&mut session).as_deref(), Some("sleep 300"), "the shell's program runs on");
}

#[test]
fn restart_shell_at_a_prompt_restarts_at_once() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	run(&mut session, r#"run "kept=yes""#);
	press_restart(&mut session);
	assert_eq!(question(&mut session), None);
	run(&mut session, "ready");
	run(&mut session, r#"run "echo kept:$kept:""#);
	run(&mut session, r#"expect "kept::""#);
}

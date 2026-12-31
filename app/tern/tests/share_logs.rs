//! Open logs and app state on a phone, which runs no shells of its own: the
//! log reaches the share sheet while the session shown stays.

use std::{
	path::PathBuf,
	thread,
	time::{Duration, Instant},
};

use serde_json::Value;
use stencil_harness::{Session, Viewport};
use stencil_ui::gfx::Rect;
use stencil_window::ShareData;
use tern::view::{Tern, commands::Command};

fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// The files of each share sheet shown so far.
fn shared(session: &mut Session<Tern>) -> Vec<Vec<PathBuf>> {
	let json = session.app().system.json();
	let log = json["log"].as_array().expect("the system log");
	log.iter()
		.filter(|entry| entry["op"] == "share")
		.map(|entry| {
			let files = entry["files"].as_array().expect("shared files");
			files
				.iter()
				.filter_map(Value::as_str)
				.map(PathBuf::from)
				.collect()
		})
		.collect()
}

/// Waits until `count` share sheets were shown, `limit` at most, and whether
/// they were. The copies are made in real time, which app time does not
/// follow.
fn shows(session: &mut Session<Tern>, count: usize, limit: Duration) -> bool {
	let deadline = Instant::now() + limit;
	loop {
		run(session, "wait 0");
		if shared(session).len() >= count {
			return true;
		}
		if Instant::now() >= deadline {
			return false;
		}
		thread::sleep(Duration::from_millis(10));
	}
}

#[test]
fn a_phone_shares_its_logs_without_leaving_the_session() {
	let logs = tempfile::tempdir().expect("a log folder");
	let shots = tempfile::tempdir().expect("shots");
	std::fs::write(
		logs.path().join("tern.log"),
		"first line\nurl=https://example.com/c/AbCd?key=1\n",
	)
	.expect("a log");
	std::fs::write(logs.path().join("tern.1.log"), "older line\n").expect("a rotated log");
	stencil_trace::init(
		stencil_trace::Config::new("Tern", "tern")
			.with_targets(&["tern"])
			.with_log_dir(logs.path()),
	);

	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 3.0 };
	session
		.open("share-logs", shots.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in ["phone", "phone no-host", "ready", "remote loopback can@devbox"] {
		run(&mut session, line);
	}
	let host = session.app().session.current_host();
	// Links nothing here takes: Tern logs each as it refuses it.
	let refused =
		["tern://omp?v=9&pane=1", "tern://attach?v=9&host=devbox", "tern-missing:open?key=1"];
	for link in refused {
		run(&mut session, &format!("open-url {link}"));
	}

	Command::OpenLogs.run(session.app());
	assert!(shows(&mut session, 1, Duration::from_secs(10)), "the share sheet did not show");
	let files = shared(&mut session).remove(0);
	assert_eq!(session.app().session.current_host(), host, "the host's session stays");
	let [log, older] = &files[..] else {
		panic!("expected the log and the one before it, got {files:?}");
	};
	assert!(!log.starts_with(logs.path()), "a copy, not the live log");
	let text = std::fs::read_to_string(log).expect("a copy");
	assert!(text.starts_with("first line\nurl=https://example.com\n"), "{text}");
	let live = std::fs::read_to_string(logs.path().join("tern.log")).expect("the live log");
	for link in refused {
		assert!(live.contains(link), "the log itself names {link}: {live}");
		assert!(!text.contains(link), "the copy leaves out {link}: {text}");
	}
	assert_eq!(std::fs::read_to_string(older).expect("a copy"), "older line\n");
	assert!(!logs.path().join("tern-state.json").exists(), "no snapshot is written");

	// Tapped again while the sheet shows: a second sheet would lose its copies
	// to the answer for the one it replaced.
	Command::OpenLogs.run(session.app());
	assert!(!shows(&mut session, 2, Duration::from_millis(500)), "one sheet at a time");
	assert!(files.iter().all(|file| file.exists()), "the sheet still offers its copies");

	run(&mut session, "share-finish cancel");
	assert!(files.iter().all(|file| !file.exists()), "the copies go with the sheet");

	Command::OpenLogs.run(session.app());
	assert!(shows(&mut session, 2, Duration::from_secs(10)), "a closed sheet can show again");
	assert!(files.iter().all(|file| file.exists()), "with new copies");
	run(&mut session, "share-finish cancel");

	// The logs' sheet replaces another share's, which is answered first.
	let text = ShareData { text: Some("hello".to_owned()), ..ShareData::default() };
	session
		.app()
		.system
		.share(text, Rect::new(0.0, 0.0, 1.0, 1.0));
	Command::OpenLogs.run(session.app());
	assert!(shows(&mut session, 4, Duration::from_secs(10)), "the logs' sheet shows");
	run(&mut session, "share-finish cancel");
	assert!(files.iter().all(|file| file.exists()), "the other share's answer spares the copies");
	run(&mut session, "share-finish cancel");
	assert!(files.iter().all(|file| !file.exists()), "the logs' own answer deletes them");
}

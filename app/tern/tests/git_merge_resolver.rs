//! Headless integration tests for the desktop 3-way merge conflict resolver.
//!
//! Covers opening a conflicted file from a real git repository at desktop
//! width, verifying Ours / Theirs / Output panes mount, stepping between
//! conflicts, picking a side and saving the resolution to disk, closing via
//! Escape, and transitioning to the 390px phone shell without leaving stale
//! merge state behind.

use std::{
	fs,
	path::{Path, PathBuf},
	process::Command,
	time::{Duration, Instant},
};

use stencil_git::repos::Place;
use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// Runs a git command inside `dir` and asserts success.
fn git(dir: &Path, args: &[&str]) -> String {
	let out = Command::new("git")
		.current_dir(dir)
		.args(args)
		.env("GIT_AUTHOR_NAME", "Tester")
		.env("GIT_AUTHOR_EMAIL", "tester@example.com")
		.env("GIT_COMMITTER_NAME", "Tester")
		.env("GIT_COMMITTER_EMAIL", "tester@example.com")
		.output()
		.unwrap_or_else(|e| panic!("git {args:?}: {e}"));
	assert!(
		out.status.success(),
		"git {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
		out.status.code(),
		String::from_utf8_lossy(&out.stdout),
		String::from_utf8_lossy(&out.stderr),
	);
	String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Creates a temporary repository in an active conflicted merge state with two
/// conflicted files: `conflict_one.txt` (two conflict hunks) and
/// `conflict_two.txt` (one conflict hunk).
fn conflicted_repo() -> (tempfile::TempDir, PathBuf) {
	let temp = tempfile::tempdir().expect("tempdir");
	let repo = fs::canonicalize(temp.path()).expect("canonicalize tempdir");

	git(&repo, &["init", "-b", "main"]);
	git(&repo, &["config", "user.name", "Tester"]);
	git(&repo, &["config", "user.email", "tester@example.com"]);

	fs::write(
		repo.join("conflict_one.txt"),
		"header\nalpha = base\nmid1\nmid2\nbeta = base\nfooter\n",
	)
	.expect("write conflict_one base");
	fs::write(repo.join("conflict_two.txt"), "top\nvalue = base\nbottom\n")
		.expect("write conflict_two base");
	git(&repo, &["add", "."]);
	git(&repo, &["commit", "-m", "base"]);

	git(&repo, &["checkout", "-b", "incoming"]);
	fs::write(
		repo.join("conflict_one.txt"),
		"header\nalpha = theirs\nmid1\nmid2\nbeta = theirs\nfooter\n",
	)
	.expect("write conflict_one theirs");
	fs::write(repo.join("conflict_two.txt"), "top\nvalue = theirs\nbottom\n")
		.expect("write conflict_two theirs");
	git(&repo, &["commit", "-am", "incoming changes"]);

	git(&repo, &["checkout", "main"]);
	fs::write(
		repo.join("conflict_one.txt"),
		"header\nalpha = ours\nmid1\nmid2\nbeta = ours\nfooter\n",
	)
	.expect("write conflict_one ours");
	fs::write(repo.join("conflict_two.txt"), "top\nvalue = ours\nbottom\n")
		.expect("write conflict_two ours");
	git(&repo, &["commit", "-am", "current changes"]);

	let merge = Command::new("git")
		.current_dir(&repo)
		.args(["merge", "--no-edit", "incoming"])
		.env("GIT_AUTHOR_NAME", "Tester")
		.env("GIT_AUTHOR_EMAIL", "tester@example.com")
		.env("GIT_COMMITTER_NAME", "Tester")
		.env("GIT_COMMITTER_EMAIL", "tester@example.com")
		.output()
		.expect("git merge");
	assert!(!merge.status.success(), "expected merge conflict, got clean merge");

	let one = fs::read_to_string(repo.join("conflict_one.txt")).expect("read conflict_one");
	assert!(one.contains("<<<<<<<"), "conflict_one.txt should contain conflict markers");
	(temp, repo)
}

/// Polls until `pred` returns `true` or `timeout` elapses.
fn wait_until(
	session: &mut Session<Tern>,
	timeout: Duration,
	what: &str,
	mut pred: impl FnMut(&Tern) -> bool,
) {
	let deadline = Instant::now() + timeout;
	while !pred(session.app()) {
		assert!(Instant::now() < deadline, "timed out waiting for {what}");
		run(session, "wait 50");
	}
}

/// Returns the laid-out `[x, y, w, h]` rectangle of the sole match for
/// `selector`.
fn single_rect(app: &Tern, selector: &str) -> [f32; 4] {
	let nodes = app.ui.query_all(selector).expect("selector");
	let &[node] = nodes.as_slice() else {
		panic!("expected one `{selector}`, got {}", nodes.len());
	};
	let r = app.ui.rect_now(node).raw();
	[r.x, r.y, r.w, r.h]
}

/// Clicks the center of the first node matching `selector`.
fn click_node(session: &mut Session<Tern>, selector: &str) {
	let nodes = session.app().ui.query_all(selector).expect("selector");
	assert!(!nodes.is_empty(), "expected at least one `{selector}` to click");
	let r = session.app().ui.rect_now(nodes[0]).raw();
	assert!(r.w > 0.0 && r.h > 0.0, "`{selector}` has empty bounds: {r:?}");
	let x = r.x + r.w * 0.5;
	let y = r.y + r.h * 0.5;
	run(session, &format!("click {x:.1} {y:.1}"));
}

/// Finds the first `.ki-row.ki-file` whose text contains `name` and clicks its
/// center.
fn click_file_row(session: &mut Session<Tern>, name: &str) {
	let nodes = session
		.app()
		.ui
		.query_all(".ki-row.ki-file")
		.expect("selector");
	let node = nodes
		.into_iter()
		.find(|&n| session.app().ui.text_content(n).contains(name))
		.unwrap_or_else(|| panic!("missing file row `{name}`"));
	let r = session.app().ui.rect_now(node).raw();
	assert!(r.w > 0.0 && r.h > 0.0, "file row `{name}` has empty bounds: {r:?}");
	let x = r.x + r.w * 0.5;
	let y = r.y + r.h * 0.5;
	run(session, &format!("click {x:.1} {y:.1}"));
}

/// Collects concatenated text inside `selector`'s first match.
fn text_of(app: &Tern, selector: &str) -> String {
	let nodes = app.ui.query_all(selector).expect("selector");
	assert!(!nodes.is_empty(), "missing `{selector}`");
	app.ui.text_content(nodes[0])
}

#[test]
fn git_merge_resolver_resolves_steps_escapes_and_closes_on_phone() {
	let (_repo_guard, repo_path) = conflicted_repo();
	let shots = tempfile::tempdir().expect("shots tempdir");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let desktop = Viewport { width: 1440.0, height: 900.0, scale: 1.0 };
	session
		.open("git-merge-resolver", shots.path().to_path_buf(), desktop, false, "")
		.expect("tern boots");

	let open_cmd = format!(r#"git open "{}""#, repo_path.display());
	for line in [open_cmd.as_str(), "git wait", "git select wip", "git wait"] {
		run(&mut session, line);
	}

	let place = Place::local(repo_path.clone());
	wait_until(&mut session, Duration::from_secs(10), "conflicted files section", |app| {
		!app
			.ui
			.query_all(".ki-sec.ki-group.ki-conf-group")
			.expect("selector")
			.is_empty()
			&& !app
				.ui
				.query_all(".ki-row.ki-file")
				.expect("selector")
				.is_empty()
	});

	// Click the first conflicted file (`conflict_one.txt`) to open the 3-way
	// merge conflict resolver.
	click_file_row(&mut session, "conflict_one.txt");
	wait_until(&mut session, Duration::from_secs(10), "3-way merge resolver panes", |app| {
		!app
			.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty()
			&& !app
				.ui
				.query_all(".km-pane.km-left .km-line.conflict")
				.expect("selector")
				.is_empty()
			&& !app
				.ui
				.query_all(".km-pane.km-right .km-line.conflict")
				.expect("selector")
				.is_empty()
			&& !app
				.ui
				.query_all(".km-pane.km-output .km-code")
				.expect("selector")
				.is_empty()
	});

	// Verify Ours, Theirs, and Output panes all mounted with positive geometry.
	for selector in [".km-pane.km-left", ".km-pane.km-right", ".km-pane.km-output"] {
		let [_, _, w, h] = single_rect(session.app(), selector);
		assert!(w > 100.0 && h > 80.0, "{selector} should have visible size, got {w}x{h}");
	}

	// `conflict_one.txt` has two conflicts; verify stepping advances and wraps
	// back cleanly.
	let initial_nav = text_of(session.app(), ".km-nav-info");
	assert!(
		initial_nav.contains('1') && initial_nav.contains('2'),
		"expected 1/2, got {initial_nav:?}"
	);
	let nav_buttons = session
		.app()
		.ui
		.query_all(".km-nav button")
		.expect("nav buttons");
	assert_eq!(nav_buttons.len(), 2, "expected prev and next conflict buttons");
	let next_rect = session.app().ui.rect_now(nav_buttons[1]).raw();
	run(
		&mut session,
		&format!(
			"click {:.1} {:.1}",
			next_rect.x + next_rect.w * 0.5,
			next_rect.y + next_rect.h * 0.5
		),
	);
	wait_until(&mut session, Duration::from_secs(5), "stepped to conflict 2/2", |app| {
		let nav = text_of(app, ".km-nav-info");
		nav.contains('2')
			&& app
				.session
				.repos
				.get(&place)
				.and_then(|r| r.merge.as_ref())
				.is_some_and(|m| m.current_conflict == 1)
	});

	// Pick Ours (A) whole side and verify all conflicts become resolved.
	click_node(&mut session, ".km-pane.km-left .km-phead .km-cb");
	wait_until(&mut session, Duration::from_secs(5), "Ours side selected and resolved", |app| {
		!app
			.ui
			.query_all(".km-pane.km-left .km-phead .km-cb.on")
			.expect("selector")
			.is_empty()
			&& !app
				.ui
				.query_all(".km-count.resolved")
				.expect("selector")
				.is_empty()
	});

	// Clicking header Close while dirty must show the discard confirmation
	// banner instead of silently closing; Escape dismisses the banner.
	let close_buttons = session
		.app()
		.ui
		.query_all(".km-head .km-acts .icon-btn")
		.expect("header icon buttons");
	let close_btn = *close_buttons
		.last()
		.expect("header close button must exist");
	let close_rect = session.app().ui.rect_now(close_btn).raw();
	run(
		&mut session,
		&format!(
			"click {:.1} {:.1}",
			close_rect.x + close_rect.w * 0.5,
			close_rect.y + close_rect.h * 0.5
		),
	);
	wait_until(&mut session, Duration::from_secs(5), "discard confirmation banner", |app| {
		!app.ui.query_all(".km-banner").expect("selector").is_empty()
			&& !app
				.ui
				.query_all(".gb-surface.km-open")
				.expect("selector")
				.is_empty()
	});
	run(&mut session, "key Escape");
	wait_until(&mut session, Duration::from_secs(5), "discard banner dismissed", |app| {
		app.ui.query_all(".km-banner").expect("selector").is_empty()
			&& !app
				.ui
				.query_all(".gb-surface.km-open")
				.expect("selector")
				.is_empty()
	});

	// Save & Resolve writes the resolved file to disk and stages it, closing
	// the resolver once the op completes.
	click_node(&mut session, ".km-head .km-save");
	wait_until(&mut session, Duration::from_secs(10), "merge resolution saved and closed", |app| {
		app.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty()
			&& app
				.session
				.repos
				.get(&place)
				.is_some_and(|r| r.merge.is_none())
	});

	let resolved_one =
		fs::read_to_string(repo_path.join("conflict_one.txt")).expect("read resolved");
	assert_eq!(
		resolved_one, "header\nalpha = ours\nmid1\nmid2\nbeta = ours\nfooter\n",
		"saved output should match Ours side"
	);
	let remaining = git(&repo_path, &["diff", "--name-only", "--diff-filter=U"]);
	assert!(
		!remaining.lines().any(|l| l == "conflict_one.txt"),
		"conflict_one.txt should no longer be unmerged; remaining={remaining:?}"
	);
	assert!(
		remaining.lines().any(|l| l == "conflict_two.txt"),
		"conflict_two.txt should still be unmerged; remaining={remaining:?}"
	);

	// Open the second conflicted file (`conflict_two.txt`) and verify Escape
	// closes an untouched resolver cleanly.
	run(&mut session, "git wait");
	wait_until(&mut session, Duration::from_secs(10), "remaining conflicted row", |app| {
		let conflicted = app.session.repos.get(&place).is_some_and(|r| {
			r.snap
				.working
				.files
				.iter()
				.filter(|f| f.conflict.is_some())
				.map(|f| f.path.as_str())
				.eq(["conflict_two.txt"])
		});
		conflicted
			&& !app
				.ui
				.query_all(".ki-sec.ki-group.ki-conf-group")
				.expect("selector")
				.is_empty()
			&& app
				.ui
				.query_all(".ki-row.ki-file")
				.expect("selector")
				.into_iter()
				.any(|n| app.ui.text_content(n).contains("conflict_two.txt"))
	});
	click_file_row(&mut session, "conflict_two.txt");
	wait_until(&mut session, Duration::from_secs(10), "second file merge resolver open", |app| {
		!app
			.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty()
			&& app
				.session
				.repos
				.get(&place)
				.and_then(|r| r.merge.as_ref())
				.is_some_and(|m| m.path == "conflict_two.txt" && m.doc.is_some())
	});

	run(&mut session, "key Escape");
	wait_until(&mut session, Duration::from_secs(5), "Escape closes merge resolver", |app| {
		app.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty()
			&& app
				.session
				.repos
				.get(&place)
				.is_some_and(|r| r.merge.is_none())
	});

	// Re-open `conflict_two.txt` and switch to the 390px phone shell: the
	// desktop resolver must close cleanly without leaving stale state behind.
	click_file_row(&mut session, "conflict_two.txt");
	wait_until(&mut session, Duration::from_secs(10), "merge resolver re-opened", |app| {
		!app
			.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty()
			&& app
				.session
				.repos
				.get(&place)
				.and_then(|r| r.merge.as_ref())
				.is_some_and(|m| m.path == "conflict_two.txt" && m.doc.is_some())
	});

	for line in ["size 390 844 1", "phone on", "wait 300"] {
		run(&mut session, line);
	}
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		let app = session.app();
		let has_phone = app.ui.has_class(app.ui.root(), "tn-phone");
		let km_open = app
			.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.len();
		let km_panes = app.ui.query_all(".km-pane").expect("selector").len();
		let merge_open = app
			.session
			.repos
			.get(&place)
			.is_some_and(|r| r.merge.is_some());
		if has_phone && km_open == 0 && km_panes == 0 && !merge_open {
			break;
		}
		assert!(
			Instant::now() < deadline,
			"timed out waiting for phone shell to close desktop resolver: has_phone={has_phone}, \
			 km_open={km_open}, km_panes={km_panes}, merge_open={merge_open}, viewport={:?}",
			app.ui.viewport
		);
		run(&mut session, "wait 50");
	}

	// Returning to desktop must not resurrect stale merge state.
	for line in ["phone off", "size 1440 900 1", "wait 300"] {
		run(&mut session, line);
	}
	assert!(
		session
			.app()
			.ui
			.query_all(".gb-surface.km-open")
			.expect("selector")
			.is_empty(),
		"merge resolver must remain closed after returning from phone shell"
	);
	assert!(
		session
			.app()
			.session
			.repos
			.get(&place)
			.is_some_and(|r| r.merge.is_none()),
		"RepoSession::merge must remain None after returning from phone shell"
	);

	// Picks not saved yet survive the phone shell (a tablet turned upright and
	// back).
	click_file_row(&mut session, "conflict_two.txt");
	wait_until(&mut session, Duration::from_secs(10), "resolver open again", |app| {
		app.session
			.repos
			.get(&place)
			.and_then(|r| r.merge.as_ref())
			.is_some_and(|m| m.path == "conflict_two.txt" && m.doc.is_some())
			&& !app
				.ui
				.query_all(".km-pane.km-left .km-phead .km-cb")
				.expect("selector")
				.is_empty()
	});
	click_node(&mut session, ".km-pane.km-left .km-phead .km-cb");
	wait_until(&mut session, Duration::from_secs(5), "picks made", |app| {
		!app
			.ui
			.query_all(".km-count.resolved")
			.expect("selector")
			.is_empty()
	});
	for line in
		["size 390 844 1", "phone on", "wait 300", "phone off", "size 1440 900 1", "wait 300"]
	{
		run(&mut session, line);
	}
	wait_until(&mut session, Duration::from_secs(5), "picks back on the desktop", |app| {
		!app
			.ui
			.query_all(".gb-surface.km-open .km-count.resolved")
			.expect("selector")
			.is_empty()
	});
}

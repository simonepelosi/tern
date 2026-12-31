//! Headless integration tests for Visual Interactive Rebase:
//! opening via the commit context menu, keyboard action transitions
//! (`P`/`R`/`S`/`D`), squash-chain validation, Escape unwinding, and
//! desktop-only (`!phone`) isolation.

use std::{path::Path, process::Command};

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn git(dir: &Path, args: &[&str]) -> String {
	let out = Command::new("git")
		.current_dir(dir)
		.env("GIT_AUTHOR_NAME", "Tester")
		.env("GIT_AUTHOR_EMAIL", "tester@example.com")
		.env("GIT_COMMITTER_NAME", "Tester")
		.env("GIT_COMMITTER_EMAIL", "tester@example.com")
		.args(args)
		.output()
		.expect("git runs");
	assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
	String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn make_linear_repo() -> (tempfile::TempDir, String) {
	let dir = tempfile::tempdir().expect("temp repo");
	let p = dir.path();
	git(p, &["init", "-b", "main"]);
	std::fs::write(p.join("base.txt"), "base\n").unwrap();
	git(p, &["add", "."]);
	git(p, &["commit", "-m", "base commit"]);
	let base = git(p, &["rev-parse", "HEAD"]);

	for (file, msg) in [
		("c1.txt", "first feature commit"),
		("c2.txt", "second feature commit"),
		("c3.txt", "third feature commit"),
	] {
		std::fs::write(p.join(file), format!("{msg}\n")).unwrap();
		git(p, &["add", "."]);
		git(p, &["commit", "-m", msg]);
	}
	(dir, base)
}

fn row_classes(session: &mut Session<Tern>) -> Vec<Vec<String>> {
	let ui = &session.app().ui;
	let rows = ui.query_all(".gb-rebase .kr-row").expect("rows selector");
	rows
		.into_iter()
		.map(|n| {
			["op-pick", "op-reword", "op-squash", "op-drop", "sel"]
				.into_iter()
				.filter(|cls| ui.has_class(n, cls))
				.map(str::to_owned)
				.collect()
		})
		.collect()
}

#[test]
fn git_interactive_rebase_actions_squash_escape_and_phone_isolation() {
	let (repo_dir, base_oid) = make_linear_repo();
	let shots = tempfile::tempdir().expect("shots");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let desktop = Viewport { width: 1440.0, height: 900.0, scale: 1.0 };
	session
		.open("git-interactive-rebase", shots.path().to_owned(), desktop, false, "")
		.expect("tern boots");

	let open_cmd = format!(r#"git open "{}""#, repo_dir.path().display());
	run(&mut session, &open_cmd);
	run(&mut session, "git wait");

	// Select the base commit (row 3: c3=0, c2=1, c1=2, base=3) and open its
	// context menu, then click the Interactive Rebase item.
	run(&mut session, &format!("git select {base_oid}"));
	run(&mut session, "git wait");
	run(&mut session, "git menu commit");
	run(&mut session, "wait 100");

	let rebase_item = {
		let ui = &session.app().ui;
		ui.query_all(".gb-menu button")
			.expect("menu items")
			.into_iter()
			.find(|&n| ui.text_content(n).contains("Interactive rebase"))
			.expect("Interactive rebase item in commit context menu")
	};
	let r = session.app().ui.rect_now(rebase_item).raw();
	run(&mut session, &format!("click {} {}", (r.x + r.w * 0.5).round(), (r.y + r.h * 0.5).round()));

	// Wait until the background RebasePlan job populates the 3 rows.
	for _ in 0..40 {
		run(&mut session, "git wait");
		run(&mut session, "wait 50");
		if session
			.app()
			.ui
			.query_all(".gb-rebase .kr-row")
			.expect("rows")
			.len()
			== 3
		{
			break;
		}
	}

	assert!(
		!session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("rebase-open")
			.is_empty(),
		"interactive rebase panel is open"
	);

	// Rows render newest-at-top (vis 0 = c3, vis 1 = c2, vis 2 = c1);
	// oldest commit (vis 2 = c1) is auto-selected.
	let initial = row_classes(&mut session);
	assert_eq!(initial, vec![vec!["op-pick"], vec!["op-pick"], vec!["op-pick", "sel"],]);

	// Squash-chain validation: pressing 's' on the oldest commit (c1) must be
	// rejected (stays Pick).
	run(&mut session, "key s");
	run(&mut session, "wait 50");
	assert_eq!(row_classes(&mut session), vec![vec!["op-pick"], vec!["op-pick"], vec![
		"op-pick", "sel"
	],]);

	// Step visually up to c2 (vis 1) and squash into c1: c2 becomes Squash and
	// c1 is automatically promoted to Reword.
	run(&mut session, "key k");
	run(&mut session, "wait 50");
	run(&mut session, "key s");
	run(&mut session, "wait 50");
	assert_eq!(row_classes(&mut session), vec![vec!["op-pick"], vec!["op-squash", "sel"], vec![
		"op-reword"
	],]);

	// Step visually up to c3 (vis 0): Drop with 'd', then restore Pick with 'p'.
	run(&mut session, "key k");
	run(&mut session, "wait 50");
	run(&mut session, "key d");
	run(&mut session, "wait 50");
	assert_eq!(row_classes(&mut session), vec![vec!["op-drop", "sel"], vec!["op-squash"], vec![
		"op-reword"
	],]);
	run(&mut session, "key p");
	run(&mut session, "wait 50");
	assert_eq!(row_classes(&mut session), vec![vec!["op-pick", "sel"], vec!["op-squash"], vec![
		"op-reword"
	],]);

	// Press 'r' to open the inline reword popover, then Escape to cancel ONLY
	// the popover while keeping the rebase panel open.
	run(&mut session, "key r");
	run(&mut session, "wait 50");
	assert!(
		!session
			.app()
			.ui
			.query_all(".gb-rebase .kr-reword-pop")
			.expect("reword pop")
			.is_empty(),
		"reword popover opens on R"
	);
	run(&mut session, "key Escape");
	run(&mut session, "wait 50");
	assert!(
		session
			.app()
			.ui
			.query_all(".gb-rebase .kr-reword-pop")
			.expect("reword pop closed")
			.is_empty(),
		"first Escape closes reword popover"
	);
	assert!(
		!session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("panel still open")
			.is_empty(),
		"rebase panel stays open after closing reword popover"
	);

	// The plan was changed: another Escape keeps it, and only Cancel drops it.
	run(&mut session, "key Escape");
	run(&mut session, "wait 50");
	assert!(
		!session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("panel still open")
			.is_empty(),
		"Escape keeps a changed plan"
	);
	let cancel = {
		let ui = &session.app().ui;
		ui.query_all(".gb-rebase button")
			.expect("the planner's buttons")
			.into_iter()
			.find(|&button| ui.text_content(button).contains("Cancel"))
			.expect("a Cancel button")
	};
	let r = session.app().ui.rect_now(cancel).raw();
	run(&mut session, &format!("click {} {}", r.x + r.w / 2.0, r.y + r.h / 2.0));
	run(&mut session, "wait 50");
	assert!(
		session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("panel closed")
			.is_empty(),
		"Cancel closes the rebase panel"
	);

	// Phone isolation: re-open Interactive Rebase on desktop, then transition to
	// phone shell; the desktop rebase panel must close/cancel cleanly.
	run(&mut session, &format!("git select {base_oid}"));
	run(&mut session, "git wait");
	run(&mut session, "git menu commit");
	run(&mut session, "wait 100");
	let rebase_item = {
		let ui = &session.app().ui;
		ui.query_all(".gb-menu button")
			.expect("menu items")
			.into_iter()
			.find(|&n| ui.text_content(n).contains("Interactive rebase"))
			.expect("Interactive rebase item")
	};
	let r = session.app().ui.rect_now(rebase_item).raw();
	run(&mut session, &format!("click {} {}", (r.x + r.w * 0.5).round(), (r.y + r.h * 0.5).round()));
	for _ in 0..40 {
		run(&mut session, "wait 50");
		if !session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("rebase-open")
			.is_empty()
		{
			break;
		}
	}
	assert!(
		!session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("reopened on desktop")
			.is_empty()
	);

	run(&mut session, "phone");
	run(&mut session, "size 390 844 3");
	run(&mut session, "wait 200");
	assert!(
		session
			.app()
			.ui
			.query_all(".gb.rebase-open")
			.expect("closed on phone")
			.is_empty(),
		"rebase panel must not remain open in phone mode"
	);
	let root = stencil_git::repos::Place::local(
		std::fs::canonicalize(repo_dir.path()).expect("canonical repo path"),
	);
	assert!(
		session
			.app()
			.session
			.repos
			.get(&root)
			.is_none_or(|r| r.rebase.is_none()),
		"rebase session must be cancelled on phone transition"
	);
}

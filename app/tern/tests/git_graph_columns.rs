//! Desktop graph column customization, WIP row resilience, keyboard-operable
//! author filtering, and phone filter isolation.

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn count_matches(session: &mut Session<Tern>, selector: &str) -> usize {
	let dump = run(session, &format!("dump {selector}")).expect("dump");
	dump["elements"].as_array().map_or(0, std::vec::Vec::len)
}

#[test]
fn desktop_graph_columns_wip_resilience_keyboard_author_and_phone_isolation() {
	let shots = tempfile::tempdir().unwrap();
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 1440.0, height: 900.0, scale: 1.0 };
	session
		.open("git-graph-columns", shots.path().to_owned(), viewport, true, "-dark")
		.expect("tern boots");
	for line in ["git open fixture", "git wait", "zoom", "wait 100"] {
		run(&mut session, line);
	}

	let initial_rows = count_matches(&mut session, ".kg-row");
	assert!(initial_rows >= 12, "expected fixture WIP + 11 commits, got {initial_rows}");

	// 1. Hiding Commit message keeps the working-tree row's label and counts
	//    visible.
	run(&mut session, "click .kg-head-gear");
	run(&mut session, "wait 100");
	assert!(
		count_matches(&mut session, ".pop.gb-menu") >= 1,
		"left-clicking .kg-head-gear must open column settings menu"
	);
	// Item 3 in Columns menu is Commit message.
	run(&mut session, "click .pop.gb-menu button.mi:nth-of-type(3)");
	run(&mut session, "wait 100");
	assert_eq!(count_matches(&mut session, ".kg-h.kg-msg"), 0, "Commit message hidden");
	assert!(
		count_matches(&mut session, ".kg-row.wip .kg-wip-body .kg-wip-in") >= 1
			|| count_matches(&mut session, ".kg-row.wip .kg-subj") >= 1,
		"WIP row body must stay visible when Commit message is hidden"
	);
	assert!(
		count_matches(&mut session, ".kg-row.wip .kg-counts") >= 1,
		"WIP row counts must stay visible when Commit message is hidden"
	);
	// Restore Commit message and enable Author column (item 4).
	run(&mut session, "click .kg-head-gear");
	run(&mut session, "wait 100");
	run(&mut session, "click .pop.gb-menu button.mi:nth-of-type(3)");
	run(&mut session, "wait 100");
	run(&mut session, "click .kg-head-gear");
	run(&mut session, "wait 100");
	run(&mut session, "click .pop.gb-menu button.mi:nth-of-type(4)");
	run(&mut session, "wait 120");
	assert_eq!(count_matches(&mut session, ".kg-h.kg-author"), 1, "Author column enabled");

	// 2. Keyboard-operable author popover selection (ArrowDown + Enter, then
	//    Escape).
	run(&mut session, "click .kg-h.kg-author .kg-h-btn");
	run(&mut session, "wait 120");
	assert_eq!(count_matches(&mut session, ".pop.kg-af-pop"), 1, "author popover open");
	assert!(
		count_matches(&mut session, "button.kg-af-row") >= 1,
		"virtualized author rows must be native focusable buttons"
	);
	run(&mut session, "key Down");
	run(&mut session, "wait 60");
	run(&mut session, "key Enter");
	run(&mut session, "wait 120");
	let filtered_author_rows = count_matches(&mut session, ".kg-row");
	assert!(
		filtered_author_rows > 0 && filtered_author_rows < initial_rows,
		"keyboard Enter on author row must filter commits (got {filtered_author_rows} vs \
		 {initial_rows})"
	);
	assert_eq!(
		count_matches(&mut session, "button.kg-af-row.on"),
		1,
		"selected author row must mark checked"
	);
	run(&mut session, "key Escape");
	run(&mut session, "wait 100");
	assert_eq!(count_matches(&mut session, ".pop.kg-af-pop"), 0, "Escape closes author popover");

	// Clear the author filter via popover Clear button so search "fix" matches
	// 2 commits (matching the exact scenario tested on desktop -> phone).
	run(&mut session, "click .kg-h.kg-author .kg-h-btn");
	run(&mut session, "wait 100");
	run(&mut session, "click .kg-af-clear");
	run(&mut session, "wait 100");
	run(&mut session, "key Escape");
	run(&mut session, "wait 80");
	assert_eq!(count_matches(&mut session, ".kg-row"), initial_rows, "Clear restores all rows");

	// 3. Desktop Filter mode must clear when entering the 390px phone shell so
	// phone History never inherits a filter it has no toggle to turn off.
	run(&mut session, "click .kg-find");
	run(&mut session, "wait 80");
	run(&mut session, "type \"fix\"");
	run(&mut session, "wait 80");
	run(&mut session, "click .kg-filter-btn");
	run(&mut session, "wait 100");
	let filtered_search_rows = count_matches(&mut session, ".kg-row");
	assert!(
		filtered_search_rows > 0 && filtered_search_rows < initial_rows,
		"desktop Filter mode on \"fix\" must narrow rows (got {filtered_search_rows} vs \
		 {initial_rows})"
	);
	run(&mut session, "size 390 844");
	run(&mut session, "phone");
	run(&mut session, "wait 200");
	let phone_rows = count_matches(&mut session, ".kg-row");
	assert!(
		phone_rows >= 10 && count_matches(&mut session, ".kg-row.wip") == 1,
		"entering phone shell must clear desktop Filter mode and restore full history (got \
		 {phone_rows} rows)"
	);
}

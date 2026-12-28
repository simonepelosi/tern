//! Reading, writing and editing task files as boards.

use stencil_board::{Board, CardId, Date, History, Meta, Span};

const OBSIDIAN: &str = include_str!("fixtures/obsidian.md");
const TODO: &str = include_str!("fixtures/todo.md");
const LOOSE: &str = include_str!("fixtures/loose.md");

/// The id of the card whose text starts with `text`.
fn id(board: &Board, text: &str) -> CardId {
	let cards = board.lanes.iter().flat_map(|lane| &lane.cards);
	cards
		.into_iter()
		.find(|card| card.text.starts_with(text))
		.map(|card| card.id)
		.unwrap()
}

/// Every card's id, in file order.
fn ids(board: &Board) -> Vec<CardId> {
	board
		.lanes
		.iter()
		.flat_map(|lane| &lane.cards)
		.map(|card| card.id)
		.collect()
}

/// Each lane's title and card texts.
fn shape(board: &Board) -> Vec<(Option<&str>, Vec<&str>)> {
	board
		.lanes
		.iter()
		.map(|lane| {
			(lane.title.as_deref(), lane.cards.iter().map(|card| card.text.as_str()).collect())
		})
		.collect()
}

#[test]
fn obsidian_board_round_trips() {
	let board = Board::parse(OBSIDIAN);
	assert_eq!(board.to_markdown(), OBSIDIAN);
	assert_eq!(shape(&board), [
		(Some("Backlog"), vec![
			"Ship the board block #tern @{2026-10-09}",
			"Write the docs #docs",
			"Fix `#123` regression [issue](https://example.com/123)",
		]),
		(Some("Doing"), vec!["Parse the format #engine"]),
		(Some("Done"), vec!["Pick a format", "Use YAML instead"]),
	]);
	assert!(board.lanes[2].complete);
	assert_eq!(board.done_lane(), Some(2));
	// `/` (in progress) is open, `-` (cancelled) done.
	assert_eq!(board.counts(), (4, 2));
	assert_eq!(board.notes(id(&board, "Write the docs")), "Mention the done lane.");
}

#[test]
fn todo_file_round_trips() {
	let board = Board::parse(TODO);
	assert_eq!(board.to_markdown(), TODO);
	assert_eq!(shape(&board), [
		(None, vec!["Untitled first task", "Untitled done task"]),
		(Some("Now"), vec!["Refactor the parser", "Document the format", "Plain item card"]),
		(Some("Later"), vec!["Ordered card", "Another ordered card"]),
	]);
	assert_eq!(board.notes(id(&board, "Untitled done task")), "with a lazy note");
	let refactor = board.card(id(&board, "Refactor")).unwrap();
	assert_eq!(refactor.subtasks(), Some((1, 3)));
	assert!(refactor.has_notes());
	let document = board.card(id(&board, "Document")).unwrap();
	// The fenced `- [ ]` is prose after the card, not a subtask.
	assert_eq!(document.subtasks(), None);
	assert_eq!(board.lanes[1].cards[2].mark, None);
	assert_eq!(board.done_lane(), None);
}

#[test]
fn crlf_without_final_newline_round_trips_and_stays_so() {
	let text = "# Tasks\r\n\r\n## A\r\n- [ ] one\r\n  note\r\n- [x] two";
	let mut board = Board::parse(text);
	assert_eq!(board.to_markdown(), text);
	assert_eq!(board.notes(id(&board, "one")), "note");
	board.insert_card(0, 2, "three");
	assert_eq!(board.to_markdown(), format!("{text}\r\n- [ ] three"));
}

#[test]
fn loose_lists_round_trip_and_stay_loose() {
	let mut board = Board::parse(LOOSE);
	assert_eq!(board.to_markdown(), LOOSE);
	board.insert_card(0, 3, "New");
	board.insert_card(1, 0, "Six");
	assert_eq!(
		board.to_markdown(),
		"## Todo\n\n- [ ] One\n\n- [ ] Two\n  with notes\n\n- [ ] Three\n\n- [ ] New\n\n## \
		 Done\n\n- [x] Six\n\n- [x] Four\n\n- [x] Five\n"
	);
}

#[test]
fn settings_block_after_a_rule_stays_last() {
	let text = "## A\n- [ ] a\n\n## B\n- [ ] b\n\n***\n\n%% kanban:settings\n```\n{}\n```\n%%\n";
	let mut board = Board::parse(text);
	assert_eq!(board.to_markdown(), text);
	assert!(board.move_lane(1, 0));
	assert_eq!(
		board.to_markdown(),
		"## B\n- [ ] b\n\n## A\n- [ ] a\n\n***\n\n%% kanban:settings\n```\n{}\n```\n%%\n"
	);
}

#[test]
fn moving_the_last_obsidian_lane_keeps_the_settings_last() {
	let mut board = Board::parse(OBSIDIAN);
	assert!(board.move_lane(2, 0));
	let text = board.to_markdown();
	let settings = OBSIDIAN.find("%% kanban:settings").unwrap();
	assert!(text.ends_with(&OBSIDIAN[settings..]));
	let again = Board::parse(&text);
	let titles: Vec<_> = again
		.lanes
		.iter()
		.map(|lane| lane.title.as_deref())
		.collect();
	assert_eq!(titles, [Some("Done"), Some("Backlog"), Some("Doing")]);
	assert_eq!(again.to_markdown(), text);
}

#[test]
fn moving_the_last_lane_keeps_the_file_end() {
	let mut board = Board::parse("## A\n- a\n\n## B\n- b\n");
	assert!(board.move_lane(1, 0));
	assert_eq!(board.to_markdown(), "## B\n- b\n\n## A\n- a\n");
	assert!(!board.move_lane(1, 1));
	assert!(!board.move_lane(0, 2));
}

#[test]
fn untitled_lane_stays_first() {
	let mut board = Board::parse(TODO);
	assert!(!board.move_lane(2, 0));
	assert!(!board.move_lane(0, 1));
	board.insert_lane(0, "Inbox");
	assert_eq!(board.lanes[0].title, None);
	assert_eq!(board.lanes[1].title.as_deref(), Some("Inbox"));
}

#[test]
fn lanes_insert_and_remove_at_the_end_keep_spacing() {
	let mut board = Board::parse("## A\n- a\n");
	board.insert_lane(1, "B");
	assert_eq!(board.to_markdown(), "## A\n- a\n\n## B\n");
	board.remove_lane(1).unwrap();
	assert_eq!(board.to_markdown(), "## A\n- a\n");
}

#[test]
fn set_done_moves_into_and_out_of_the_done_lane() {
	let mut board = Board::parse("## Todo\n- [ ] a\n- [ ] b\n\n## Done ✅\n- [x] c\n");
	let (a, c) = (id(&board, "a"), id(&board, "c"));
	assert_eq!(board.set_done(a, true), Some((1, 0)));
	assert_eq!(board.to_markdown(), "## Todo\n- [ ] b\n\n## Done ✅\n- [x] a\n- [x] c\n");
	assert_eq!(board.set_done(c, false), Some((0, 0)));
	assert_eq!(board.to_markdown(), "## Todo\n- [ ] c\n- [ ] b\n\n## Done ✅\n- [x] a\n");
	// Already where it belongs: only the mark changes.
	assert_eq!(board.set_done(id(&board, "b"), false), Some((0, 1)));
	assert_eq!(board.set_done(a, true), Some((1, 0)));
}

#[test]
fn set_done_without_a_done_lane_only_marks() {
	let mut board = Board::parse("## Ideas\n- [/] a\n- [-] b\n");
	let (a, b) = (id(&board, "a"), id(&board, "b"));
	assert_eq!(board.set_done(a, true), Some((0, 0)));
	assert_eq!(board.set_done(b, false), Some((0, 1)));
	assert_eq!(board.to_markdown(), "## Ideas\n- [x] a\n- [ ] b\n");
}

#[test]
fn move_card_marks_by_the_done_lane() {
	let mut board = Board::parse("## Todo\n- [ ] a\n- [ ] b\n- [ ] c\n\n## Done\n- [x] d\n");
	let (a, d) = (id(&board, "a"), id(&board, "d"));
	// `at` counts the lane without the moved card.
	assert_eq!(board.move_card(a, 0, 2), Some((0, 2)));
	assert_eq!(board.move_card(a, 1, 9), Some((1, 1)));
	assert!(board.card(a).unwrap().done());
	assert_eq!(board.move_card(d, 0, 0), Some((0, 0)));
	assert!(!board.card(d).unwrap().done());
	assert_eq!(board.to_markdown(), "## Todo\n- [ ] d\n- [ ] b\n- [ ] c\n\n## Done\n- [x] a\n");
}

#[test]
fn move_card_without_a_done_lane_keeps_marks() {
	let mut board = Board::parse("## A\n- [x] a\n\n## B\n- [ ] b\n");
	board.move_card(id(&board, "a"), 1, 1);
	assert_eq!(board.to_markdown(), "## A\n\n## B\n- [ ] b\n- [x] a\n");
}

#[test]
fn insert_card_follows_the_lane_style() {
	let mut board = Board::parse("## A\n* [ ] a\n\n## B\n1. [ ] b\n\n## C\n-\n");
	board.insert_card(0, 1, "x\ny");
	board.insert_card(1, 1, "z");
	board.insert_card(2, 1, "w");
	assert_eq!(
		board.to_markdown(),
		"## A\n* [ ] a\n* [ ] x y\n\n## B\n1. [ ] b\n1. [ ] z\n\n## C\n-\n- [ ] w\n"
	);
}

#[test]
fn insert_card_spaces_an_empty_lane() {
	let mut board = Board::template();
	assert_eq!(board.to_markdown(), "## Todo\n\n## Doing\n\n## Done\n");
	board.insert_card(0, 0, "a");
	board.insert_card(2, 0, "b");
	assert_eq!(board.to_markdown(), "## Todo\n\n- [ ] a\n\n## Doing\n\n## Done\n\n- [x] b\n");
}

#[test]
fn insert_card_into_a_board_without_lanes() {
	let mut board = Board::parse("# Notes\n\nNothing yet.\n");
	board.insert_card(0, 0, "first");
	assert_eq!(board.to_markdown(), "# Notes\n\nNothing yet.\n\n- [ ] first\n");
	assert_eq!(Board::parse(&board.to_markdown()).lanes[0].cards.len(), 1);
}

#[test]
fn notes_round_trip_at_the_content_column() {
	let mut board = Board::parse("## A\n- [ ] a\n10. [ ] b\n- [ ] c\n");
	let (a, b) = (id(&board, "a"), id(&board, "b"));
	let notes = "First line\n\n  indented\n- [ ] sub";
	assert!(board.set_notes(a, &format!("{notes}\n\n")));
	assert!(board.set_notes(b, "Wide"));
	let text = board.to_markdown();
	assert_eq!(
		text,
		"## A\n- [ ] a\n  First line\n\n    indented\n  - [ ] sub\n10. [ ] b\n    Wide\n- [ ] c\n"
	);
	let again = Board::parse(&text);
	assert_eq!(again.notes(a), notes);
	assert_eq!(again.card(a).unwrap().subtasks(), Some((0, 1)));
	assert_eq!(again.lanes[0].cards.len(), 3);
	assert!(!board.set_notes(a, notes));
	assert!(board.set_notes(a, ""));
	assert_eq!(board.notes(a), "");
	assert!(!board.card(a).unwrap().has_notes());
}

#[test]
fn notes_keep_a_tab_indent() {
	let mut board = Board::parse("## A\n- [ ] a\n\told\n");
	let a = id(&board, "a");
	assert_eq!(board.notes(a), "old");
	board.set_notes(a, "new\n\tdeeper");
	assert_eq!(board.to_markdown(), "## A\n- [ ] a\n\tnew\n\t\tdeeper\n");
}

#[test]
fn toggle_subtask_flips_exactly_that_one() {
	let mut board = Board::parse(TODO);
	let card = id(&board, "Refactor");
	let before = board.card(card).unwrap().subtask_list();
	assert_eq!(before, [
		(true, "Split line classification".to_string()),
		(false, "Write the scanner".to_string()),
		(false, "Nested deeper".to_string()),
	]);
	for n in 0..before.len() {
		let mut board = board.clone();
		assert!(board.toggle_subtask(card, n));
		let after = board.card(card).unwrap().subtask_list();
		for (i, (was, now)) in before.iter().zip(&after).enumerate() {
			assert_eq!(was.0 != now.0, i == n);
			assert_eq!(was.1, now.1);
		}
	}
	assert!(board.toggle_subtask(card, 2));
	assert!(board.to_markdown().contains("    - [x] Nested deeper\n"));
	assert!(!board.toggle_subtask(card, 3));
}

#[test]
fn renaming_the_untitled_lane_gives_it_a_heading() {
	let mut board = Board::parse(TODO);
	assert!(board.rename_lane(0, "Inbox"));
	let text = board.to_markdown();
	assert!(text.contains("release.\n\n## Inbox\n- [ ] Untitled first task\n"));
	let again = Board::parse(&text);
	assert_eq!(shape(&again)[0], (Some("Inbox"), vec!["Untitled first task", "Untitled done task"]));
	assert!(!board.rename_lane(0, "Inbox"));
}

#[test]
fn complete_marks_the_done_lane() {
	let mut board = Board::parse("## Shipped!\n- [x] a\n\n## Archive\n- [ ] b\n");
	assert_eq!(board.done_lane(), Some(0));
	assert!(board.set_complete(1, true));
	assert_eq!(board.done_lane(), Some(1));
	assert_eq!(board.to_markdown(), "## Shipped!\n- [x] a\n\n## Archive\n\n**Complete**\n- [ ] b\n");
	assert!(board.lanes[1].complete);
	assert!(Board::parse(&board.to_markdown()).lanes[1].complete);
	assert!(board.set_complete(1, false));
	assert_eq!(board.done_lane(), Some(0));
}

#[test]
fn meta_reads_tags_due_dates_and_spans() {
	let card = |text: &str| Board::parse(&format!("- [ ] {text}")).lanes[0].cards[0].meta();
	let meta =
		card("Fix #bug in **parser** #123 `#code` [docs](https://x.y) due:2026-02-28 #bug #ui/dark");
	assert_eq!(meta.tags, ["bug", "ui/dark"]);
	assert_eq!(meta.due, Date::parse("2026-02-28"));
	assert_eq!(meta.spans, [
		Span::Text("Fix in parser #123 ".to_string()),
		Span::Code("#code".to_string()),
		Span::Text(" ".to_string()),
		Span::Link { text: "docs".to_string(), url: "https://x.y".to_string() },
	]);
	for text in ["a 📅 2026-10-09", "a 📅2026-10-09", "a @{2026-10-09}", "a due:2026-10-09"] {
		let meta = card(text);
		assert_eq!(meta.due.map(|d| d.to_string()).as_deref(), Some("2026-10-09"), "{text}");
		assert_eq!(meta.spans, [Span::Text("a".to_string())], "{text}");
	}
	let invalid = card("a due:2026-02-30");
	assert_eq!(invalid.due, None);
	assert_eq!(invalid.spans, [Span::Text("a due:2026-02-30".to_string())]);
	assert_eq!(card("``a ` b``").spans, [Span::Code("a ` b".to_string())]);
	assert_eq!(card("x#y `open").spans, [Span::Text("x#y `open".to_string())]);
}

#[test]
fn unmatched_markdown_preserves_later_links_code_and_metadata() {
	let body = "Task [[[**docs**](guide) ```` `a `` b` ``#keep`` [x]( [y]( `#also` [[[";
	let text = format!("{body} #old due:2026-02-28");
	let meta = Board::parse(&format!("- [ ] {text}")).lanes[0].cards[0].meta();
	assert_eq!(meta.tags, ["old"]);
	assert_eq!(meta.due, Date::parse("2026-02-28"));
	assert_eq!(meta.spans, [
		Span::Text("Task [[".into()),
		Span::Link { text: "docs".into(), url: "guide".into() },
		Span::Text(" ```` ".into()),
		Span::Code("a `` b".into()),
		Span::Text(" ".into()),
		Span::Code("#keep".into()),
		Span::Text(" [x]( [y]( ".into()),
		Span::Code("#also".into()),
		Span::Text(" [[[".into()),
	]);
	assert_eq!(Meta::replace(&text, Some(&["new".into()]), Some(None)), format!("{body} #new"));
}

#[test]
fn dates_validate_days_per_month() {
	assert!(Date::parse("2024-02-29").is_some());
	assert!(Date::parse("2100-02-29").is_none());
	assert!(Date::parse("2000-02-29").is_some());
	assert!(Date::parse("2026-04-31").is_none());
	assert!(Date::parse("2026-13-01").is_none());
	assert!(Date::parse("2026-1-01").is_none());
	assert!(Date::parse("2026-01-05") < Date::parse("2026-02-01"));
}

#[test]
fn matches_needs_every_word() {
	let board = Board::parse(TODO);
	let refactor = board.card(id(&board, "Refactor")).unwrap();
	assert!(refactor.matches("REFACTOR scanner"));
	assert!(!refactor.matches("refactor docs"));
	assert!(refactor.matches(""));
	let board = Board::parse(OBSIDIAN);
	let ship = board.card(id(&board, "Ship")).unwrap();
	assert!(ship.matches("#TE board"));
	assert!(!ship.matches("#ern"));
	// `#123` is an issue reference, not a tag, so it filters as text.
	let fix = board.card(id(&board, "Fix")).unwrap();
	assert!(fix.meta().tags.is_empty());
	assert!(fix.matches("#123"));
}

#[test]
fn history_undoes_and_redoes_with_the_same_ids() {
	let mut history = History::new();
	let mut board = Board::parse(LOOSE);
	let one = id(&board, "One");
	history.record(board.clone());
	board.remove_card(one);
	board = history.undo(board).unwrap();
	assert_eq!(board.card(one).unwrap().text, "One");
	assert!(history.can_redo());
	board = history.redo(board).unwrap();
	assert_eq!(board.card(one), None);
	board = history.undo(board).unwrap();
	history.record(board.clone());
	assert!(!history.can_redo());
	assert!(history.undo(board.clone()).is_some());
	assert!(history.undo(board).is_none());
}

#[test]
fn board_api_metadata_replaces_fields_without_flattening_markdown() {
	let text = "**Task** `#keep` [link](url) #old 📅 2026-01-01";
	assert_eq!(
		Meta::replace(text, Some(&["new".into()]), Some(None)),
		"**Task** `#keep` [link](url) #new",
	);
	assert_eq!(Meta::replace("No change  ", None, None), "No change  ");
	let due = Date::parse("2026-10-03").unwrap();
	assert_eq!(
		Meta::replace("Task #old @{2026-01-01}", None, Some(Some(due))),
		"Task #old due:2026-10-03",
	);
	assert_eq!(
		Meta::replace("Task ``#not-a-token` #replace", Some(&[]), None),
		"Task ``#not-a-token`",
	);
}

#[test]
fn a_reread_keeps_the_ids_of_cards_still_there_and_of_edited_ones_in_place() {
	let old = Board::parse("## Todo\n- [ ] A\n- [ ] B\n- [ ] C\n\n## Done\n- [x] D\n");
	// Another program added two cards above B, ticked C and renamed D.
	let mut new = Board::parse(
		"## Todo\n- [ ] A\n- [ ] New 1\n- [ ] New 2\n- [ ] B\n- [x] C\n\n## Done\n- [x] D, renamed\n",
	);
	new.keep_ids(&old);
	for text in ["A", "B", "C"] {
		assert_eq!(id(&new, text), id(&old, text), "{text} keeps its id");
	}
	assert_eq!(id(&new, "D, renamed"), id(&old, "D"), "an edited card keeps its id in place");
	let (one, two) = (id(&new, "New 1"), id(&new, "New 2"));
	let kept = ids(&old);
	assert!(one != two && !kept.contains(&one) && !kept.contains(&two), "new cards get unused ids");
	assert_eq!(new.lanes[0].id, old.lanes[0].id);
	assert_eq!(new.lanes[1].id, old.lanes[1].id);
	// Ids made later never collide with the kept ones.
	new.insert_card(0, 0, "New 3");
	let mut all = ids(&new);
	let cards = all.len();
	all.sort();
	all.dedup();
	assert_eq!(all.len(), cards, "every card has its own id");
}

#[test]
fn a_reread_drops_the_ids_of_cards_and_lanes_that_went() {
	let old = Board::parse("## Todo\n- [ ] A\n- [ ] B\n\n## Doing\n- [ ] C\n\n## Done\n");
	let mut new = Board::parse("## Todo\n- [ ] B\n\n## Done\n- [x] C\n");
	new.keep_ids(&old);
	assert_eq!(id(&new, "B"), id(&old, "B"));
	assert_eq!(id(&new, "C"), id(&old, "C"), "a card moved to the next lane keeps its id");
	assert_eq!(new.card(id(&old, "A")), None, "a deleted card's id is gone");
	assert_eq!(new.lanes[0].id, old.lanes[0].id);
	assert_eq!(new.lanes[1].id, old.lanes[2].id, "Done keeps its id after Doing went");
}

#[test]
fn history_keeps_the_last_200_edits() {
	let mut history = History::new();
	for n in 0..205 {
		history.record(Board::parse(&format!("- [ ] {n}")));
	}
	let mut board = Board::template();
	for _ in 0..200 {
		board = history.undo(board).unwrap();
	}
	assert_eq!(board.lanes[0].cards[0].text, "5");
	assert!(!history.can_undo());
}

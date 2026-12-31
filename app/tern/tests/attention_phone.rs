//! The phone's Attention sheet: its rows scroll behind Carly's dock, never
//! over it, and the sheet stays at the height and place its user left it.

use stencil_harness::{Session, Viewport};
use stencil_image::{Bitmap, Format, Limits, decode};
use stencil_ui::css::{Keyword, Property};
use stencil_window::Json;
use tern::view::Tern;

/// The smallest iPhone and a common one (px), with their keyboards' heights.
const PHONES: [(f32, f32, f32); 2] = [(320.0, 568.0, 253.0), (393.0, 852.0, 336.0)];

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// A phone `w` × `h` px whose panes left ten entries, the list opened from
/// the bell.
fn busy(dir: &tempfile::TempDir, w: f32, h: f32) -> Session<Tern> {
	let mut session = boot(dir, w, h);
	fill(&mut session);
	open(&mut session);
	session
}

/// Leaves ten entries across five tabs.
fn fill(session: &mut Session<Tern>) {
	for tab in 0..5 {
		if tab > 0 {
			run(session, "tab new");
			run(session, "ready");
		}
		run(session, r#"alert failed "Tests failed in the parser""#);
		run(session, "alert bell");
	}
}

fn boot(dir: &tempfile::TempDir, w: f32, h: f32) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: w, height: h, scale: 1.0 };
	session
		.open("attention-phone", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in ["phone", "home-indicator 34", "ready"] {
		run(&mut session, line);
	}
	session
}

/// Opens the sheet once the banners have gone.
fn open(session: &mut Session<Tern>) {
	run(session, "wait 16000");
	run(session, "inbox");
	run(session, "wait 900");
}

/// The first `selector` drawn.
fn one(ui: &stencil_ui::Document, selector: &str) -> stencil_ui::NodeId {
	let nodes = ui.query_all(selector).expect("selector");
	*nodes
		.first()
		.unwrap_or_else(|| panic!("no {selector} is drawn"))
}

/// The one shown `selector`: left, top, right and bottom (px).
fn edges(session: &mut Session<Tern>, selector: &str) -> [f32; 4] {
	let ui = &session.app().ui;
	let node = one(ui, selector);
	let r = ui.rect_now(node).raw();
	[r.x, r.y, r.right(), r.bottom()]
}

/// The sheet's detent and how many pages it stacks.
fn sheet(session: &mut Session<Tern>) -> (String, usize) {
	let state = run(session, "state").expect("state");
	let sheet = &state["phone_sheet"];
	let detent = sheet["detent"].as_str().expect("an open sheet").to_owned();
	(detent, sheet["pages"].as_array().expect("pages").len())
}

/// Drags the sheet by its grabber down to Medium.
fn to_medium(session: &mut Session<Tern>, w: f32, h: f32) {
	drag(session, w, h * 0.5);
	assert_eq!(sheet(session).0, "medium");
}

/// Drags the sheet's grabber to `to` and lets it go there at rest.
fn drag(session: &mut Session<Tern>, w: f32, to: f32) {
	let [_, top, ..] = edges(session, ".at-sheet .ps-grab");
	let (x, from) = (w / 2.0, top + 9.0);
	for line in [
		format!("touch down 1 {x} {from}"),
		format!("touch move 1 {x} {to} steps 8"),
		"wait 100".to_owned(),
		format!("touch up 1 {x} {to}"),
		"wait 900".to_owned(),
	] {
		run(session, &line);
	}
}

/// Gives the window `w` × `h` px, the keyboard staying as it is.
fn resize(session: &mut Session<Tern>, w: f32, h: f32) {
	run(session, &format!("size {w} {h} 1"));
	run(session, "wait 900");
}

/// The keyboard comes up over the home indicator and leaves the window
/// `w` × `h` px.
fn keyboard_up(session: &mut Session<Tern>, w: f32, h: f32) {
	run(session, "phone keyboard on");
	run(session, "home-indicator 0");
	resize(session, w, h);
}

/// The keyboard goes, the home indicator shows again, and the window is
/// `w` × `h` px.
fn keyboard_down(session: &mut Session<Tern>, w: f32, h: f32) {
	run(session, "phone keyboard off");
	run(session, "home-indicator 34");
	resize(session, w, h);
}

/// Asks Carly from the sheet: her answer's page, longer than Medium holds.
fn ask(session: &mut Session<Tern>) {
	run(session, r#"carly ask "why did it fail?""#);
	let reply = format!("carly reply \"{}\"", "The build stops at the parser. ".repeat(30));
	run(session, &reply);
	run(session, "wait 800");
	assert_eq!(sheet(session).1, 2, "her answer is a page over the list");
}

fn back(session: &mut Session<Tern>) {
	run(session, r#"click ".at-sheet .ps-back""#);
	run(session, "wait 900");
	assert_eq!(sheet(session).1, 1, "Back shows the list");
}

fn scroll(session: &mut Session<Tern>, w: f32, h: f32, dy: f32) {
	run(session, &format!("move {} {}", w / 2.0, h / 2.0));
	run(session, &format!("wheel 0 {dy}"));
	run(session, "wait 500");
}

fn row_at(session: &mut Session<Tern>, x: f32, y: f32) -> bool {
	let ui = &session.app().ui;
	ui.hit_test(x, y).is_some_and(|hit| {
		ui.inclusive_ancestors(hit)
			.any(|node| ui.has_class(node, "at-row"))
	})
}

/// The window as drawn.
fn shoot(session: &mut Session<Tern>) -> Bitmap {
	let shot = run(session, "shot dock").expect("shot replies");
	let png = std::fs::read(shot["png"].as_str().expect("png path")).expect("read shot");
	decode(Format::Png, &png, Limits::NONE).expect("decode shot")
}

/// No row takes a touch in the dock.
fn assert_dock_clear(session: &mut Session<Tern>, w: f32, h: f32, at: &str) {
	let [_, top, ..] = edges(session, ".at-sheet .ps-foot");
	for y in (top as u32 + 1..h as u32).step_by(6) {
		for x in (2..w as u32).step_by(12) {
			assert!(
				!row_at(session, x as f32, y as f32),
				"{at}: a row takes a touch in the dock at {x}, {y}"
			);
		}
	}
	assert!(row_at(session, w / 2.0, top - 6.0) || row_at(session, w / 2.0, top - 40.0));
}

/// No row is drawn in the dock: it looks the same without them, down to the
/// sheet's visible edge.
fn assert_dock_opaque(session: &mut Session<Tern>, w: f32, h: f32, at: &str) {
	let [_, top, ..] = edges(session, ".at-sheet .ps-foot");
	let [left, _, right, _] = edges(session, ".at-sheet");
	// The sheet's glass and edges have come to rest: only the rows change.
	run(session, "wait 2000");
	let shown = shoot(session);
	let ui = &mut session.app().ui;
	let list = one(ui, ".at-sheet .at-list");
	ui.style(list).set(Property::Visibility, Keyword::Hidden);
	let plain = shoot(session);
	session.app().ui.style(list).clear(Property::Visibility);
	let scale = shown.width as f32 / w;
	// Short of Large the sheet floats 8px over the window's foot.
	let (foot, corner) = if sheet(session).0 == "medium" {
		(h - 8.0, 28.0)
	} else {
		(h, 0.0)
	};
	// From under its translucent hairline.
	for y in ((top + 2.0) * scale) as u32..(foot * scale) as u32 {
		// The rim of its round corners is blended with what is behind it.
		let rim = if y as f32 / scale < foot - corner {
			0.0
		} else {
			corner
		};
		for x in ((left + rim) * scale).ceil() as u32..((right - rim) * scale) as u32 {
			let (ink, bare) = (shown.pixel(x, y).0, plain.pixel(x, y).0);
			let off = (0..3).map(|c| ink[c].abs_diff(bare[c])).max().unwrap_or(0);
			assert!(off < 4, "{at}: a row shows through the dock at {x}, {y}: {ink:?}, not {bare:?}");
		}
	}
}

#[test]
fn attention_rows_stay_behind_carlys_dock() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		assert_eq!(sheet(&mut session).0, "large", "a busy list opens at full height");
		assert_dock_clear(&mut session, w, h, &format!("{w} large"));
		for dy in [23.0, 41.0] {
			scroll(&mut session, w, h, dy);
			assert_dock_clear(&mut session, w, h, &format!("{w} scrolled"));
		}
		scroll(&mut session, w, h, 4000.0);
		let ui = &session.app().ui;
		let row = *ui
			.query_all(".at-row")
			.expect("rows")
			.last()
			.expect("a row");
		let bottom = ui.rect_now(row).raw().bottom();
		let [_, dock, ..] = edges(&mut session, ".at-sheet .ps-foot");
		assert!(bottom <= dock, "{w}: the last row ends at {bottom}, under the dock at {dock}");
		scroll(&mut session, w, h, -4000.0);
		to_medium(&mut session, w, h);
		assert_dock_clear(&mut session, w, h, &format!("{w} medium"));
	}
}

/// At Medium the scaled sheet leaves the foot short of its visible edge by a
/// fraction of a pixel: three pixels a point, a line of the rows shows there
/// unless the dock runs on past it. What takes a touch, the other tests check.
#[test]
fn no_line_of_a_row_shows_under_carlys_dock_at_half_height() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, _) = PHONES[1];
	let mut session = busy(&dir, w, h);
	run(&mut session, "appearance light");
	run(&mut session, &format!("size {w} {h} 3"));
	to_medium(&mut session, w, h);
	assert_dock_opaque(&mut session, w, h, "half height");
}

#[test]
fn a_tap_on_carlys_dock_never_opens_the_row_behind_it() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		for medium in [false, true] {
			if medium {
				to_medium(&mut session, w, h);
			}
			let [left, top, right, _] = edges(&mut session, ".at-sheet .ps-foot");
			for x in [left + 6.0, w / 2.0, right - 6.0] {
				run(&mut session, &format!("touch tap 1 {x} {}", top + 5.0));
				run(&mut session, "wait 400");
				assert_eq!(sheet(&mut session).1, 1, "{w}: a tap on the dock at {x} opened a row");
			}
			let [x, y, right, bottom] = edges(&mut session, ".at-sheet .at-face");
			run(&mut session, &format!("touch tap 1 {} {}", x.midpoint(right), y.midpoint(bottom)));
			run(&mut session, "wait 700");
			assert_eq!(sheet(&mut session).1, 2, "{w}: a tap on a row opens it");
			run(&mut session, r#"click ".at-sheet .ps-back""#);
			run(&mut session, "wait 700");
		}
		assert_eq!(sheet(&mut session).0, "medium", "Back returns to the height it was left at");
	}
}

/// The demo computer offers no Carly: the sheet has no dock to hide rows, and
/// no page for an answer of hers.
#[test]
fn without_carly_the_list_runs_to_the_sheets_end() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = boot(&dir, w, h);
		for line in ["phone demo", "click .tr-skip", "wait 400"] {
			run(&mut session, line);
		}
		fill(&mut session);
		open(&mut session);
		assert_eq!(sheet(&mut session).0, "large", "{w}: a busy list opens at full height");
		assert_list_to_the_end(&mut session, w, h, &format!("{w} large"));
		to_medium(&mut session, w, h);
		assert_list_to_the_end(&mut session, w, h, &format!("{w} medium"));

		// A scheduled task of hers ends meanwhile.
		run(&mut session, r#"carly task run 1 "All green""#);
		run(&mut session, "alert bell");
		run(&mut session, "wait 900");
		assert_eq!(sheet(&mut session).1, 1, "{w}: her page opened without her");

		// Off the demo computer, the bell brings her back.
		let app = session.app();
		app.session.switch_host(tern::session::hosts::LOCAL);
		app.render();
		run(&mut session, "inbox");
		run(&mut session, "wait 900");
		let [_, top, _, bottom] = edges(&mut session, ".at-sheet .cy-pill");
		assert!(bottom > top && bottom <= h, "{w}: her field shows from {top} to {bottom}");
	}
}

/// No foot shows, and the list takes the touches in the last of the sheet,
/// where the dock would be.
fn assert_list_to_the_end(session: &mut Session<Tern>, w: f32, h: f32, at: &str) {
	let ui = &session.app().ui;
	assert!(!ui.visible(one(ui, ".at-sheet .ps-foot")), "{at}: an empty foot shows");
	let list = one(ui, ".at-sheet .at-list");
	for up in (12..48).step_by(4) {
		let hit = ui.hit_test(w / 2.0, h - up as f32);
		assert!(
			hit.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|node| node == list)),
			"{at}: the list ends more than {up} px over the sheet's end"
		);
	}
}

#[test]
fn a_new_notification_keeps_the_sheets_height_and_place() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		scroll(&mut session, w, h, 260.0);
		let [_, dock, ..] = edges(&mut session, ".at-sheet .ps-foot");
		let (row, y) = row_in_sight(&mut session, dock);
		// It goes in at the top of the list, above what is being read.
		run(&mut session, r#"alert waiting "Needs your permission""#);
		run(&mut session, "wait 900");
		let ui = &session.app().ui;
		let now = ui.rect_now(row).raw().y;
		assert!((now - y).abs() < 1.0, "{w}: the row being read moved from {y} to {now}");
		assert_eq!(sheet(&mut session).0, "large");

		scroll(&mut session, w, h, -4000.0);
		to_medium(&mut session, w, h);
		let [_, before, ..] = edges(&mut session, ".at-sheet");
		run(&mut session, r#"alert finished "Done with the parser""#);
		run(&mut session, "wait 900");
		let [_, after, ..] = edges(&mut session, ".at-sheet");
		assert!((after - before).abs() < 1.0, "{w}: the sheet moved from {before} to {after}");
	}
}

#[test]
fn a_short_attention_list_stays_low_as_it_fills() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, _) = PHONES[1];
	let mut session = boot(&dir, w, h);
	open(&mut session);
	assert_eq!(sheet(&mut session).0, "medium", "nothing listed: a small sheet");
	run(&mut session, r#"click ".at-sheet .ps-done""#);
	run(&mut session, "alert bell");
	open(&mut session);
	assert_eq!(sheet(&mut session).0, "medium", "one entry: a small sheet");
	let [_, top, ..] = edges(&mut session, ".at-sheet");
	assert!(top > h * 0.4, "one entry leaves the pane in sight: {top}");
	for line in [
		r#"alert waiting "Needs you""#,
		r#"alert failed "Failed""#,
		r#"alert finished "Finished""#,
		"wait 900",
	] {
		run(&mut session, line);
	}
	let [_, top, ..] = edges(&mut session, ".at-sheet");
	assert!(top > h * 0.4, "arriving entries threw the sheet up to {top}");
}

#[test]
fn a_short_list_opened_over_the_keyboard_stays_low_as_it_fills() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[0];
	let mut session = boot(&dir, w, h);
	run(&mut session, "alert bell");
	keyboard_up(&mut session, w, h - keyboard);
	open(&mut session);
	assert_eq!(sheet(&mut session).0, "large", "no room for Medium over the keyboard");
	keyboard_down(&mut session, w, h);
	let [_, low, ..] = edges(&mut session, ".at-sheet");
	assert!(low > h * 0.4, "one entry leaves the pane in sight: {low}");
	for _ in 0..4 {
		for line in ["tab new", "ready", r#"alert failed "Failed""#, "wait 900"] {
			run(&mut session, line);
		}
	}
	let [_, top, ..] = edges(&mut session, ".at-sheet");
	assert!(top > h * 0.4, "arriving entries threw the sheet up to {top}");
	assert_eq!(sheet(&mut session).0, "medium");
}

/// Over the keyboard the sheet has no home indicator to clear, so the same
/// list asks for less there than it does once the keyboard has gone.
#[test]
fn a_list_too_tall_for_half_height_opens_full_over_the_keyboard_too() {
	let (w, h, keyboard) = PHONES[1];
	let filled = |dir: &tempfile::TempDir| {
		let mut session = boot(dir, w, h);
		for tab in 0..4 {
			if tab > 0 {
				run(&mut session, "tab new");
				run(&mut session, "ready");
			}
			run(&mut session, r#"alert failed "Failed""#);
		}
		session
	};
	let dir = tempfile::tempdir().expect("shots");
	let mut session = filled(&dir);
	open(&mut session);
	assert_eq!(sheet(&mut session).0, "large", "a little too tall for half height");
	let [_, full, ..] = edges(&mut session, ".at-sheet");
	let size = format!("size {w} {h} 1");
	// What the host says of a keyboard leaving, in either order.
	for leaving in [["phone keyboard off", "home-indicator 34", &size], [
		&size,
		"home-indicator 34",
		"phone keyboard off",
	]] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = filled(&dir);
		keyboard_up(&mut session, w, h - keyboard);
		open(&mut session);
		for line in leaving {
			run(&mut session, line);
		}
		run(&mut session, "wait 900");
		let [_, top, ..] = edges(&mut session, ".at-sheet");
		assert!((top - full).abs() < 1.0, "{leaving:?}: at {top}, not {full}");
		assert_eq!(sheet(&mut session).0, "large", "{leaving:?}");
	}
}

#[test]
fn a_cleared_list_comes_back_at_the_height_it_had() {
	for (w, h, _) in PHONES {
		for detent in ["large", "medium"] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = busy(&dir, w, h);
			if detent == "medium" {
				to_medium(&mut session, w, h);
			}
			let [_, before, ..] = edges(&mut session, ".at-sheet");
			clear(&mut session);
			let [_, empty, ..] = edges(&mut session, ".at-sheet");
			assert!(empty > h * 0.4, "{w}: nothing listed leaves the pane in sight: {empty}");
			undo(&mut session);
			let [_, after, ..] = edges(&mut session, ".at-sheet");
			assert!((after - before).abs() < 1.0, "{w} {detent}: back at {after}, not {before}");
			assert_eq!(sheet(&mut session).0, detent, "{w}");
		}
	}
}

#[test]
fn a_cleared_list_leaves_the_sheet_low_in_every_language() {
	let (w, h, _) = PHONES[0];
	let (mut high, mut hidden) = (Vec::new(), Vec::new());
	// The longest words for an empty list, over either kind of home button.
	for locale in ["de", "fil", "hi", "kk"] {
		for home in [0, 34] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = boot(&dir, w, h);
			run(&mut session, &format!("locale {locale}"));
			run(&mut session, &format!("home-indicator {home}"));
			fill(&mut session);
			open(&mut session);
			let [_, before, ..] = edges(&mut session, ".at-sheet");
			clear(&mut session);
			let [_, empty, ..] = edges(&mut session, ".at-sheet");
			if empty < h * 0.4 {
				high.push(format!("{locale}, home indicator {home}: at {empty}"));
			}
			let [_, _, _, words] = edges(&mut session, ".at-sheet .at-empty-s");
			let [_, dock, ..] = edges(&mut session, ".at-sheet .ps-foot");
			if words > dock {
				hidden.push(format!("{locale}, home indicator {home}: to {words}, dock at {dock}"));
			}
			undo(&mut session);
			let [_, after, ..] = edges(&mut session, ".at-sheet");
			assert!((after - before).abs() < 1.0, "{locale}: back at {after}, not {before}");
		}
	}
	assert!(high.is_empty(), "an empty sheet covers the pane: {high:#?}");
	assert!(hidden.is_empty(), "the dock covers the words of an empty sheet: {hidden:#?}");
}

#[test]
fn a_cleared_list_stays_low_as_it_fills_again() {
	for (w, h, _) in PHONES {
		for dragged in [false, true] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = busy(&dir, w, h);
			if dragged {
				to_medium(&mut session, w, h);
				drag(&mut session, w, 70.0);
				assert_eq!(sheet(&mut session).0, "large");
			}
			clear(&mut session);
			// Undo has gone: what arrives now is a new list.
			run(&mut session, "wait 12000");
			for n in 1..=6 {
				for line in ["tab new", "ready", r#"alert failed "Failed""#, "wait 900"] {
					run(&mut session, line);
				}
				let [_, top, ..] = edges(&mut session, ".at-sheet");
				assert!(top > h * 0.4, "{w}, dragged {dragged}: entry {n} threw it up to {top}");
			}
		}
	}
}

#[test]
fn undo_after_a_new_notification_brings_a_cleared_list_back_at_its_height() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, _) = PHONES[1];
	let mut session = busy(&dir, w, h);
	let [_, before, ..] = edges(&mut session, ".at-sheet");
	clear(&mut session);
	run(&mut session, "alert bell");
	run(&mut session, "wait 900");
	let [_, low, ..] = edges(&mut session, ".at-sheet");
	assert!(low > h * 0.4, "one new entry leaves the pane in sight: {low}");
	undo(&mut session);
	let [_, after, ..] = edges(&mut session, ".at-sheet");
	assert!((after - before).abs() < 1.0, "back at {after}, not {before}");
}

#[test]
fn a_list_cleared_over_the_keyboard_comes_back_at_full_height() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[1];
	let mut session = busy(&dir, w, h);
	run(&mut session, r#"click ".at-sheet .ps-done""#);
	run(&mut session, "wait 900");
	keyboard_up(&mut session, w, h - keyboard);
	open(&mut session);
	clear(&mut session);
	keyboard_down(&mut session, w, h);
	undo(&mut session);
	assert_eq!(sheet(&mut session).0, "large");
	let [_, top, ..] = edges(&mut session, ".at-sheet");
	assert!(top < h * 0.2, "the busy list came back low, at {top}");
}

/// Muting the busiest tab over the keyboard leaves a list short enough to
/// lower the sheet; taken back, the list is as tall as it was.
#[test]
fn a_mute_taken_back_over_the_keyboard_leaves_the_list_at_full_height() {
	let dir = tempfile::tempdir().expect("shots");
	// The largest iPhone: over its keyboard one entry fits half height.
	let (w, h, keyboard) = (440.0, 956.0, 346.0);
	let mut session = boot(&dir, w, h);
	for line in [
		"alert bell",
		"tab new",
		"ready",
		"alert bell",
		r#"alert finished "Finished""#,
		r#"alert failed "Failed""#,
		r#"alert waiting "Needs you""#,
	] {
		run(&mut session, line);
	}
	keyboard_up(&mut session, w, h - keyboard);
	open(&mut session);
	assert_eq!(sheet(&mut session).0, "large", "too tall for half height");
	let rows = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		ui.query_all(".at-row").expect("selector").len()
	};
	let listed = rows(&mut session);
	// Swiped right, a row uncovers Mute; all the way, it mutes.
	let [x, y, right, bottom] = edges(&mut session, ".at-sheet .at-face");
	let y = y.midpoint(bottom);
	for line in [
		format!("touch down 1 {} {y}", x + 20.0),
		format!("touch move 1 {} {y} steps 12", right - 10.0),
		format!("touch up 1 {} {y}", right - 10.0),
		"wait 900".to_owned(),
	] {
		run(&mut session, &line);
	}
	assert_eq!(rows(&mut session), 1, "the muted tab's entries go");
	assert_eq!(sheet(&mut session).0, "medium", "what is left fits");
	undo(&mut session);
	assert_eq!(rows(&mut session), listed, "and come back");
	keyboard_down(&mut session, w, h);
	assert_eq!(sheet(&mut session).0, "large");
}

#[test]
fn a_busy_list_left_low_returns_there_after_the_keyboard() {
	for (w, h, keyboard) in PHONES {
		for asked in [false, true] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = busy(&dir, w, h);
			to_medium(&mut session, w, h);
			let [_, before, ..] = edges(&mut session, ".at-sheet");
			run(&mut session, "click .cy-input");
			keyboard_up(&mut session, w, h - keyboard);
			assert_eq!(sheet(&mut session).0, "large", "{w}: raised over the keyboard");
			if asked {
				ask(&mut session);
			}
			keyboard_down(&mut session, w, h);
			if asked {
				back(&mut session);
			}
			assert_eq!(sheet(&mut session).0, "medium", "{w}, asked {asked}");
			let [_, after, ..] = edges(&mut session, ".at-sheet");
			assert!((after - before).abs() < 1.0, "{w}, asked {asked}: at {after}, not {before}");
		}
	}
}

#[test]
fn back_over_the_keyboard_lowers_the_list_only_once_it_has_gone() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[1];
	let mut session = busy(&dir, w, h);
	to_medium(&mut session, w, h);
	run(&mut session, "click .cy-input");
	keyboard_up(&mut session, w, h - keyboard);
	ask(&mut session);
	back(&mut session);
	assert_eq!(sheet(&mut session).0, "large", "the keyboard is still up");
	keyboard_down(&mut session, w, h);
	assert_eq!(sheet(&mut session).0, "medium");
}

#[test]
fn a_height_picked_over_the_keyboard_outlasts_it() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[1];
	let mut session = busy(&dir, w, h);
	to_medium(&mut session, w, h);
	run(&mut session, "click .cy-input");
	keyboard_up(&mut session, w, h - keyboard);
	to_medium(&mut session, w, h - keyboard);
	drag(&mut session, w, 70.0);
	assert_eq!(sheet(&mut session).0, "large", "dragged back up over the keyboard");
	keyboard_down(&mut session, w, h);
	assert_eq!(sheet(&mut session).0, "large", "the user's own pick stays");
}

#[test]
fn a_short_list_pulled_up_over_the_keyboard_is_low_again_without_it() {
	let (w, h, keyboard) = PHONES[1];
	let over = h - keyboard;
	for scrolled in [false, true] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = boot(&dir, w, h);
		for line in
			[r#"alert failed "Failed""#, "alert bell", "tab new", "ready", r#"alert failed "Failed""#]
		{
			run(&mut session, line);
		}
		open(&mut session);
		assert_eq!(sheet(&mut session).0, "medium", "three entries fit half height");
		run(&mut session, "click .cy-input");
		keyboard_up(&mut session, w, over);
		to_medium(&mut session, w, over);
		if scrolled {
			run(&mut session, &format!("move {} {}", w / 2.0, over * 0.7));
			run(&mut session, "wheel 0 60");
			run(&mut session, "wait 900");
		} else {
			drag(&mut session, w, 70.0);
		}
		assert_eq!(sheet(&mut session).0, "large", "pulled up, scrolled {scrolled}");
		keyboard_down(&mut session, w, h);
		assert_eq!(sheet(&mut session).0, "medium", "it fits again, scrolled {scrolled}");
		for line in ["tab new", "ready", r#"alert failed "Failed""#, "wait 900"] {
			run(&mut session, line);
		}
		let [_, top, ..] = edges(&mut session, ".at-sheet");
		assert!(top > h * 0.4, "scrolled {scrolled}: a new entry threw it up to {top}");
	}
}

#[test]
fn a_list_left_low_returns_there_after_turning_the_phone_over_the_keyboard() {
	// The smallest iPhone keeps the sheet on its side, too short for Medium
	// there; an opened foldable has room for it both ways.
	for (w, h, keyboard, shell) in
		[(320.0, 568.0, 253.0, "phone"), (700.0, 840.0, 330.0, "phone unfolded")]
	{
		let dir = tempfile::tempdir().expect("shots");
		let mut session = boot(&dir, w, h);
		run(&mut session, shell);
		fill(&mut session);
		open(&mut session);
		to_medium(&mut session, w, h);
		let [_, before, ..] = edges(&mut session, ".at-sheet");
		run(&mut session, "click .cy-input");
		keyboard_up(&mut session, w, h - keyboard);
		assert_eq!(sheet(&mut session).0, "large", "{w}: raised over the keyboard");
		resize(&mut session, h, w - 170.0);
		assert_eq!(sheet(&mut session).0, "large", "{w}: turned, the keyboard still up");
		// The system's bars take their part of the height.
		keyboard_down(&mut session, h, w - 24.0);
		if shell == "phone unfolded" {
			let [_, top, ..] = edges(&mut session, ".at-sheet");
			assert_eq!(sheet(&mut session).0, "medium", "{w}: on its side without the keyboard");
			assert!(top > w * 0.3, "{w}: Medium on its side leaves the pane in sight: {top}");
		}
		resize(&mut session, w, h);
		assert_eq!(sheet(&mut session).0, "medium", "{w}: turned back");
		let [_, after, ..] = edges(&mut session, ".at-sheet");
		assert!((after - before).abs() < 1.0, "{w}: turned back at {after}, not {before}");
		// Her field may keep the focus once the keyboard has gone: turning the
		// phone then shrinks the window with no keyboard up.
		resize(&mut session, h, w - 24.0);
		if shell == "phone unfolded" {
			assert_eq!(sheet(&mut session).0, "medium", "{w}: turned again, no keyboard");
		}
	}
}

/// Split screen can take part of the window while the keyboard is up.
#[test]
fn a_list_left_low_returns_there_as_the_keyboard_leaves_a_shorter_window() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[1];
	let mut session = busy(&dir, w, h);
	to_medium(&mut session, w, h);
	run(&mut session, "click .cy-input");
	keyboard_up(&mut session, w, h - keyboard);
	assert_eq!(sheet(&mut session).0, "large", "raised over the keyboard");
	keyboard_down(&mut session, w, 700.0);
	assert_eq!(sheet(&mut session).0, "medium", "the keyboard has gone");
	// Shorter again, her field still in focus: no keyboard, nothing to rise for.
	resize(&mut session, w, 660.0);
	assert_eq!(sheet(&mut session).0, "medium", "no keyboard came");
}

/// The list and the page over it keep heights of their own.
#[test]
fn a_height_dragged_on_a_notification_is_not_the_lists() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		let message = "Needs your permission to run the build. ".repeat(40);
		run(&mut session, &format!("alert waiting \"{message}\""));
		run(&mut session, "wait 900");
		for list in ["large", "medium"] {
			if list == "medium" {
				to_medium(&mut session, w, h);
			}
			let [x, y, right, bottom] = edges(&mut session, ".at-sheet .at-face");
			let (x, y) = (x.midpoint(right), y.midpoint(bottom));
			run(&mut session, &format!("touch tap 1 {x} {y}"));
			run(&mut session, "wait 900");
			to_medium(&mut session, w, h);
			if list == "medium" {
				drag(&mut session, w, 70.0);
				assert_eq!(sheet(&mut session).0, "large", "{w}: the page is dragged up");
			}
			back(&mut session);
			assert_eq!(sheet(&mut session).0, list, "{w}: the list keeps its own height");
		}
	}
}

#[test]
fn reading_on_in_a_notification_leaves_the_list_low_on_back() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		let message = "Needs your permission to run the build. ".repeat(40);
		run(&mut session, &format!("alert waiting \"{message}\""));
		run(&mut session, "wait 900");
		to_medium(&mut session, w, h);
		let [x, y, right, bottom] = edges(&mut session, ".at-sheet .at-face");
		let (x, y) = (x.midpoint(right), y.midpoint(bottom));
		run(&mut session, &format!("touch tap 1 {x} {y}"));
		run(&mut session, "wait 900");
		assert_eq!(sheet(&mut session), ("large".to_owned(), 2), "{w}: its page rises");
		to_medium(&mut session, w, h);
		run(&mut session, &format!("move {} {}", w / 2.0, h * 0.7));
		run(&mut session, "wheel 0 60");
		run(&mut session, "wait 900");
		assert_eq!(sheet(&mut session).0, "large", "{w}: scrolling raises the page");
		back(&mut session);
		assert_eq!(sheet(&mut session).0, "medium", "{w}");
	}
}

#[test]
fn a_nudge_on_carlys_answer_leaves_a_short_list_low_as_it_fills() {
	let dir = tempfile::tempdir().expect("shots");
	let (w, h, keyboard) = PHONES[0];
	let mut session = boot(&dir, w, h);
	run(&mut session, "alert bell");
	open(&mut session);
	run(&mut session, "click .cy-input");
	keyboard_up(&mut session, w, h - keyboard);
	assert_eq!(sheet(&mut session).0, "large", "no room for Medium over the keyboard");
	ask(&mut session);
	keyboard_down(&mut session, w, h);
	let [_, top, ..] = edges(&mut session, ".at-sheet .ps-grab");
	drag(&mut session, w, top + 39.0);
	assert_eq!(sheet(&mut session).0, "large", "a nudge lands where it was");
	back(&mut session);
	for _ in 0..4 {
		for line in ["tab new", "ready", r#"alert failed "Failed""#, "wait 900"] {
			run(&mut session, line);
		}
	}
	let [_, top, ..] = edges(&mut session, ".at-sheet");
	assert!(top > h * 0.4, "arriving entries threw the sheet up to {top}");
	assert_eq!(sheet(&mut session).0, "medium");
}

/// Clears the list from the header.
fn clear(session: &mut Session<Tern>) {
	run(session, r##"click "#tn-at-clear""##);
	run(session, "wait 900");
	let ui = &session.app().ui;
	assert!(ui.query_all(".at-row").expect("selector").is_empty(), "Clear empties the list");
}

/// Takes Clear back from its toast.
fn undo(session: &mut Session<Tern>) {
	run(session, r#"click ".ps-undo .toast-act""#);
	run(session, "wait 900");
	let ui = &session.app().ui;
	assert!(!ui.query_all(".at-row").expect("selector").is_empty(), "Undo restores the list");
}

#[test]
fn attention_rows_stay_reachable_over_the_keyboard() {
	for (w, h, keyboard) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		let h = h - keyboard;
		run(&mut session, "click .cy-input");
		keyboard_up(&mut session, w, h);
		let [_, _, _, pill] = edges(&mut session, ".at-sheet .cy-pill");
		assert!(pill <= h, "{w}: Carly's field ends at {pill}, under the keyboard at {h}");
		assert_dock_clear(&mut session, w, h, &format!("{w} keyboard"));
		scroll(&mut session, w, h, 4000.0);
		let [_, dock, ..] = edges(&mut session, ".at-sheet .ps-foot");
		let ui = &session.app().ui;
		let last = *ui
			.query_all(".at-row")
			.expect("rows")
			.last()
			.expect("a row");
		let r = ui.rect_now(last).raw();
		assert!(r.bottom() <= dock, "{w}: the last row ends under the dock");
		let (x, y) = (r.center().x, r.center().y);
		run(&mut session, &format!("touch tap 1 {x} {y}"));
		run(&mut session, "wait 700");
		assert_eq!(sheet(&mut session).1, 2, "{w}: the last row opens over the keyboard");
	}
}

#[test]
fn carlys_answer_leaves_the_sheets_header_to_a_finger() {
	for (w, h, _) in PHONES {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = busy(&dir, w, h);
		run(&mut session, r#"carly ask "why did it fail?""#);
		let reply = format!("carly reply \"{}\"", "The build stops at the parser. ".repeat(30));
		run(&mut session, &reply);
		run(&mut session, "wait 800");
		to_medium(&mut session, w, h);
		for button in [".at-sheet .ps-back", ".at-sheet .at-chat", ".at-sheet .ps-done"] {
			let [x, y, right, bottom] = edges(&mut session, button);
			let (x, y) = (x.midpoint(right), y.midpoint(bottom));
			let ui = &session.app().ui;
			let node = one(ui, button);
			assert!(
				ui.hit_test(x, y)
					.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|n| n == node)),
				"{w}: her answer covers {button}"
			);
		}
		let [_, _, _, head] = edges(&mut session, ".at-sheet .ps-head");
		let [_, card, _, end] = edges(&mut session, ".at-sheet .cy-card");
		let [_, pill, ..] = edges(&mut session, ".at-sheet .cy-pill");
		assert!(card >= head - 1.0 && end <= pill, "{w}: her answer fits between header and field");
	}
}

/// Back drops its name where it would push the title and Done out, and says
/// it to a screen reader still; with room it keeps it.
#[test]
fn a_long_name_on_back_leaves_the_title_and_done_in_the_header() {
	for (w, h, _) in PHONES {
		for (locale, needs_you) in [("en", "Needs you"), ("de", "Braucht deine Aufmerksamkeit")] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = boot(&dir, w, h);
			run(&mut session, &format!("locale {locale}"));
			run(&mut session, "alert bell");
			open(&mut session);
			ask(&mut session);
			let named = assert_head_fits(&mut session, w, &format!("{w} {locale}: Carly"));
			assert_eq!(named, locale == "en", "{w} {locale}: Back shows its name");
			let ui = &session.app().ui;
			let back = one(ui, ".at-sheet .ps-back");
			let label = ui
				.attr(back, "aria-label")
				.and_then(|name| name.text())
				.expect("a name");
			assert!(label.contains(needs_you), "{w} {locale}: Back is {label:?}");
		}
	}
}

/// Only Needs you narrows Back to its arrow: a terminal's History, whose title
/// Russian leaves no room on the small phone, gives Back its name's width.
#[test]
fn back_keeps_its_width_in_other_sheets() {
	let (w, h, _) = PHONES[0];
	let dir = tempfile::tempdir().expect("shots");
	let mut session = boot(&dir, w, h);
	run(&mut session, "locale ru");
	for line in [
		format!("touch down 1 {} {}", w / 2.0, h * 0.7),
		"wait 600".to_owned(),
		format!("touch up 1 {} {}", w / 2.0, h * 0.7),
		"wait 600".to_owned(),
		r#"click ".ps-row[data-key=history]""#.to_owned(),
		"wait 900".to_owned(),
	] {
		run(&mut session, &line);
	}
	assert_eq!(sheet(&mut session).1, 2, "History is a page");
	let ui = &session.app().ui;
	let back = ui.box_size(one(ui, ".ps-sheet .ps-back")).w;
	let name = ui.box_size(one(ui, ".ps-sheet .ps-back-t")).w;
	assert!(back >= name, "Back takes {back} px, its name {name}");
}

/// The pushed page's Back, title and Done lie in the window beside each
/// other, the title whole; whether Back shows its name.
fn assert_head_fits(session: &mut Session<Tern>, w: f32, at: &str) -> bool {
	let [left, top, back, bottom] = edges(session, ".ps-sheet .ps-back");
	let [title, _, title_end, _] = edges(session, ".ps-sheet .ps-title");
	let [done, _, right, _] = edges(session, ".ps-sheet .ps-done");
	assert!(left >= 0.0 && back <= title + 0.5, "{at}: Back {left} to {back}, title at {title}");
	assert!(title_end <= done + 0.5, "{at}: the title ends at {title_end}, Done starts at {done}");
	assert!(right <= w, "{at}: Done ends at {right}");
	let ui = &session.app().ui;
	let node = one(ui, ".ps-sheet .ps-title");
	let (shown, text) = (ui.box_size(node).w, ui.scroll_size(node).w);
	assert!(shown > 0.0 && text <= shown + 0.5, "{at}: the title shows {shown} of {text}px");
	let [_, name, _, name_end] = edges(session, ".ps-sheet .ps-back-t");
	name >= top - 0.5 && name_end <= bottom + 0.5
}

#[test]
fn buttons_take_a_whole_fingertip_in_every_language() {
	let mut short = Vec::new();
	for (w, h, _) in PHONES {
		// Chinese and Arabic have the shortest words for Copy, Chat and Done.
		for locale in ["en", "zh-Hans", "ar"] {
			let dir = tempfile::tempdir().expect("shots");
			let mut session = boot(&dir, w, h);
			run(&mut session, &format!("locale {locale}"));
			run(&mut session, "alert bell");
			open(&mut session);
			let mut check = |session: &mut Session<Tern>, button: &str| {
				let detent = sheet(session).0;
				let [wide, tall] = touch_size(session, button);
				if wide < 44.0 || tall < 44.0 {
					short.push(format!("{w} {locale} {detent}: {button} takes {wide}x{tall}px"));
				}
			};
			check(&mut session, ".at-sheet .at-clear");
			// Asked in her field about a shell at its prompt, her code offers Run
			// in.
			run(&mut session, "ready");
			run(&mut session, "click .cy-input");
			run(&mut session, r#"carly ask "how do I build?""#);
			run(
				&mut session,
				concat!(
					r#"carly reply "```sh\ncargo build\n```\n\n```mermaid\ngraph LR; A-->B\n```\n\n"#,
					r#"```obj\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n```""#,
				),
			);
			run(&mut session, "wait 800");
			for medium in [false, true] {
				if medium {
					to_medium(&mut session, w, h);
				}
				for button in [".at-sheet .ps-back", ".at-sheet .at-chat", ".at-sheet .ps-done"] {
					check(&mut session, button);
				}
				for button in [
					".at-sheet .cy-run",
					".at-sheet .code-copy",
					".at-sheet .mfig-open",
					".at-sheet .m3d-reset",
				] {
					let ui = &mut session.app().ui;
					let node = one(ui, button);
					ui.scroll_into_view(node, stencil_ui::ScrollBlock::Center);
					run(&mut session, "wait 300");
					check(&mut session, button);
				}
			}
		}
	}
	assert!(short.is_empty(), "{short:#?}");
}

/// How wide and tall the one shown `button` takes touches through its middle
/// (px), what its ancestors clip left out.
fn touch_size(session: &mut Session<Tern>, button: &str) -> [f32; 2] {
	const STEP: f32 = 0.25;
	let [left, top, right, bottom] = edges(session, button);
	let (x, y) = (left.midpoint(right), top.midpoint(bottom));
	let ui = &session.app().ui;
	let node = one(ui, button);
	let hit = |x, y| {
		ui.hit_test(x, y)
			.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|n| n == node))
	};
	let steps = |from: f32, to: f32| {
		(0..((to - from) / STEP) as u32).map(move |i| from + (i as f32 + 0.5) * STEP)
	};
	let wide = steps(left, right).filter(|&x| hit(x, y)).count();
	let tall = steps(top, bottom).filter(|&y| hit(x, y)).count();
	[wide as f32 * STEP, tall as f32 * STEP]
}

/// The first row wholly over the dock past the header: the row and its top.
fn row_in_sight(session: &mut Session<Tern>, dock: f32) -> (stencil_ui::NodeId, f32) {
	let [_, _, _, head] = edges(session, ".at-sheet .ps-head");
	let ui = &session.app().ui;
	ui.query_all(".at-row")
		.expect("rows")
		.into_iter()
		.find_map(|row| {
			let r = ui.rect_now(row).raw();
			(r.y >= head && r.bottom() <= dock).then_some((row, r.y))
		})
		.expect("a row in sight")
}

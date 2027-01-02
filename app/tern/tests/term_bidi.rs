//! End-to-end bidirectional terminal behaviour through Tern's real session:
//! logical selection and copying, links, find, IME, phone touch, scrollback,
//! alternate screen, resizing, split panes and accessibility.
//!
//! Fed output comes from the harness stand-in, so the rows land at the same
//! cells whatever the machine's shell and prompt.

use std::path::Path;

use serde_json::Value;
use stencil_harness::{Session, Viewport};
use stencil_ui::{
	NodeId,
	a11y::accesskit::{Node as AkNode, NodeId as AkId, Role},
	gfx::Rect,
};
use tern::view::Tern;

const DESKTOP: Viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
const PHONE: Viewport = Viewport { width: 390.0, height: 844.0, scale: 3.0 };

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Value {
	let (result, _) = session.control(line);
	match result {
		Ok(value) => value.unwrap_or(Value::Null),
		Err(error) => panic!("{line}: {error}"),
	}
}

fn state(session: &mut Session<Tern>) -> Value {
	run(session, "state")
}

fn selected(session: &mut Session<Tern>) -> Option<String> {
	state(session)["focused"]["selection"]
		.as_str()
		.map(str::to_owned)
}

fn boot(name: &str, cwd: Option<&Path>, out: &Path, viewport: Viewport) -> Session<Tern> {
	let args = cwd
		.map_or_else(Vec::new, |cwd| vec![String::from("--dir"), cwd.to_string_lossy().into_owned()]);
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	session
		.open(name, out.to_path_buf(), viewport, false, "")
		.expect("tern boots");
	session
}

fn desktop(name: &str, dir: &tempfile::TempDir) -> Session<Tern> {
	let mut session = boot(name, None, dir.path(), DESKTOP);
	run(&mut session, "ready");
	session
}

fn phone(name: &str, dir: &tempfile::TempDir) -> Session<Tern> {
	let mut session = boot(name, None, dir.path(), PHONE);
	run(&mut session, "phone");
	run(&mut session, "ready");
	session
}

/// Feeds `bytes` into the focused pane as its program's output.
fn feed(session: &mut Session<Tern>, dir: &tempfile::TempDir, bytes: &str) {
	let file = dir.path().join("output");
	std::fs::write(&file, bytes).expect("write terminal output");
	let path = file.to_str().expect("a UTF-8 path");
	run(session, &format!("feed {path:?}"));
}

/// Clears the screen and scrollback and shows `rows` from the top.
fn clear_rows(session: &mut Session<Tern>, dir: &tempfile::TempDir, rows: &str) {
	feed(session, dir, &format!("\\e[3J\\e[2J\\e[H{rows}"));
}

fn focused_grid(session: &mut Session<Tern>) -> (u64, NodeId, stencil_termview::GridHandle) {
	let app = session.app();
	let id = app.session.focus_id().expect("a focused pane");
	let (_, pane, handle) = app
		.stage
		.grid_handles()
		.find(|(pane, ..)| *pane == id)
		.expect("a focused grid");
	(id, pane, handle)
}

fn focused_rows(session: &mut Session<Tern>) -> NodeId {
	let (_, pane, _) = focused_grid(session);
	let rows = session
		.app()
		.ui
		.query_all_in(pane, ".tv-rows")
		.expect("a selector");
	rows.first().copied().expect("a rows element")
}

fn focused_root(session: &mut Session<Tern>) -> NodeId {
	focused_grid(session).2.root()
}

fn find_a11y_node(node: &Value, id: u64) -> Option<&Value> {
	if node["id"].as_u64() == Some(id) {
		return Some(node);
	}
	node["children"]
		.as_array()?
		.iter()
		.find_map(|child| find_a11y_node(child, id))
}

/// The focused terminal's accessible rows, one per document row, trailing
/// empty rows dropped.
fn grid_text(session: &mut Session<Tern>) -> Vec<String> {
	let rows = focused_rows(session);
	let id = stencil_ui::a11y::node_id(rows).0;
	let tree = run(session, "a11y");
	let node = find_a11y_node(&tree, id).expect("the terminal's accessible rows");
	let value = node["value"].as_str().unwrap_or_default();
	let mut lines: Vec<String> = value.split('\n').map(str::to_owned).collect();
	while lines.last().is_some_and(String::is_empty) {
		lines.pop();
	}
	lines
}

/// The centre of drawn cell (`row`, `col`) in viewport px.
fn cell_center(session: &mut Session<Tern>, row: u16, col: u16) -> (f32, f32) {
	let (_, pane, handle) = focused_grid(session);
	let app = session.app();
	let rows = app.ui.query_all_in(pane, ".tv-rows").expect("a selector")[0];
	let rect = app.ui.rect_now(rows).raw();
	let cell = handle
		.get(&app.ui)
		.and_then(|grid| grid.cell())
		.expect("a measured cell")
		.size();
	(rect.x + (f32::from(col) + 0.5) * cell.w, rect.y + (f32::from(row) + 0.5) * cell.h)
}

/// The viewport rectangle of logical cell (`row`, `logical_col`), at the drawn
/// column its row places it.
fn cell_rect(session: &mut Session<Tern>, row: u16, logical_col: u16) -> Rect {
	let (..) = focused_grid(session);
	let app = session.app();
	let id = app.session.focus_id().expect("a focused pane");
	let grid = app.stage.grid(&app.ui, id).expect("a focused grid");
	grid
		.cell_rect(&app.ui, row, logical_col, 1)
		.expect("a drawn cell")
}

fn drag_between(session: &mut Session<Tern>, from: (f32, f32), to: (f32, f32)) {
	let (x0, y0) = from;
	let (x1, y1) = to;
	for line in [
		format!("move {x0:.2} {y0:.2}"),
		format!("down {x0:.2} {y0:.2}"),
		format!("move {x1:.2} {y1:.2}"),
		format!("up {x1:.2} {y1:.2}"),
	] {
		run(session, &line);
	}
}

/// Drags across the drawn columns (`row`, `from_col`..=`to_col`).
fn select_cells(session: &mut Session<Tern>, row: u16, from_col: u16, to_col: u16) {
	let from = cell_center(session, row, from_col);
	let to = cell_center(session, row, to_col);
	drag_between(session, from, to);
}

/// Drags from logical column `from` to logical column `to` on visible `row`,
/// using the drawn position each logical cell has.
fn select_logical_cells(session: &mut Session<Tern>, row: u16, from: u16, to: u16) {
	select_logical_span(session, (row, from), (row, to));
}

/// Drags from logical cell `from` to logical cell `to`, each (row, column).
fn select_logical_span(session: &mut Session<Tern>, from: (u16, u16), to: (u16, u16)) {
	let a = cell_rect(session, from.0, from.1).center();
	let b = cell_rect(session, to.0, to.1).center();
	drag_between(session, (a.x, a.y), (b.x, b.y));
}

/// Focuses pane `id` directly; the world `focus` command settles on every
/// visible pane's prompt, which a fed stand-in never shows.
fn focus_pane(session: &mut Session<Tern>, id: u64) {
	session.app().session.focus(id);
	session.app().render();
	run(session, "wait 100");
}

fn dblclick_at(session: &mut Session<Tern>, x: f32, y: f32) {
	run(session, &format!("dblclick {x:.2} {y:.2}"));
}

fn click_at(session: &mut Session<Tern>, x: f32, y: f32, shift: bool) {
	let shift = if shift { " shift" } else { "" };
	run(session, &format!("click {x:.2} {y:.2}{shift}"));
}

fn move_at(session: &mut Session<Tern>, x: f32, y: f32) {
	run(session, &format!("move {x:.2} {y:.2}"));
}

fn copy_selection(session: &mut Session<Tern>) -> String {
	run(session, "copy");
	let selected = selected(session).expect("a selection to copy");
	assert_eq!(clipboard_text(session), selected, "the clipboard matches the selection");
	selected
}

/// The text of the last copy: a world command's pending host request, else
/// the system log (a clipboard write the app recorded itself).
fn clipboard_text(session: &mut Session<Tern>) -> String {
	let mut requests = Vec::new();
	session.app().ui.drain_host_requests(&mut requests);
	if let Some(text) = requests.iter().rev().find_map(|request| match request {
		stencil_ui::HostRequest::Clipboard { text, .. } => Some(text.clone()),
		_ => None,
	}) {
		return text;
	}
	let system = run(session, "system");
	let log = system["log"].as_array().expect("a system log");
	log.iter()
		.rev()
		.find(|entry| entry["op"] == "clipboard")
		.and_then(|entry| entry["text"].as_str())
		.expect("a clipboard write with text")
		.to_owned()
}

/// Reads the headless clipboard by pasting it into the find field.
fn clipboard_via_find(session: &mut Session<Tern>) -> String {
	run(session, r#"find "x""#);
	run(session, "key Meta+a");
	run(session, "key Meta+v");
	run(session, "wait 50");
	let query = state(session)["find"]["query"]
		.as_str()
		.unwrap_or_default()
		.to_owned();
	run(session, "key Escape");
	run(session, "wait 50");
	query
}

fn file_blocks(session: &mut Session<Tern>) -> Vec<String> {
	// A click opens when its existence check answers, if that is within the
	// click's window: settle it before the wait runs app time past that.
	run(session, "link-read");
	let double_click = stencil_platform::double_click_time().as_millis();
	run(session, &format!("wait {}", double_click + 600));
	run(session, "link-read");
	state(session)["file_blocks"]
		.as_array()
		.expect("the file blocks")
		.iter()
		.filter_map(|block| block["path"].as_str().map(str::to_owned))
		.collect()
}

fn tap(session: &mut Session<Tern>, selector: &str) {
	let app = session.app();
	let node = app.ui.query_all(selector).expect("a selector")[0];
	let at = app.ui.rect_now(node).raw().center();
	run(session, &format!("touch tap 1 {:.2} {:.2}", at.x, at.y));
	run(session, "wait 300");
}

fn hovered_grid(session: &mut Session<Tern>) -> (bool, Option<String>) {
	let root = focused_root(session);
	let app = session.app();
	let url = app.ui.has_class(root, "url");
	let title = app
		.ui
		.attr(root, "title")
		.and_then(|value| value.text())
		.map(|text| text.into_owned());
	(url, title)
}

fn find_query(session: &mut Session<Tern>, query: &str) -> Value {
	run(session, &format!("find {query:?}"));
	state(session)["find"].clone()
}

#[test]
fn right_to_left_rows_select_and_copy_in_logical_order() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-copy", &dir);
	let rows = [
		"السلام عليكم — مرحبا",
		"שלום src/main.rs",
		"پژوهش 123abc",
		"│ אב │ x │ גד. │",
		"\\e[31mمرح\\e[32mبا\\e[0m",
		"אב 日本",
	];
	let expected = [
		"السلام عليكم — مرحبا",
		"שלום src/main.rs",
		"پژوهش 123abc",
		"│ אב │ x │ גד. │",
		"مرحبا",
		"אב 日本",
	];
	clear_rows(&mut session, &dir, &format!("{}\n", rows.join("\n")));
	run(&mut session, "wait 100");

	let shown = grid_text(&mut session);
	assert_eq!(shown.iter().map(String::as_str).collect::<Vec<_>>(), expected);

	// 日 and 本 take two cells each.
	select_logical_span(&mut session, (0, 0), (5, 6));
	run(&mut session, "copy");
	let want = expected.join("\n");
	assert_eq!(selected(&mut session).as_deref(), Some(want.as_str()));
	assert_eq!(clipboard_text(&mut session), want);
}

#[test]
fn dragging_and_double_clicking_right_to_left_rows_selects_logical_text() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-select", &dir);
	clear_rows(&mut session, &dir, "אב cd גד\nשלום src/main.rs\n");
	run(&mut session, "wait 100");

	// Row 1 is drawn `src/main.rs םולש`: the LTR path at drawn columns 0..10
	// and the Hebrew word at 12..15.
	let (x, y) = cell_center(&mut session, 1, 0);
	dblclick_at(&mut session, x, y);
	assert_eq!(selected(&mut session).as_deref(), Some("src/main.rs"));
	assert_eq!(copy_selection(&mut session), "src/main.rs");

	let (x, y) = cell_center(&mut session, 1, 12);
	dblclick_at(&mut session, x, y);
	assert_eq!(selected(&mut session).as_deref(), Some("שלום"));
	assert_eq!(copy_selection(&mut session), "שלום");

	// Row 0 is drawn `דג cd בא`: `cd` at drawn columns 3..4 and the Hebrew
	// words at 0..1 (`גד`) and 6..7 (`אב`).
	let (x, y) = cell_center(&mut session, 0, 3);
	dblclick_at(&mut session, x, y);
	assert_eq!(selected(&mut session).as_deref(), Some("cd"));
	assert_eq!(copy_selection(&mut session), "cd");

	let first = cell_rect(&mut session, 0, 0);
	let (x, y) = (first.center().x, first.center().y);
	dblclick_at(&mut session, x, y);
	assert_eq!(selected(&mut session).as_deref(), Some("אב"));
	assert_eq!(copy_selection(&mut session), "אב");

	let last = cell_rect(&mut session, 0, 6);
	let (x, y) = (last.center().x, last.center().y);
	dblclick_at(&mut session, x, y);
	assert_eq!(selected(&mut session).as_deref(), Some("גד"));
	assert_eq!(copy_selection(&mut session), "גד");

	// Dragging either way across the drawn cells of `אב` selects the logical
	// word, never the reversed letters shown.
	for (from, to) in [(6, 7), (7, 6)] {
		select_cells(&mut session, 0, from, to);
		assert_eq!(selected(&mut session).as_deref(), Some("אב"), "{from}..{to}");
		assert_eq!(copy_selection(&mut session), "אב");
	}
	for (from, to) in [(0, 1), (1, 0)] {
		select_cells(&mut session, 0, from, to);
		assert_eq!(selected(&mut session).as_deref(), Some("גד"), "{from}..{to}");
		assert_eq!(copy_selection(&mut session), "גד");
	}

	// A shift-click extends from the anchor in logical order: anchor on the
	// drawn `א` (logical column 0), extending to the drawn `c` (logical column
	// 3) selects `אב c`.
	select_cells(&mut session, 0, 7, 6);
	assert_eq!(selected(&mut session).as_deref(), Some("אב"));
	let (x, y) = cell_center(&mut session, 0, 3);
	click_at(&mut session, x, y, true);
	assert_eq!(selected(&mut session).as_deref(), Some("אב c"));
	assert_eq!(copy_selection(&mut session), "אב c");
}

#[test]
fn hovering_and_clicking_a_path_in_a_right_to_left_row_opens_it() {
	let dir = tempfile::tempdir().expect("a folder");
	std::fs::create_dir(dir.path().join("src")).expect("a folder in it");
	std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").expect("a file");
	std::fs::write(dir.path().join("notes.txt"), "notes\n").expect("a file");
	let main = dunce::canonicalize(dir.path().join("src/main.rs"))
		.expect("the main file")
		.to_string_lossy()
		.into_owned();
	let mut session = boot("term-bidi-links", Some(dir.path()), dir.path(), DESKTOP);
	run(&mut session, "ready");
	clear_rows(&mut session, &dir, "שלום src/main.rs\n");
	run(&mut session, "wait 100");

	// The drawn Hebrew word at the right (drawn column 12) is not a link.
	let (x, y) = cell_center(&mut session, 0, 12);
	move_at(&mut session, x, y);
	run(&mut session, "link-read");
	let link = state(&mut session)["term_link"].clone();
	assert!(
		link.is_null() || link["underlined"].as_bool() != Some(true),
		"the Hebrew word is not underlined: {link}"
	);

	// The drawn path at columns 0..10 is.
	let (x, y) = cell_center(&mut session, 0, 0);
	move_at(&mut session, x, y);
	run(&mut session, "link-read");
	let link = state(&mut session)["term_link"].clone();
	assert_eq!(link["underlined"].as_bool(), Some(true), "{link}");
	assert_eq!(link["path"].as_str(), Some(main.as_str()), "{link}");

	click_at(&mut session, x, y, false);
	assert_eq!(file_blocks(&mut session), [main]);

	// A URL in the same row is discovered at its drawn cells, never at the
	// Hebrew word on the right.
	let url_dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-url", &url_dir);
	clear_rows(&mut session, &url_dir, "שלום https://example.com\n");
	run(&mut session, "wait 100");
	let (x, y) = cell_center(&mut session, 0, 0);
	move_at(&mut session, x, y);
	run(&mut session, "link-read");
	run(&mut session, "wait 50");
	let (url, title) = hovered_grid(&mut session);
	assert!(url, "the URL under the pointer hovers");
	assert_eq!(title.as_deref(), Some("https://example.com"));
	assert!(state(&mut session)["term_link"].is_null(), "a URL is the grid's own");

	let (x, y) = cell_center(&mut session, 0, 21);
	move_at(&mut session, x, y);
	run(&mut session, "link-read");
	run(&mut session, "wait 50");
	let (url, title) = hovered_grid(&mut session);
	assert!(!url, "the Hebrew word is not a URL");
	assert_eq!(title, None);
	assert!(state(&mut session)["term_link"].is_null());
}

#[test]
fn find_finds_and_marks_right_to_left_text() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-find", &dir);
	clear_rows(&mut session, &dir, "שלום src/main.rs\nאבג abc דהו\n");
	run(&mut session, "wait 100");

	for (query, hits) in [("src", 1), ("אבג", 1), ("דהו", 1), ("ג abc", 1)] {
		let found = find_query(&mut session, query);
		assert_eq!(found["query"], query, "{query}");
		assert_eq!(found["hits"], hits, "{query}");
		assert_eq!(found["current"].as_u64(), Some(1), "{query}");
	}
	// Enter steps through one match and stays on it.
	run(&mut session, "key Enter");
	let found = state(&mut session)["find"].clone();
	assert_eq!(found["hits"], 1);
	assert_eq!(found["current"].as_u64(), Some(1));

	run(&mut session, "key Escape");
	run(&mut session, "wait 50");
	assert!(state(&mut session)["find"].is_null(), "Escape closes find");

	let miss_dir = tempfile::tempdir().expect("a folder");
	let mut miss = desktop("term-bidi-find-miss", &miss_dir);
	clear_rows(&mut miss, &miss_dir, "plain text\n");
	run(&mut miss, "wait 100");
	let found = find_query(&mut miss, "אבג");
	assert_eq!(found["query"], "אבג");
	assert_eq!(found["hits"], 0);
	assert!(found["current"].is_null());
}

#[test]
fn ime_composition_commits_logical_text_at_a_right_to_left_cursor() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-ime", &dir);
	run(&mut session, &format!("type {:?}", "echo "));
	run(&mut session, r#"expect "echo""#);
	run(&mut session, "wait 100");
	let before = grid_text(&mut session);
	assert!(
		before.iter().any(|line| line.contains("echo")),
		"the typed line shows before the composition: {before:?}"
	);

	// A cancelled composition leaves the line as it was.
	run(&mut session, &format!("preedit {:?}", "אבג"));
	run(&mut session, "wait 100");
	run(&mut session, &format!("preedit {:?}", ""));
	run(&mut session, "wait 100");
	let after_cancel = grid_text(&mut session);
	assert_eq!(after_cancel, before, "cancelling a composition adds nothing");
	assert!(
		after_cancel.iter().all(|line| !line.contains("אבג")),
		"no composition text was committed: {after_cancel:?}"
	);

	// Committing writes the logical text at the cursor.
	run(&mut session, &format!("preedit {:?}", "אבג"));
	run(&mut session, "wait 100");
	run(&mut session, &format!("commit {:?}", "אבגד"));
	run(&mut session, "wait 100");
	run(&mut session, &format!("expect {:?}", "אבגד"));
	let lines = grid_text(&mut session);
	assert!(
		lines.iter().any(|line| line.contains("echo אבגד")),
		"the committed logical text is drawn in order: {lines:?}"
	);
}

#[test]
fn phone_long_press_selects_and_copies_a_right_to_left_word() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = phone("term-bidi-phone", &dir);
	clear_rows(&mut session, &dir, "שלום עולם\n");
	run(&mut session, "wait 100");

	// Drawn `םלוע םולש`: the logical word `שלום` sits at drawn columns 5..8.
	let (x, y) = cell_center(&mut session, 0, 6);
	run(&mut session, &format!("touch down 1 {x:.2} {y:.2}"));
	run(&mut session, "wait 600");
	run(&mut session, &format!("touch up 1 {x:.2} {y:.2}"));
	run(&mut session, "wait 300");
	assert_eq!(selected(&mut session).as_deref(), Some("שלום"));

	let first = cell_rect(&mut session, 0, 0);
	let last = cell_rect(&mut session, 0, 3);
	let app = session.app();
	let handles = app.ui.query_all(".tv-handle").expect("a selector");
	let start = app.ui.query_all(".tv-handle.start").expect("a selector");
	let end = app.ui.query_all(".tv-handle.end").expect("a selector");
	assert!(!handles.is_empty() && !start.is_empty() && !end.is_empty(), "both handles exist");
	let start_node = *start.first().expect("a start handle");
	let end_node = *end.first().expect("an end handle");
	assert!(!app.ui.has_class(start_node, "gone"), "the start handle shows");
	assert!(!app.ui.has_class(end_node, "gone"), "the end handle shows");
	let start_x = app.ui.rect_now(start_node).raw().center().x;
	let end_x = app.ui.rect_now(end_node).raw().center().x;
	assert!(
		(start_x - (first.x + first.w)).abs() < 0.05,
		"the start handle sits at the right edge of the drawn first cell: {start_x} vs {}",
		first.x + first.w
	);
	assert!(
		(end_x - last.x).abs() < 0.05,
		"the end handle sits at the left edge of the drawn last cell: {end_x} vs {}",
		last.x
	);

	tap(&mut session, ".ts-copy");
	assert_eq!(clipboard_via_find(&mut session), "שלום");
}

#[test]
fn scrollback_alt_screen_and_resize_keep_selection_logical() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-scrollback", &dir);
	let rows: Vec<String> = (0..40).map(|i| format!("אבג {i}")).collect();
	clear_rows(&mut session, &dir, &format!("{}\n", rows.join("\n")));
	run(&mut session, "wait 100");
	run(&mut session, "scroll 10");
	run(&mut session, "wait 50");

	let visible = grid_text(&mut session);
	let top = visible.first().expect("a visible row").clone();
	let width = u16::try_from(top.chars().count()).expect("a row width");
	select_logical_cells(&mut session, 0, 0, width - 1);
	assert_eq!(selected(&mut session).as_deref(), Some(top.as_str()));
	assert_eq!(copy_selection(&mut session), top);

	// The alternate screen reorders and selects its own row, then restores
	// the main screen's.
	feed(&mut session, &dir, "\\e[?1049h\\e[2J\\e[Hאבג alt");
	run(&mut session, "wait 100");
	let alt = grid_text(&mut session);
	assert!(alt.iter().any(|line| line == "אבג alt"), "{alt:?}");
	let alt_width = u16::try_from("אבג alt".chars().count()).expect("a row width");
	select_logical_cells(&mut session, 0, 0, alt_width - 1);
	assert_eq!(selected(&mut session).as_deref(), Some("אבג alt"));
	assert_eq!(copy_selection(&mut session), "אבג alt");

	feed(&mut session, &dir, "\\e[?1049l");
	run(&mut session, "wait 100");
	let restored = grid_text(&mut session);
	let at = restored
		.iter()
		.position(|line| line == &top)
		.unwrap_or_else(|| panic!("the original row {top:?} returns: {restored:?}"));
	let at = u16::try_from(at).expect("a visible row");
	select_logical_cells(&mut session, at, 0, width - 1);
	assert_eq!(selected(&mut session).as_deref(), Some(top.as_str()));
	assert_eq!(copy_selection(&mut session), top);

	// A resize and a font change refit the grid; pointer mapping follows.
	run(&mut session, "size 900 600");
	run(&mut session, "wait 200");
	session.app().session.set_font(16);
	session.app().render();
	run(&mut session, "wait 200");
	clear_rows(&mut session, &dir, "אב cd\n");
	run(&mut session, "wait 100");
	assert_eq!(grid_text(&mut session), ["אב cd"]);
	let width = u16::try_from("אב cd".chars().count()).expect("a row width");
	select_logical_cells(&mut session, 0, 0, width - 1);
	assert_eq!(selected(&mut session).as_deref(), Some("אב cd"));
	assert_eq!(copy_selection(&mut session), "אב cd");
}

#[test]
fn split_panes_keep_bidi_state_per_pane() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-panes", &dir);
	let left = state(&mut session)["focused"]["id"]
		.as_u64()
		.expect("the left pane");
	run(&mut session, "split right");
	run(&mut session, "ready");
	let right = state(&mut session)["focused"]["id"]
		.as_u64()
		.expect("the right pane");
	assert_ne!(left, right);

	focus_pane(&mut session, right);
	clear_rows(&mut session, &dir, "שלום src/main.rs\n");
	run(&mut session, "wait 100");
	assert_eq!(grid_text(&mut session), ["שלום src/main.rs"]);
	select_logical_cells(&mut session, 0, 0, 15);
	assert_eq!(selected(&mut session).as_deref(), Some("שלום src/main.rs"));
	assert_eq!(copy_selection(&mut session), "שלום src/main.rs");

	focus_pane(&mut session, left);
	clear_rows(&mut session, &dir, "plain text\n");
	run(&mut session, "wait 100");
	assert_eq!(grid_text(&mut session), ["plain text"]);
	select_logical_cells(&mut session, 0, 0, 9);
	assert_eq!(selected(&mut session).as_deref(), Some("plain text"));
	assert_eq!(copy_selection(&mut session), "plain text");
}

#[test]
fn accessibility_reports_logical_text_and_caret_for_right_to_left_rows() {
	let dir = tempfile::tempdir().expect("a folder");
	let mut session = desktop("term-bidi-a11y", &dir);
	clear_rows(&mut session, &dir, "\\e[?25hשלום src/main.rs\nمرحبا 123\n");
	run(&mut session, "wait 100");
	let logical = "שלום src/main.rs\nمرحبا 123";
	assert_eq!(
		grid_text(&mut session)
			.iter()
			.map(String::as_str)
			.collect::<Vec<_>>(),
		["שלום src/main.rs", "مرحبا 123"]
	);

	let tree = session.app().ui.accessibility_tree(Some("Tern"));
	let by_id: Vec<(AkId, &AkNode)> = tree.nodes.iter().map(|(id, node)| (*id, node)).collect();
	let node = by_id
		.iter()
		.map(|(_, node)| *node)
		.find(|node| {
			node.role() == Role::MultilineTextInput
				&& node
					.value()
					.is_some_and(|value| value.trim_end_matches('\n') == logical)
		})
		.expect("the terminal's accessible text node");
	assert_eq!(node.value().map(|v| v.trim_end_matches('\n')), Some(logical));
	let caret = node
		.text_selection()
		.expect("an accessible caret/selection");
	assert_eq!(caret.anchor, caret.focus, "the terminal cursor is a caret");
	let focus = caret.focus;
	let run = by_id
		.iter()
		.find(|(id, _)| *id == focus.node)
		.map(|(_, node)| *node)
		.expect("the caret's text run");
	let run_text = run.value().expect("the run's text");
	assert!(
		focus.character_index <= run_text.chars().count(),
		"the caret index {} lies in its run {run_text:?}",
		focus.character_index
	);
	let mut offset = 0usize;
	for &child in node.children() {
		if child == focus.node {
			break;
		}
		if let Some((_, child)) = by_id.iter().find(|(id, _)| *id == child) {
			offset += child.value().map_or(0, |value| value.chars().count());
		}
	}
	offset += focus.character_index;
	assert_eq!(offset, logical.chars().count(), "the caret is at the logical text's end");
}

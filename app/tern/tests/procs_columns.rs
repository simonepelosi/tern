//! Processes' columns fit their translated headers: a label stays inside its
//! column, off the header beside it, and the cells keep the header's box.

#![cfg(desktop)]

use stencil_harness::{Session, Viewport};
use stencil_ui::{NodeId, gfx::Rect};
use tern::view::Tern;

/// The sort chevron and its gap beside a label (procs.css).
const CHEVRON: f32 = 13.0;

fn control(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// A task-manager block with rows, in `locale`, sorted by `column`.
fn processes(locale: &str, column: &str) -> (Session<Tern>, tempfile::TempDir) {
	let dir = tempfile::tempdir().expect("shots");
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	// Wide enough that no label here reaches the share of the row a column
	// may take, also at a larger interface size.
	let viewport = Viewport { width: 2400.0, height: 900.0, scale: 1.0 };
	session
		.open("procs-columns", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in ["ready", &format!("locale {locale}"), "procs open", "procs sample"] {
		control(&mut session, line);
	}
	control(&mut session, &format!("procs sort {column}"));
	control(&mut session, "wait 600");
	(session, dir)
}

fn all(session: &mut Session<Tern>, selector: &str) -> Vec<NodeId> {
	let nodes = session.app().ui.query_all(selector).expect("selector");
	assert!(!nodes.is_empty(), "nothing matches {selector}");
	nodes
}

fn rect(session: &mut Session<Tern>, selector: &str) -> Rect {
	let node = all(session, selector)[0];
	session.app().ui.rect_now(node).raw()
}

/// The sorted `column`'s header holds its whole label (as wide as its probe
/// draws it, so without an ellipsis) and chevron, clear of the header `before`
/// it, and its cells share its left and right edges.
fn assert_fits(session: &mut Session<Tern>, column: &str, before: &str) {
	let header = rect(session, &format!(".pr-h.{column}.on"));
	let chevron = rect(session, &format!(".pr-h.{column} .ico"));
	let before = rect(session, &format!(".pr-h.{before}"));
	assert!(
		chevron.x >= header.x - 0.5 && chevron.x >= before.right(),
		"{column}: the chevron at {chevron:?} leaves {header:?} for {before:?}"
	);
	let label = rect(session, &format!(".pr-h.{column} .bl"));
	let whole = rect(session, &format!(".pr-w.{column}"));
	assert!(
		whole.w > 0.0 && label.w >= whole.w - 0.5,
		"{column}: {}px of label in {}px",
		whole.w,
		label.w
	);
	for cell in all(session, &format!(".pr-c.{column}")) {
		let cell = session.app().ui.rect_now(cell).raw();
		assert!(
			(cell.x - header.x).abs() < 0.5 && (cell.right() - header.right()).abs() < 0.5,
			"{column}: a cell at {cell:?} under the header at {header:?}"
		);
	}
}

#[test]
fn a_chinese_gpu_header_stays_off_memory_and_over_its_cells() {
	let (mut session, _dir) = processes("zh-Hans", "gpu");
	assert_fits(&mut session, "gpu", "memory");
	// The columns follow the interface's size, measured again.
	control(&mut session, "ui-font-size 18");
	control(&mut session, "wait 600");
	assert_fits(&mut session, "gpu", "memory");
}

#[test]
fn a_long_german_header_takes_no_more_than_its_label() {
	let (mut session, _dir) = processes("de", "memory");
	assert_fits(&mut session, "memory", "cpu");
	let header = rect(&mut session, ".pr-h.memory");
	let label = rect(&mut session, ".pr-h.memory .bl");
	let spare = header.w - label.w - CHEVRON;
	assert!(spare < 1.5, "{spare}px beside a {}px label in {}px", label.w, header.w);
}

fn state_json(session: &mut Session<Tern>) -> serde_json::Value {
	let (result, _) = session.control("state");
	result.expect("state").expect("state json")
}

#[test]
fn paging_updates_after_resize_while_sampling_is_paused() {
	let (mut session, _dir) = processes("en", "cpu");
	// Pause sampling so no sampler tick will refresh settings on our behalf.
	control(&mut session, "click .pr-pause");
	control(&mut session, "wait 100");
	let state = state_json(&mut session);
	assert_eq!(state["task_manager_blocks"]["paused"], serde_json::json!(true), "sampling paused");

	// Focus the table, jump to row 0, and measure one PageDown jump at tall
	// height.
	control(&mut session, "click .pr-row");
	control(&mut session, "key Home");
	control(&mut session, "wait 100");
	let first_pid = state_json(&mut session)["task_manager_blocks"]["blocks"][0]["selected"][0]
		.as_u64()
		.expect("first row selected");
	control(&mut session, "key PageDown");
	control(&mut session, "wait 100");
	let tall_pid = state_json(&mut session)["task_manager_blocks"]["blocks"][0]["selected"][0]
		.as_u64()
		.expect("tall PageDown selected");
	assert_ne!(tall_pid, first_pid, "PageDown moved off the first row");

	// Shrink viewport height while still paused, without changing shell mode or
	// driving terminal output, and verify PageDown jumps a shorter page.
	control(&mut session, "resize 1200 320");
	control(&mut session, "wait 200");
	control(&mut session, "key Home");
	control(&mut session, "wait 100");
	control(&mut session, "key PageDown");
	control(&mut session, "wait 100");
	let short_pid = state_json(&mut session)["task_manager_blocks"]["blocks"][0]["selected"][0]
		.as_u64()
		.expect("short PageDown selected");
	assert_ne!(short_pid, first_pid, "PageDown moved off the first row after resize");
	assert_ne!(
		short_pid, tall_pid,
		"PageDown after shrinking viewport while paused must use the updated page height"
	);
}

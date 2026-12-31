//! The phone's New sheet (`+` in the top bar) lists the block types the host's
//! plugins offer, and opens them where its scope bar says.
#![cfg(desktop)]

use std::path::Path;

use stencil_harness::{Session, Viewport};
use stencil_ui::ScrollBlock;
use stencil_window::Json;
use tern::view::Tern;

const ROWS: &str = ".pn-new .ps-group[aria-label='Plugins'] .ps-row";

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// A phone whose window started in `dir`.
fn phone(dir: &Path) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 1.0 };
	session
		.open("phone-new", dir.to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "phone");
	run(&mut session, "ready");
	session
}

/// Writes package `launch` to `dir`: a block it offers, whose icon is an SVG
/// far off the 16px grid, and one it keeps out of the palette.
fn write_package(dir: &Path) {
	std::fs::create_dir_all(dir).expect("the package directory");
	let manifest = r#"
schema = 1
id = "launch"
name = "Launch"
version = "1"
host = "host.luau"

[icons]
mark = "mark.svg"

[[blocks]]
id = "villa"
title = "Villa"
icon = "mark"

[[blocks]]
id = "viewer"
title = "Viewer"
palette = false
"#;
	let host = r#"
local tern = require("tern")
for _, id in { "villa", "viewer" } do
	tern.block.define(id, {
		init = function() return {} end,
		view = function() return { main = tern.ui.text({ tern.ui.span("hi") }) } end,
	})
end
"#;
	let mark = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 512 512'><rect width='512' \
	            height='512' fill='#e0249a'/></svg>";
	for (name, content) in [("plugin.toml", manifest), ("host.luau", host), ("mark.svg", mark)] {
		std::fs::write(dir.join(name), content).expect("a package file");
	}
}

/// Opens New from the top bar.
fn open_new(session: &mut Session<Tern>) {
	run(session, "click .ph-add");
	run(session, "wait 700");
}

/// Drags the sheet up to Large, where it scrolls, and taps the one Plugins
/// row.
fn tap_plugin(session: &mut Session<Tern>) {
	for line in [
		"touch down 1 195 389",
		"touch move 1 195 60 steps 8",
		"wait 100",
		"touch up 1 195 60",
		"wait 900",
	] {
		run(session, line);
	}
	let ui = &mut session.app().ui;
	let row = ui.query_all(ROWS).expect("a selector")[0];
	ui.scroll_into_view(row, ScrollBlock::Center);
	run(session, "wait 300");
	run(session, &format!("click \"{ROWS}\""));
	run(session, "wait 700");
}

#[test]
fn new_lists_offered_plugin_blocks_and_opens_them_where_it_says() {
	let tmp = tempfile::tempdir().expect("a directory");
	let root = tmp.path().canonicalize().expect("its path");
	let here = root.join("here");
	std::fs::create_dir_all(&here).expect("a folder");
	let mut session = phone(&here);

	open_new(&mut session);
	let ui = &session.app().ui;
	assert!(ui.query_all(ROWS).expect("a selector").is_empty(), "no plugins, no rows");
	let headings = ui.query_all(".pn-new .ps-section").expect("a selector");
	assert_eq!(headings.len(), 1, "no plugins, no Plugins heading");
	run(&mut session, "click .ps-done");
	run(&mut session, "wait 700");

	let package = root.join("launch");
	write_package(&package);
	run(&mut session, &format!("plugins load {:?}", package.to_str().expect("UTF-8")));

	// New tab, where the focused pane is.
	open_new(&mut session);
	let ui = &session.app().ui;
	let rows = ui.query_all(ROWS).expect("a selector");
	let labels: Vec<String> = rows.iter().map(|&row| ui.text_content(row)).collect();
	assert_eq!(labels, ["VillaLaunch"], "its title and plugin, without the `palette = false` one");
	let icons: Vec<_> = ui
		.query_all(".pn-new .ps-row > svg")
		.expect("a selector")
		.iter()
		.map(|&icon| ui.rect_now(icon).raw())
		.collect();
	let (tern, own) = (icons[0], icons[icons.len() - 1]);
	assert!(
		(own.w - tern.w).abs() < 0.1 && (own.h - tern.h).abs() < 0.1,
		"a 512px drawing is as large as Tern's own icons: {own:?}, {tern:?}"
	);
	let tabs = session.app().session.tabs.len();
	tap_plugin(&mut session);
	let s = &session.app().session;
	assert_eq!(s.tabs.len(), tabs + 1, "a tab of its own");
	let pane = s.focused().expect("the block takes focus");
	assert_eq!(pane.plugin.as_ref().map(|p| p.kind.as_str()), Some("launch.villa"));
	assert_eq!(pane.dir.path, here);

	// In tab, in the folder above, picked from the scope bar.
	open_new(&mut session);
	run(&mut session, "click .pn-place");
	run(&mut session, "click .pn-dir");
	run(&mut session, "wait 700");
	run(&mut session, "click \".ps-group[aria-label='Folders'] .ps-row:nth-child(2)\"");
	run(&mut session, "wait 700");
	tap_plugin(&mut session);
	let s = &session.app().session;
	assert_eq!(s.tabs.len(), tabs + 1, "beside the focused pane, in its tab");
	assert_eq!(s.tab().expect("a tab").root.leaves().len(), 2);
	let pane = s.focused().expect("the block takes focus");
	assert_eq!(pane.plugin.as_ref().map(|p| p.kind.as_str()), Some("launch.villa"));
	assert_eq!(pane.dir.path, root);
}

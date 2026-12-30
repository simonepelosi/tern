//! Keyboard and context-menu Quick Look in the Files block.

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) {
	session
		.control(line)
		.0
		.unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn assert_preview(session: &mut Session<Tern>, name: Option<&str>) {
	let ui = &mut session.app().ui;
	let overlays = ui.query_all(".ex-ql-overlay").expect("an overlay selector");
	let [overlay] = overlays[..] else {
		panic!("one Quick Look overlay")
	};
	assert_eq!(ui.visible(overlay), name.is_some());
	if let Some(name) = name {
		let titles = ui.query_all(".ex-ql-name").expect("a title selector");
		let [title] = titles[..] else {
			panic!("one Quick Look title")
		};
		assert_eq!(ui.text_content(title), name);
	}
}

#[test]
fn space_toggles_the_files_block_quick_look() {
	let dir = tempfile::tempdir().expect("a folder");
	std::fs::write(dir.path().join("preview.txt"), "Preview this file").expect("a file");
	let args = vec![String::from("--dir"), dir.path().display().to_string()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open("files-quick-look", dir.path().join("out"), viewport, false, "")
		.expect("tern boots");
	let tile = r#"".ex-tile[title=\"preview.txt\"]""#;
	for line in ["ready", "explorer open", "explorer mode grid", &format!("click {tile}")] {
		run(&mut session, line);
	}

	run(&mut session, "key Space");
	assert_preview(&mut session, Some("preview.txt"));
	run(&mut session, "key Space");
	assert_preview(&mut session, None);

	for line in [&format!("click {tile} right"), "key q", "key Enter"] {
		run(&mut session, line);
	}
	assert_preview(&mut session, Some("preview.txt"));
	run(&mut session, "key Space");
	assert_preview(&mut session, None);

	run(&mut session, "click .ex-search-in");
	run(&mut session, "key Space");
	assert_preview(&mut session, None);
	let ui = &mut session.app().ui;
	assert_eq!(ui.input_value(ui.focused().expect("the filter has focus")), " ");
}

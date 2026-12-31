//! Copy the chosen chat image directly or from the viewer after stepping.

use std::time::{Duration, Instant};

use serde_json::json;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_harness::{Session, Viewport};
use tern::view::Tern;

fn expect_image(session: &mut Session<Tern>, index: usize, size: [u32; 2]) {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		session.control("wait 16").0.unwrap();
		let system = session.control("system").0.unwrap().unwrap();
		let writes = system["log"].as_array().unwrap();
		if let Some(data) = writes.iter().filter(|v| v["op"] == "clipboard").nth(index) {
			assert_eq!(data["image"], json!(size));
			assert!(data["text"].is_null() && data["html"].is_null());
			return;
		}
		assert!(Instant::now() < deadline, "Copy Image {index} did not reach the clipboard");
	}
}

fn copy_from_menu(session: &mut Session<Tern>, selector: &str, button: &str) {
	session
		.control(&format!("expect-node {selector:?}"))
		.0
		.unwrap();
	session
		.control(&format!("click {selector:?} {button}"))
		.0
		.unwrap();
	session.control("wait 300").0.unwrap();
	let ui = &session.app().ui;
	assert!(ui.query_all(".tn-lb").unwrap().is_empty(), "{button} opened the viewer");
	let label = tern::i18n::t("core.menus.copy_image");
	let copy = ui
		.query_all(".pop .mi")
		.unwrap()
		.into_iter()
		.find(|&n| ui.text_content(n) == label)
		.expect("Copy Image in the context menu");
	let at = ui.rect_now(copy).raw().center();
	session
		.control(&format!("click {} {}", at.x, at.y))
		.0
		.unwrap();
}

#[test]
fn a_markdown_image_with_a_long_svg_prologue_copies_as_pixels() {
	// The root is beyond the XML file sniffer's prefix, but the renderer
	// can still display the SVG. Copy the painted Markdown frame itself.
	let svg = format!(
		r#"<!--{}--><svg xmlns="http://www.w3.org/2000/svg" width="96" height="52"><circle cx="24" cy="24" r="20"/></svg>"#,
		"x".repeat(9000)
	);
	let text = format!("![diagram](data:image/svg+xml;base64,{})", STANDARD.encode(svg));
	let open = json!({"t":0,"dir":"out","verb":"o","body":{
		"id":"s1","mode":"inline","role":"omp.session"
	}});
	let frame = json!({"t":1,"dir":"out","verb":"f","body":{"sf":"s1","s":1,"ops":[
		["add","main","s1",null,{"id":"main","k":"col","c":[
			{"id":"diagram","k":"md","p":{"text":text}}
		]}]
	]}});
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("diagram.jsonl");
	std::fs::write(&path, format!("{open}\n{frame}\n")).unwrap();
	let mut session = Session::<Tern>::new(Vec::new()).unwrap();
	let size = Viewport { width: 800.0, height: 600.0, scale: 1.0 };
	session
		.open("markdown-copy", dir.path().to_owned(), size, false, "")
		.unwrap();
	session.control("ready").0.unwrap();
	session
		.control(&format!("surface-play {path:?}"))
		.0
		.unwrap();
	copy_from_menu(&mut session, ".md-img-frame", "right");
	expect_image(&mut session, 0, [192, 104]);
}

fn gallery(dir: &tempfile::TempDir, folded: bool) -> Session<Tern> {
	let here = crate::checkout::crate_dir().display().to_string();
	let play = format!(r#"surface-play "{here}/goldens/fixtures/omp-images-gallery.jsonl" until 4"#);
	let mut session = Session::<Tern>::new(vec![String::from("--dir"), here]).unwrap();
	let size = Viewport { width: 1280.0, height: 900.0, scale: 1.0 };
	session
		.open("image-menu", dir.path().to_owned(), size, false, "")
		.unwrap();
	session.control("ready").0.unwrap();
	if !folded {
		session.control("palette \"Fold work\"").0.unwrap();
		session.control("key Enter").0.unwrap();
	}
	session.control(&play).0.unwrap();
	session.control("wait 300").0.unwrap();
	session
}

const CONTEXT: &str = if cfg!(target_os = "macos") {
	"ctrl"
} else {
	"right"
};

#[test]
fn folded_work_copies_the_clicked_original_not_the_cropped_thumbnail() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = gallery(&dir, true);
	copy_from_menu(&mut session, ".sf-work-shot.sf-thumb-ready:first-child", CONTEXT);
	expect_image(&mut session, 0, [390, 844]);
	session.control("wait 300").0.unwrap();
	copy_from_menu(&mut session, ".sf-work-shot.sf-thumb-ready:nth-child(2)", CONTEXT);
	expect_image(&mut session, 1, [400, 119]);
}

#[test]
fn copy_image_uses_the_pressed_picture_or_the_one_visible_in_the_viewer() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = gallery(&dir, false);
	// The first picture advertises a 1170×2532 display size but its PNG
	// is 390×844. The other picture must copy its own bytes, not the first's.
	for (index, button, expected) in [(0, CONTEXT, [390, 844]), (1, "right", [400, 119])] {
		let selector = format!(".sf-zoom[data-id='rd.img{index}']");
		copy_from_menu(&mut session, &selector, button);
		expect_image(&mut session, index, expected);
		session.control("wait 300").0.unwrap();
	}

	session.control("click \"[data-id='rd.img0']\"").0.unwrap();
	session.control("media wait").0.unwrap();
	session.control("click .tn-lb-copy").0.unwrap();
	expect_image(&mut session, 2, [390, 844]);
	let tools_x = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		ui.rect_now(ui.query_all(".tn-lb-tools").unwrap()[0])
			.raw()
			.x
	};
	let x = tools_x(&mut session);
	session.control("click .tn-lb-nav.next").0.unwrap();
	assert!((tools_x(&mut session) - x).abs() < 0.1, "toolbar moved while the next image loaded");
	session.control("click .tn-lb-copy").0.unwrap();
	session.control("media wait").0.unwrap();
	expect_image(&mut session, 3, [400, 119]);
	assert!((tools_x(&mut session) - x).abs() < 0.1, "toolbar moved after the image loaded");
}

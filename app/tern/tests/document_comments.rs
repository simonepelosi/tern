//! Comments written on rendered documents reach an agent as one message: a
//! box on a PDF page with a picture of it, a passage of rendered Markdown
//! with the lines it is on by then.

use std::{
	fs,
	path::Path,
	time::{Duration, Instant},
};

use serde::Deserialize;
use stencil_harness::{Session, Viewport};
use stencil_image::{Format, Limits, decode};
use stencil_window::Json;
use tern::view::{Tern, file::send};

use crate::pdf_view::test_pdf;

/// Comment on selection's chord on this host's keyboard.
const COMMENT: &str = if stencil_termview::Keyboard::HOST.is_pc() {
	"key Meta+Alt+Shift+m"
} else {
	"key Meta+Alt+m"
};

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// The box of the first element `selector` matches.
fn rect(session: &mut Session<Tern>, selector: &str) -> [f64; 4] {
	let dump = run(session, &format!("dump {selector}")).expect("dump");
	<[f64; 4]>::deserialize(&dump["elements"][0]["rect"])
		.unwrap_or_else(|e| panic!("no {selector}: {e}"))
}

/// How many elements `selector` matches.
fn count(session: &mut Session<Tern>, selector: &str) -> usize {
	let dump = run(session, &format!("dump {selector}")).expect("dump");
	dump["elements"].as_array().map_or(0, Vec::len)
}

/// Boots a Tern with an agent block whose program writes what it is told to
/// `heard`, and `file` open beside it.
fn boot(dir: &Path, file: &Path, heard: &Path) -> Session<Tern> {
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 1400.0, height: 900.0, scale: 1.0 };
	session
		.open("document-comments", dir.join("shots"), viewport, false, "")
		.expect("tern boots");
	// A stand-in agent at a marked prompt.
	let agent = format!(
		"stty raw -echo; printf '\\033]133;A\\007> \\033]133;B\\007'; exec cat >'{}'",
		heard.display()
	);
	for line in [
		"ready",
		&format!("agent-command {agent:?}"),
		"block agent",
		"wait 300",
		&format!("file open {file:?} beside"),
		"file wait",
		"wait 300",
	] {
		run(&mut session, line);
	}
	session
}

/// What the agent heard once it holds `last`, the message's end.
fn hear(session: &mut Session<Tern>, heard: &Path, last: &str) -> String {
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		run(session, "wait 50");
		let text = fs::read_to_string(heard).unwrap_or_default();
		if text.contains(last) {
			return text.replace('\r', "\n");
		}
		assert!(Instant::now() < deadline, "the agent heard only {text:?}");
		std::thread::sleep(Duration::from_millis(20));
	}
}

/// Comments `text` on a box inside the first page's rectangle, drawn with
/// the toolbar's Comment.
fn comment_on_box(session: &mut Session<Tern>, text: &str) {
	let [x, y, w, _] = rect(session, ".ed-pdf-canvas");
	let (cx, cy) = (x + w / 2.0, y + 150.0);
	for line in [
		"click .ed-pdf-tools .ed-pdf-btn[aria-pressed=false]:last-child",
		&format!("down {} {}", cx - 40.0, cy - 30.0),
		&format!("move {} {}", cx + 40.0, cy + 30.0),
		&format!("up {} {}", cx + 40.0, cy + 30.0),
		"wait 100",
		&format!("type {text:?}"),
		"click .cmt-save",
		"wait 100",
	] {
		run(session, line);
	}
}

#[test]
fn a_comment_on_a_pdf_that_changed_since_says_so_and_has_no_picture() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (file, heard) = (dir.path().join("paper.pdf"), dir.path().join("heard"));
	fs::write(&file, test_pdf(&[300, 300])).expect("write the PDF");
	let mut session = boot(dir.path(), &file, &heard);
	comment_on_box(&mut session, "Wrong color");

	fs::write(&file, test_pdf(&[300, 300, 300])).expect("rebuild the PDF");
	let deadline = Instant::now() + Duration::from_secs(20);
	let pages = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		let readout = ui.query_all(".ed-pdf-page").unwrap().first().copied();
		readout.map_or_default(|n| ui.text_content(n))
	};
	while pages(&mut session) != "1 / 3" {
		assert!(Instant::now() < deadline, "the PDF did not reload");
		run(&mut session, "wait 100");
		std::thread::sleep(Duration::from_millis(20));
	}
	run(&mut session, "click .cmt-send");
	let text = hear(&mut session, &heard, "Wrong color");
	assert!(text.contains("1. page 1, boxed region, in an earlier version of the file:"), "{text}");
	assert!(!text.contains("Picture"), "{text}");
}

#[test]
fn boxes_on_pdf_pages_go_to_the_agent_with_their_pictures() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (file, heard) = (dir.path().join("paper.pdf"), dir.path().join("heard"));
	fs::write(&file, test_pdf(&[300, 300])).expect("write the PDF");
	let mut session = boot(dir.path(), &file, &heard);
	comment_on_box(&mut session, "Wrong color");
	assert_eq!(count(&mut session, ".cmt-box"), 0, "the composer closed");
	assert_eq!(count(&mut session, ".cmt-send"), 1, "the comment waits to be sent");

	run(&mut session, "click .cmt-send");
	let text = hear(&mut session, &heard, "Wrong color");
	assert!(text.contains("1. page 1, boxed region:"), "{text}");
	let picture = text
		.lines()
		.find_map(|l| l.trim().strip_prefix("Picture of it: "))
		.unwrap_or_else(|| panic!("no picture: {text}"));
	let png = fs::read(picture).expect("the picture is there to read");
	let image = decode(Format::Png, &png, Limits::EMBEDDED).expect("a PNG");
	let [r, g, b, _] = image.pixel(image.width / 2, image.height / 2).0;
	assert!(r > 180 && g < 80 && b < 80, "the red of page 1, not {r} {g} {b}");
	assert_eq!(count(&mut session, ".cmt-send"), 0, "sent comments are done with");
}

#[test]
fn markdown_comments_go_together_on_the_lines_their_text_is_on_by_then() {
	let dir = tempfile::tempdir().expect("tempdir");
	// macOS reaches its temporary folder through a symlink; the message names
	// the document by its real path.
	let root = dunce::canonicalize(dir.path()).expect("its real path");
	let (file, heard) = (root.join("plan.md"), root.join("heard"));
	fs::write(&file, "# Plan\n\nFirst step.\n\nSecond step.\n").expect("write the document");
	let mut session = boot(&root, &file, &heard);

	// The agent has the comments only once both are sent together.
	for (nth, comment) in [(1, "Say why"), (2, "Drop it")] {
		let [x, y, _, h] = rect(&mut session, &format!(".mde p:nth-of-type({nth})"));
		for line in [
			&format!("dblclick {} {}", x + 10.0, y + h / 2.0),
			COMMENT,
			"wait 100",
			&format!("type {comment:?}"),
			"key Meta+Enter",
			"wait 100",
		] {
			run(&mut session, line);
		}
	}
	assert_eq!(fs::read_to_string(&heard).unwrap_or_default(), "");
	run(&mut session, "file disk \"# Plan\\n\\nNew.\\n\\nFirst step.\\n\\nSecond step.\\n\"");
	let deadline = Instant::now() + Duration::from_secs(20);
	while count(&mut session, ".mde p") != 3 {
		assert!(Instant::now() < deadline, "the document did not reload");
		run(&mut session, "wait 100");
		std::thread::sleep(Duration::from_millis(20));
	}
	// A shell on another machine may report the same directory path.
	let app = session.app();
	let [id] = send::targets(app).try_into().expect("one agent");
	let agent = app.session.pane_mut(id).expect("agent");
	agent.dir.path = root;
	agent.dir.host = Some("unattached.invalid".into());
	run(&mut session, "click .cmt-send");
	let text = hear(&mut session, &heard, "Drop it");
	let (intro, comments) = text.split_once("\n\n").expect("a line, then the comments");
	assert!(intro.contains(&format!("on the rendered {}:", file.display())), "{intro}");
	assert_eq!(
		comments.trim_end(),
		"1. line 5:\n   > First\n   Say why\n\n2. line 7:\n   > Second\n   Drop it"
	);
}

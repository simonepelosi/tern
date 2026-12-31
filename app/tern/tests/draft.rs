//! The draft editor: ⌃G in a chat whose composer holds a draft opens it in
//! Tern's Markdown editor (source), the caret where the composer had it;
//! Esc puts the edited text back in the composer as one whole-draft `edit`
//! event, the caret where it was left, and the composer has the keys again.
//!
//! Headless: omp's three-line draft (`omp-composer-draft-edit.jsonl`, its
//! caret at the end of the second line) over a stand-in program that
//! applies `edit` events (its `hello`).

use std::fs;

use serde_json::{Value, json};
use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

use crate::checkout;

/// The fixture's draft.
const DRAFT: &str = "Refactor the frame loop so acks go out after the diff.\nKeep the credit \
                     window per surface.\nThen rerun the flow-control budget test.";
/// The fixture's caret: the end of the draft's second line.
const CARET: usize = 90;

/// omp's ⌃G (Ctrl+G) as this host's keyboard reports it: ⌃, the harness's
/// `Control`, on Apple keyboards; Ctrl is `primary`, its `Meta`, on PCs.
const CTRL_G: &str = if stencil_termview::Keyboard::HOST.is_pc() {
	"key Meta+g"
} else {
	"key Control+g"
};

/// Find as this host's keyboard reports it: ⌘F, or Ctrl+Shift+F on PCs.
const FIND: &str = if stencil_termview::Keyboard::HOST.is_pc() {
	"key Meta+Shift+f"
} else {
	"key Meta+f"
};

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// The window's state.
fn state(session: &mut Session<Tern>) -> Json {
	run(session, "state").expect("state replies")
}

/// Boots Tern headless as `name` and plays omp's draft fixture
/// (`omp-composer-draft-edit.jsonl`) until its composer settles.
fn open_draft(name: &str) -> Session<Tern> {
	let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
		.expect("tern boots");
	let path = checkout::crate_dir().join("goldens/fixtures/omp-composer-draft-edit.jsonl");
	let play = format!("surface-play {:?} until 1", path.display().to_string());
	for line in ["ready", &play, "wait 700"] {
		run(&mut session, line);
	}
	session
}

#[test]
fn ctrl_g_edits_the_draft_and_esc_puts_it_back() {
	let mut session = open_draft("draft-editor");
	assert_eq!(state(&mut session)["draft"], Value::Null, "no editor before ⌃G");

	for line in [CTRL_G, "wait 300"] {
		run(&mut session, line);
	}
	let draft = state(&mut session)["draft"].clone();
	assert_eq!(draft["text"], DRAFT, "the composer's draft: {draft}");
	assert_eq!(draft["caret"], CARET, "at the composer's caret: {draft}");
	assert_eq!(draft["mode"], "source", "as Markdown source: {draft}");
	assert_eq!(draft["focused"], true, "with the keys: {draft}");

	for line in ["down 420 86", "move 1100 485"] {
		run(&mut session, line);
	}
	assert_eq!(state(&mut session)["pane_drag"], Value::Null, "a draft is not a pane");
	for line in ["up 1100 485", "type \" Throw this away.\"", "click .tn-draft-discard"] {
		run(&mut session, line);
	}
	assert_eq!(state(&mut session)["draft"], Value::Null, "Discard dismisses it");
	for line in [CTRL_G, "wait 300"] {
		run(&mut session, line);
	}
	assert_eq!(state(&mut session)["draft"]["text"], DRAFT, "Discard never rewrites the composer");

	let added = " Same for the ack budget.";
	for line in [&format!("type {added:?}"), "wait 100", "key Escape", "wait 300"] {
		run(&mut session, line);
	}
	let state = state(&mut session);
	assert_eq!(state["draft"], Value::Null, "Esc closed it");
	let edited = format!("{}{added}{}", &DRAFT[..CARET], &DRAFT[CARET..]);
	let edits: Vec<&Value> = state["focused"]["surface_events"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|e| e["ev"] == "edit")
		.collect();
	assert_eq!(edits.len(), 1, "one edit event: {edits:?}");
	let edit = edits[0];
	// The whole draft replaced (UTF-16 offsets; the draft is ASCII).
	assert_eq!(edit["from"], 0, "{edit}");
	assert_eq!(edit["to"], DRAFT.len(), "{edit}");
	assert_eq!(edit["len"], DRAFT.len(), "{edit}");
	assert_eq!(edit["text"], edited.as_str(), "{edit}");
	assert_eq!(edit["cursor"], CARET + added.len(), "the caret where it was left: {edit}");
	assert_eq!(edit["sf"], "s:1", "{edit}");
	let focused = state["focused_element"].to_string();
	assert!(focused.contains("tv-input"), "the composer's grid has the keys: {focused}");
}

#[test]
fn keys_typed_as_ctrl_g_opens_the_editor_land_at_the_caret() {
	let mut session = open_draft("draft-typeahead");
	// No frame passes between ⌃G and the keys but the one ⌃G draws: the
	// editor has not laid out yet, and the keys must already go where the
	// composer's caret was.
	for line in [CTRL_G, "type \"XY\"", "wait 300"] {
		run(&mut session, line);
	}
	let draft = state(&mut session)["draft"].clone();
	let typed = format!("{}XY{}", &DRAFT[..CARET], &DRAFT[CARET..]);
	assert_eq!(draft["text"], typed.as_str(), "{draft}");
	assert_eq!(draft["caret"], CARET + 2, "{draft}");
}

#[test]
fn the_composer_recovers_unclaimed_keys_but_leaves_find_in_focus() {
	let mut session = open_draft("draft-focus");
	for line in [FIND, "window-focus off", "window-focus on", "wait 100"] {
		run(&mut session, line);
	}
	let ui = &session.app().ui;
	assert!(ui.focused().is_some_and(|f| ui.has_class(f, "find-in")));

	run(&mut session, "key Escape");
	// An input can let go without another control taking focus or the pane
	// changing.
	session.app().ui.blur();
	run(&mut session, "wait 50");
	let ui = &session.app().ui;
	assert!(
		ui.focused().is_some_and(|f| ui.has_class(f, "tv-input")),
		"the composer has the keys again"
	);
	for line in ["key Meta+a", "type \"x\""] {
		run(&mut session, line);
	}
	let events = &state(&mut session)["focused"]["surface_events"];
	assert!(
		events.as_array().unwrap().iter().any(|e| {
			e["ev"] == "edit" && e["from"] == 0 && e["to"] == DRAFT.len() && e["text"] == "x"
		}),
		"the first key replaces the draft: {events}"
	);
}

#[test]
fn typing_right_after_select_all_replaces_the_whole_draft() {
	let mut session = open_draft("select-all");
	// No frame passes between ⌘A and the first typed key but the one ⌘A
	// draws: that key must already see the selection.
	for line in ["key Meta+a", "type \"keep\""] {
		run(&mut session, line);
	}
	let state = state(&mut session);
	let edit = state["focused"]["surface_events"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|e| e["ev"] == "edit")
		.unwrap_or_else(|| panic!("an edit event: {state}"));
	assert_eq!(edit["from"], 0, "{edit}");
	assert_eq!(edit["to"], DRAFT.len(), "{edit}");
	assert_eq!(edit["len"], DRAFT.len(), "no key reached the program ahead of it: {edit}");
	assert_eq!(edit["text"], "k", "the first key replaces the selection: {edit}");
}

/// What reached the chat program, distinguishing a paste from a key or
/// submission.
#[derive(Debug, PartialEq, Eq)]
enum ReplyInput {
	Key(Vec<u8>),
	Paste(String),
}

struct ReplyRecorder(flume::Sender<ReplyInput>);

impl stencil_term::DeferredInput for ReplyRecorder {
	fn write(&mut self, bytes: &[u8]) {
		self.0.send(ReplyInput::Key(bytes.to_vec())).unwrap();
	}

	fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
		self.0.send(ReplyInput::Paste(text.to_owned())).unwrap();
	}
}

#[test]
fn reply_with_selection_from_a_recorded_shortcut_and_the_palette() {
	let mut session = open_draft("reply-with-selection");
	for line in [
		r#"prefs search "Reply with Selection""#,
		r#"click ".pf-key[data-q*='reply_with_selection'] .pf-add""#,
		"key F8",
		"key Enter",
		"prefs close",
	] {
		run(&mut session, line);
	}

	let (send, input) = flume::unbounded();
	let app = session.app();
	let pane = app.session.focus_id().unwrap();
	app.stage
		.grid_handle(pane)
		.unwrap()
		.with(&mut app.ui, |_, _, term| {
			term
				.unwrap()
				.defer_input(Some(Box::new(ReplyRecorder(send))));
		})
		.unwrap();

	// Double-click the first word of the fixture's message, not a fixed screen
	// position.
	let paragraph = app.ui.query_all(".md p").unwrap()[0];
	let rect = app.ui.rect_now(paragraph).raw();
	let select = format!("dblclick {:.0} {:.0}", rect.x + 12.0, rect.y + 9.0);
	let quote = ReplyInput::Paste("> Tighten\n\n".into());
	for steps in [&["key F8"][..], &["palette", r#"type ">Reply with Selection""#, "key Enter"]] {
		run(&mut session, &select);
		// Headless clicks lay out without the frame that publishes shortcut
		// context.
		run(&mut session, "wait 9");
		assert_eq!(stencil_ui::input::selection_text(&session.app().ui), "Tighten");
		for step in steps {
			run(&mut session, step);
		}
		assert_eq!(input.try_recv().as_ref(), Ok(&quote), "{steps:?}");
		assert!(input.is_empty(), "{steps:?} must not paste twice or submit");
		let focused = state(&mut session)["focused_element"].to_string();
		assert!(focused.contains("tv-input"), "the chat has the keys: {focused}");
	}

	// Neither an empty selection nor the draft itself is a transcript selection.
	for step in ["click .sf-editor", "key Meta+a"] {
		run(&mut session, step);
		run(&mut session, "wait 9");
		run(&mut session, "key F8");
		assert_eq!(input.try_recv(), Ok(ReplyInput::Key(b"\x1b[19~".to_vec())), "{step}");
		assert!(input.is_empty(), "only F8 reaches the program after {step}");
	}
}

#[test]
fn ime_commit_replaces_the_selected_composer_text() {
	let composition = ["preedit \"に\"", "preedit \"にほん\"", "commit \"日本\""];
	for (name, keys, from, to) in [
		("ime-select-all", &["key Meta+a"][..], 0, DRAFT.len()),
		("ime-select-part", &["key Shift+ArrowLeft"; 2][..], CARET - 2, CARET),
	] {
		let mut session = open_draft(name);
		for line in keys.iter().copied().chain(composition) {
			run(&mut session, line);
		}
		let state = state(&mut session);
		let mut edits = state["focused"]["surface_events"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|e| e["ev"] == "edit");
		let edit = edits
			.next()
			.unwrap_or_else(|| panic!("{name}: the commit did not reach the composer as an edit"));
		assert_eq!(edit["from"], from, "{name}: {edit}");
		assert_eq!(edit["to"], to, "{name}: {edit}");
		assert_eq!(edit["len"], DRAFT.len(), "{name}: {edit}");
		assert_eq!(edit["text"], "日本", "{name}: {edit}");
		assert_eq!(edits.next(), None, "{name}: only the commit should send an edit");
	}
}

#[test]
fn an_empty_chat_keeps_startup_notices_in_place_as_the_draft_grows() {
	let dir = tempfile::tempdir().expect("scratch directory");
	let recording =
		fs::read_to_string(checkout::crate_dir().join("goldens/fixtures/omp-fresh.jsonl"))
			.expect("fresh chat recording");
	let (opening, conversation) = recording.trim_end().rsplit_once('\n').expect("first turn");
	let mut conversation: Value = serde_json::from_str(conversation).expect("first turn frame");
	conversation["body"]["s"] = json!(4);
	let draft = "draft\nsecond line\nthird line\nfourth line\nfifth line";
	let edit = json!({
		"dir": "out", "verb": "f", "body": {"sf": "s:1", "s": 3, "ops": [
			["set", "k.line/input", {"text": draft, "cursor": draft.len()}]
		]}
	});
	let path = dir.path().join("fresh.jsonl");
	fs::write(&path, format!("{opening}\n{edit}\n{conversation}\n")).expect("write fixture");

	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 826.0, height: 650.0, scale: 1.0 };
	session
		.open("fresh-chat-draft", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	let play = |range| format!("surface-play {:?} {range}", path.display().to_string());
	let start = play("until 2");
	for line in ["ready", &start, "wait 1200", "size 826 454", "wait 200"] {
		run(&mut session, line);
	}
	let geometry = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		let rect = |sel| {
			let el = ui.query_all(sel).unwrap()[0];
			ui.rect_now(el).raw()
		};
		assert!(ui.query_all(".tv-bar.has").unwrap().is_empty(), "no rail before the first turn");
		let notice = rect("[data-role='omp.notice.info']");
		let pane = rect(".tv");
		assert!(notice.y >= pane.y && notice.bottom() <= pane.bottom(), "{notice:?}");
		let dock = rect(".tv-dock.seated");
		let slot = rect(".sf-slot.open");
		assert!((dock.center().y - slot.center().y).abs() <= 1.0, "{dock:?} vs {slot:?}");
		(notice.y, rect(".sf-editor").h)
	};
	let (before, short) = geometry(&mut session);
	let grow = play("from 2 until 3");
	for line in ["click .sf-editor", "type draft", &grow, "wait 200"] {
		run(&mut session, line);
	}
	let (after, tall) = geometry(&mut session);
	assert!(tall > short, "the typed draft grew: {short} to {tall}");
	assert!((before - after).abs() <= 1.0, "the notice jumped: {before} to {after}");

	let respond = play("from 3 until 4");
	for line in [&respond, "size 826 320", "wait 900"] {
		run(&mut session, line);
	}
	let ui = &session.app().ui;
	assert!(!ui.query_all(".tv-bar.has").unwrap().is_empty(), "the transcript overflows");
}

/// The attachments fixture: omp's composer holding a picture (`IMG #1`)
/// and 124 lines of pasted text (`TXT #2`, sent whole), its caret at the
/// end; its second frame is omp taking a pasted picture (`IMG #3`).
const ATTACHED: &str = "goldens/fixtures/omp-draft-attachments.jsonl";
/// The picture's label (omp's nerd glyph).
const IMG: &str = "\u{f03e}";
/// The pasted text's label glyph.
const TXT: &str = "\u{f15c}";

/// The attachments fixture's draft before its paste's label.
const BEFORE_PASTE: &str = "\u{f03e} #1 compare these against the ANSI render ";

#[test]
fn value_drafts_apply_on_an_outside_click_but_discard_leaves_the_source_alone() {
	let dir = tempfile::tempdir().expect("scratch directory");
	let path = dir.path().join("draft.json");
	let original = json!({
		"value": "First line\r\nA long second line that stays visible in the expanded draft.",
		"other": 7,
	});
	fs::write(&path, original.to_string()).expect("write fixture");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open("value-draft", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	let open = format!("file open {:?} tab", path.to_string_lossy());
	for line in [
		"ready",
		"file autosave off",
		&open,
		"file mode outline",
		"click .ed-dt-reveal",
		"wait 260",
		"key Meta+a",
		"type \"Discard me\"",
		"click .tn-draft-discard",
		"file save",
		"file wait saved",
	] {
		run(&mut session, line);
	}
	let disk = || {
		serde_json::from_slice::<Value>(&fs::read(&path).expect("read source")).expect("JSON source")
	};
	assert_eq!(disk(), original, "Discard does not change the source");
	for line in [
		"click .ed-dt-reveal",
		"wait 260",
		"key Meta+a",
		"type \"New\"",
		"key Enter",
		"type \"value\"",
		"click 640 780",
		"file save",
		"file wait saved",
	] {
		run(&mut session, line);
	}
	assert_eq!(state(&mut session)["draft"], Value::Null, "the outside press dismisses it");
	assert_eq!(disk(), json!({"value": "New\r\nvalue", "other": 7}), "only the value changes");
}

/// Boots Tern headless as `name`, plays the attachments fixture's first
/// frame and opens its draft with ⌃G.
fn open_attached(name: &str) -> Session<Tern> {
	let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
		.expect("tern boots");
	let path = checkout::crate_dir().join(ATTACHED);
	let play = format!("surface-play {:?} until 1", path.display().to_string());
	for line in ["ready", &play, "wait 700", CTRL_G, "wait 400"] {
		run(&mut session, line);
	}
	session
}

/// The open draft editor's text.
fn text(session: &mut Session<Tern>) -> String {
	state(session)["draft"]["text"]
		.as_str()
		.unwrap_or_default()
		.to_owned()
}

/// The open draft editor's attachment cards (`state`'s `draft.attachments`).
fn cards(session: &mut Session<Tern>) -> Vec<Value> {
	state(session)["draft"]["attachments"]["cards"]
		.as_array()
		.cloned()
		.unwrap_or_default()
}

#[test]
fn the_draft_strip_marks_a_removed_label_gone_and_a_click_restores_it() {
	let mut session = open_attached("draft-strip");
	let opened = text(&mut session);
	let cards_now = cards(&mut session);
	let labels: Vec<&str> = cards_now
		.iter()
		.filter_map(|c| c["label"].as_str())
		.collect();
	assert_eq!(labels, [format!("{IMG} #1"), format!("{TXT} #2")], "a card per chip: {cards_now:?}");
	assert_eq!(cards_now[0]["kind"], "image");
	assert_eq!(cards_now[1]["kind"], "text");
	assert_eq!(cards_now[0]["gone"], false, "the picture's label in the text: {cards_now:?}");

	// A click on the picture's card selects its pill; ⌫ takes it whole.
	for line in ["click .tn-draft-att-main", "wait 100", "key Backspace", "wait 100"] {
		run(&mut session, line);
	}
	assert_eq!(text(&mut session), opened[format!("{IMG} #1").len()..]);
	let cards_now = cards(&mut session);
	assert_eq!(cards_now[0]["gone"], true, "its card says it is dropped: {cards_now:?}");
	assert_eq!(cards_now[0]["shown"], true, "and stays to bring it back: {cards_now:?}");

	for line in ["click .tn-draft-att.gone .tn-draft-att-main", "wait 100"] {
		run(&mut session, line);
	}
	let draft = state(&mut session)["draft"].clone();
	assert_eq!(draft["text"], opened.as_str(), "the label back at the caret: {draft}");
	assert_eq!(draft["caret"], format!("{IMG} #1").len(), "after it: {draft}");
	assert_eq!(cards(&mut session)[0]["gone"], false);
}

#[test]
fn the_draft_opens_its_paste_in_place_of_its_label() {
	let mut session = open_attached("draft-paste-text");
	let draft = state(&mut session)["draft"].clone();
	let text = draft["text"].as_str().unwrap_or_default();
	assert!(
		text.starts_with(&format!("{BEFORE_PASTE}import {{ Agent }}")),
		"the label's place holds the pasted text: {text:?}"
	);
	assert!(text.ends_with("// line 124"), "all of it: {text:?}");
	assert!(!text.contains(TXT), "no label left: {text:?}");
	assert_eq!(draft["caret"], text.len(), "the composer's caret after the paste: {draft}");
	let cards_now = cards(&mut session);
	assert_eq!(cards_now[1]["shown"], false, "it is text, no attachment: {cards_now:?}");
	assert_eq!(cards_now[0]["shown"], true);

	// Closed unedited, the composer keeps its chips.
	for line in ["key Escape", "wait 300"] {
		run(&mut session, line);
	}
	let state = state(&mut session);
	assert_eq!(state["draft"], Value::Null, "Esc closed it");
	let edits = state["focused"]["surface_events"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|e| e["ev"] == "edit")
		.count();
	assert_eq!(edits, 0, "nothing told the program: {state}");
}

#[test]
fn a_tldraw_copy_is_an_attachment_not_markup_in_the_draft() {
	let envelope = json!({
		"type": "application/tldraw",
		"kind": "content",
		"version": 2,
		"data": { "shapes": [
			{"id":"shape:note","type":"note","props":{"text":"A board","color":"yellow"}}
		]}
	});
	for (i, clipboard) in [
		format!("clipboard html {:?} text \"A board\"", format!("<div data-tldraw>{envelope}</div>")),
		format!("clipboard text {:?}", envelope.to_string()),
	]
	.into_iter()
	.enumerate()
	{
		let mut session = open_attached(&format!("draft-tldraw-{i}"));
		let opened = text(&mut session);
		for line in [clipboard.as_str(), "key Meta+v", "wait 200"] {
			run(&mut session, line);
		}
		assert_eq!(text(&mut session), opened, "the markup must not land in the editor");
		assert_eq!(
			state(&mut session)["draft"]["attachments"]["waiting"],
			true,
			"the copied canvas takes the attachment path"
		);
	}
}

#[test]
fn a_picture_pasted_into_the_draft_lands_at_its_caret_once_the_program_attaches_it() {
	let dir = tempfile::tempdir().expect("a temporary directory");
	let mut png = Vec::new();
	stencil_image::encode_png(1, 1, &[stencil_color::Rgba8::new(9, 8, 7, 255)], &mut png)
		.expect("a PNG");
	let shot = dir.path().join("shot.png");
	std::fs::write(&shot, &png).expect("written");
	let path = checkout::crate_dir().join(ATTACHED);
	let play = format!("surface-play {:?} from 1 until 2", path.display().to_string());
	for (name, flavors) in [
		("draft-paste", "flavor image/png"),
		("draft-paste-with-text", "text \"Text from the screenshot\" flavor public.png"),
	] {
		let mut session = open_attached(name);
		let opened = text(&mut session);
		let clipboard = format!("clipboard {flavors} {:?}", shot.display().to_string());
		for line in [clipboard.as_str(), "key Meta+v", "wait 100"] {
			run(&mut session, line);
		}
		assert_eq!(text(&mut session), opened, "{name}: no fallback text in the draft");
		assert_eq!(
			state(&mut session)["draft"]["attachments"]["waiting"],
			true,
			"{name}: the program can read the attachment"
		);
		// omp attaches the picture and emits the label and a third chip.
		for line in [play.as_str(), "wait 300"] {
			run(&mut session, line);
		}
		let draft = state(&mut session)["draft"].clone();
		let want = format!("{opened} {IMG} #3 ");
		assert_eq!(draft["text"], want.as_str(), "the label at the caret: {draft}");
		assert_eq!(draft["caret"], want.len(), "the caret after it: {draft}");
		let cards_now = cards(&mut session);
		assert_eq!(cards_now.len(), 3, "its card joins the strip: {cards_now:?}");
		assert_eq!(cards_now[2]["gone"], false);
	}
}

#[test]
fn clicking_a_paste_chip_opens_it_editable_and_ctrl_g_unfolds_nerd_icon_pastes() {
	let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open(
			"draft-paste-edit",
			std::env::temp_dir().join("stencil-draft-paste-edit"),
			viewport,
			false,
			"",
		)
		.expect("tern boots");
	let pasted = "sooo line 1\nI know line 2\nline 3";
	let fixture_dir = tempfile::tempdir().expect("temp dir");
	let fixture = fixture_dir.path().join("paste-edit.jsonl");
	let chips = json!({
		"id": "chips", "k": "row", "p": {"role": "omp.composer.chips"}, "c": [
			{"id": "c1", "k": "card", "p": {
				"role": "omp.composer.chip", "kind": "paste",
				"head": [{"s": "strong icon", "t": TXT}, {"s": "strong", "t": "#1"}],
				"actions": {"click": "edit"},
			}, "c": [
				{"id": "c1.p", "k": "text", "p": {"spans": [{"t": "sooo line 1\nI know line 2", "s": "muted"}]}},
				{"id": "c1.m", "k": "text", "p": {"spans": [{"t": "+3 lines", "s": "dim"}]}},
			]},
		],
	});
	let line = json!({
		"id": "line", "k": "row", "p": {"role": "omp.composer.line"}, "c": [
			{"id": "ed", "k": "editor", "p": {
				"text": format!("{TXT} #1 "), "cursor": 5,
				"decor": [
					{"from": 0, "to": 4, "s": "accent strong", "atom": true,
						"richAtom": {"type": "paste", "n": 1, "content": pasted}, "plain": pasted},
				],
			}},
		],
	});
	let comp = json!({"id": "comp", "k": "col", "p": {"role": "omp.editor"}, "c": [chips, line]});
	let ops = json!([
		["add", "main", "s:1", null, {"id": "main", "k": "col"}],
		["add", "dock", "s:1", null, {"id": "dock", "k": "col"}],
		["add", "layer", "s:1", null, {"id": "layer", "k": "col"}],
		["add", "comp", "dock", null, comp],
		["focus", "ed"],
	]);
	let lines = [
		json!({"t": 1790699999999u64, "dir": "out", "verb": "q", "body": {"q": "hello", "v": [1], "app": "omp", "features": ["edit"]}}),
		json!({"t": 1790700000000u64, "dir": "out", "verb": "o", "body": {"id": "s:1", "mode": "inline", "title": "omp", "role": "omp.session"}}),
		json!({"t": 1790700000200u64, "dir": "out", "verb": "f", "body": {"sf": "s:1", "s": 1, "ops": ops}}),
	];
	let body = lines
		.iter()
		.map(|v| serde_json::to_string(v).unwrap())
		.collect::<Vec<_>>()
		.join("\n");
	fs::write(&fixture, format!("{body}\n")).expect("fixture written");
	let play = format!("surface-play {:?} until 1", fixture.display().to_string());
	for line in ["ready", &play, "wait 400"] {
		run(&mut session, line);
	}

	// Clicking the paste chip opens Tern's editable draft editor with its full
	// text, and saving sends `change` back to the card.
	for line in ["click [data-role=\"omp.composer.chip\"]", "wait 100"] {
		run(&mut session, line);
	}
	let draft = state(&mut session)["draft"].clone();
	assert_eq!(draft["text"], pasted, "paste card opens its text editable: {draft}");
	for line in ["type \"edited: \"", "key Escape", "wait 200"] {
		run(&mut session, line);
	}
	assert_eq!(state(&mut session)["draft"], Value::Null, "Esc closes and saves");
	let changes: Vec<Value> = state(&mut session)["focused"]["surface_events"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|e| e["ev"] == "change" && e["id"] == "c1")
		.cloned()
		.collect();
	assert_eq!(changes.len(), 1, "one change event sent: {changes:?}");
	assert_eq!(changes[0]["value"], format!("edited: {pasted}"));

	// ⌃G unfolds the Nerd-Font paste chip completely with no attachment icon or
	// strip card left.
	for line in [CTRL_G, "wait 100"] {
		run(&mut session, line);
	}
	let full = state(&mut session)["draft"].clone();
	assert_eq!(full["text"], format!("{pasted} "));
	assert!(!full["text"].as_str().unwrap().contains(TXT));
	assert_eq!(full["attachments"]["cards"][0]["shown"], false);
}

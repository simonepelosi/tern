//! A tall omp ask stays inside its pane. In a pane shorter than the window
//! (the lower half of a split) the ask used to grow to the window's 60vh cap
//! and run off the pane's top, its tabs and question out of sight; now the
//! dock never outgrows the pane, the ask's options (and its Review tab's
//! answers) scroll, and its actions stay at its foot.
//!
//! Headless: omp's three-question ask (`omp-panel-ask-multi.jsonl`) in the
//! lower pane of a 760×600 window split down, then an ask whose question
//! runs to several paragraphs (`omp-panel-ask-tall.jsonl`), which used to
//! push Submit and Skip off the ask's foot, in the composer's place: the
//! question scrolls instead, and the composer's model and effort chips, which
//! went with the composer, stay in sight in the ask's footer.
//!
//! An ask written as an HTML form (`omp-panel-ask-form.jsonl`: six tabs,
//! sentence-long question labels) keeps what the user is on in sight: the
//! form scrolls to the text field it focuses, which used to stay below the
//! fold, the tab strip scrolls to the active tab, which used to stay clipped
//! past the strip's end, and Review's answers keep their room, which the
//! labels used to take whole.
//!
//! omp's ask over the composer (`omp-ask.jsonl`) collapses to a line that
//! gives its room to the transcript, and on a phone a finger on its grabber
//! moves the sheet alone, not the transcript behind it.
//!
//! An extension's yes/no question with 80 lines under its title
//! (`omp-panel-confirm-long.jsonl`) used to put its answers below the
//! window: its text scrolls, and the answers stay in the pane. A pick with
//! more options than its card holds (`omp-panel-pick-long.jsonl`) scrolls to
//! its last one under a title that stays, and a text prompt with a long
//! explanation (`omp-panel-hook-input-long.jsonl`) keeps its field and buttons.

use std::{fs, path::Path};

use serde_json::Value;
use stencil_harness::{Session, Viewport};
use stencil_math::DRect;
use stencil_ui::TextPos;
use stencil_window::Json;
use tern::view::Tern;

use crate::checkout;

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// The box (`[left, top, width, height]`, px) of every element `selector`
/// matches.
fn rects(session: &mut Session<Tern>, selector: &str) -> Vec<DRect> {
	let dump = run(session, &format!("dump {selector}")).expect("dump");
	let rects: Vec<DRect> = dump["elements"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|e| {
			let rect = &e["rect"];
			Some(DRect::new(
				rect[0].as_f64()?,
				rect[1].as_f64()?,
				rect[2].as_f64()?,
				rect[3].as_f64()?,
			))
		})
		.collect();
	assert!(!rects.is_empty(), "no {selector} box: {dump}");
	rects
}

/// The top and bottom (px) of every element `selector` matches.
fn spans(session: &mut Session<Tern>, selector: &str) -> Vec<(f64, f64)> {
	rects(session, selector)
		.into_iter()
		.map(|r| (r.y, r.y + r.h))
		.collect()
}

/// A headless 760×600 Tern named `name`.
fn boot(name: &str) -> Session<Tern> {
	let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 760.0, height: 600.0, scale: 1.0 };
	session
		.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
		.expect("tern boots");
	session
}

/// The control line that plays recording `fixture` (of `goldens/fixtures`)
/// up to frame `until`.
fn play(fixture: &str, until: u32) -> String {
	let path = checkout::crate_dir().join("goldens/fixtures").join(fixture);
	format!("surface-play {:?} until {until}", path.display().to_string())
}

/// The control line that plays recording `fixture` on from after frame
/// `from` up to frame `until`, in the pane already playing it.
fn resume(fixture: &str, from: u32, until: u32) -> String {
	let path = checkout::crate_dir().join("goldens/fixtures").join(fixture);
	format!("surface-play {:?} from {from} until {until}", path.display().to_string())
}

/// Asserts the ask lies inside the lower pane with its actions at its foot.
fn assert_inside(session: &mut Session<Tern>, tab: &str) {
	const ASK: &str = ".sf-col[data-role='omp.editor.ask']";
	let pane = spans(session, ".tv")
		.into_iter()
		.max_by(|a, b| a.0.total_cmp(&b.0))
		.expect("the lower pane");
	let ask = spans(session, ASK)[0];
	let actions = spans(session, &format!("{ASK} > [data-role='omp.actions']"))[0];
	assert!(
		ask.0 >= pane.0 && ask.1 <= pane.1 + 0.5,
		"{tab}: the ask spans {ask:?}, outside its pane at {pane:?}"
	);
	assert!(
		actions.1 <= ask.1 + 0.5,
		"{tab}: the ask's actions end at {}, below the ask's foot at {}",
		actions.1,
		ask.1
	);
}

#[test]
fn long_permission_choices_keep_the_enter_default_in_view() {
	const SHEET: &str = "[data-role='omp.overlay.permission']";
	let mut session = boot("dock-permission");
	for line in ["ready", &play("acp-permission.jsonl", 1), "wait 500"] {
		run(&mut session, line);
	}
	for (width, style) in [(760, "Reader"), (420, "Console")] {
		run(&mut session, &format!("size {width} 600"));
		run(&mut session, &format!("palette \"Chat style: {style}\""));
		run(&mut session, "key Enter");
		run(&mut session, "wait 500");
		let sheet = rects(&mut session, SHEET)[0];
		assert!(sheet.x >= 0.0 && sheet.x + sheet.w <= f64::from(width), "{style}: {sheet:?}");
		let buttons = format!("{SHEET} [data-role='omp.btn']");
		let options = rects(&mut session, &buttons);
		let labels = rects(&mut session, &format!("{buttons} > .sf-text"));
		let primary = rects(&mut session, &format!("{buttons}[data-tone='accent']"))[0];
		assert_eq!(options.len(), 3);
		assert_eq!(labels.len(), options.len());
		assert_eq!(primary, options[2]);
		for pair in options.windows(2) {
			let [a, b] = [pair[0], pair[1]];
			assert!(a.x + a.w <= b.x || a.y + a.h <= b.y, "{style}: {a:?} overlaps {b:?}");
		}
		for (button, label) in options.iter().zip(labels) {
			for (outer, inner) in [(sheet, *button), (*button, label)] {
				assert!(
					inner.w > 0.0
						&& inner.h > 0.0
						&& inner.x >= outer.x - 0.5
						&& inner.y >= outer.y - 0.5
						&& inner.x + inner.w <= outer.x + outer.w + 0.5
						&& inner.y + inner.h <= outer.y + outer.h + 0.5,
					"{width}px: {inner:?} outside {outer:?}"
				);
			}
		}
	}
}

#[test]
fn a_long_confirm_scrolls_with_its_answers_in_reach() {
	const CARD: &str = "[data-role='omp.overlay.hook-confirm']";
	let mut session = boot("dock-confirm");
	for line in ["ready", &play("omp-panel-confirm-long.jsonl", 1), "wait 500"] {
		run(&mut session, line);
	}
	// Beside the question, under it in a narrow pane, then in half the height.
	for (style, setup) in
		[("Reader", "size 760 600"), ("Console", "size 340 600"), ("Spine", "size 760 300")]
	{
		run(&mut session, setup);
		run(&mut session, &format!("palette \"Chat style: {style}\""));
		run(&mut session, "key Enter");
		run(&mut session, "wait 500");
		let pane = rects(&mut session, ".tv")[0];
		let question =
			rects(&mut session, &format!("{CARD} > [data-role='omp.hook-select.head']"))[0];
		let text = format!("{CARD} [data-role='omp.hook-select.detail']");
		assert!(question.y >= pane.y, "{style}: the question {question:?} leaves its pane {pane:?}");
		for answer in rects(&mut session, &format!("{CARD} [data-role='omp.btn']")) {
			assert!(
				answer.h > 0.0 && answer.y >= pane.y && answer.y + answer.h <= pane.y + pane.h,
				"{style}: the answer {answer:?} leaves its pane {pane:?}"
			);
		}
		let below = rects(&mut session, &text)[0];
		assert!(below.y + below.h > question.y + question.h, "{style}: nothing to scroll");
		run(&mut session, &format!("move {} {}", question.x + 40.0, question.y + 40.0));
		run(&mut session, "wheel 0 5000");
		run(&mut session, "wait 500");
		let end = rects(&mut session, &text)[0];
		assert!(
			end.y + end.h <= question.y + question.h,
			"{style}: the last line ends at {}, below the question's foot {question:?}",
			end.y + end.h
		);
	}
}

/// Asserts `inner` lies within `outer`, top to bottom.
fn assert_within(outer: DRect, inner: DRect, what: &str) {
	assert!(
		inner.h > 0.0 && inner.y >= outer.y - 0.5 && inner.y + inner.h <= outer.y + outer.h + 0.5,
		"{what} at {inner:?} leaves {outer:?}"
	);
}

#[test]
fn a_long_pick_scrolls_to_its_last_option_under_its_title() {
	const CARD: &str = "[data-role='omp.overlay.hook-select']";
	let mut session = boot("dock-pick");
	for line in ["size 760 500", "ready", &play("omp-panel-pick-long.jsonl", 1), "wait 500"] {
		run(&mut session, line);
	}
	let pane = rects(&mut session, ".tv")[0];
	let card = rects(&mut session, CARD)[0];
	assert_within(pane, card, "the card");
	let head = rects(&mut session, &format!("{CARD} > [data-role='omp.hook-select.head']"))[0];
	for part in ["title", "detail"] {
		let text = rects(&mut session, &format!("{CARD} [data-role='omp.hook-select.{part}']"))[0];
		assert_within(head, text, part);
	}
	let list = rects(&mut session, &format!("{CARD} > .sf-list"))[0];
	assert_within(card, list, "the list");
	run(&mut session, &format!("move {} {}", list.x + 40.0, list.y + 40.0));
	run(&mut session, "wheel 0 5000");
	run(&mut session, "wait 500");
	let last = *rects(&mut session, &format!("{CARD} .sf-item"))
		.last()
		.expect("options");
	assert_within(list, last, "the last option");
}

#[test]
fn a_long_text_prompt_keeps_its_field_and_buttons() {
	const CARD: &str = "[data-role='omp.overlay.hook-input']";
	let mut session = boot("dock-prompt");
	for line in ["size 760 300", "ready", &play("omp-panel-hook-input-long.jsonl", 1), "wait 500"] {
		run(&mut session, line);
	}
	let pane = rects(&mut session, ".tv")[0];
	let head = rects(&mut session, &format!("{CARD} > [data-role='omp.hook-input.head']"))[0];
	let title = rects(&mut session, &format!("{CARD} [data-role='omp.hook-input.title']"))[0];
	assert_within(head, title, "the title");
	for part in ["[data-role='omp.hook-input.field']", "[data-role='omp.btn']"] {
		for rect in rects(&mut session, &format!("{CARD} {part}")) {
			assert_within(pane, rect, part);
		}
	}
}

#[test]
fn a_tall_ask_stays_inside_a_split_pane() {
	const FIXTURE: &str = "omp-panel-ask-multi.jsonl";
	let mut session = boot("dock-ask");

	for line in ["ready", "split down", &play(FIXTURE, 8), "wait 500"] {
		run(&mut session, line);
	}
	assert_inside(&mut session, "the Tests question");

	for line in [&play(FIXTURE, 9), "wait 500"] {
		run(&mut session, line);
	}
	assert_inside(&mut session, "Review");

	// The composer, its bar, then an ask with a long question in its place,
	// in a fresh window.
	const TALL: &str = "omp-panel-ask-tall.jsonl";
	const ASK: &str = ".sf-col[data-role='omp.editor.ask']";
	drop(session);
	let mut session = boot("dock-ask-tall");
	for line in ["ready", "split down", &play(TALL, 1), "wait 500", &resume(TALL, 1, 2), "wait 500"]
	{
		run(&mut session, line);
	}
	assert_inside(&mut session, "a long question");
	let ask = spans(&mut session, ASK)[0];
	let question = spans(&mut session, &format!("{ASK} > [data-role='omp.ask.question']"))[0];
	assert!(
		question.1 - question.0 >= 20.0 && question.0 >= ask.0,
		"the question spans {question:?} in an ask at {ask:?}"
	);
	const FOOT: &str = "> [data-role='omp.actions']";
	let actions = spans(&mut session, &format!("{ASK} {FOOT}"))[0];
	let model = rects(&mut session, &format!("{ASK} {FOOT} > .sf-ask-bar .sf-ask-model"))[0];
	let (top, width, height) = (model.y, model.w, model.h);
	assert!(
		width > 0.0 && height > 0.0 && top >= actions.0 && top + height <= actions.1 + 0.5,
		"the model chip is {width}×{height} at {top}, outside the ask's actions at {actions:?}"
	);
}

#[test]
fn a_form_ask_keeps_what_the_user_is_on_in_sight() {
	const FIXTURE: &str = "omp-panel-ask-form.jsonl";
	const FORM: &str = ".sf-col[data-role='omp.editor.ask'] > .sf-list";
	const TABS: &str = ".sf-tabs[data-role='omp.ask.questions']";
	const ANSWERS: &str = ".sf-kv[data-role='omp.ask.answers']";
	let mut session = boot("dock-ask-form");

	// The form opens with the caret in its text field, under more context
	// than the ask's height shows.
	for line in ["ready", &play(FIXTURE, 1), "wait 500"] {
		run(&mut session, line);
	}
	let view = spans(&mut session, FORM)[0];
	let field = spans(&mut session, &format!("{FORM} .sf-editor"))[0];
	assert!(
		field.0 >= view.0 && field.1 <= view.1 + 0.5,
		"the focused field spans {field:?}, outside the form's view at {view:?}"
	);

	// The fifth question's tab lies past the strip's width.
	for line in [&play(FIXTURE, 9), "wait 500"] {
		run(&mut session, line);
	}
	let strip = rects(&mut session, TABS)[0];
	let (left, width) = (strip.x, strip.w);
	let active = rects(&mut session, &format!("{TABS} > .sf-tab.on"))[0];
	let (tab, tab_width) = (active.x, active.w);
	assert!(
		tab >= left && tab + tab_width <= left + width + 0.5,
		"the active tab spans {tab}..{}, outside its strip at {left}..{}",
		tab + tab_width,
		left + width
	);

	for line in [&play(FIXTURE, 10), "wait 500"] {
		run(&mut session, line);
	}
	let room = rects(&mut session, ANSWERS)[0].w;
	for r in rects(&mut session, &format!("{ANSWERS} .sf-kv-v")) {
		let answer = r.w;
		assert!(answer >= room / 2.0, "an answer is {answer} px wide in a review {room} px wide");
	}
}

#[test]
fn a_question_over_the_composer_collapses_out_of_the_transcripts_way() {
	const DIALOG: &str = "[data-role='omp.dock.dialog']";
	const REPLY: &str = ".sf-tool[data-role='omp.tool.ask']";
	const PEEK: &str = ".sf-ask-peek";
	let mut session = boot("dock-ask-collapse");
	for line in ["ready", &play("omp-ask.jsonl", 187), "wait 500"] {
		run(&mut session, line);
	}
	for style in ["Reader", "Spine", "Console"] {
		run(&mut session, &format!("palette \"Chat style: {style}\""));
		for line in ["key Enter", "wait 500"] {
			run(&mut session, line);
		}
		let whole = rects(&mut session, DIALOG)[0];
		for line in ["click .sf-ask-fold", "wait 600"] {
			run(&mut session, line);
		}
		let line = rects(&mut session, DIALOG)[0];
		assert!(line.h < 60.0 && line.h * 3.0 < whole.h, "{style}: {whole:?} collapses to {line:?}");
		assert!(
			(line.y + line.h - whole.y - whole.h).abs() < 1.0,
			"{style}: {line:?} leaves the composer {whole:?} stood on"
		);
		for line in ["click .sf-ask-peek", "wait 600"] {
			run(&mut session, line);
		}
		assert_eq!(rects(&mut session, DIALOG)[0], whole, "{style}: it opens as it was");
	}

	// On a phone.
	drop(session);
	let mut session = boot("dock-ask-collapse-phone");
	for line in ["size 390 844 3", "phone", "ready", &play("omp-ask.jsonl", 187), "wait 600"] {
		run(&mut session, line);
	}
	let grab = rects(&mut session, ".ph-ask-grab")[0];
	let (x, y) = (grab.x + grab.w / 2.0, grab.y + grab.h / 2.0);
	let (sheet, reply) = (rects(&mut session, DIALOG)[0], rects(&mut session, REPLY)[0]);
	run(&mut session, &format!("touch down 1 {x} {y}"));
	run(&mut session, &format!("touch move 1 {x} {} steps 6", y + 70.0));
	assert!((rects(&mut session, DIALOG)[0].y - sheet.y - 70.0).abs() < 1.0, "it follows");
	assert_eq!(rects(&mut session, REPLY)[0].y, reply.y, "the transcript stays put");
	run(&mut session, &format!("touch move 1 {x} {} steps 6", y + 140.0));
	run(&mut session, &format!("touch up 1 {x} {}", y + 140.0));
	run(&mut session, "wait 600");
	let bar = rects(&mut session, PEEK)[0];
	assert!((44.0..60.0).contains(&bar.h), "a bar a thumb can press: {bar:?}");
}

/// The recording of an extension's prompt: asked, typed in, refused.
const PROMPT_FIXTURE: &str = "omp-panel-hook-input.jsonl";
/// The prompt.
const PROMPT: &str = ".sf-col[data-role='omp.overlay.hook-input']";
/// The prompt's hint and the reason its input is refused, as recorded.
const HINT: &str = "Match a title or an author, or jump straight to a number.";
const REASON: &str = "“#4a2” isn't a pull request number; use digits, like #482.";
/// A phone's width, its height and the height its keyboard leaves.
const SMALL_PHONE: [u32; 3] = [320, 568, 312];
const PHONE: [u32; 3] = [390, 844, 470];

/// Prose of `len` characters.
fn prose(len: usize) -> String {
	"plain words that wrap over the lines of a phone "
		.chars()
		.cycle()
		.take(len)
		.collect()
}

/// Writes the prompt's recording to `dir` with `from` replaced by `to`;
/// returns its path.
fn edited_prompt(dir: &Path, from: &str, to: &str) -> String {
	let source = checkout::crate_dir()
		.join("goldens/fixtures")
		.join(PROMPT_FIXTURE);
	let recording = fs::read_to_string(source).expect("the prompt's recording");
	assert!(recording.contains(from), "no {from} in the prompt's recording");
	let path = dir.join(PROMPT_FIXTURE);
	fs::write(&path, recording.replace(from, to)).expect("the edited recording");
	path.to_str().expect("a UTF-8 path").to_owned()
}

/// Plays `fixture`'s prompt on a phone, taps its field and opens the
/// keyboard.
fn type_in_prompt(
	session: &mut Session<Tern>,
	fixture: &str,
	[width, height, over_keyboard]: [u32; 3],
) {
	for line in [
		&format!("size {width} {height} 3"),
		"phone",
		"home-indicator 0",
		"ready",
		&play(fixture, 1),
		"wait 500",
		&format!("click {PROMPT} .sf-input"),
		&format!("size {width} {over_keyboard} 3"),
		"wait 500",
	] {
		run(session, line);
	}
}

/// Plays the prompt [`type_in_prompt`] opened on until its input is refused.
fn refuse(session: &mut Session<Tern>, fixture: &str) {
	for line in [&resume(fixture, 1, 3), "wait 700"] {
		run(session, line);
	}
}

/// Asserts the refused prompt's title, field, reason and Submit show in that
/// order between the dock's top and the keyboard, and Cancel over none of
/// them.
fn assert_answerable(session: &mut Session<Tern>, case: &str) {
	let (dock_top, dock_foot) = spans(session, ".tv-dock")[0];
	let submit_foot = spans(session, &format!("{PROMPT} [data-id$='/submit']"))[0].1;
	assert!(
		submit_foot <= dock_foot + 0.5,
		"{case}: Submit ends at {submit_foot}, under the keyboard at {dock_foot}"
	);
	let mut above = ("the dock's top", dock_top);
	for (name, selector) in [
		("the title", "[data-role='omp.hook-input.title']"),
		("the field", ".sf-input"),
		("the reason", ".sf-input + .sf-text"),
		("Submit", "[data-id$='/submit']"),
	] {
		let (top, foot) = spans(session, &format!("{PROMPT} {selector}"))[0];
		assert!(foot - top >= 16.0, "{case}: {name} is {} px high", foot - top);
		assert!(top >= above.1 - 0.5, "{case}: {name} at {top} is over {} at {}", above.0, above.1);
		above = (name, foot);
	}
	assert_cancel_clear(session, case, &[
		"[data-role='omp.hook-input.title']",
		".sf-input",
		".ph-clear",
		".sf-input + .sf-text",
		"[data-id$='/submit']",
	]);
}

/// Asserts the prompt's Cancel overlaps none of its parts `selectors` match.
fn assert_cancel_clear(session: &mut Session<Tern>, case: &str, selectors: &[&str]) {
	let cancel = rects(session, &format!("{PROMPT} [data-id$='/cancel']"))[0];
	for selector in selectors {
		let part = rects(session, &format!("{PROMPT} {selector}"))[0];
		assert!(
			cancel.x + cancel.w <= part.x + 0.5
				|| part.x + part.w <= cancel.x + 0.5
				|| cancel.y + cancel.h <= part.y + 0.5
				|| part.y + part.h <= cancel.y + 0.5,
			"{case}: Cancel at {cancel:?} overlaps {selector} at {part:?}"
		);
	}
}

#[test]
fn a_refused_prompt_keeps_its_reason_and_submit_over_the_keyboard() {
	let mut session = boot("dock-ask-keyboard");
	type_in_prompt(&mut session, PROMPT_FIXTURE, SMALL_PHONE);
	refuse(&mut session, PROMPT_FIXTURE);
	assert_answerable(&mut session, "a small phone");
}

#[test]
fn a_long_refusal_reason_scrolls_over_submit() {
	let dir = tempfile::tempdir().expect("a directory");
	let fixture = edited_prompt(dir.path(), REASON, &prose(620));
	for (name, phone) in [("small-phone", SMALL_PHONE), ("phone", PHONE)] {
		let mut session = boot(&format!("dock-ask-long-reason-{name}"));
		type_in_prompt(&mut session, &fixture, phone);
		refuse(&mut session, &fixture);
		assert_answerable(&mut session, name);

		let reason = format!("{PROMPT} .sf-input + .sf-text");
		for line in [&format!("hover {reason}"), "wheel 0 2000", "wait 500"] {
			run(&mut session, line);
		}
		let view = spans(&mut session, &reason)[0];
		let text = spans(&mut session, &format!("{reason} > span"))[0];
		assert!(
			text.0 < view.0 && text.1 <= view.1 + 0.5,
			"{name}: scrolled to its end, the reason spans {text:?} in {view:?}"
		);
	}
}

/// A long hint gives its height to the field and Submit, and scrolls in the
/// box it keeps, clear of Cancel.
#[test]
fn a_long_hint_scrolls_over_the_field_and_submit() {
	const DETAIL: &str = "[data-role='omp.hook-input.detail']";
	let dir = tempfile::tempdir().expect("a directory");
	let hint = edited_prompt(dir.path(), HINT, &prose(950));
	let mut session = boot("dock-ask-long-hint");
	type_in_prompt(&mut session, &hint, PHONE);
	let dock_foot = spans(&mut session, ".tv-dock")[0].1;
	for part in [".sf-input", "[data-id$='/submit']"] {
		let foot = spans(&mut session, &format!("{PROMPT} {part}"))[0].1;
		assert!(foot <= dock_foot + 0.5, "{part} ends at {foot}, under the keyboard at {dock_foot}");
	}
	let scrolled = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		let hint = ui
			.query_all(&format!("{PROMPT} {DETAIL}"))
			.expect("a selector")[0];
		ui.node(hint).scroll[1]
	};
	assert!(scrolled(&mut session) < 0.5, "the hint opens at its start");
	let detail = rects(&mut session, &format!("{PROMPT} {DETAIL}"))[0];
	for line in [&format!("move {} {}", detail.x + 20.0, detail.y + 20.0), "wheel 0 60", "wait 500"]
	{
		run(&mut session, line);
	}
	let by = scrolled(&mut session);
	assert!(by >= 40.0, "the hint scrolled by {by} px");
	assert_cancel_clear(&mut session, "a scrolled hint", &[DETAIL, ".sf-input"]);
}

#[test]
fn cancel_keeps_clear_of_the_field_over_a_long_reason() {
	let dir = tempfile::tempdir().expect("a directory");
	let reason = edited_prompt(dir.path(), REASON, &prose(370));
	let mut session = boot("dock-ask-reason");
	type_in_prompt(&mut session, &reason, PHONE);
	refuse(&mut session, &reason);
	assert_answerable(&mut session, "a long reason");
}

#[test]
fn a_working_row_leaves_a_refused_prompt_its_title() {
	const DOCKED: &str = r#"["add","2","dock","#;
	let source = checkout::crate_dir().join("goldens/fixtures/omp-composer-working.jsonl");
	let recording = fs::read_to_string(source).expect("the working row's recording");
	let row = recording
		.lines()
		.map(|line| serde_json::from_str::<Value>(line).expect("a JSON frame"))
		.find_map(|frame| {
			let ops = frame["body"]["ops"].as_array()?;
			ops.iter()
				.find(|op| op[0] == "add" && op[1] == "act")
				.cloned()
		})
		.expect("the working row");
	let dir = tempfile::tempdir().expect("a directory");
	let fixture = edited_prompt(dir.path(), DOCKED, &format!("{row},{DOCKED}"));
	let mut session = boot("dock-ask-working");
	type_in_prompt(&mut session, &fixture, SMALL_PHONE);
	refuse(&mut session, &fixture);
	assert_answerable(&mut session, "under a working row");
}

/// The prompt's title, as recorded, and one of several lines.
const TITLE: &str = "Search open pull requests";
const LONG_TITLE: &str = "The deploy script wants a release tag that is not taken yet. Which tag \
                          should it push to the production remote now?";

/// Short of room the hint gives up its height first, down to a line, then a
/// title of several lines, down to two, and only then the reason.
#[test]
fn a_prompts_title_shows_whole_while_there_is_room() {
	/// A line of the hint, and two of the title, where the prompt is not
	/// compact.
	const LEAST: [f64; 2] = [20.3, 44.0];
	let dir = tempfile::tempdir().expect("a directory");
	let fixture = edited_prompt(dir.path(), TITLE, LONG_TITLE);
	let mut session = boot("dock-ask-title");
	let heights = |session: &mut Session<Tern>| {
		[
			"[data-role='omp.hook-input.detail']",
			"[data-role='omp.hook-input.title']",
			".sf-input + .sf-text",
		]
		.map(|part| rects(session, &format!("{PROMPT} {part}"))[0].h)
	};
	let [width, height, least] = SMALL_PHONE;
	type_in_prompt(&mut session, &fixture, [width, 844, 844]);
	refuse(&mut session, &fixture);
	let whole = heights(&mut session);
	assert!(whole[0] >= 40.0 && whole[1] >= 150.0, "{whole:?} px are not several lines");

	// The hint gives way, then the title, nearly down to its two lines.
	let mut given = [false; 2];
	for over_keyboard in [580, height, 560, 540, 500, 440] {
		run(&mut session, &format!("size {width} {over_keyboard} 3"));
		run(&mut session, "wait 200");
		let shown = heights(&mut session);
		for (part, name) in ["title", "reason"].into_iter().enumerate() {
			let cut = shown[part + 1] < whole[part + 1] - 0.2;
			assert!(
				!cut || shown[part] <= LEAST[part] + 0.2,
				"{over_keyboard} px high, the {name} is cut before what gives way first is at its \
				 least: {shown:?} of {whole:?}"
			);
			given[part] |= shown[part] < whole[part] - 0.2;
		}
	}
	assert_eq!(given, [true; 2], "the hint and the title give way");

	run(&mut session, &format!("size {width} {least} 3"));
	run(&mut session, "wait 500");
	assert_answerable(&mut session, "a title of several lines on a small phone");
	let title = heights(&mut session)[1];
	assert!(title >= 38.0, "{title} px of the title's two lines show");
}

/// Window widths, interface font sizes and window heights over the keyboard
/// the prompt is laid out at, under a 20 px status bar and over the key row:
/// the lowest height, and both sides of the ones the prompt turns compact and
/// omp's rows leave it their room at.
const ROOMS: [(u32, u32, [u32; 5]); 4] = [
	(320, 13, [312, 451, 452, 549, 550]),
	(390, 13, [312, 451, 452, 549, 550]),
	(320, 32, [312, 533, 534, 644, 645]),
	(390, 32, [312, 619, 620, 754, 755]),
];

/// Asserts the prompt's parts show whole, or at their least, in the box
/// `within` matches, in every chat style and each of [`ROOMS`]; the refused
/// prompt's reason too.
fn assert_whole_in_every_room(session: &mut Session<Tern>, within: &str, refused: bool) {
	run(session, "status-bar 20");
	for style in ["Reader", "Spine", "Console"] {
		for line in [&format!("palette \"Chat style: {style}\""), "key Enter", "wait 500"] {
			run(session, line);
		}
		for (width, font, heights) in ROOMS {
			run(session, &format!("ui-font-size {font}"));
			for height in heights {
				run(session, &format!("size {width} {height} 2"));
				run(session, "wait 200");
				let case = format!("{style}, refused {refused}, font {font}, {width}x{height}");
				if refused {
					assert_answerable(session, &case);
				}
				let sheet = rects(session, PROMPT)[0];
				let around = rects(session, within)[0];
				let top = sheet.y.max(around.y);
				let foot = (sheet.y + sheet.h).min(around.y + around.h);
				for (part, least) in [
					("[data-role='omp.hook-input.title']", 16.0),
					(".sf-input", 43.9),
					("[data-id$='/cancel']", 43.9),
					("[data-id$='/submit']", 43.9),
					// A line under the field's gap.
					(".sf-input + .sf-text", 22.0),
				]
				.into_iter()
				.take(if refused { 5 } else { 4 })
				{
					let r = rects(session, &format!("{PROMPT} {part}"))[0];
					assert!(
						r.h >= least
							&& r.y >= top - 0.5
							&& r.y + r.h <= foot + 0.5
							&& r.x >= sheet.x - 0.5
							&& r.x + r.w <= sheet.x + sheet.w + 0.5,
						"{case}: {part} at {r:?} is cut or small in {sheet:?} from {top} to {foot}"
					);
				}
			}
		}
	}
}

#[test]
fn a_prompt_shows_whole_over_the_keyboard_in_every_chat_style() {
	let mut session = boot("dock-prompt-whole");
	type_in_prompt(&mut session, PROMPT_FIXTURE, SMALL_PHONE);
	assert_whole_in_every_room(&mut session, ".tv-dock", false);
	refuse(&mut session, PROMPT_FIXTURE);
	assert_whole_in_every_room(&mut session, ".tv-dock", true);
}

/// The prompt in the dialog omp docks over its folded composer, under the
/// working row and queued messages, with a long title and a long reason.
#[test]
fn a_prompt_docked_over_the_composer_keeps_its_reason_at_every_height() {
	const LONG_REASON: &str = "The tag v2.4 already exists on the remote. Pick a tag that is not \
	                           taken, starts with a v and has three numbers, like v2.4.1.";
	let added = |fixture: &str, id: &str| {
		let source = checkout::crate_dir().join("goldens/fixtures").join(fixture);
		let recording = fs::read_to_string(source).expect("a recording");
		recording
			.lines()
			.map(|line| serde_json::from_str::<Value>(line).expect("a JSON frame"))
			.find_map(|frame| {
				let ops = frame["body"]["ops"].as_array()?;
				ops.iter().find(|op| op[0] == "add" && op[1] == id).cloned()
			})
			.expect("the node")
	};
	let rows = ["act", "q"].map(|id| added("omp-composer-queued.jsonl", id));
	let composer = added("acp-permission.jsonl", "dock")[4]["c"][0]["c"][1].clone();
	assert_eq!(composer["p"]["role"], "omp.editor");
	let dir = tempfile::tempdir().expect("a directory");
	let path = edited_prompt(dir.path(), TITLE, LONG_TITLE);
	let recording = fs::read_to_string(&path).expect("the prompt's recording");
	let docked: Vec<String> = recording
		.replace(REASON, LONG_REASON)
		.lines()
		.map(|line| {
			let mut frame: Value = serde_json::from_str(line).expect("a JSON frame");
			if let Some(ops) = frame["body"]["ops"].as_array_mut()
				&& let Some(at) = ops.iter().position(|op| op[0] == "add" && op[1] == "2")
			{
				let prompt = ops[at][4]["c"].take();
				ops[at][4]["c"] = serde_json::json!([
					{"id": "dialog", "k": "col", "p": {"role": "omp.dock.dialog"}, "c": prompt},
					composer,
				]);
				ops.splice(at..at, rows.iter().cloned());
			}
			frame.to_string()
		})
		.collect();
	fs::write(&path, docked.join("\n") + "\n").expect("the docked recording");
	let mut session = boot("dock-ask-dialog");
	type_in_prompt(&mut session, &path, SMALL_PHONE);
	refuse(&mut session, &path);
	assert_whole_in_every_room(&mut session, "[data-role='omp.dock.dialog']", true);
}

/// Heights a keyboard leaves of [`PHONE`] that [`console_prompt`]'s prompt is
/// drawn smaller at.
const SHORT: [u32; 3] = [330, 312, 300];

/// Plays `fixture`'s prompt typed in on a phone without its keyboard, in
/// Console with a large interface font.
fn console_prompt(name: &str, fixture: &str) -> Session<Tern> {
	let [width, height, _] = PHONE;
	let mut session = boot(name);
	type_in_prompt(&mut session, fixture, [width, height, height]);
	for line in [
		"palette \"Chat style: Console\"",
		"key Enter",
		"ui-font-size 20",
		&format!("size {width} {height} 2"),
		"wait 500",
		&resume(fixture, 1, 2),
		"wait 500",
	] {
		run(&mut session, line);
	}
	session
}

/// Leaves the prompt [`console_prompt`] plays a window `height` px high.
fn leave_height(session: &mut Session<Tern>, height: u32) {
	run(session, &format!("size {} {height} 2", PHONE[0]));
	run(session, "wait 300");
}

/// The zoom the prompt's field is drawn at, and the x (px) its text `text`
/// starts and ends at.
fn drawn_text(session: &mut Session<Tern>, text: &str) -> (f32, [f32; 2]) {
	let ui = &session.app().ui;
	let flow = ui
		.query_all(&format!("{PROMPT} .sf-ed-text"))
		.expect("a selector")[0];
	let &node = ui
		.children(flow)
		.iter()
		.find(|&&child| ui.text_content(child) == text)
		.expect("the field's text");
	let ends = [0, text.len()].map(|at| {
		ui.caret_rect(TextPos::new(ui, node, at))
			.expect("the text is laid out")
			.x
	});
	(ui.node(flow).style().computed.zoom(), ends)
}

/// Console's text keeps its size while the prompt around it shrinks, so the
/// caret stays as far into the text in window px, not in the field's own.
#[test]
fn the_caret_stays_at_the_texts_end_as_the_prompt_shrinks() {
	let mut session = console_prompt("dock-ask-caret", PROMPT_FIXTURE);
	let assert_at_end = |session: &mut Session<Tern>, case: &str| {
		let (zoom, [_, end]) = drawn_text(session, "credit stall");
		let caret = rects(session, &format!("{PROMPT} .sf-caret"))[0].x;
		assert!(
			(caret - f64::from(end)).abs() < 1.0,
			"{case}: the caret is at {caret}, the text ends at {end}"
		);
		zoom
	};
	let whole = assert_at_end(&mut session, "without the keyboard");
	for height in SHORT {
		leave_height(&mut session, height);
		let shrunk = assert_at_end(&mut session, &format!("{height} px high"));
		assert!(shrunk < whole * 0.9, "the prompt is drawn at {shrunk} of {whole}");
	}
}

#[test]
fn line_numbers_keep_clear_of_the_text_as_the_prompt_shrinks() {
	const FIELD: &str = r#""prompt":"> ""#;
	let dir = tempfile::tempdir().expect("a directory");
	let fixture = edited_prompt(dir.path(), FIELD, r#""gutter":["100 "]"#);
	let mut session = console_prompt("dock-ask-gutter", &fixture);
	let assert_clear = |session: &mut Session<Tern>, case: &str| {
		let (zoom, [start, _]) = drawn_text(session, "credit stall");
		let number = rects(session, &format!("{PROMPT} .sf-ed-gutter"))[0];
		let foot = number.x + number.w;
		assert!(
			(foot - f64::from(start)).abs() < 1.0,
			"{case}: the line number ends at {foot}, the text starts at {start}"
		);
		zoom
	};
	let whole = assert_clear(&mut session, "without the keyboard");
	for height in SHORT {
		leave_height(&mut session, height);
		let shrunk = assert_clear(&mut session, &format!("{height} px high"));
		assert!(shrunk < whole * 0.9, "the prompt is drawn at {shrunk} of {whole}");
	}
}

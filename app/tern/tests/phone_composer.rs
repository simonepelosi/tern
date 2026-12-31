//! The context line on a phone's composer: its share and window stand over
//! the composer's top edge, off what else is there: the job lines over the
//! folded pill, the mode chip of an unfolded one, the key row below it.

use stencil_harness::{Session, Viewport};
use stencil_math::Rect;
use tern::view::Tern;

const COMPOSER: &str = "[data-composer-part=composer]";
const LABELS: [&str; 2] = [
	"[data-role='omp.composer.context'] .sf-mt-lbl",
	"[data-role='omp.composer.context'] .sf-mt-total",
];

fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// A phone playing recording `fixture` up to its composer.
fn play(dir: &tempfile::TempDir, fixture: &str) -> Session<Tern> {
	let args = vec![String::from("--dir"), crate::checkout::crate_dir().display().to_string()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 3.0 };
	session
		.open("phone-composer", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in [
		"phone",
		"home-indicator 34",
		"ready",
		&format!(r#"surface-play "goldens/fixtures/{fixture}.jsonl""#),
		"wait 700",
	] {
		run(&mut session, line);
	}
	session
}

fn rect(session: &mut Session<Tern>, selector: &str) -> Rect {
	let ui = &session.app().ui;
	let found = ui.query_all(selector).expect("selector");
	let &el = found.last().unwrap_or_else(|| panic!("no {selector}"));
	ui.rect_now(el).raw()
}

#[test]
fn the_context_labels_stand_between_the_job_lines_and_the_folded_pill() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = play(&dir, "omp-console-minimized");
	let pill = rect(&mut session, COMPOSER);
	let jobs = rect(&mut session, "[data-role='omp.hud.job']");
	for label in LABELS {
		let at = rect(&mut session, label);
		assert!(at.y >= jobs.bottom() - 0.5, "{label} {at:?} runs into the jobs {jobs:?}");
		assert!(at.bottom() <= pill.y + 1.0, "{label} {at:?} runs into the pill {pill:?}");
	}
}

#[test]
fn the_context_labels_clear_a_phones_mode_chip() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = play(&dir, "omp-composer-bash-mode");
	let pill = rect(&mut session, COMPOSER).center();
	run(&mut session, &format!("touch tap 1 {} {}", pill.x, pill.y));
	for line in ["home-indicator 0", "size 390 470 3", "wait 900"] {
		run(&mut session, line);
	}
	let composer = rect(&mut session, COMPOSER);
	let chip = rect(&mut session, "[data-role='omp.composer.mode']");
	assert!(chip.w > 0.0, "the chip shows once the composer unfolds");
	for label in LABELS {
		let at = rect(&mut session, label);
		assert!(at.x >= chip.right() - 0.5, "{label} {at:?} runs into the chip {chip:?}");
		assert!(at.bottom() <= composer.y + 1.0, "{label} {at:?} is not over {composer:?}");
	}
}

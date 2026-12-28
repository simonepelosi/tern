//! Phone lightbox stays styled and sized when rotating to landscape (past
//! `COMPACT` width, which drops `html.tn-phone` while `.tn-lb.phone` stays
//! mounted).

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn rect(session: &mut Session<Tern>, selector: &str) -> [f32; 4] {
	let ui = &session.app().ui;
	let nodes = ui.query_all(selector).expect("selector");
	let &[node] = nodes.as_slice() else {
		panic!("expected one {selector}, got {}", nodes.len());
	};
	let r = ui.rect_now(node).raw();
	[r.x, r.y, r.w, r.h]
}

#[test]
fn phone_lightbox_stays_sized_and_styled_when_rotated_to_landscape() {
	let dir = tempfile::tempdir().expect("shots");
	let here = crate::checkout::crate_dir().display().to_string();
	let fixture = format!("{here}/goldens/fixtures/omp-mermaid.jsonl");
	let play = format!(r#"surface-play "{fixture}" until 1"#);
	let args = vec![String::from("--dir"), here];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let portrait = Viewport { width: 390.0, height: 844.0, scale: 3.0 };
	session
		.open("lightbox-phone-rotate", dir.path().to_path_buf(), portrait, false, "")
		.expect("tern boots");

	for line in [
		"phone",
		"home-indicator 34",
		"ready",
		&play,
		"wait 300",
		"touch down 1 195 120",
		"touch up 1 195 120",
		"media wait",
		"wait 300",
	] {
		run(&mut session, line);
	}

	{
		let ui = &session.app().ui;
		assert!(ui.has_class(ui.root(), "tn-phone"), "portrait uses phone shell");
	}
	let [_, _, pw, ph] = rect(&mut session, ".tn-lb-frame");
	assert!(pw >= 380.0 && ph >= 400.0, "portrait frame sized: {pw}x{ph}");
	let [_, _, ptw, pth] = rect(&mut session, ".tn-lb-tools");
	assert!(ptw == 0.0 && pth == 0.0, "desktop tools hidden in portrait: {ptw}x{pth}");

	// Rotate sideways past COMPACT (600px): html.tn-phone drops while
	// .tn-lb.phone stays open.
	for line in ["size 844 390 3", "home-indicator 21", "wait 300"] {
		run(&mut session, line);
	}

	{
		let ui = &session.app().ui;
		assert!(!ui.has_class(ui.root(), "tn-phone"), "landscape leaves phone shell");
	}
	let [_, fy, fw, fh] = rect(&mut session, ".tn-lb-frame");
	assert!(fw >= 800.0 && fh >= 150.0, "landscape frame must not collapse: {fw}x{fh} at y={fy}");
	let [_, _, tw, th] = rect(&mut session, ".tn-lb-tools");
	assert!(tw == 0.0 && th == 0.0, "desktop tools must stay hidden in landscape: {tw}x{th}");
	let [fx, foot_y, foot_w, foot_h] = rect(&mut session, ".tn-lb-foot");
	assert!(
		foot_w >= 600.0 && foot_h >= 50.0 && foot_y > 250.0,
		"phone foot bar stays positioned in landscape: [{fx}, {foot_y}, {foot_w}, {foot_h}]"
	);

	// Back button remains hittable and Source toggle works in landscape.
	let [bx, by, bw, bh] = rect(&mut session, ".tn-lb-back");
	let ui = &session.app().ui;
	let hit = ui.hit_test(bx + bw * 0.5, by + bh * 0.5);
	let back = ui.query_all(".tn-lb-back").unwrap()[0];
	assert!(
		hit.is_some_and(|h| ui.inclusive_ancestors(h).any(|el| el == back)),
		"Back button stays tappable in landscape"
	);

	run(&mut session, r#"click ".tn-lb-seg button[data-m='source']""#);
	run(&mut session, "wait 200");
	{
		let ui = &session.app().ui;
		let lb = ui.query_all(".tn-lb.phone").unwrap()[0];
		assert!(ui.has_class(lb, "source"), "Source view opens in landscape");
	}

	// Rotate back to portrait.
	for line in [
		r#"click ".tn-lb-seg button[data-m='diagram']""#,
		"size 390 844 3",
		"home-indicator 34",
		"wait 300",
	] {
		run(&mut session, line);
	}
	{
		let ui = &session.app().ui;
		assert!(ui.has_class(ui.root(), "tn-phone"), "portrait regains phone shell");
	}
	let [_, _, rpw, rph] = rect(&mut session, ".tn-lb-frame");
	assert!(rpw >= 380.0 && rph >= 400.0, "portrait frame restored: {rpw}x{rph}");
}

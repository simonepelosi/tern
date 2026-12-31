//! A muted tab says so and can be let through again: from its menu, from the
//! phone's tab sheet, and at once with Undo.

use serde_json::Value;
use stencil_harness::{Session, Viewport};
use stencil_i18n::{Locale, with_locale};
use tern::view::Tern;

const PHONE: Viewport = Viewport { width: 393.0, height: 852.0, scale: 1.0 };
const DESKTOP: Viewport = Viewport { width: 1000.0, height: 700.0, scale: 1.0 };
const ALERT: &str = r#"alert failed "Tests failed in the parser""#;
const SWITCH: &str = ".ps-row[data-key=alerts]";

fn boot(dir: &tempfile::TempDir, viewport: Viewport) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	session
		.open("tab-alerts", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	if viewport == PHONE {
		run(&mut session, "phone");
	}
	run(&mut session, "ready");
	session
}

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Value> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn count(session: &mut Session<Tern>, selector: &str) -> usize {
	let ui = &session.app().ui;
	ui.query_all(selector).expect("selector").len()
}

/// The middle of the `nth` node matching `selector`.
fn middle(session: &mut Session<Tern>, selector: &str, nth: usize) -> (f32, f32) {
	let ui = &session.app().ui;
	let nodes = ui.query_all(selector).expect("selector");
	let node = *nodes
		.get(nth)
		.unwrap_or_else(|| panic!("no {selector} number {nth}"));
	let r = ui.rect_now(node).raw();
	(r.x + r.w / 2.0, r.y + r.h / 2.0)
}

/// What the inbox lists, newest first.
fn listed(session: &mut Session<Tern>) -> Vec<(u64, String)> {
	let inbox = &session.app().session.inbox;
	inbox
		.entries()
		.iter()
		.map(|e| (e.pane, e.detail.clone()))
		.collect()
}

/// Mutes the tab from its banner's menu: a long press, then its second row.
fn mute_from_banner(session: &mut Session<Tern>) {
	run(session, ALERT);
	run(session, "wait 900");
	let (x, y) = middle(session, ".tn-bn-card", 0);
	run(session, &format!("touch down 1 {x} {y}"));
	run(session, "wait 700");
	run(session, &format!("touch up 1 {x} {y}"));
	run(session, "wait 400");
	let (x, y) = middle(session, ".mi", 1);
	run(session, &format!("click {x} {y}"));
	run(session, "wait 400");
	assert!(listed(session).is_empty(), "muting takes the tab's alerts out");
}

/// Drags the open sheet's top edge to `to`.
fn drag_sheet(session: &mut Session<Tern>, to: f32) {
	let (x, y) = middle(session, ".ps-grab", 0);
	run(session, &format!("touch down 1 {x} {y}"));
	run(session, &format!("touch move 1 {x} {to} steps 8"));
	run(session, "wait 100");
	run(session, &format!("touch up 1 {x} {to}"));
	run(session, "wait 900");
}

/// Opens the tab's ⋯ sheet, pulled up to its full height, with its Alerts
/// switch in sight.
fn open_sheet(session: &mut Session<Tern>) {
	run(session, r##"click "#tn-ph-more""##);
	run(session, "wait 900");
	drag_sheet(session, 60.0);
	run(session, &format!("a11y scroll-into-view \"{SWITCH}\""));
	run(session, "wait 400");
}

/// Asserts that the open menu's labeled rows, controls and items alike, share
/// one label edge and one icon column, with `controls` control rows among
/// them.
fn assert_aligned(session: &mut Session<Tern>, controls: usize) {
	let ui = &session.app().ui;
	let rows = |selector: &str| {
		let rows = ui.query_all(selector).expect("selector");
		rows
			.into_iter()
			.filter_map(|row| {
				let text = *ui.children(row).iter().find(|&&n| ui.node(n).is_text())?;
				let icon = ui
					.query_all(".ico")
					.expect("selector")
					.into_iter()
					.find(|&icon| {
						std::iter::successors(ui.parent(icon), |&n| ui.parent(n)).any(|n| n == row)
							&& ui.rect_now(icon).raw().right() <= ui.rect_now(text).raw().x
							&& !ui.has_class(ui.parent(icon).expect("a slot"), "mi-ck")
					})
					.map(|icon| ui.rect_now(icon).raw().center().x);
				Some((ui.text_content(row), ui.rect_now(text).raw().x, icon))
			})
			.collect::<Vec<_>>()
	};
	let items = rows("body > .pop > .mi");
	let (_, label, icon) = items
		.iter()
		.find(|(_, _, icon)| icon.is_some())
		.expect("an item with an icon");
	let labeled = rows("body > .pop > .mi-row:not(.bare)");
	assert_eq!(labeled.len(), controls, "{labeled:?}");
	for (name, x, at) in items.iter().chain(&labeled) {
		assert!((x - label).abs() < 0.5, "{name}'s label is at {x}, the others' at {label}");
		if let (Some(at), Some(icon)) = (at, icon) {
			assert!((at - icon).abs() < 0.5, "{name}'s icon is at {at}, the others' at {icon}");
		}
	}
}

fn checked(session: &mut Session<Tern>, selector: &str) -> bool {
	count(session, &format!("{selector}[aria-checked=true]")) == 1
}

#[test]
fn a_tab_muted_from_a_banner_is_let_through_again_from_its_sheet() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	mute_from_banner(&mut session);
	run(&mut session, "wait 20000");
	assert_eq!(count(&mut session, ".ps-undo"), 0, "Undo is gone");
	run(&mut session, ALERT);
	assert!(listed(&mut session).is_empty(), "still muted");

	open_sheet(&mut session);
	assert_eq!(count(&mut session, SWITCH), 1);
	assert!(!checked(&mut session, SWITCH), "the switch shows the mute");
	run(&mut session, &format!("click \"{SWITCH}\""));
	run(&mut session, "wait 400");
	assert!(checked(&mut session, SWITCH));
	run(&mut session, ALERT);
	assert_eq!(listed(&mut session).len(), 1, "a new alert is recorded again");
}

#[test]
fn undo_after_muting_from_a_banner_restores_what_it_took() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	run(&mut session, "alert bell");
	run(&mut session, ALERT);
	let before = listed(&mut session);
	assert_eq!(before.len(), 2);
	mute_from_banner(&mut session);
	run(&mut session, r#"click ".ps-undo .toast-act""#);
	run(&mut session, "wait 400");
	let after = listed(&mut session);
	assert!(before.iter().all(|e| after.contains(e)), "{before:?} came back in {after:?}");
	let session = &session.app().session;
	let tab = session.tab().expect("a tab").id;
	assert!(!session.inbox.muted(tab), "and the tab is heard");
}

#[test]
fn undo_puts_the_open_sheets_switch_back_on() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	open_sheet(&mut session);
	assert!(checked(&mut session, SWITCH));
	run(&mut session, &format!("click \"{SWITCH}\""));
	run(&mut session, "wait 400");
	assert!(!checked(&mut session, SWITCH));
	// Undo waits behind the tall sheet until there is room above it.
	drag_sheet(&mut session, 400.0);
	run(&mut session, r#"click ".ps-undo .toast-act""#);
	run(&mut session, "wait 400");
	assert!(checked(&mut session, SWITCH), "the switch follows Undo");
	run(&mut session, ALERT);
	assert_eq!(listed(&mut session).len(), 1);
}

#[test]
fn turning_alerts_back_on_under_a_tall_sheet_takes_its_held_undo_along() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	run(&mut session, ALERT);
	run(&mut session, "wait 20000");
	open_sheet(&mut session);
	let before = listed(&mut session);
	assert_eq!(before.len(), 1);
	run(&mut session, &format!("click \"{SWITCH}\""));
	run(&mut session, "wait 400");
	assert!(listed(&mut session).is_empty());
	assert_eq!(count(&mut session, ".toast.held"), 1, "Undo waits behind the sheet");
	run(&mut session, &format!("click \"{SWITCH}\""));
	run(&mut session, "wait 400");
	assert!(checked(&mut session, SWITCH));
	assert_eq!(listed(&mut session), before, "the same step back as Undo");
	assert_eq!(count(&mut session, ".toast"), 0);
	drag_sheet(&mut session, 400.0);
	run(&mut session, "wait 400");
	assert_eq!(count(&mut session, ".toast"), 0, "nothing shows late");
}

/// Holds the drawer's first tab until its menu opens.
fn open_drawer_menu(session: &mut Session<Tern>) {
	let (x, y) = middle(session, ".dw-tab", 0);
	run(session, &format!("touch down 1 {x} {y}"));
	run(session, "wait 700");
	run(session, &format!("touch up 1 {x} {y}"));
	run(session, "wait 600");
}

/// The open menu's swatches: each one's width and its distance from the one
/// before it.
fn swatches(session: &mut Session<Tern>) -> Vec<(f32, f32)> {
	let ui = &session.app().ui;
	let rects: Vec<_> = ui
		.query_all("body > .pop .tn-tc-sw")
		.expect("selector")
		.into_iter()
		.map(|n| ui.rect_now(n).raw())
		.collect();
	rects
		.iter()
		.zip(&rects[1..])
		.map(|(a, b)| (b.w, b.x - a.x))
		.collect()
}

#[test]
fn a_phone_tabs_menu_keeps_its_controls_in_line_with_its_other_rows() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	run(&mut session, "click .ph-menu");
	run(&mut session, "wait 600");
	let mut wide = None;
	// The widest translations of Color (fr) and of a limit's Off (es).
	for (width, locale) in [(393.0_f32, "en"), (320.0, "en"), (320.0, "fr"), (320.0, "es")] {
		run(&mut session, &format!("size {width} 693"));
		run(&mut session, "wait 600");
		let locale = Locale::parse(locale).expect("a locale");
		with_locale(locale.clone(), || open_drawer_menu(&mut session));
		assert_aligned(&mut session, 3);
		let sizes = swatches(&mut session);
		assert_eq!(sizes.len(), 7);
		assert_eq!(&sizes, wide.get_or_insert_with(|| sizes.clone()), "as easy to tap at {width}");
		let ui = &session.app().ui;
		let menu = ui
			.rect_now(ui.query_all("body > .pop").expect("selector")[0])
			.raw();
		assert!(menu.x >= 0.0 && menu.right() <= width, "{menu:?} on a {width} px screen");
		for row in ui
			.query_all("body > .pop > .mi-row:not(.bare)")
			.expect("selector")
		{
			let edge = ui.rect_now(row).raw();
			let name = ui.text_content(row);
			for part in ui
				.query_all(".tn-tc-sw, .sld-track, .sld-v")
				.expect("selector")
			{
				if !std::iter::successors(ui.parent(part), |&n| ui.parent(n)).any(|n| n == row) {
					continue;
				}
				let slider = ui.has_class(part, "sld-track");
				if slider {
					let label = ui
						.children(row)
						.iter()
						.copied()
						.find(|&n| ui.node(n).is_text())
						.expect("label");
					let label = ui.rect_now(label).raw();
					assert!(label.right() <= ui.rect_now(part).raw().x, "{name}: {label:?}");
				}
				assert!(!slider || edge.h < 40.0, "{name}'s slider left its label's line");
				let part = ui.rect_now(part).raw();
				assert!(
					part.right() <= edge.right() && part.y >= edge.y && part.bottom() <= edge.bottom(),
					"{} at {width}: {part:?} leaves {name} {edge:?}",
					locale.tag()
				);
			}
		}
		run(&mut session, "key Escape");
		run(&mut session, "wait 400");
	}
}

/// Drags the open menu's last slider from its first step to its last and
/// back, asserting that its row and track hold still and its text stays in
/// the row; the texts it went through on the way up.
fn drag_last_slider(session: &mut Session<Tern>, locale: &str) -> Vec<String> {
	let place = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		let last = |selector: &str| {
			*ui.query_all(selector)
				.expect("selector")
				.last()
				.expect("a slider")
		};
		let tracks = ui
			.query_all("body > .pop > .mi-row .sld-track")
			.expect("selector");
		let &[first, track] = tracks.as_slice() else {
			panic!("{locale}: expected two sliders, got {tracks:?}");
		};
		assert_eq!(ui.rect_now(first).raw().x, ui.rect_now(track).raw().x, "{locale}");
		let text = last("body > .pop > .mi-row .sld-v");
		let row = ui.rect_now(ui.closest(track, ".mi-row").expect("its row"));
		let (row, edge) = (row.raw(), ui.rect_now(text).raw());
		assert!(
			edge.right() <= row.right() && edge.bottom() <= row.bottom(),
			"{locale}: {edge:?} leaves {row:?}"
		);
		((ui.rect_now(track).raw(), row), ui.text_content(text))
	};
	let (at, first) = place(session);
	let (track, _) = at;
	// The bar's ends are 7px in from the track's.
	let (start, length) = (track.x + 7.0, track.w - 14.0);
	let y = track.y + track.h / 2.0;
	run(session, &format!("touch down 1 {start} {y}"));
	let mut texts = vec![first];
	for step in 1_u8..=10 {
		let x = start + length * f32::from(step) / 10.0;
		run(session, &format!("touch move 1 {x} {y}"));
		run(session, "wait 50");
		let (now, text) = place(session);
		assert_eq!(now, at, "{locale}: the slider moved at {text}");
		texts.push(text);
	}
	run(session, &format!("touch move 1 {start} {y}"));
	run(session, &format!("touch up 1 {start} {y}"));
	run(session, "wait 400");
	assert_eq!(place(session).0, at, "{locale}: the slider moved on release");
	texts.dedup();
	texts
}

#[test]
fn screen_quality_keeps_both_labels_beside_full_tracks() {
	for viewport in [PHONE, DESKTOP] {
		let dir = tempfile::tempdir().expect("a directory");
		let mut session = boot(&dir, viewport);
		run(&mut session, "screen open");
		let widths: &[u16] = if viewport == PHONE {
			&[320, 375]
		} else {
			&[1000]
		};
		for &width in widths {
			run(&mut session, &format!("size {width} 693"));
			for submenu in [false, true] {
				if submenu {
					run(&mut session, "context pane");
					run(&mut session, "wait 400");
					let (x, y) = middle(&mut session, "body > .pop > .mi.has-sub", 0);
					run(&mut session, &format!("click {x} {y}"));
				} else {
					run(&mut session, "click .sc-q");
				}
				run(&mut session, "wait 600");
				let ui = &session.app().ui;
				let tracks = ui.query_all(".pop .mi-row .sld-track").expect("tracks");
				let &[a, b] = tracks.as_slice() else {
					panic!("expected two sliders")
				};
				assert_eq!(ui.rect_now(a).raw().x, ui.rect_now(b).raw().x);
				for track in [a, b] {
					let row = ui.closest(track, ".mi-row").expect("row");
					let size = ui.box_size(track);
					assert_eq!((size.w, size.h), (112.0, 20.0), "{width}, submenu: {submenu}");
					assert!(ui.box_size(row).h <= 32.0, "{width}: {} wrapped", ui.text_content(row));
				}
				if submenu {
					run(&mut session, "key Escape");
				}
				run(&mut session, "key Escape");
				run(&mut session, "wait 400");
			}
		}
	}
}

#[test]
fn a_phone_menus_slider_holds_still_while_its_text_changes() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, PHONE);
	run(&mut session, "size 320 693");
	// Bitrate: No cap is far wider than the rates in de and ru, and cs has
	// the longest label.
	run(&mut session, "screen open");
	for tag in ["de", "ru", "cs", "en", "fr", "es"] {
		let locale = Locale::parse(tag).expect("a locale");
		with_locale(locale, || run(&mut session, "click .sc-q"));
		run(&mut session, "wait 600");
		let texts = drag_last_slider(&mut session, tag);
		assert_eq!(texts.len(), 11, "the finger went through every step: {texts:?}");
		run(&mut session, "key Escape");
		run(&mut session, "wait 400");
	}
	// RAM, whose Off is widest in es.
	run(&mut session, "click .ph-menu");
	run(&mut session, "wait 600");
	for tag in ["en", "fr", "es"] {
		let locale = Locale::parse(tag).expect("a locale");
		with_locale(locale, || open_drawer_menu(&mut session));
		assert!(drag_last_slider(&mut session, tag).len() > 1);
		run(&mut session, "key Escape");
		run(&mut session, "wait 400");
	}
}

#[test]
fn a_desktop_tabs_menu_mutes_it_marks_it_and_lets_it_through_again() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, DESKTOP);
	for now in [false, true] {
		let (x, y) = middle(&mut session, ".tt", 0);
		run(&mut session, &format!("click {x} {y} right"));
		run(&mut session, "wait 400");
		// Color, vCPU and RAM.
		assert_aligned(&mut session, 3);
		assert_eq!(count(&mut session, "body > .pop .mi-ck"), 0, "no row makes room for a check");
		click_alerts(&mut session, now);
		assert_eq!(count(&mut session, ".tt .tn-muted"), usize::from(!now), "the crossed bell");
		run(&mut session, ALERT);
		assert_eq!(listed(&mut session).is_empty(), !now);
	}
}

/// Clicks the open tab menu's row letting the tab's alerts through (`on`) or
/// muting it.
fn click_alerts(session: &mut Session<Tern>, on: bool) {
	let label = if on { "Unmute tab" } else { "Mute tab" };
	let ui = &session.app().ui;
	let nth = ui
		.query_all("body > .pop > .mi")
		.expect("selector")
		.iter()
		.position(|&row| ui.text_content(row) == label)
		.unwrap_or_else(|| panic!("no {label} row"));
	let (x, y) = middle(session, "body > .pop > .mi", nth);
	run(session, &format!("click {x} {y}"));
	run(session, "wait 400");
}

/// Turns the alerts of the `nth` tab on or off from its menu.
fn switch_from_menu(session: &mut Session<Tern>, nth: usize, on: bool) {
	let (x, y) = middle(session, ".tt", nth);
	run(session, &format!("click {x} {y} right"));
	run(session, "wait 400");
	click_alerts(session, on);
}

#[test]
fn turning_alerts_back_on_takes_down_only_its_own_undo() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, DESKTOP);
	run(&mut session, ALERT);
	let first = listed(&mut session);
	assert_eq!(first.len(), 1);

	switch_from_menu(&mut session, 0, false);
	assert!(listed(&mut session).is_empty());
	assert_eq!(count(&mut session, ".toast"), 1);
	switch_from_menu(&mut session, 0, true);
	assert_eq!(count(&mut session, ".toast"), 0, "no Undo for a tab that is heard");
	assert_eq!(listed(&mut session), first, "the same step back as Undo");

	run(&mut session, "tab new");
	run(&mut session, ALERT);
	let second: Vec<_> = listed(&mut session)
		.into_iter()
		.filter(|e| !first.contains(e))
		.collect();
	assert_eq!(second.len(), 1);
	switch_from_menu(&mut session, 0, false);
	switch_from_menu(&mut session, 1, false);
	assert!(listed(&mut session).is_empty());
	// The second tab's toast replaced the first's.
	switch_from_menu(&mut session, 0, true);
	assert_eq!(count(&mut session, ".toast"), 1, "the other tab's Undo stays");
	assert!(listed(&mut session).is_empty(), "the first tab's Undo was gone");
	run(&mut session, r#"click ".toast .toast-act""#);
	run(&mut session, "wait 400");
	assert_eq!(listed(&mut session), second);
}

/// Clicks Undo, expecting `before` back in the inbox and the tab heard.
fn undo_restores(session: &mut Session<Tern>, before: &[(u64, String)]) {
	assert!(listed(session).is_empty(), "muting takes the tab's alerts out");
	assert_eq!(count(session, ".toast .toast-act"), 1, "with Undo");
	run(session, r#"click ".toast .toast-act""#);
	run(session, "wait 400");
	assert_eq!(listed(session), before);
	assert_eq!(count(session, ".tt .tn-muted"), 0);
}

#[test]
fn muting_from_a_needs_you_card_offers_undo() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, DESKTOP);
	run(&mut session, r#"alert waiting "Deploy?""#);
	let before = listed(&mut session);
	assert_eq!(before.len(), 1);
	run(&mut session, "inbox");
	run(&mut session, "wait 900");
	run(&mut session, r#"click ".tn-ib .tn-nd-opt""#);
	run(&mut session, "wait 400");
	// Mute this tab closes the menu.
	let last = count(&mut session, "body > .pop > .mi") - 1;
	let (x, y) = middle(&mut session, "body > .pop > .mi", last);
	run(&mut session, &format!("click {x} {y}"));
	run(&mut session, "wait 400");
	undo_restores(&mut session, &before);
}

#[test]
fn muting_a_chatty_tab_offers_undo() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, DESKTOP);
	for _ in 0..10 {
		run(&mut session, "alert bell");
	}
	let before = listed(&mut session);
	assert!(!before.is_empty());
	run(&mut session, "inbox");
	run(&mut session, "wait 900");
	assert_eq!(count(&mut session, ".tn-ib-act"), 2, "Keep and Mute this tab");
	let (x, y) = middle(&mut session, ".tn-ib-act", 1);
	run(&mut session, &format!("click {x} {y}"));
	run(&mut session, "wait 900");
	assert_eq!(count(&mut session, ".tn-ib-act"), 0, "its card is gone");
	undo_restores(&mut session, &before);
	// The press on Undo, outside the Center, closed it.
	run(&mut session, "inbox");
	run(&mut session, "wait 900");
	assert_eq!(count(&mut session, ".tn-ib-act"), 2, "and is back");
}

#[test]
fn a_desktop_menus_slider_holds_still_while_its_text_changes() {
	let dir = tempfile::tempdir().expect("a directory");
	let mut session = boot(&dir, DESKTOP);
	run(&mut session, "screen open");
	for tag in ["en", "fr", "es"] {
		let locale = Locale::parse(tag).expect("a locale");
		with_locale(locale.clone(), || run(&mut session, "click .sc-q"));
		run(&mut session, "wait 600");
		assert_eq!(drag_last_slider(&mut session, tag).len(), 11);
		run(&mut session, "key Escape");
		run(&mut session, "wait 400");
		let (x, y) = middle(&mut session, ".tt", 0);
		with_locale(locale, || run(&mut session, &format!("click {x} {y} right")));
		run(&mut session, "wait 400");
		assert!(drag_last_slider(&mut session, tag).len() > 1);
		run(&mut session, "key Escape");
		run(&mut session, "wait 400");
	}
}

/// A plugin card's sliders: the second one's unit is as long as a unit gets.
const LEVELS: &str = r#"
local function slider(unit)
	return { value = 0, min = 0, max = 1000, step = 100, unit = unit }
end
tern.chrome.widget("levels", {
	name = "Levels",
	render = function()
		return { text = "Levels", card = {
			{ id = "short", label = "Queue", slider = slider("tracks") },
			{ id = "long", label = "Cache", slider = slider(string.rep("megabyte", 8)) },
		} }
	end,
})
"#;

#[test]
fn a_plugin_cards_sliders_hold_still_and_keep_inside_it() {
	let dir = tempfile::tempdir().expect("a directory");
	let package = dir.path().join("levels");
	std::fs::create_dir(&package).expect("a package");
	std::fs::write(
		package.join("plugin.toml"),
		"schema = 1\nid = \"levels\"\nname = \"Levels\"\nversion = \"0.1.0\"\nwindow = \
		 \"window.luau\"\n",
	)
	.expect("a manifest");
	std::fs::write(package.join("window.luau"), LEVELS).expect("an entry");
	let mut session = boot(&dir, DESKTOP);
	run(&mut session, &format!("plugins load {:?}", package.to_str().expect("UTF-8")));
	run(&mut session, "widgets set levels/levels");
	run(&mut session, "widgets card levels/levels");
	run(&mut session, "wait 600");
	let place = |session: &mut Session<Tern>, nth: usize| {
		let ui = &session.app().ui;
		let all = |selector: &str| ui.query_all(selector).expect("selector");
		let slider = all(".wgc-plugin-slider")[nth];
		let row = ui
			.rect_now(ui.closest(slider, ".wgc-plugin-row").expect("its row"))
			.raw();
		let text = all(".wgc-plugin-slider .sld-v")[nth];
		let right = ui.rect_now(text).raw().right();
		assert!(right <= row.right() + 0.5, "{right} leaves {row:?}");
		let tracks = all(".wgc-plugin-slider .sld-track");
		let track = ui.rect_now(tracks[nth]).raw();
		assert_eq!(track.x, ui.rect_now(tracks[1 - nth]).raw().x);
		assert!(track.x >= row.x, "{track:?} leaves {row:?}");
		((track, row), ui.text_content(text))
	};
	for nth in 0..2 {
		let (at, first) = place(&mut session, nth);
		let (track, _) = at;
		assert!((track.w - 136.0).abs() < 0.5, "the track keeps its size: {track:?}");
		let y = track.y + track.h / 2.0;
		run(&mut session, &format!("move {} {y}", track.x + 7.0));
		run(&mut session, "down");
		run(&mut session, &format!("move {} {y}", track.right() - 7.0));
		run(&mut session, "wait 50");
		let (now, last) = place(&mut session, nth);
		assert_ne!(first, last, "the slider moved to another step");
		assert_eq!(now, at, "the slider moved at {last}");
		run(&mut session, "up");
		run(&mut session, "wait 400");
	}
}

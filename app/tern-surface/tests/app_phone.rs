//! omp's full-screen git view under a finger: the diff, the changed files and
//! the commit box each keep their own part of the pane.

use serde_json::{Value, json};
use stencil_math::{Size, Vec2};
use stencil_ui::{InputEvent, Modifiers, NodeId, ScrollBlock, ScrollPhase, Tag};
use tern_surface::{Chat, view::DESIGN_FONT};

use crate::support::{Pane, apc};

/// The git view with a long diff and 40 changed files, drawn in a pane of
/// `w` by `h` on a client marked `class` (space-separated; none on a desktop).
fn git_view(class: &str, narrow: bool, w: f32, h: f32) -> Pane {
	git_view_in(class, narrow, w, h, DESIGN_FONT)
}

/// [`git_view`] at the interface text size `font`.
fn git_view_in(class: &str, narrow: bool, w: f32, h: f32, font: f32) -> Pane {
	let mut pane = Pane::new();
	pane.ui_font = font;
	pane.phone = class.contains("tn-phone");
	let host = pane.host;
	let ui = &mut pane.app.ui;
	ui.set_viewport(w, h, 1.0);
	// The cover a full-screen surface fills, `h` high and 10px off the sides,
	// the touch size, and no key hints under a finger, all of which Tern's own
	// sheets set. The region zooms by the text size.
	ui.add_sheet(
		"screen.css",
		&format!(
			":root{{--tp-ctl:44px}}.tv-cover{{position:absolute;top:0;left:10px;right:10px;height:\
			 {h}px;display:flex;flex-direction:column;overflow:clip}}.tn-phone \
			 .kbds,.tn-touch:not(.tn-desk) .kbds{{display:none}}"
		),
	);
	ui.add_class(host, "tv-cover");
	let root = ui.root();
	for name in class.split_whitespace() {
		ui.add_class(root, name);
	}
	pane
		.screen
		.feed(&apc("o", &json!({"id": "s2", "mode": "screen", "role": "omp.session"})));
	let diff: String = std::iter::once("@@ -1,60 +1,60 @@\n".to_owned())
		.chain((0..60).map(|i| format!(" line {i}\n")))
		.collect();
	let button = |id: &str, name: &str| {
		json!({"id": id, "k": "icon", "p":
			{"role": "omp.app.ibtn", "name": name, "actions": {"click": id}}})
	};
	let tabs = |id: &str, names: &[&str]| {
		let items: Vec<Value> = names.iter().map(|n| json!({"id": n, "label": n})).collect();
		json!({"id": id, "k": "tabs", "p":
			{"role": "omp.app.seg", "active": names[0], "items": items}})
	};
	let role = if narrow {
		"omp.app.git-narrow"
	} else {
		"omp.app.git"
	};
	let kind = if narrow { "col" } else { "row" };
	let mut tools = vec![
		json!({"id": "steps", "k": "row", "p": {"gap": "none", "align": "center"},
			"c": [button("prev", "chevron-up"), button("next", "chevron-down")]}),
		tabs("look", &["File", "Split", "Inline", "Hunks"]),
	];
	if !narrow {
		tools.extend([button("whitespace", "type"), button("wrap", "corner-down-right")]);
	}
	tools.extend([
		json!({"id": "stage", "k": "row", "p": {"role": "omp.btn", "actions": {"click": "stage"}},
			"c": [{"id": "stage-text", "k": "text", "p": {"text": "Stage file"}},
				{"id": "stage-key", "k": "kbd", "p": {"keys": ["s"]}}]}),
		button("help", "keyboard"),
		button("close", "x"),
	]);
	let view = json!({"id": "git", "k": kind, "p": {"role": role}, "c": [
		{"id": "main-part", "k": "col", "p": {"role": "omp.app.git.main"}, "c": [
			{"id": "bar", "k": "row", "p": {"role": "omp.app.git.bar", "justify": "between"}, "c": [
				{"id": "where", "k": "row", "p": {"role": "omp.app.git.where"}, "c": [
					{"id": "path", "k": "text", "p":
						{"role": "omp.app.git.path", "truncate": "start", "spans": spans("shop/src/orders/total.rs")}},
					{"id": "stat", "k": "text", "p": {"role": "omp.app.git.stat", "text": "+18 −5"}},
					{"id": "badge", "k": "badge", "p": {"text": "Unstaged", "tone": "warning"}},
				]},
				{"id": "tools", "k": "row", "p": {"role": "omp.app.git.tools"}, "c": tools},
			]},
			{"id": "diff", "k": "diff", "p": {"role": "omp.app.git.diff", "text": diff}},
		]},
		{"id": "side", "k": "col", "p": {"role": "omp.app.git.side"}, "c": [
			{"id": "head", "k": "row", "p": {"role": "omp.app.git.head", "justify": "between"}, "c": [
				{"id": "title", "k": "row", "p": {"role": "omp.app.git.title"}, "c": [
					{"id": "count", "k": "text", "p": {"text": "40 changes"}},
				]},
				tabs("style", &["Path", "Tree"]),
			]},
			{"id": "changes", "k": "col", "p": {"role": "omp.app.git.changes"}, "c": [
				files("files", 40),
			]},
			{"id": "commit", "k": "col", "p": {"role": "omp.app.git.commit"}, "c": [
				{"id": "summary", "k": "text", "p": {"role": "omp.app.git.summary", "text": "Summary"}},
				{"id": "body", "k": "text", "p": {"role": "omp.app.git.body", "text": "Description"}},
				{"id": "foot", "k": "row", "p": {"role": "omp.app.git.foot", "justify": "between"}, "c": [
					{"id": "amend", "k": "row", "p": {"role": "omp.app.git.toggle", "actions": {"click": "amend"}},
						"c": [{"id": "amend-text", "k": "text", "p": {"text": "Amend"}}]},
					{"id": "send", "k": "row", "p": {"role": "omp.btn", "actions": {"click": "commit"}},
						"c": [{"id": "send-text", "k": "text", "p": {"text": "Commit"}}]},
				]},
			]},
		]},
	]});
	frame(
		&mut pane,
		1,
		&json!([["add", "main", "s2", null, {"id": "main", "k": "col", "c": [view]}]]),
	);
	pane
}

/// omp's two spans of a file's path: its folders and its name.
fn spans(path: &str) -> Value {
	let (folders, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
	json!([{"s": "dim", "t": folders}, {"s": "strong", "t": name}])
}

/// A list of `count` changed files.
fn files(id: &str, count: usize) -> Value {
	let items: Vec<Value> = (0..count)
		.map(|i| {
			json!({"id": format!("f{i}"), "k": "item", "p":
				{"role": "omp.app.git.file-d0", "label": format!("part_{i}.rs"), "hint": ["M"]}})
		})
		.collect();
	json!({"id": id, "k": "list", "p": {"role": "omp.app.git.files"}, "c": items})
}

/// Applies `ops` as the view's frame `seq` and settles its layout.
fn frame(pane: &mut Pane, seq: u64, ops: &Value) {
	pane
		.screen
		.feed(&apc("f", &json!({"sf": "s2", "s": seq, "ops": ops})));
	for _ in 0..4 {
		pane.sync();
	}
}

/// The box of the node `id`: left, top, right, bottom.
fn edges(pane: &mut Pane, id: &str) -> [f32; 4] {
	let el = pane.el(id).unwrap_or_else(|| panic!("{id} is drawn"));
	let r = pane.app.ui.rect(el).raw();
	[r.x, r.y, r.x + r.w, r.y + r.h]
}

fn scroll(pane: &Pane, el: NodeId) -> f32 {
	pane.app.ui.node(el).scroll[1]
}

/// Scrolls `id` with the wheel, then with a finger, each from its middle.
fn scrolls_by_wheel_and_finger(pane: &mut Pane, case: &str, id: &str) {
	let el = pane.el(id).unwrap();
	// The page itself scrolls where it is too short for every part.
	pane.app.ui.scroll_into_view(el, ScrollBlock::Center);
	pane.sync();
	let at = pane.middle(el);
	pane.app.ui.handle_input(InputEvent::Wheel {
		x:        at.x,
		y:        at.y,
		dx:       0.0,
		dy:       60.0,
		precise:  true,
		phase:    ScrollPhase::Began,
		momentum: ScrollPhase::None,
		mods:     Modifiers::default(),
	});
	for _ in 0..20 {
		pane.pass(16.0);
	}
	let wheeled = scroll(pane, el);
	assert!(wheeled > 20.0, "{case}: the wheel scrolls {id}: {wheeled}");
	pane.touch_down(at);
	for step in 1..=6_u8 {
		pane.drag_to(at - Vec2::new(0.0, f32::from(step) * 10.0));
		pane.pass(16.0);
	}
	pane.lift(at - Vec2::new(0.0, 60.0));
	let dragged = scroll(pane, el);
	assert!(dragged > wheeled + 20.0, "{case}: a finger scrolls {id}: {wheeled} to {dragged}");
}

#[test]
fn git_on_touch_gives_the_diff_and_the_files_room_to_scroll() {
	// (class, omp's narrow layout, width, height, the least height of each)
	for (class, narrow, w, h, least) in [
		("tn-phone", true, 393.0, 740.0, 120.0),
		("tn-phone", true, 320.0, 460.0, 120.0),
		// The keyboard is up.
		("tn-phone", true, 393.0, 400.0, 120.0),
		("tn-touch", true, 820.0, 1100.0, 200.0),
		// A phone on its side is wide enough for omp's two columns.
		("tn-phone", false, 852.0, 330.0, 120.0),
		// A narrow pane on a desktop has the same stacked layout.
		("", true, 700.0, 820.0, 120.0),
	] {
		let mut pane = git_view(class, narrow, w, h);
		let case = format!("{class:?} {w}x{h}");
		for id in ["changes", "diff"] {
			let [_, top, _, bottom] = edges(&mut pane, id);
			assert!(bottom - top >= least, "{case}: {id} is {} high", bottom - top);
		}
		let list = edges(&mut pane, "changes");
		let commit = edges(&mut pane, "commit");
		assert!(list[3] <= commit[1], "{case}: files end at {}, commit at {}", list[3], commit[1]);
		scrolls_by_wheel_and_finger(&mut pane, &case, "changes");
		scrolls_by_wheel_and_finger(&mut pane, &case, "diff");
	}
}

/// Stacked, the diff gets about two thirds of the height it shares with the
/// files, and both keep 120px where the page is too low for that.
#[test]
fn git_on_touch_gives_the_diff_two_thirds_of_the_shared_height() {
	for (class, w, h, share) in [
		("tn-phone", 393.0, 740.0, 0.58..0.75),
		("tn-touch", 820.0, 1100.0, 0.62..0.75),
		("tn-phone", 320.0, 460.0, 0.49..0.75),
	] {
		let mut pane = git_view(class, true, w, h);
		let [diff, list] = ["diff", "changes"].map(|id| {
			let [_, top, _, bottom] = edges(&mut pane, id);
			bottom - top
		});
		let case = format!("{w}x{h}: the diff is {diff} high, the files {list}");
		assert!(diff >= 120.0 && list >= 120.0, "{case}");
		assert!(share.contains(&(diff / (diff + list))), "{case}");
	}
}

#[test]
fn git_on_touch_keeps_its_bar_controls_apart_and_finger_sized() {
	const CONTROLS: [&str; 7] = ["where", "prev", "next", "help", "close", "look", "stage"];
	for (narrow, w, h, font) in [
		(true, 320.0, 460.0, DESIGN_FONT),
		(true, 393.0, 740.0, DESIGN_FONT),
		(false, 852.0, 330.0, DESIGN_FONT),
		// An interface larger than the terminal's text, which keeps the columns
		// omp needs for its two-column view.
		(false, 852.0, 330.0, 18.0),
	] {
		let mut pane = git_view_in("tn-phone", narrow, w, h, font);
		let bar = edges(&mut pane, "bar");
		let boxes = CONTROLS.map(|id| (id, edges(&mut pane, id)));
		for (i, &(id, a)) in boxes.iter().enumerate() {
			assert!(a[0] >= bar[0] - 0.5 && a[2] <= bar[2] + 0.5, "{w}: {id} {a:?} leaves {bar:?}");
			assert!(id == "where" || a[3] - a[1] >= 44.0, "{w}: {id} is {} high", a[3] - a[1]);
			for &(other, b) in &boxes[i + 1..] {
				let apart = a[2] <= b[0] + 0.5 || b[2] <= a[0] + 0.5 || a[3] <= b[1] || b[3] <= a[1];
				assert!(apart, "{w}: {id} {a:?} covers {other} {b:?}");
			}
		}
		let [left, _, right, _] = edges(&mut pane, "path");
		assert!(right - left >= 60.0, "{w} at {font}: the file name has {} px", right - left);
	}
}

/// The path as the toolbar shows it, `…` where the layout cut it, with every
/// part of it inside the row.
fn shown_path(pane: &mut Pane) -> String {
	let row = edges(pane, "where");
	let path = pane.el("path").expect("the path is drawn");
	let ui = &mut pane.app.ui;
	// One line of text, or a line for each of its spans.
	let parts = if ui.node(path).layout().inline.is_some() {
		vec![path]
	} else {
		ui.children(path).to_vec()
	};
	let mut shown = String::new();
	for part in parts {
		let at = ui.rect(part).raw();
		assert!(at.x >= row[0] - 0.5 && at.x + at.w <= row[2] + 0.5, "{at:?} leaves {row:?}");
		let Some(inline) = ui.node(part).layout().inline.as_ref() else {
			continue;
		};
		let Some(line) = inline.paragraph.lines.first() else {
			continue;
		};
		for run in &line.runs {
			let text = ui.text_content(inline.spans[run.span as usize]);
			shown.push_str(if run.text_range.is_empty() {
				"…"
			} else {
				&text[run.text_range.clone()]
			});
		}
		// Neither cut off by its box nor leaving a hole before the next part.
		let spare = at.w - line.width;
		assert!((-0.5..10.0).contains(&spare), "{shown:?}: {spare} px to spare");
	}
	shown
}

#[test]
fn git_on_touch_cuts_the_folders_before_the_badge_goes() {
	for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
		for (class, narrow, w, h, path, name) in [
			("tn-phone", true, 393.0, 740.0, "crates/surface/src/kinds/diff.rs", "diff.rs"),
			("tn-phone", true, 430.0, 820.0, "crates/surface/src/kinds/diff.rs", "diff.rs"),
			(
				"tn-touch",
				false,
				1180.0,
				820.0,
				"app/tern-surface/styles/omp-phone-panels.css",
				"omp-phone-panels.css",
			),
		] {
			let mut pane = git_view(class, narrow, w, h);
			pane.chat = chat;
			frame(&mut pane, 2, &json!([["set", "path", {"spans": spans(path)}]]));
			let shown = shown_path(&mut pane);
			assert!(shown.ends_with(name), "{chat:?} {w}: {shown:?}");
			assert!(shows_in_bar(&mut pane, "badge"), "{chat:?} {w}: no badge beside {shown:?}");
		}
	}
}

/// The toolbar's groups on one line, in the order omp sends them, with room
/// between them: as on the desktop.
#[test]
fn git_on_touch_keeps_the_desktops_order_where_the_bar_fits_on_one_line() {
	const ORDER: [&str; 8] =
		["where", "steps", "look", "whitespace", "wrap", "stage", "help", "close"];
	for (class, w, h) in [("tn-touch", 1180.0, 820.0), ("tn-touch tn-desk", 1280.0, 800.0)] {
		let mut pane = git_view(class, false, w, h);
		let bar = edges(&mut pane, "bar");
		let boxes = ORDER.map(|id| (id, edges(&mut pane, id)));
		for pair in boxes.windows(2) {
			let [(left, a), (right, b)] = pair else {
				unreachable!()
			};
			assert!(b[0] - a[2] >= 5.5, "{class}: {left} {a:?} then {right} {b:?}");
		}
		let close = boxes[7].1;
		assert!((close[2] - bar[2]).abs() < 0.5, "{class}: {close:?} ends the bar {bar:?}");
		assert!(bar[3] - bar[1] <= 44.5, "{class}: one line, {bar:?}");
	}
}

#[test]
fn git_on_a_large_android_screen_keeps_the_desktops_control_sizes() {
	let mut pane = git_view("tn-touch tn-desk", false, 1180.0, 820.0);
	for (id, most) in [("prev", 26.0), ("close", 26.0), ("look", 28.0), ("style", 28.0)] {
		let [_, top, _, bottom] = edges(&mut pane, id);
		assert!(bottom - top <= most, "{id} is {} high", bottom - top);
	}
}

#[test]
fn git_on_touch_shares_the_height_with_a_clean_trees_files() {
	for (narrow, w, h, least) in
		[(true, 393.0, 740.0, 150.0), (true, 820.0, 1100.0, 200.0), (false, 1180.0, 820.0, 300.0)]
	{
		// A few files, and more than omp's lists mount as nodes.
		for count in [40, 900] {
			let mut pane = git_view("tn-touch", narrow, w, h);
			// omp shows the HEAD commit, its files right in the sheet.
			let info = json!({"id": "info", "k": "col", "p": {"role": "omp.app.git.commit-info"}, "c": [
				{"id": "subject", "k": "text", "p": {"role": "omp.app.git.subject", "text": "fix: totals"}},
			]});
			let ops = json!([
				["del", "head"],
				["del", "changes"],
				["del", "commit"],
				["add", "info", "side", null, info],
				["add", "commit-files", "side", null, files("commit-files", count)],
			]);
			frame(&mut pane, 2, &ops);
			let case = format!("{w}x{h} with {count} files");
			for id in ["diff", "commit-files"] {
				let [_, top, _, bottom] = edges(&mut pane, id);
				assert!(bottom - top >= least, "{case}: {id} is {} high", bottom - top);
				assert!(bottom <= h, "{case}: {id} ends at {bottom}");
				scrolls_by_wheel_and_finger(&mut pane, &case, id);
			}
		}
	}
}

#[test]
fn git_on_touch_keeps_the_files_in_place_whatever_stands_in_for_the_diff() {
	let loading = json!({"id": "instead", "k": "row", "p": {"role": "omp.app.git.state"}, "c": [
		{"id": "loading", "k": "text", "p": {"text": "Loading total.rs"}},
	]});
	let empty = json!({"id": "instead", "k": "col", "p": {"role": "omp.app.git.empty"}, "c": [
		{"id": "nothing", "k": "text", "p": {"text": "No changes"}},
	]});
	let compare = json!({"id": "instead", "k": "row", "p": {"role": "omp.app.git.compare", "grow": 1}, "c": [
		{"id": "before", "k": "text", "p": {"text": "Before"}},
		{"id": "after", "k": "text", "p": {"text": "After"}},
	]});
	for (w, h) in [(320.0, 460.0), (393.0, 740.0), (820.0, 1100.0)] {
		for (what, instead) in [("loading", &loading), ("empty", &empty), ("compare", &compare)] {
			let mut pane = git_view("tn-phone", true, w, h);
			let before = edges(&mut pane, "changes");
			frame(
				&mut pane,
				2,
				&json!([["del", "diff"], ["add", "instead", "main-part", null, instead]]),
			);
			let after = edges(&mut pane, "changes");
			assert_eq!(after, before, "{w}x{h}: the files with {what} in place of the diff");
		}
	}
	// What omp says after staging a file takes its room from the diff, also
	// where the diff is at its least height.
	for (w, h) in [(320.0, 460.0), (360.0, 534.0), (393.0, 740.0)] {
		let mut pane = git_view("tn-phone", true, w, h);
		let before = edges(&mut pane, "changes");
		let status = json!({"id": "status", "k": "text", "p":
			{"role": "omp.app.status", "truncate": "end", "text": "Staged total.rs"}});
		frame(&mut pane, 2, &json!([["add", "status", "main-part", "diff", status]]));
		assert_eq!(edges(&mut pane, "changes"), before, "{w}x{h}: the files under a status line");
	}
}

/// The terminal's text size and line height: its own, a raised line height,
/// and two larger text sizes.
const TEXT_SIZES: [(f32, f32); 4] = [(13.0, 17.0), (13.0, 26.0), (20.0, 28.0), (32.0, 45.0)];

/// Asserts that the letters of the one-line text `el`, from the top of its
/// capitals to the end of its descenders, are inside `clip` (top, bottom).
fn assert_letters_inside(pane: &mut Pane, case: &str, el: NodeId, clip: [f32; 2]) {
	let ui = &mut pane.app.ui;
	let top = ui.rect(el).raw().y;
	let inline = ui
		.node(el)
		.layout()
		.inline
		.as_ref()
		.expect("a line of text");
	let line = &inline.paragraph.lines[0];
	let size = line.runs.iter().map(|run| run.size).fold(0.0, f32::max);
	assert!(size > 0.0, "{case}: no letters");
	let baseline = top + inline.origin.y + line.baseline;
	let letters = [baseline - 0.7 * size, baseline + 0.2 * size];
	assert!(
		letters[0] >= clip[0] - 0.5 && letters[1] <= clip[1] + 0.5,
		"{case}: letters at {letters:?} are cut by {clip:?}"
	);
}

#[test]
fn git_on_touch_shows_a_status_line_whole_at_any_text_size() {
	let status = json!({"id": "status", "k": "text", "p":
		{"role": "omp.app.status", "truncate": "end", "text": "Staged jpg.rs"}});
	for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
		// The diff at its least height, and with room to spare.
		for h in [460.0, 740.0] {
			let mut pane = git_view("tn-phone", true, 393.0, h);
			pane.chat = chat;
			let mut seq = 1;
			for (font, line) in TEXT_SIZES {
				(pane.font, pane.cell) = (font, Size::new(font * 0.55, line));
				pane.sync();
				let before = edges(&mut pane, "changes");
				frame(&mut pane, seq + 1, &json!([["add", "status", "main-part", "diff", status]]));
				let case = format!("{chat:?} {font}/{line} in {h}");
				let [_, top, _, bottom] = edges(&mut pane, "status");
				let el = pane.el("status").unwrap();
				assert_letters_inside(&mut pane, &case, el, [top, bottom]);
				assert_eq!(
					edges(&mut pane, "changes"),
					before,
					"{case}: the files under a status line"
				);
				frame(&mut pane, seq + 2, &json!([["del", "status"]]));
				seq += 2;
			}
		}
	}
}

#[test]
fn git_on_touch_shows_the_file_line_whole_at_any_text_size() {
	for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
		let mut pane = git_view("tn-touch", true, 1000.0, 740.0);
		pane.chat = chat;
		frame(&mut pane, 2, &json!([["set", "path", {"spans": spans("src/jpg.rs")}]]));
		for (font, line) in TEXT_SIZES {
			(pane.font, pane.cell) = (font, Size::new(font * 0.55, line));
			pane.sync();
			let case = format!("{chat:?} {font}/{line}");
			let [_, top, _, bottom] = edges(&mut pane, "where");
			let path = pane.el("path").unwrap();
			let name = *pane.app.ui.children(path).last().expect("the file name");
			assert_letters_inside(&mut pane, &case, name, [top, bottom]);
			assert!(shows_in_bar(&mut pane, "badge"), "{case}: no badge");
			if shows_in_bar(&mut pane, "stat") {
				let stat = pane.el("stat").unwrap();
				assert_letters_inside(&mut pane, &case, stat, [top, bottom]);
			}
		}
	}
}

/// Gives the pane's input, where a field of omp's takes its keys, the focus.
/// It stands in the pane's grid, which the cover lies over.
fn type_in(pane: &mut Pane) {
	let host = pane.host;
	let ui = &mut pane.app.ui;
	let body = ui.body();
	ui.add_class(body, "tv");
	let grid = ui.create(Tag::Div);
	ui.add_class(grid, "tv-grid");
	ui.insert_before(body, grid, Some(host));
	ui.set_style(grid, "position:absolute");
	let input = ui.create(Tag::Textarea);
	ui.add_class(input, "tv-input");
	ui.append(grid, input);
	ui.focus(input);
	pane.sync();
}

#[test]
fn git_on_touch_keeps_the_commit_box_in_sight_while_the_message_is_typed() {
	let ops = json!([
		["del", "summary"],
		["add", "summary", "commit", "body", {"id": "summary", "k": "row", "p":
			{"role": "omp.app.git.summary.on"}, "c": [
				{"id": "input", "k": "input", "p": {"text": "fix: totals", "cursor": 11, "grow": 1}},
			]}],
		["focus", "input"],
	]);
	for (narrow, w, h, font) in [
		(true, 320.0, 212.0, DESIGN_FONT),
		(true, 393.0, 400.0, DESIGN_FONT),
		(true, 375.0, 560.0, DESIGN_FONT),
		(false, 852.0, 160.0, DESIGN_FONT),
		// Too narrow for the file beside the buttons, then for the buttons.
		(true, 320.0, 212.0, 14.0),
		(true, 393.0, 400.0, 20.0),
		(true, 320.0, 400.0, 24.0),
		(false, 852.0, 230.0, 18.0),
	] {
		let mut pane = git_view_in("tn-phone", narrow, w, h, font);
		let shared = edges(&mut pane, "diff");
		frame(&mut pane, 2, &ops);
		// The field is omp's pick, but the keyboard is away: nothing gives way.
		let rest = edges(&mut pane, "diff");
		let case = format!("{w}x{h} at {font}");
		assert!(rest[3] - rest[1] >= shared[3] - shared[1], "{case}: the diff at rest is {rest:?}");
		type_in(&mut pane);
		// The fields stay over the keyboard; larger text may push the buttons
		// under them out.
		let last = if font > DESIGN_FONT { "body" } else { "commit" };
		for id in ["summary", last] {
			let [_, top, _, bottom] = edges(&mut pane, id);
			assert!(top >= 0.0 && bottom <= h, "{case}: {id} spans {top} to {bottom}");
		}
		// Whole in the part that scrolls it, before anyone scrolls, also beside
		// a file line that large terminal text makes higher than the buttons.
		for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
			pane.chat = chat;
			for (font, line) in [(13.0, 17.0), (32.0, 64.0)] {
				(pane.font, pane.cell) = (font, Size::new(font * 0.55, line));
				pane.sync();
				let part = edges(&mut pane, "main-part");
				let close = edges(&mut pane, "close");
				assert!(
					close[1] >= part[1].max(0.0) && close[3] <= part[3].min(h) + 0.5,
					"{case}, {chat:?} {font}/{line}: the way out {close:?} is cut by {part:?}"
				);
			}
		}
	}
}

#[test]
fn git_on_touch_reaches_every_part_of_two_columns_too_low_for_them() {
	for (w, h, font) in [
		(852.0, 301.0, 20.0),
		(932.0, 338.0, 20.0),
		(844.0, 270.0, 18.0),
		(852.0, 160.0, DESIGN_FONT),
	] {
		for id in ["prev", "diff", "changes", "commit"] {
			let mut pane = git_view_in("tn-phone", false, w, h, font);
			pane.app.ui.handle_input(InputEvent::Wheel {
				x:        60.0,
				y:        40.0,
				dx:       0.0,
				dy:       if id == "prev" { 0.0 } else { 2000.0 },
				precise:  true,
				phase:    ScrollPhase::Began,
				momentum: ScrollPhase::None,
				mods:     Modifiers::default(),
			});
			for _ in 0..20 {
				pane.pass(16.0);
			}
			let [_, top, _, bottom] = edges(&mut pane, id);
			assert!(top < h && bottom > 0.0, "{w}x{h} at {font}: {id} spans {top} to {bottom}");
			if matches!(id, "diff" | "commit") {
				assert!(bottom <= h, "{w}x{h} at {font}: {id} ends at {bottom}");
			}
		}
	}
}

#[test]
fn git_on_touch_shows_the_badge_whole_or_not_at_all_and_drops_the_counts_first() {
	for w in [320.0, 360.0, 375.0, 393.0] {
		for counts in ["+18 −5", "+1204 −867"] {
			let mut pane = git_view("tn-phone", true, w, 740.0);
			let ops = json!([["set", "path", {"spans": spans("total.rs")}], ["set", "stat", {"text": counts}]]);
			frame(&mut pane, 2, &ops);
			let badge = shows_in_bar(&mut pane, "badge");
			let stat = shows_in_bar(&mut pane, "stat");
			assert!(badge || !stat, "{w}, {counts}: the counts show without the badge");
			assert!(badge || w < 360.0, "{w}, {counts}: no badge");
		}
	}
}

/// Whether `id` shows beside the file name: whole, or not at all.
fn shows_in_bar(pane: &mut Pane, id: &str) -> bool {
	let row = edges(pane, "where");
	let a = edges(pane, id);
	let inside =
		a[0] >= row[0] - 0.5 && a[1] >= row[1] - 0.5 && a[2] <= row[2] + 0.5 && a[3] <= row[3] + 0.5;
	let outside = a[1] >= row[3] || a[3] <= row[1] || a[0] >= row[2] || a[2] <= row[0];
	assert!(inside || outside, "{id} {a:?} is cut by {row:?}");
	inside
}

/// At any width, and with buttons omp may add, nothing in the bar overlaps.
/// It is one line in omp's order, or it wraps with the way out at the end of
/// the first line and the view choice and Stage below. A long name keeps its
/// badge from 1000px on.
#[test]
fn git_on_touch_keeps_the_bar_in_order_and_the_way_out_on_top_at_any_width() {
	let path = "app/tern-surface/styles/omp-phone-panels.css";
	for (class, narrow, from, to) in [
		("tn-phone", true, 320, 1000),
		("tn-touch", false, 700, 1400),
		("tn-touch tn-desk", false, 700, 1400),
	] {
		for added in [0, 1, 3] {
			let mut pane = git_view(class, narrow, 1000.0, 820.0);
			let mut ops = vec![json!(["set", "path", {"spans": spans(path)}])];
			let mut order = vec!["where", "prev", "next", "look"];
			if !narrow {
				order.extend(["whitespace", "wrap"]);
			}
			order.push("stage");
			for &id in &["extra-1", "extra-2", "extra-3"][..added] {
				let button = json!({"id": id, "k": "icon", "p":
					{"role": "omp.app.ibtn", "name": "eye", "actions": {"click": id}}});
				ops.push(json!(["add", id, "tools", "help", button]));
				order.push(id);
			}
			order.extend(["help", "close"]);
			frame(&mut pane, 2, &Value::from(ops));
			let sweep = (from..=to)
				.step_by(40)
				.chain([393, 700, 852].into_iter().filter(|&w| w >= from));
			for (w, chat) in sweep.flat_map(|w: u16| {
				[Chat::Reader, Chat::Spine, Chat::Console].map(|chat| (f32::from(w), chat))
			}) {
				pane.chat = chat;
				pane.app.ui.set_viewport(w, 820.0, 1.0);
				pane.sync();
				let case = format!("{class} {chat:?} {w}, narrow {narrow}, added {added}");
				let bar = edges(&mut pane, "bar");
				let boxes: Vec<_> = order.iter().map(|&id| (id, edges(&mut pane, id))).collect();
				let at = |id: &str| boxes.iter().find(|(name, _)| *name == id).unwrap().1;
				for (i, &(id, a)) in boxes.iter().enumerate() {
					let inside = a[0] >= bar[0] - 0.5 && a[2] <= bar[2] + 0.5;
					assert!(inside, "{case}: {id} {a:?} leaves {bar:?}");
					for &(other, b) in &boxes[i + 1..] {
						let apart = a[2] <= b[0] + 0.5
							|| b[2] <= a[0] + 0.5
							|| a[3] <= b[1] + 0.5
							|| b[3] <= a[1] + 0.5;
						assert!(apart, "{case}: {id} {a:?} covers {other} {b:?}");
					}
				}
				let [file, look, stage, close] = ["where", "look", "stage", "close"].map(at);
				assert!((close[2] - bar[2]).abs() < 0.5, "{case}: {close:?} ends {bar:?}");
				let first = boxes.iter().map(|(_, a)| a[1]).fold(f32::MAX, f32::min);
				assert!(close[1] < first + 12.0, "{case}: {close:?} under the first line, {file:?}");
				if look[1] < close[3] {
					// Several more buttons may take a second line, but not the
					// way out.
					let ordered = boxes[..boxes.len() - 1].windows(2).all(|pair| {
						let [(_, a), (_, b)] = pair else {
							unreachable!()
						};
						a[2] <= b[0] + 0.5 || added > 1 && b[1] >= a[3]
					});
					assert!(ordered, "{case}: one line, reordered: {boxes:?}");
					assert!(added > 1 || bar[3] - bar[1] <= 44.5, "{case}: one line, {bar:?}");
				} else {
					assert!(stage[1] >= close[3], "{case}: {stage:?} beside {close:?}");
				}
				if !narrow && added == 0 && w >= 1000.0 {
					assert!(shows_in_bar(&mut pane, "badge"), "{case}: no badge");
				}
			}
		}
	}
}

/// A name wider than the line has it to itself and keeps both its ends.
#[test]
fn git_on_touch_cuts_a_file_name_wider_than_the_line_in_its_middle() {
	let path = "crates/desktop/src/a_very_long_file_name_for_the_commit_graph_layout.rs";
	for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
		let mut pane = git_view("tn-phone", true, 393.0, 740.0);
		pane.chat = chat;
		frame(&mut pane, 2, &json!([["set", "path", {"spans": spans(path)}]]));
		let shown = shown_path(&mut pane);
		assert!(shown.contains("a_very") && shown.ends_with("layout.rs"), "{chat:?}: {shown:?}");
	}
}

#[test]
fn git_on_touch_drops_the_counts_and_the_badge_before_it_cuts_the_file_name() {
	for chat in [Chat::Reader, Chat::Spine, Chat::Console] {
		let mut pane = git_view("tn-phone", true, 393.0, 740.0);
		pane.chat = chat;
		frame(&mut pane, 2, &json!([["set", "stat", {"text": "+1 −5"}]]));
		let mut seq = 2;
		for name in ["total.rs", "omp-panels.css", "omp-phone-panels.css"] {
			for folders in ["", "app/tern-surface/styles/"] {
				let path = format!("{folders}{name}");
				seq += 1;
				frame(&mut pane, seq, &json!([["set", "path", {"spans": spans(&path)}]]));
				// What shows on a phone still shows on a wider one.
				let mut before = (false, false);
				for w in [375.0, 393.0, 430.0] {
					pane.app.ui.set_viewport(w, 740.0, 1.0);
					pane.sync();
					let case = format!("{chat:?} {w}: {path}");
					let shown = shown_path(&mut pane);
					assert!(shown.ends_with(name), "{case} reads {shown:?}");
					assert!(!folders.is_empty() || shown == name, "{case} reads {shown:?}");
					let badge = shows_in_bar(&mut pane, "badge");
					let counts = shows_in_bar(&mut pane, "stat");
					assert!(badge || !counts, "{case}: the counts without the badge");
					assert!(badge || name.len() > 8, "{case}: no badge");
					assert!((badge || !before.0) && (counts || !before.1), "{case}: less than narrower");
					before = (badge, counts);
				}
			}
		}
	}
}

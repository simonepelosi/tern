use std::sync::Arc;

use parking_lot::Mutex;
use stencil_math::Vec2;
use stencil_ui::{
	Key, Tag,
	color::{Rgba, Rgba8},
};

use super::{
	fit::grid_size, pointer::grab_hover, typing::commits_as_paste, wheel::in_dock_scroller, *,
};

#[test]
fn stylesheet_parses() {
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let (_, errors) = stencil_ui::css::parse_stylesheet(SHEET.css, SHEET.name);
	assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn minimap_and_thumb_reset_when_overflow_ends_or_alt_screen_starts() {
	for alternate in [false, true] {
		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut doc = Document::new();
		doc.add_compiled(&stencil_kit::sheets::SCROLLBAR);
		doc.add_compiled(&SHEET);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let mut grid = Grid::mount(&mut doc, body);
		doc.set_style(grid.root(), "width:800px;height:600px");
		let mut screen = stencil_term::Screen::new(80, 24);
		let key = SurfaceId::new(1).unwrap();
		grid.block(&mut doc, key);
		grid.set_marks(key, vec![Mark { top: 20.0, reply: None, label: Rc::from("prompt") }]);
		grid.surfaces.anchors.push((0, key));
		grid.view.layout = Layout::new(20.0, 0, 24, &[Span { row: 0, rows: 1, h: 1200.0 }], &[]);
		grid.view.view_h = 600.0;
		doc.update(0.0);
		grid.show_bar(&mut doc);
		grid.sync_bar(&mut doc, &screen, None);
		let geometry = |doc: &Document, grid: &Grid| {
			overview::geometry(doc, grid.track.bar).expect("the bar is a rail")
		};
		let shown = geometry(&doc, &grid);
		assert_eq!(grid.track.tick_at.len(), 1);
		assert_eq!(shown.marks.len(), 1);
		assert!(shown.thumb.is_some());
		if alternate {
			screen.feed(b"\x1b[?1049h");
		} else {
			grid.view.layout = Layout::new(20.0, 0, 24, &[], &[]);
		}
		grid.sync_bar(&mut doc, &screen, None);
		assert!(grid.track.tick_at.is_empty());
		assert_eq!(geometry(&doc, &grid), overview::Geometry::default());
		assert_eq!(grid.track.bar_until, 0.0);
		assert!(!doc.has_class(grid.track.bar, "has"));
		assert!(!doc.has_class(grid.track.bar, "marked"));
		assert!(!doc.has_class(grid.track.bar, "on"));
		doc.update(doc.now);
		assert_eq!(
			doc.node(grid.track.bar)
				.style()
				.computed
				.keyword(P::Visibility),
			Some(stencil_ui::css::Keyword::Hidden)
		);
		// Returning to overflow rebuilds live marks and thumb geometry.
		if alternate {
			screen.feed(b"\x1b[?1049l");
		}
		grid.view.layout = Layout::new(20.0, 0, 24, &[Span { row: 0, rows: 1, h: 1200.0 }], &[]);
		grid.sync_bar(&mut doc, &screen, None);
		assert_eq!(grid.track.tick_at.len(), 1);
		assert_eq!(geometry(&doc, &grid), shown);
	}
}

/// A program served nowhere: the test hands the terminal its output.
struct Silent;

impl stencil_term::Link for Silent {
	fn write(&mut self, _bytes: &[u8]) {}

	fn resize(&mut self, _cols: u16, _rows: u16, _width: u16, _height: u16) {}

	fn paste(&mut self, _text: &str, _flavors: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

/// A pane's foot that slides up over a terminal, as on a software keyboard,
/// takes the last row in use along from where it meets it, px by px, and lets
/// it back down. Once it rests, the terminal has the rows that fit, and the
/// last one springs from the foot into its place.
#[test]
fn the_last_row_in_use_rides_on_a_foot_that_slides_over_it() {
	const ROW: f32 = 17.0;
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	// Each: what the program wrote, lines scrolled back, smooth scrolling, and
	// whether the foot takes the rows along.
	let lines = |n| "line\r\n".repeat(n);
	// A prompt with a bar and what completes it below, the cursor back on it.
	let bar = r#"{"v":1,"left":[{"k":"dir","t":[{"t":"~","s":"anchor"}]}]}"#;
	let listed = |n| {
		format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07\x1b7")
			+ &"\r\nitem".repeat(n)
			+ "\x1b8"
	};
	for (name, drawn, mut back, smooth, rides) in [
		("full", lines(30), 0, true, true),
		("full, without scrollback", lines(23), 0, true, true),
		("whole rows", lines(30), 0, false, true),
		("a list under the prompt", listed(22), 0, true, true),
		("a list that fills the screen", listed(23), 0, true, true),
		("a few lines", lines(3), 0, true, false),
		("cleared", lines(30) + "\x1b[H\x1b[2Jline", 0, true, false),
		("scrolled back", lines(60), 10, true, false),
		("full screen", String::from("\x1b[?1049h") + &lines(30), 0, true, false),
	] {
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let handle = GridHandle::mount(&mut doc, body, Rc::new(RefCell::new(None::<Terminal>)));
		handle.with_grid(&mut doc, |grid, doc| {
			grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: ROW, advance: 8.0 }));
			grid.options.smooth_scroll = smooth;
		});
		let inbox = stencil_term::Inbox::new();
		let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
		inbox.push(drawn.as_bytes());
		term.pump();
		let mut now = 0.0;
		// Where the last row in use ends in a pane `h` px high (0: its top).
		let mut frame = |h: f32, rows: Option<u16>| {
			doc.set_style(handle.root(), format!("width:800px;height:{h}px"));
			now += 8.0;
			doc.update(now);
			doc.run_callbacks();
			handle
				.with_grid(&mut doc, |grid, doc| {
					grid.sizing.size = Some(gfx::Size::new(800.0, h));
					let fit = match rows {
						None => grid.fit_covered(doc),
						Some(rows) => {
							let fit = grid.fit_viewport(doc);
							term.resize_interactive(80, rows, stencil_term::CellSize::new(8, 17), true);
							fit
						},
					};
					if fit.draw || rows.is_some() {
						grid.draw(doc, &mut term);
						term.scroll(std::mem::take(&mut back));
					}
					let last = i64::from(term.screen().used_rows()) - 1;
					let y = grid.view.layout.y(last) - grid.view.scroll + f64::from(ROW);
					y as f32 + grid.options.padding.y + grid.scrolling.band.over
				})
				.expect("a mounted grid")
		};
		// 24 rows and 6 px, then up to where 22 rows and 13 px fit.
		frame(430.0, Some(24));
		let rest = frame(430.0, Some(24));
		let up = [430.0, 424.0, 420.0, 411.0, 403.0].map(|h| frame(h, None));
		let down = [410.0, 424.0, 430.0].map(|h| frame(h, None));
		let foot = |h: f32| h - 8.0;
		if rides {
			// All 24 rows fit above it down to 424 px.
			let on = |h: f32| rest.min(foot(h));
			assert_eq!(up, [rest, rest, on(420.0), on(411.0), foot(403.0)], "{name}");
			assert_eq!(down, [on(410.0), rest, rest], "{name}");
		} else {
			assert_eq!((up, down), ([rest; 5], [rest; 3]), "{name}");
		}
		if name.starts_with("a list") {
			// The shell draws the list again for the size it gets.
			continue;
		}
		frame(403.0, None);
		let landed = frame(403.0, Some(22));
		if rides {
			assert_eq!(landed, foot(403.0) - if smooth { 0.0 } else { 13.0 }, "{name}");
			frame(403.0, Some(22));
			assert_eq!(frame(403.0, Some(22)), foot(403.0) - 13.0, "{name}");
		} else if name == "a few lines" || name == "cleared" {
			assert_eq!(landed, rest, "{name}");
		}
	}
}

#[test]
fn a_bar_stays_live_through_its_command_and_the_next_prompt_supersedes_it_in_one_draw() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	// A shell's prompt: the bar first, then the marks around two blank
	// columns.
	let prompt = |bar: &str| format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07");
	let native =
		|dir: &str| format!(r#"{{"v":1,"left":[{{"k":"dir","t":[{{"t":"{dir}","s":"anchor"}}]}}]}}"#);
	// A transient p10k bar: styled, its prompt `❯ `.
	let transient = r#"{"v":1,"ephemeral":true,"styled":{"left":["three"],"input":"❯ "}}"#;
	// Each shown native bar's directory and whether it is drawn past.
	let shown = |doc: &mut Document, grid: &mut Grid, term: &mut Terminal| {
		term.pump();
		grid.draw(doc, term);
		doc.update(0.0);
		let mut bars: Vec<(String, bool)> = doc
			.query_all(".tv-pb:not(.gone)")
			.expect("selector")
			.into_iter()
			.map(|el| (doc.text_content(el), doc.has_class(el, "past")))
			.collect();
		bars.sort();
		bars
	};
	let at = |dir: &str, past: bool| (dir.to_owned(), past);
	inbox.push(prompt(&native("one")).as_bytes());
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [at("one", false)]);
	// Enter: the command runs and prints under the bar, which looks the same.
	inbox.push(b"ls\r\n\x1b]133;C\x07out\r\n");
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [at("one", false)]);
	// The next prompt: the earlier bar turns past in the same draw.
	inbox.push(b"\x1b]133;D;0\x07");
	inbox.push(prompt(&native("two")).as_bytes());
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [at("one", true), at("two", false)]);
	// A transient bar collapses when superseded: no gap, its prompt kept.
	inbox.push(format!("pwd\r\n\x1b]133;C\x07/\r\n{}", prompt(transient)).as_bytes());
	shown(&mut doc, &mut grid, &mut term);
	let row = term.screen().cursor().expect("a cursor").0;
	let gap = grid.view.layout.gap(i64::from(row));
	inbox.push(format!("pwd\r\n\x1b]133;C\x07/\r\n{}", prompt(&native("four"))).as_bytes());
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [
		at("four", false),
		at("one", true),
		at("two", true)
	]);
	assert!(gap > 0.0, "the live transient bar had a gap");
	assert_eq!(grid.view.layout.gap(i64::from(row)), 0.0, "the collapsed one has none");
	let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("the cells");
	let runs = cells.frame.rows[usize::from(row)]
		.runs
		.as_deref()
		.expect("drawn");
	let text: String = runs.iter().map(|r| r.text.as_str()).collect();
	assert!(text.starts_with("❯ pwd"), "{text:?}");
	drop(cells);
	// Enter on the empty prompt: the draw after the shell's newline shows
	// the next prompt's bar on the new row already, and the bar above it
	// past; the real prompt then only refreshes it (no frame without a
	// live bar, no shift).
	term.write(b"\r");
	inbox.push(b"\r\n");
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [
		at("four", false),
		at("four", true),
		at("one", true),
		at("two", true)
	]);
	let row = term.screen().cursor().expect("a cursor").0;
	let gap = grid.view.layout.gap(i64::from(row));
	assert!(gap > 0.0, "the predicted bar has its gap");
	// The caret is where the next prompt's input starts already, not at
	// the row's start where the shell's newline left the cursor.
	let caret = |grid: &Grid| grid.cursor.caret.as_ref().and_then(|c| c.at);
	assert_eq!(caret(&grid), Some((row, 2)));
	inbox.push(prompt(&native("four")).as_bytes());
	assert_eq!(shown(&mut doc, &mut grid, &mut term), [
		at("four", false),
		at("four", true),
		at("one", true),
		at("two", true)
	]);
	assert_eq!(term.screen().cursor().expect("a cursor").0, row);
	assert_eq!(grid.view.layout.gap(i64::from(row)), gap, "nothing moved");
	assert_eq!(caret(&grid), Some((row, 2)), "the caret didn't move");
}

#[test]
fn a_shaped_bar_draws_its_blocks_as_shapes_without_powerline_glyphs() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	let bar = r#"{"v":1,"shaped":{"input":"❯ ","left":[{"bg":"236","text":"\u001b[38;5;31m ~/w "},{"bg":"236","text":" main "}],"right":[{"bg":"1","text":" ✘ "}]}}"#;
	inbox.push(format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07").as_bytes());
	term.pump();
	grid.draw(&mut doc, &mut term);
	doc.update(0.0);
	assert!(
		doc.query_all(".tv-pb:not(.gone)")
			.expect("selector")
			.is_empty(),
		"no chips"
	);
	let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("the cells");
	let row = cells
		.frame
		.rows
		.iter()
		.find(|row| !row.plates().strips.is_empty())
		.expect("a row with the bar's blocks");
	assert_eq!(row.plates().strips.len(), 2, "both sides");
	let runs = row.runs.as_deref().expect("drawn");
	let text: String = runs.iter().map(|r| r.text.as_str()).collect();
	assert!(text.contains("~/w") && text.contains("main") && text.contains('✘'), "{text:?}");
	assert!(
		!text.chars().any(|c| ('\u{e0a0}'..='\u{e0d7}').contains(&c)),
		"no powerline glyphs: {text:?}"
	);
	let dir = runs
		.iter()
		.find(|r| r.text.contains('~'))
		.expect("the directory");
	let indexed = stencil_term::Color::Indexed;
	assert_eq!((dir.pen.fg, dir.pen.bg), (indexed(31), indexed(236)));
	// A payload without a shape of its own draws Rounded.
	assert_eq!(row.plates().form, stencil_term::PromptShape::Rounded.form());
}

#[test]
fn an_image_under_the_text_draws_over_the_cells_backgrounds() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let [red, green, blue, yellow] =
		[[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]].map(|[r, g, b]| Rgba8([r, g, b, 255]));
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(420.0, 220.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "--tv-px:0px;--tv-py:0px;--tv-bg:#ffff00;width:400px;height:200px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(40, 8), Silent, &inbox);
	// One green pixel stretched over four cells of a row, then the row's
	// text on red.
	let row = |row: u32, keys: &str, text: &str| {
		format!(
			"\x1b[{row}H\x1b_Ga=T,q=2,f=32,s=1,v=1,c=4,r=1,C=1,i={row},{keys};AP8A/w==\x1b\\\x1b[48;\
			 2;255;0;0m{text}\x1b[0m"
		)
	};
	let placeholder = "\x1b[38;5;1m\u{10eeee}\u{305}\u{305}\u{10eeee}\u{10eeee}\u{10eeee}";
	for output in [
		row(1, "U=1", placeholder),
		row(2, "z=-1", "    "),
		row(3, "z=-1", "\x1b[38;2;0;0;255m\u{2588}\u{2588}\u{2588}\u{2588}"),
		row(4, "z=-1073741825", "    "),
		row(5, "z=-1", "\x1b[38;2;0;0;255m\u{2588}\u{2588}\u{2588}\u{2588}"),
		"\x1b[5H".into(),
	] {
		inbox.push(output.as_bytes());
	}
	term.pump();
	// An input method composes over the last row's text and image.
	grid.focus(&mut doc);
	doc.handle_input(stencil_ui::InputEvent::Preedit { text: "....".into(), cursor: None });
	grid.draw(&mut doc, &mut term);
	let composing = doc
		.painted::<Cells>(grid.drawn.rows_el)
		.is_some_and(|cells| cells.frame.composed.is_some());
	assert!(composing, "the composition draws as a row");
	doc.update(0.0);
	let gpu = gfx::Gpu::new().expect("GPU");
	let mut renderer = gfx::Renderer::new(&gpu);
	doc.scene(&gpu, &mut renderer);
	let (scene, fonts) = doc.last_frame();
	let image = renderer.render_to_image(&gpu, scene, fonts, 420, 220, 1.0, Rgba::TRANSPARENT);
	let cells = doc.rect(grid.drawn.rows_el).raw();
	let shown = [0.0, 1.0, 2.0, 3.0].map(|row: f32| {
		let (x, y) = (cells.x + 16.0, cells.y + (row + 0.5) * 17.0);
		image.pixel(x as u32, y as u32)
	});
	assert_eq!(shown, [
		green, // a Unicode placeholder
		green, // a negative z-index
		blue,  // which stays under the text
		red,   // a z-index under the backgrounds too
	]);
	// Above the composition's dots.
	let composed = image.pixel((cells.x + 16.0) as u32, (cells.y + 4.0 * 17.0 + 3.0) as u32);
	assert_eq!(composed, yellow, "a composition hides the text and the image it covers");
}

#[test]
fn prompt_jumps_move_a_smooth_view_to_the_marks_and_hold_there() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.set_options(&mut doc, Options { smooth_scroll: true, ..Options::default() });
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	// Tern's native prompt: a bar above each prompt, so the view lays
	// its rows out in segments around the bars' gaps.
	let bar = r#"{"v":1,"left":[{"k":"dir","t":[{"t":"~","s":"anchor"}]}]}"#;
	let prompt = format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07");
	for n in 0..3 {
		inbox.push(format!("{prompt}cmd{n}\r\n\x1b]133;C\x07").as_bytes());
		for i in 0..30 {
			inbox.push(format!("out{n}-{i}\r\n").as_bytes());
		}
		inbox.push(b"\x1b]133;D;0\x07");
	}
	inbox.push(prompt.as_bytes());
	let frame = |doc: &mut Document, grid: &mut Grid, term: &mut Terminal| {
		term.pump();
		grid.draw(doc, term);
		doc.update(0.0);
		grid.draw(doc, term);
	};
	frame(&mut doc, &mut grid, &mut term);
	assert!(grid.view.pixels, "a smooth view");
	assert!(grid.view.layout.segmented(), "laid out around the bars");
	let top = |term: &Terminal| -> String {
		term
			.screen()
			.runs(0)
			.into_iter()
			.map(|run| run.text)
			.collect()
	};
	assert_eq!(term.screen().display_offset(), 0);
	let jumps = [(-1, "$ cmd2"), (-1, "$ cmd1"), (-1, "$ cmd0"), (1, "$ cmd1"), (-1, "$ cmd0")];
	for (delta, want) in jumps {
		assert!(grid.scroll_to_prompt(&mut doc, &mut term, delta));
		// The next frames keep the view on the prompt.
		frame(&mut doc, &mut grid, &mut term);
		frame(&mut doc, &mut grid, &mut term);
		assert_eq!(top(&term), want, "after {delta}");
	}
	assert!(!grid.scroll_to_prompt(&mut doc, &mut term, -1), "no prompt above the first");
}

/// A flick moves the view on every frame, by that frame's own time. A
/// display refreshes a hair faster than a 120 Hz timer comes due (a
/// phone's every 8.327 ms), which left a timer-stepped coast still on
/// every other frame.
#[test]
fn a_flick_coasts_on_every_frame_of_a_display_a_hair_faster_than_120_hz() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.set_options(&mut doc, Options { smooth_scroll: true, ..Options::default() });
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	for i in 0..200 {
		inbox.push(format!("line {i}\r\n").as_bytes());
	}
	term.pump();
	grid.draw(&mut doc, &mut term);
	doc.update(0.0);
	grid.draw(&mut doc, &mut term);
	let mut lift = Event::new(EventKind::PointerUp, grid.root);
	lift.momentum = ScrollPhase::Changed;
	// Toward the history, as a finger flicking down throws it.
	grid.fingers.coast = Some(Coast { speed: -2.0, last: doc.now, lift });
	let (mut at, mut now) = (grid.view.scroll, doc.now);
	for frame in 0..24 {
		now += 8.327;
		doc.set_time(now);
		assert!(grid.tick(&mut doc, Some(&mut term), true), "frame {frame}: it asks for the next");
		assert!(
			grid.view.scroll < at,
			"frame {frame} moved the view: {} from {at}",
			grid.view.scroll
		);
		at = grid.view.scroll;
	}
}

/// A tap on the back pill while a flick still coasts toward the history
/// (a phone's "Latest" right after a fling) ends at the live end: the flick
/// stops instead of scrolling on and dropping the glide back.
#[test]
fn back_to_the_end_stops_a_coasting_flick() {
	for glide in [true, false] {
		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let mut grid = Grid::mount(&mut doc, body);
		doc.set_style(grid.root(), "width:800px;height:600px");
		grid.set_options(&mut doc, Options { smooth_scroll: true, ..Options::default() });
		grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		let inbox = stencil_term::Inbox::new();
		let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
		// Prompt bars lay the view out in segments, as a chat's is: the tap
		// glides there.
		let bar = r#"{"v":1,"left":[{"k":"dir","t":[{"t":"~","s":"anchor"}]}]}"#;
		let prompt = format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07");
		for n in 0..6 {
			inbox.push(format!("{prompt}cmd{n}\r\n\x1b]133;C\x07").as_bytes());
			for i in 0..30 {
				inbox.push(format!("out{n}-{i}\r\n").as_bytes());
			}
			inbox.push(b"\x1b]133;D;0\x07");
		}
		inbox.push(prompt.as_bytes());
		term.pump();
		grid.draw(&mut doc, &mut term);
		doc.update(0.0);
		grid.draw(&mut doc, &mut term);
		assert!(grid.view.layout.segmented(), "laid out around the bars");
		assert!(grid.follows(), "starts at the live end");
		let mut now = doc.now;
		let mut frames = |doc: &mut Document, grid: &mut Grid, term: &mut Terminal, n: usize| {
			for _ in 0..n {
				now += 8.327;
				doc.set_time(now);
				grid.tick(doc, Some(term), true);
			}
		};
		let mut lift = Event::new(EventKind::PointerUp, grid.root);
		lift.momentum = ScrollPhase::Changed;
		grid.fingers.coast = Some(Coast { speed: -2.0, last: doc.now, lift });
		frames(&mut doc, &mut grid, &mut term, 12);
		assert!(!grid.follows(), "the flick scrolled back");
		assert!(grid.fingers.coast.is_some(), "and coasts on");
		if glide {
			grid.glide_to_end(&mut doc, &mut term);
		} else {
			grid.scroll_to_end(&mut doc, &mut term);
		}
		frames(&mut doc, &mut grid, &mut term, 240);
		assert!(grid.fingers.coast.is_none(), "glide {glide}: the flick stopped");
		assert!(grid.follows(), "glide {glide}: back at the live end");
		assert_eq!(term.screen().display_offset(), 0, "glide {glide}");
	}
}

#[test]
fn typing_into_a_field_in_the_content_keeps_the_view_where_it_is() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.set_options(&mut doc, Options { smooth_scroll: true, ..Options::default() });
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	let bar = r#"{"v":1,"left":[{"k":"dir","t":[{"t":"~","s":"anchor"}]}]}"#;
	let prompt = format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07");
	for n in 0..3 {
		inbox.push(format!("{prompt}cmd{n}\r\n\x1b]133;C\x07").as_bytes());
		for i in 0..30 {
			inbox.push(format!("out{n}-{i}\r\n").as_bytes());
		}
		inbox.push(b"\x1b]133;D;0\x07");
	}
	inbox.push(prompt.as_bytes());
	let frame = |doc: &mut Document, grid: &mut Grid, term: &mut Terminal| {
		term.pump();
		grid.draw(doc, term);
		doc.update(0.0);
		grid.draw(doc, term);
	};
	frame(&mut doc, &mut grid, &mut term);
	assert!(grid.view.layout.segmented(), "laid out around the bars");
	assert!(grid.scroll_to_prompt(&mut doc, &mut term, -1));
	frame(&mut doc, &mut grid, &mut term);
	frame(&mut doc, &mut grid, &mut term);
	let back = term.screen().display_offset();
	assert!(back > 0, "scrolled back");
	// A focused surface editor outside the dock has the keys (a field
	// in a block): what is typed into it leaves the view where it is.
	let field = grid.root();
	grid.set_caret(&mut doc, Some(field));
	grid.type_bytes(&mut doc, &mut term, b"1");
	frame(&mut doc, &mut grid, &mut term);
	frame(&mut doc, &mut grid, &mut term);
	assert_eq!(term.screen().display_offset(), back, "the view stayed");
	// At the terminal cursor typing follows the live end.
	grid.set_caret(&mut doc, None);
	grid.type_bytes(&mut doc, &mut term, b"2");
	frame(&mut doc, &mut grid, &mut term);
	assert_eq!(term.screen().display_offset(), 0, "back at the live end");
}

/// The composer's caret glides as a stand-in over the dock, unless the
/// host draws it (its editor `.hosted`, `UIKit`'s caret on iPhone and iPad):
/// Tern then shows no caret of its own beside the host's.
#[test]
fn a_hosted_composer_caret_glides_no_stand_in() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	let composer = CursorStyle { glide_ms: 150, ..CursorStyle::PLAIN };
	grid.set_options(&mut doc, Options { composer, ..Options::default() });
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let editor = doc.create(Tag::Div);
	doc.add_class(editor, "sf-editor");
	doc.append(grid.dock(), editor);
	let caret = doc.create(Tag::Span);
	doc.add_class(caret, "sf-caret");
	doc.append(editor, caret);
	grid.focus(&mut doc);
	let mut now = 0.0;
	// The caret moves 40 px along its line: whether Tern glides a stand-in.
	let mut glides = |doc: &mut Document, grid: &mut Grid, hosted: bool| {
		doc.toggle_class(editor, "hosted", hosted);
		for left in [0, 40] {
			now += 100.0;
			doc.set_style(
				caret,
				format!("display:inline-block;width:2px;height:17px;margin-left:{left}px"),
			);
			doc.update(now);
			grid.set_caret(doc, Some(caret));
			grid.tick(doc, None, true);
		}
		doc.has_class(caret, "tv-gliding")
	};
	assert!(glides(&mut doc, &mut grid, false), "Tern's caret glides");
	assert!(!glides(&mut doc, &mut grid, true), "the host's caret stands alone");
}

/// The field corrects words at a surface field's caret only (the composer,
/// or a field in the transcript such as omp's ask card), and not at all with
/// autocorrect off, which applies at once to the caret it is at.
#[test]
fn the_composer_spellchecks_unless_autocorrect_is_off() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let caret = doc.create(Tag::Span);
	doc.append(grid.dock(), caret);
	let input = grid.input();
	assert!(!doc.spellchecks(input), "the cells take commands");
	assert!(doc.key_repeat(input), "held keys repeat at the cells");
	grid.set_caret(&mut doc, Some(caret));
	assert!(doc.spellchecks(input), "the composer takes prose");
	assert!(!doc.key_repeat(input), "and keeps the accent menu");
	grid.set_options(&mut doc, Options { autocorrect: false, ..Options::default() });
	assert!(!doc.spellchecks(input), "turned off where the caret is");
	grid.set_caret(&mut doc, None);
	grid.set_caret(&mut doc, Some(caret));
	assert!(!doc.spellchecks(input), "and stays off at the composer");
	grid.set_options(&mut doc, Options::default());
	assert!(doc.spellchecks(input), "back on at once");
	grid.set_caret(&mut doc, None);
	assert!(!doc.spellchecks(input), "off at the cells");
	// A field outside the dock takes prose too, and owns the host's text
	// input as the composer does: dictation in an ask card's answer used to
	// see a terminal's input, committed and cleared word by word.
	let card = doc.create(Tag::Span);
	doc.append(grid.root(), card);
	grid.set_caret(&mut doc, Some(card));
	assert!(grid.at_surface_field() && !grid.at_composer());
	assert!(doc.spellchecks(input), "a transcript field takes prose");
	grid.set_caret(&mut doc, None);
	assert!(!grid.at_surface_field() && !doc.spellchecks(input));
	assert!(doc.key_repeat(input));
}

/// Where the program's prompt reads sentences the cells take prose, with the
/// input method on whatever its option says (corrections replace a
/// composition); never at a password, and back to keys when it stops.
#[test]
fn cells_take_prose_only_while_the_program_reads_it() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	let input = grid.input();
	let takes = |doc: &Document| (doc.spellchecks(input), doc.ime(input));
	let keys = Options { ime: false, ..Options::default() };
	grid.set_options(&mut doc, keys);
	assert_eq!(takes(&doc), (false, false), "raw keys");
	grid.set_prose(&mut doc, true);
	assert_eq!(takes(&doc), (true, true));
	grid.set_options(&mut doc, Options { smooth_scroll: false, ..keys });
	assert_eq!(takes(&doc), (true, true), "other options leave it");
	grid.set_password_input(&mut doc, true);
	assert_eq!(takes(&doc), (false, false), "a password is no prose");
	grid.set_password_input(&mut doc, false);
	assert_eq!(takes(&doc), (true, true));
	grid.set_prose(&mut doc, false);
	assert_eq!(takes(&doc), (false, false));
	grid.set_options(&mut doc, Options::default());
	assert_eq!(takes(&doc), (false, true), "the input method composes, suggesting nothing");
}

/// The phone's key row presses keys the input method never sees: the word it
/// composes goes to the program first, else the key would be lost to it, and
/// in prose it starts afresh even between words.
#[test]
fn a_key_row_key_goes_after_the_word_being_composed() {
	use stencil_ui::{HostRequest, InputEvent, Physical};
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let screen = stencil_term::Screen::new(80, 24);
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term);
	let (root, input) = handle
		.with_grid(&mut doc, |grid, _| (grid.root(), grid.input()))
		.expect("mounted");
	doc.focus(input);
	let escape = InputEvent::KeyDown {
		key:      Key::Escape,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Physical::default(),
	};
	let restarts = |doc: &mut Document| {
		let mut requests = Vec::new();
		doc.drain_host_requests(&mut requests);
		requests.contains(&HostRequest::EndComposition)
	};
	let compose = |doc: &mut Document| {
		doc.handle_input(InputEvent::Preedit { text: "hello".into(), cursor: None });
	};

	compose(&mut doc);
	handle.with_grid(&mut doc, |grid, doc| grid.set_prose(doc, true));
	assert!(!doc.spellchecks(input), "a new input type would drop the word");
	doc.handle_input(escape.clone());
	assert!(sent.lock().is_empty(), "the key alone is the input method's");
	finish_composition(&mut doc, root);
	doc.handle_input(escape);
	assert_eq!(sent.lock().as_slice(), b"hello\x1b");
	assert!(restarts(&mut doc), "the input method drops its copy");

	finish_composition(&mut doc, root);
	assert!(!restarts(&mut doc), "nothing under way");
	handle.with_grid(&mut doc, |grid, doc| grid.set_prose(doc, true));
	finish_composition(&mut doc, root);
	assert!(restarts(&mut doc), "a later correction would replace other text");
	assert_eq!(sent.lock().as_slice(), b"hello\x1b", "and types nothing");
}

#[test]
fn the_input_field_follows_the_cursor() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	inbox.push(b"$ ");
	doc.update(0.0);
	grid.focus(&mut doc);
	term.pump();
	grid.draw(&mut doc, &mut term);
	let before = doc.rect(grid.typing.input).raw();
	inbox.push(b"ls");
	term.pump();
	grid.draw(&mut doc, &mut term);
	let after = doc.rect(grid.typing.input).raw();
	assert_eq!([after.x - before.x, after.y - before.y], [16.0, 0.0], "two cells right");
	// Drawn again where it is, the field is left alone.
	let generation = doc.generation();
	grid.place_input(&mut doc);
	assert_eq!(doc.generation(), generation, "nothing marked");
}

/// OSC 12 and OSC 21 recolor the cursor, its trails and the character under
/// it, without the cursor moving, until the program resets them.
#[test]
fn the_cursor_takes_the_colors_a_program_sets() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(
		grid.root(),
		"width:800px;height:600px;--tv-cur:#111111;--tv-cur-ink:#222222;--tv-fg:#333333;--tv-bg:#\
		 444444;--ansi1:#555555",
	);
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	doc.update(0.0);
	grid.focus(&mut doc);
	// The cursor's fill, the character under it and the trails.
	let mut colors = |bytes: &str| {
		inbox.push(bytes.as_bytes());
		term.pump();
		grid.draw(&mut doc, &mut term);
		doc.update(0.0);
		let of = |el, property| {
			let color = doc.node(el).style().computed.color(property);
			color.to_rgba8().rgb().to_string()
		};
		[
			of(grid.cursor.el, P::BackgroundColor),
			of(grid.cursor.el, P::Color),
			of(grid.cursor.fx, P::Color),
		]
	};
	let (cur, ink) = ("#111111", "#222222");
	// On a red `x`.
	assert_eq!(colors("\x1b[31mx\x1b[D"), [cur, ink, cur], "the theme's");
	assert_eq!(colors("\x1b]12;#ff0000\x07"), ["#ff0000", ink, "#ff0000"]);
	assert_eq!(
		colors("\x1b]21;cursor_text=#00ff00\x07"),
		["#ff0000", "#00ff00", "#ff0000"],
		"its own text color"
	);
	assert_eq!(
		colors("\x1b]21;cursor_text=\x07"),
		["#ff0000", "#444444", "#ff0000"],
		"text in the cell's background"
	);
	assert_eq!(
		colors("\x1b]21;cursor=\x07"),
		["#555555", "#444444", "#555555"],
		"the cell reversed"
	);
	assert_eq!(colors("\x1b[C"), ["#333333", "#444444", "#333333"], "and a blank one");
	assert_eq!(
		colors("\x1b[?2026h\x1b]12;#ff0000\x07"),
		["#333333", "#444444", "#333333"],
		"held with its update"
	);
	assert_eq!(colors("\x1b[?2026l")[0], "#ff0000");
	assert_eq!(colors("\x1b]112\x07\x1b]21;cursor_text\x07"), [cur, ink, cur], "reset");
}

#[test]
fn the_cursor_stops_blinking_once_idle_until_typing_or_focus() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	doc.set_style(grid.root(), "width:800px;height:600px");
	grid.adopt_cell(&mut doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	inbox.push(b"$ ");
	doc.update(0.0);
	grid.focus(&mut doc);
	term.pump();
	grid.draw(&mut doc, &mut term);
	let tick = |doc: &mut Document, grid: &mut Grid, term: &mut Terminal, now: f64, window| {
		doc.update(now);
		grid.tick(doc, Some(term), window);
	};
	// The first focused tick restarts the blink (focus gained): at 0, as the
	// focus did.
	tick(&mut doc, &mut grid, &mut term, 0.0, true);
	tick(&mut doc, &mut grid, &mut term, BLINK_MS + 10.0, true);
	assert!(doc.has_class(grid.cursor.el, "off"), "it blinks");
	let past = 21.0 * BLINK_MS + 10.0; // an odd phase starting past the timeout
	tick(&mut doc, &mut grid, &mut term, past, true);
	assert!(!doc.has_class(grid.cursor.el, "off"), "idle, it holds on");
	assert!(doc.has_class(grid.root, "caret-idle"));
	assert!(
		doc.next_timer_due()
			.is_none_or(|due| due >= past + 2.0 * BLINK_MS),
		"and wakes nothing"
	);
	grid.type_bytes(&mut doc, &mut term, b"x");
	assert!(!doc.has_class(grid.root, "caret-idle"), "typing wakes it");
	tick(&mut doc, &mut grid, &mut term, past + BLINK_MS + 10.0, true);
	assert!(doc.has_class(grid.cursor.el, "off"), "and it blinks again");
	// Away from the window past the timeout, then back: it blinks from the
	// refocus.
	tick(&mut doc, &mut grid, &mut term, past + 2.0 * BLINK_MS, false);
	let back = past + 30_000.0;
	tick(&mut doc, &mut grid, &mut term, back, true);
	tick(&mut doc, &mut grid, &mut term, back + BLINK_MS + 10.0, true);
	assert!(doc.has_class(grid.cursor.el, "off"), "the window back, it blinks again");
}

#[test]
fn pointer_option_picks_the_cells_cursor_and_links_keep_the_hand() {
	use stencil_ui::css::Keyword;
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	let cursor = |doc: &mut Document, grid: &Grid| {
		doc.update(doc.now);
		let of = |n: NodeId| doc.node(n).style().computed.keyword(P::Cursor);
		let (root, rows) = (of(grid.root), of(grid.drawn.rows_el));
		assert_eq!(root, rows, "the cells take the grid's pointer");
		root
	};
	assert_eq!(cursor(&mut doc, &grid), Some(Keyword::Text), "the I-beam by default");
	let arrow = Options { pointer: Pointer::Arrow, ..Options::default() };
	grid.set_options(&mut doc, arrow);
	assert_eq!(cursor(&mut doc, &grid), Some(Keyword::Default), "the arrow on a mounted grid");
	doc.toggle_class(grid.root, "url", true);
	assert_eq!(cursor(&mut doc, &grid), Some(Keyword::Pointer), "a link shows the hand");
	doc.toggle_class(grid.root, "url", false);
	grid.set_options(&mut doc, Options::default());
	assert_eq!(cursor(&mut doc, &grid), Some(Keyword::Text), "back to the I-beam");
}

#[test]
fn mouse_tracking_shows_the_arrow_until_shift_bypasses_it() {
	use stencil_ui::css::Keyword;
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut grid = Grid::mount(&mut doc, body);
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	let mut cursor = |grid: &mut Grid, term: &Terminal, shift: bool| {
		let mut ev = Event::new(EventKind::PointerMove, grid.root);
		ev.mods.shift = shift;
		grab_hover(&mut doc, grid, term, &ev);
		doc.update(doc.now);
		doc.node(grid.drawn.rows_el)
			.style()
			.computed
			.keyword(P::Cursor)
	};
	assert_eq!(cursor(&mut grid, &term, false), Some(Keyword::Text), "no tracking: I-beam");
	for mode in ["1000", "1002", "1003"] {
		inbox.push(format!("\x1b[?{mode}h").as_bytes());
		term.pump();
		assert_eq!(cursor(&mut grid, &term, false), Some(Keyword::Default), "{mode}: arrow");
		assert_eq!(cursor(&mut grid, &term, true), Some(Keyword::Text), "{mode}: ⇧ selects");
		inbox.push(format!("\x1b[?{mode}l").as_bytes());
		term.pump();
		assert_eq!(cursor(&mut grid, &term, false), Some(Keyword::Text), "{mode} off: I-beam");
	}
}

#[test]
fn dock_wheel_goes_to_a_scrollable_popover_only() {
	use stencil_ui::Tag;
	let mut doc = Document::new();
	let css =
		".pop{height:50px;overflow-y:auto}.i{height:100px}.short{height:200px;overflow-y:auto}";
	assert!(doc.add_sheet("t.css", css).is_empty());
	let body = doc.body();
	let dock = doc.create(Tag::Div);
	doc.add_class(dock, "tv-dock");
	doc.append(body, dock);
	let add = |doc: &mut Document, parent: NodeId, class: &str| {
		let n = doc.create(Tag::Div);
		doc.add_class(n, class);
		doc.append(parent, n);
		n
	};
	let pop = add(&mut doc, dock, "pop");
	let item = add(&mut doc, pop, "i");
	let chip = add(&mut doc, dock, "chip");
	// Scrollable, but with nothing to scroll: the wheel stays the terminal's.
	let short = add(&mut doc, dock, "short");
	let line = add(&mut doc, short, "i");
	let outside = add(&mut doc, body, "i");
	doc.update(0.0);
	assert!(in_dock_scroller(&doc, item));
	assert!(!in_dock_scroller(&doc, chip));
	assert!(!in_dock_scroller(&doc, line));
	assert!(!in_dock_scroller(&doc, outside));
}

#[test]
fn grid_size_fits_whole_cells_inside_the_padding() {
	let m = Metrics { font: 12, w: 7.5, h: 17.0, advance: 7.5 };
	let pad = Vec2::new(14.0, 8.0);
	let (w, h) = (2.0f32.mul_add(pad.x, 7.5 * 80.0 + 3.0), 2.0f32.mul_add(pad.y, 17.0 * 24.0));
	assert_eq!(grid_size(w, h, m, pad), Some((80, 24)));
	assert_eq!(grid_size(0.0, h, m, pad), None);
	assert_eq!(grid_size(10.0, 10.0, m, pad), Some((2, 1)));
	// Less padding fits more.
	assert_eq!(grid_size(w, h, m, Vec2::new(10.0, 4.0)), Some((81, 24)));
}

#[test]
fn committed_words_are_typed_and_only_line_breaks_paste() {
	// An input method's word, CJK text or a dictated sentence is typing,
	// in order with the keys after it.
	assert!(!commits_as_paste("this"));
	assert!(!commits_as_paste("你好"));
	assert!(!commits_as_paste("hello there, world"));
	assert!(!commits_as_paste("\n"), "one key is typed as it is");
	assert!(commits_as_paste("ls\nrm -rf x"));
	assert!(commits_as_paste("a\tb"));
}

/// A program that records the input reaching it.
struct Recorder(Arc<Mutex<Vec<u8>>>);

impl stencil_term::Link for Recorder {
	fn write(&mut self, bytes: &[u8]) {
		self.0.lock().extend_from_slice(bytes);
	}

	fn resize(&mut self, _cols: u16, _rows: u16, _width: u16, _height: u16) {}

	fn paste(&mut self, _text: &str, _flavors: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}
}

#[test]
fn extended_function_keys_reach_the_program() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let screen = stencil_term::Screen::new(80, 24);
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Linux, ..Options::default() });
	});
	let input = handle.get(&doc).unwrap().input();
	let mut key = |code: stencil_ui::Code, mods| {
		let mut ev = Event::new(EventKind::KeyDown, input);
		ev.key = Some(Key::from(code));
		ev.mods = mods;
		keydown(&mut doc, handle.root(), &mut ev);
	};
	let none = Modifiers::default();
	let super_key = Modifiers { secondary: true, ..none };
	key(stencil_ui::Code::F13, none);
	key(stencil_ui::Code::F20, Modifiers { primary: true, ..none });
	key(stencil_ui::Code::F13, super_key);
	assert_eq!(sent.lock().as_slice(), b"\x1b[57376u\x1b[57383;5u");
	term.borrow_mut().screen_mut().feed(b"\x1b[>1u");
	key(stencil_ui::Code::F13, super_key);
	assert!(sent.lock().ends_with(b"\x1b[57376;9u"));
}

fn apple_terminal() -> (Document, Arc<Mutex<Vec<u8>>>) {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let screen = stencil_term::Screen::new(80, 24);
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term);
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Apple, ..Options::default() });
	});
	let input = handle.get(&doc).unwrap().input();
	doc.focus(input);
	(doc, sent)
}

#[test]
fn terminal_leaves_replacement_of_forwarded_text_to_backspace_keys() {
	use stencil_ui::InputEvent;
	let (mut doc, sent) = apple_terminal();
	doc.handle_input(InputEvent::Text("🇧🇨".into()));
	let edit = InputEvent::ReplaceText { suffix: "🇧🇨".into(), text: "X".into() };
	assert!(!doc.handle_input(edit));
	assert_eq!(sent.lock().as_slice(), "🇧🇨".as_bytes());
}

/// A Hangul input method ends its composition on ⌃A, then passes the key on
/// as `moveToBeginningOfParagraph:`: the program gets the syllable, then ^A.
/// A ⌃ chord it keeps (a Japanese input method's ⌃K to katakana) sends
/// nothing.
#[test]
fn a_control_chord_ending_a_composition_reaches_the_program_after_it() {
	use stencil_ui::{EditCommand, InputEvent, Physical};
	let (mut doc, sent) = apple_terminal();
	let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
	let down =
		|key| InputEvent::KeyDown { key, mods: ctrl, repeat: false, physical: Physical::default() };
	let preedit = |text: &str| InputEvent::Preedit { text: text.into(), cursor: None };

	doc.handle_input(preedit("한"));
	assert!(!doc.handle_input(down(Key::Char('a'))), "the input method has it first");
	doc.handle_input(preedit(""));
	doc.handle_input(InputEvent::Text("한".into()));
	assert!(doc.handle_input(InputEvent::Command(EditCommand::MoveLineStart { extend: false })));
	assert_eq!(sent.lock().as_slice(), "한\x01".as_bytes());

	sent.lock().clear();
	doc.handle_input(preedit("か"));
	doc.handle_input(down(Key::Char('k')));
	doc.handle_input(preedit("カ"));
	assert!(sent.lock().is_empty(), "the composition goes on");
}

/// On macOS a key for the program waits for the menu bar: a shortcut the
/// user or the system gave a menu item (⌃⌥⌘↑ for Zoom, 🌐⌃← for tiling)
/// never reaches the program, any other key does, once.
#[test]
fn keys_reach_the_program_only_when_the_menu_bar_leaves_them() {
	use stencil_ui::{InputEvent, Physical};
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"\x1b[>1u");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term);
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Apple, ..Options::default() });
	});
	let input = handle.get(&doc).unwrap().input();
	doc.focus(input);
	let down =
		|key, mods| InputEvent::KeyDown { key, mods, repeat: false, physical: Physical::default() };
	let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
	let all = Modifiers { primary: true, alt: true, ..ctrl };

	for (key, mods, bytes) in [
		(Key::Up, all, "\x1b[1;15A"),
		(Key::Left, ctrl, "\x1b[1;5D"),
		// Keys with a default action in a text field: it must not run.
		(Key::Tab, Modifiers::default(), "\t"),
		(Key::Enter, Modifiers::default(), "\r"),
	] {
		// The menu bar takes it: nothing more comes.
		doc.set_menus_next(true);
		assert!(!doc.handle_input(down(key, mods)), "{key:?} is left to the menu bar");
		assert!(doc.holds_key());
		assert_eq!(doc.focused(), Some(input));
		assert!(sent.lock().is_empty(), "{key:?} waits");

		// It leaves it.
		doc.set_menus_next(true);
		doc.handle_input(down(key, mods));
		assert!(doc.handle_input(InputEvent::KeyUnclaimed));
		assert!(!doc.handle_input(InputEvent::KeyUnclaimed), "{key:?} is sent once");
		assert_eq!(String::from_utf8_lossy(&sent.lock()), bytes);
		sent.lock().clear();

		// Without a menu bar next it goes right away.
		assert!(doc.handle_input(down(key, mods)));
		assert!(!doc.holds_key());
		assert_eq!(String::from_utf8_lossy(&sent.lock()), bytes);
		sent.lock().clear();
	}
	assert!(doc.node(input).input().value().is_empty());

	// ⌘C and the menus' standard chords are never held.
	let cmd = Modifiers { primary: true, ..Modifiers::default() };
	doc.set_menus_next(true);
	doc.handle_input(down(Key::Char('m'), cmd));
	assert!(!doc.holds_key());
}

#[test]
fn shift_arrows_select_at_the_shell_but_reach_raw_programs_unmodified() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07abc");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	doc.update(0.0);
	handle.with_grid(&mut doc, |grid, doc| {
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	let at = handle
		.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, 0, 3, 1).unwrap().center())
		.unwrap();
	let mut click = Event::new(EventKind::PointerDown, root);
	click.button = PointerButton::Primary;
	click.clicks = 1;
	click.x = at.x;
	click.y = at.y;
	pointerdown(&mut doc, root, &mut click);
	pointerup(&mut doc, root, &click);
	assert_eq!(sent.lock().as_slice(), b"\x1b[D\x1b[D");
	sent.lock().clear();
	let input = handle.get(&doc).unwrap().input();
	let mut shift = |key| {
		let mut ev = Event::new(EventKind::KeyDown, input);
		ev.key = Some(key);
		ev.mods.shift = true;
		keydown(&mut doc, handle.root(), &mut ev);
	};
	shift(Key::Left);
	shift(Key::Left);
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("bc"));
	shift(Key::Right);
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("c"));
	assert_eq!(sent.lock().as_slice(), b"\x1b[D\x1b[D\x1b[C");
	term.borrow_mut().screen_mut().feed(b"\r\n\x1b]133;C\x07");
	sent.lock().clear();
	shift(Key::Left);
	shift(Key::Right);
	assert_eq!(sent.lock().as_slice(), b"\x1b[1;2D\x1b[1;2C");
}

/// A finger on the cells types into the grid from the moment it lands: a host
/// asks for its on-screen keyboard as the finger lifts, over what has the keys
/// then.
#[test]
fn a_finger_on_the_cells_leaves_the_keys_with_the_grid() {
	use stencil_ui::{InputEvent, Pointer, PointerType};
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let inbox = stencil_term::Inbox::new();
	let term =
		Rc::new(RefCell::new(Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term);
	doc.set_style(handle.root(), "width:800px;height:600px");
	doc.update(0.0);
	let input = handle.get(&doc).unwrap().input();
	let pointer =
		Pointer { kind: PointerType::Touch, id: 1, pressure: 0.5, primary: true, ..Pointer::MOUSE };
	let (button, mods) = (PointerButton::Primary, Modifiers::default());
	let (x, y) = (400.0, 300.0);
	doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	assert_eq!(doc.focused(), Some(input));
}

#[test]
fn windows_right_click_requests_clipboard_even_when_a_cli_tracks_mouse() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let inbox = stencil_term::Inbox::new();
	let term =
		Rc::new(RefCell::new(Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Windows, ..Options::default() });
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	});
	doc.update(0.0);
	let actions = Rc::new(RefCell::new(Vec::new()));
	let out = actions.clone();
	doc.on_action::<TermAction>(root, move |_, action| {
		out.borrow_mut().push(match action {
			TermAction::RequestPaste => "paste",
			TermAction::Menu(_) => "menu",
			_ => return false,
		});
		true
	});
	let mut ev = Event::new(EventKind::PointerDown, root);
	ev.button = PointerButton::Secondary;
	ev.x = 50.0;
	ev.y = 50.0;
	pointerdown(&mut doc, root, &mut ev);
	term.borrow_mut().screen_mut().feed(b"\x1b[?1000h");
	pointerdown(&mut doc, root, &mut ev);
	ev.mods.shift = true;
	pointerdown(&mut doc, root, &mut ev);
	doc.drain_work();
	assert_eq!(&*actions.borrow(), &["paste", "paste", "menu"]);
}

#[test]
fn windows_right_click_menu_mode_opens_menu_without_pasting_or_reporting() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"hello https://example.com   ");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options {
			keyboard: Keyboard::Windows,
			right_click: RightClick::Menu,
			..Options::default()
		});
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	let actions = Rc::new(RefCell::new(Vec::new()));
	let out = actions.clone();
	doc.on_action::<TermAction>(root, move |_, action| {
		out.borrow_mut().push(action.clone());
		true
	});

	let mut cell = |row, col| {
		handle
			.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, row, col, 1).unwrap().center())
			.unwrap()
	};
	let blank = cell(2, 2);
	let link = cell(0, 8);
	let mut right_click = |at: Vec2, shift: bool| {
		let mut ev = Event::new(EventKind::PointerDown, root);
		ev.button = PointerButton::Secondary;
		ev.mods.shift = shift;
		ev.x = at.x;
		ev.y = at.y;
		pointerdown(&mut doc, root, &mut ev);
		doc.drain_work();
	};

	// Plain right-click on empty cell opens the context menu without pasting.
	right_click(blank, false);
	// Same under mouse reporting (?1000h): menu takes precedence, program sees
	// nothing.
	term.borrow_mut().screen_mut().feed(b"\x1b[?1000h");
	right_click(blank, false);
	// Plain right-click on a URL under ?1000h opens the menu carrying the URL.
	right_click(link, false);
	// Plain right-click with a selection under ?1000h opens the menu with
	// selected=true.
	term.borrow_mut().screen_mut().select_word_range((0, 1));
	right_click(blank, false);
	// Shift+right-click also opens the context menu.
	right_click(blank, true);

	assert!(sent.lock().is_empty(), "mouse reporting must not swallow Windows menu clicks");
	let recorded = actions.borrow();
	assert_eq!(recorded.len(), 5);
	assert!(recorded.iter().all(|a| matches!(a, TermAction::Menu(_))), "{recorded:?}");
	let TermAction::Menu(plain) = &recorded[0] else {
		unreachable!()
	};
	assert!(!plain.selected && plain.link.is_none());
	let TermAction::Menu(reporting) = &recorded[1] else {
		unreachable!()
	};
	assert!(!reporting.selected && reporting.link.is_none());
	let TermAction::Menu(on_link) = &recorded[2] else {
		unreachable!()
	};
	assert_eq!(on_link.link.as_deref(), Some("https://example.com"));
	let TermAction::Menu(with_sel) = &recorded[3] else {
		unreachable!()
	};
	assert!(with_sel.selected);
	let TermAction::Menu(shifted) = &recorded[4] else {
		unreachable!()
	};
	assert!(shifted.selected);
}

#[test]
fn windows_right_click_copy_or_paste_mode_copies_and_clears_a_selection() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"hello https://example.com   ");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options {
			keyboard: Keyboard::Windows,
			right_click: RightClick::CopyOrPaste,
			..Options::default()
		});
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	let actions = Rc::new(RefCell::new(Vec::new()));
	let out = actions.clone();
	doc.on_action::<TermAction>(root, move |_, action| {
		out.borrow_mut().push(action.clone());
		true
	});

	let mut cell = |row, col| {
		handle
			.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, row, col, 1).unwrap().center())
			.unwrap()
	};
	let blank = cell(2, 2);
	let link = cell(0, 8);
	let right_click = |doc: &mut Document, at: Vec2, shift: bool| {
		let mut ev = Event::new(EventKind::PointerDown, root);
		ev.button = PointerButton::Secondary;
		ev.mods.shift = shift;
		ev.x = at.x;
		ev.y = at.y;
		pointerdown(doc, root, &mut ev);
		doc.drain_work();
	};
	let select = || term.borrow_mut().screen_mut().select_word_range((0, 1));
	let selected = || term.borrow().screen().has_selection();

	// The first click copies the selection and clears it, the next pastes.
	select();
	right_click(&mut doc, blank, false);
	assert_eq!(doc.copied(), Some("hello"));
	assert!(!selected());
	assert!(actions.borrow().is_empty(), "a copying click must not paste or open the menu");
	right_click(&mut doc, blank, false);
	assert_eq!(&*actions.borrow(), &[TermAction::RequestPaste]);

	// So does text selected in a surface block: the document's selection,
	// which a press on the cells drops.
	let select_note = |doc: &mut Document, note, text: &str| {
		doc.append_text(note, text);
		doc.update(0.0);
		let r = doc.rect(note).raw();
		let (x, y, button) = (r.x + 4.0, r.y + r.h / 2.0, PointerButton::Primary);
		let (pointer, mods) = (stencil_ui::Pointer::MOUSE, Modifiers::default());
		doc.handle_input(stencil_ui::InputEvent::PointerDown {
			x,
			y,
			button,
			clicks: 2,
			pointer,
			mods,
		});
		doc.handle_input(stencil_ui::InputEvent::PointerUp { x, y, button, pointer, mods });
		assert_eq!(stencil_ui::input::selection_text(doc), text);
		// The selection may have been announced.
		doc.drain_work();
		actions.borrow_mut().clear();
	};
	let note = doc.create(Tag::P);
	doc.append(root, note);
	doc.add_class(note, "tv-block");
	doc.set_style(note, "top:300px;z-index:9;user-select:text");
	select_note(&mut doc, note, "surface");
	right_click(&mut doc, blank, false);
	assert_eq!(doc.copied(), Some("surface"));
	assert_eq!(stencil_ui::input::selection_text(&doc), "");
	assert!(actions.borrow().is_empty(), "nor may this copying click paste");

	// Text selected in another pane is not this terminal's: the click pastes.
	let other = doc.create(Tag::P);
	doc.append(body, other);
	doc.set_style(other, "position:fixed;left:0;top:400px;z-index:9;user-select:text");
	select_note(&mut doc, other, "elsewhere");
	right_click(&mut doc, blank, false);
	assert_eq!(doc.copied(), Some("surface"));
	assert_eq!(&*actions.borrow(), &[TermAction::RequestPaste]);

	// A link without a selection still opens the menu.
	actions.borrow_mut().clear();
	right_click(&mut doc, link, false);
	assert!(matches!(&actions.borrow()[..], [TermAction::Menu(menu)] if menu.link.is_some()));

	// Over a program tracking the mouse, Tern's own selection still copies
	// without the program seeing the click.
	actions.borrow_mut().clear();
	term
		.borrow_mut()
		.screen_mut()
		.feed(b"\x1b[?1000h\x1b[?1006h");
	sent.lock().clear();
	select();
	right_click(&mut doc, blank, false);
	assert!(!selected());
	assert!(actions.borrow().is_empty());
	assert!(sent.lock().is_empty(), "a copying click must not reach the program");
	// Without one the click is the program's, which may hold a selection of
	// its own: pasting would type over it.
	right_click(&mut doc, blank, false);
	assert!(actions.borrow().is_empty(), "a click the program takes must not paste");
	assert_eq!(sent.lock().as_slice(), b"\x1b[<2;3;3M");

	// Shift+right-click opens the menu and keeps the selection.
	actions.borrow_mut().clear();
	select();
	right_click(&mut doc, blank, true);
	assert!(matches!(&actions.borrow()[..], [TermAction::Menu(menu)] if menu.selected));
	assert!(selected());
}

#[test]
fn windows_right_click_paste_mode_opens_menu_on_selection_or_url_without_pasting() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(b"hello https://example.com   ");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options {
			keyboard: Keyboard::Windows,
			right_click: RightClick::Paste,
			..Options::default()
		});
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	let actions = Rc::new(RefCell::new(Vec::new()));
	let out = actions.clone();
	doc.on_action::<TermAction>(root, move |_, action| {
		out.borrow_mut().push(action.clone());
		true
	});

	let mut cell = |row, col| {
		handle
			.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, row, col, 1).unwrap().center())
			.unwrap()
	};
	let blank = cell(2, 2);
	let link = cell(0, 8);
	let mut right_click = |at: Vec2, shift: bool| {
		let mut ev = Event::new(EventKind::PointerDown, root);
		ev.button = PointerButton::Secondary;
		ev.mods.shift = shift;
		ev.x = at.x;
		ev.y = at.y;
		pointerdown(&mut doc, root, &mut ev);
		doc.drain_work();
	};

	// Empty cell with no selection pastes.
	right_click(blank, false);
	// Over a URL opens the menu carrying the URL, never pastes.
	right_click(link, false);
	// With an active selection opens the menu with selected=true, never pastes.
	term.borrow_mut().screen_mut().select_word_range((0, 1));
	right_click(blank, false);
	assert!(sent.lock().is_empty());

	{
		let recorded = actions.borrow();
		assert_eq!(recorded.len(), 3);
		assert_eq!(recorded[0], TermAction::RequestPaste);
		let TermAction::Menu(on_link) = &recorded[1] else {
			panic!("expected menu on URL, got {:?}", recorded[1]);
		};
		assert_eq!(on_link.link.as_deref(), Some("https://example.com"));
		let TermAction::Menu(with_sel) = &recorded[2] else {
			panic!("expected menu with selection, got {:?}", recorded[2]);
		};
		assert!(with_sel.selected);
	}

	// Under ?1000h mouse tracking, Paste mode preserves pass-through on links
	// and selections while Shift+right-click still opens the menu and blank
	// cells without a selection still paste.
	actions.borrow_mut().clear();
	term.borrow_mut().screen_mut().clear_selection();
	term.borrow_mut().screen_mut().feed(b"\x1b[?1000h");

	sent.lock().clear();
	right_click(link, false);
	assert!(actions.borrow().is_empty(), "URL under ?1000h must not paste or open menu");
	assert!(!sent.lock().is_empty(), "URL under ?1000h should forward mouse press");

	sent.lock().clear();
	term.borrow_mut().screen_mut().select_word_range((0, 1));
	right_click(blank, false);
	assert!(actions.borrow().is_empty(), "selection under ?1000h must not paste or open menu");
	assert!(!sent.lock().is_empty(), "selection under ?1000h should forward mouse press");

	sent.lock().clear();
	right_click(blank, true);
	assert!(sent.lock().is_empty(), "Shift+right-click must not send mouse press");
	{
		let recorded = actions.borrow();
		assert_eq!(recorded.len(), 1);
		let TermAction::Menu(shifted) = &recorded[0] else {
			panic!("expected menu on Shift+right-click, got {:?}", recorded[0]);
		};
		assert!(shifted.selected);
	}

	actions.borrow_mut().clear();
	sent.lock().clear();
	term.borrow_mut().screen_mut().clear_selection();
	right_click(blank, false);
	assert!(sent.lock().is_empty(), "blank cell paste under ?1000h must not send mouse press");
	assert_eq!(&*actions.borrow(), &[TermAction::RequestPaste]);
}

/// What a test policy holds back from its program.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holds {
	/// Nothing: input goes.
	Nothing,
	/// Every input (an agent starting).
	All,
	/// A Return (a composer that takes no submission yet).
	Return,
}

/// Typing a host holds waits in the grid, drawn at the cursor (⌫ erasing,
/// Return starting the line over), with all typed after it, and reaches the
/// program in typing order as the host lets each go: a Return after the
/// text before it. Ctrl+C discards held typing; Ctrl+D goes after it.
#[test]
fn held_typing_draws_at_the_cursor_and_reaches_the_program_in_order() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let screen = stencil_term::Screen::new(80, 24);
	let inbox = stencil_term::Inbox::new();
	let term = Terminal::remote(screen, Recorder(Arc::clone(&sent)), &inbox);
	let source: TermSource = Rc::new(RefCell::new(term));
	let handle = GridHandle::mount(&mut doc, body, source);
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Apple, ..Options::default() });
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	});
	let holds = Rc::new(std::cell::Cell::new(Holds::All));
	let holds_hook = Rc::clone(&holds);
	doc.provide(root, TermPolicy {
		holds: Some(Rc::new(move |_, _, input| match holds_hook.get() {
			Holds::Nothing => false,
			Holds::All => true,
			Holds::Return => matches!(input, Sending::Key(TermKey::Enter, ..)),
		})),
		..TermPolicy::default()
	});
	let input = handle.get(&doc).expect("mounted").input();
	doc.focus(input);
	let key = |doc: &mut Document, key: Key, mods: Modifiers| {
		let mut ev = Event::new(EventKind::KeyDown, input);
		ev.key = Some(key);
		ev.mods = mods;
		keydown(doc, root, &mut ev);
	};
	let text = |doc: &mut Document, text: &str| {
		doc.set_input_value(input, text);
		let ev = Event::new(EventKind::Input, input);
		super::typing::input(doc, root, &ev);
	};
	// The row drawn over the cursor's.
	let drawn = |doc: &mut Document| {
		doc.update(0.0);
		handle
			.with(doc, |grid, doc, term| {
				grid.draw(doc, term.expect("term"));
				let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("the cells");
				cells.frame.composed.map_or_default(|at| {
					let runs = cells.frame.rows[at].runs.as_deref().unwrap_or_default();
					runs.iter().map(|r| r.text.as_str()).collect::<String>()
				})
			})
			.expect("connected")
	};
	let none = Modifiers::default();
	text(&mut doc, "fix it");
	key(&mut doc, Key::Backspace, none);
	text(&mut doc, "t!");
	assert_eq!(drawn(&mut doc), "fix it!");
	key(&mut doc, Key::Enter, none);
	text(&mut doc, "and");
	assert_eq!(drawn(&mut doc), "and", "a Return starts the line over");
	assert!(sent.lock().is_empty(), "nothing reached the program");
	// The program draws, its composer takes no Return yet: the text before
	// the Return goes, the Return and all after it wait.
	holds.set(Holds::Return);
	release_ready(&mut doc, root);
	assert_eq!(sent.lock().as_slice(), b"fix it\x7ft!");
	text(&mut doc, " more");
	assert_eq!(sent.lock().as_slice(), b"fix it\x7ft!", "behind the Return");
	holds.set(Holds::Nothing);
	release_ready(&mut doc, root);
	assert_eq!(sent.lock().as_slice(), b"fix it\x7ft!\rand more");
	assert!(!handle.get(&doc).expect("mounted").holds());
	assert_eq!(drawn(&mut doc), "");
	let ctrl = Modifiers { secondary: true, ..none };
	// Ctrl+C discards held typing, as at a prompt.
	holds.set(Holds::All);
	text(&mut doc, "oops");
	key(&mut doc, Key::Char('c'), ctrl);
	assert!(!handle.get(&doc).expect("mounted").holds());
	assert!(sent.lock().ends_with(b"and more"), "nothing more went");
	// Ctrl+D goes at once, after what was held.
	text(&mut doc, "x");
	key(&mut doc, Key::Char('d'), ctrl);
	assert!(sent.lock().ends_with(b"x\x04"));
	assert!(!handle.get(&doc).expect("mounted").holds());
}

/// A pane read inside a flow surface's block: the block's view lays out
/// a column of children (`heights`, as styled), a keyed list as a
/// transcript's view mounts its blocks.
struct Reader {
	ui:       Document,
	handle:   GridHandle,
	key:      SurfaceId,
	column:   NodeId,
	children: Vec<NodeId>,
	heights:  Vec<f32>,
}

impl Reader {
	/// Twenty 100 px children, read from 1000 px down the block: the
	/// top of child 10, as the user scrolled there.
	fn new() -> Self {
		Self::with_output(b"$ tool\r\n\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"flow\"}\x1b\\")
	}

	fn with_output(output: &[u8]) -> Self {
		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut ui = Document::new();
		ui.add_compiled(&SHEET);
		ui.set_viewport(800.0, 600.0, 1.0);
		let body = ui.body();
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		screen.feed(output);
		let anchors = screen.anchors();
		assert_eq!(anchors.len(), 1, "the surface's anchor row");
		let key = anchors[0].1;
		let term = Terminal::remote(screen, Silent, &stencil_term::Inbox::new());
		let handle = GridHandle::mount(&mut ui, body, Rc::new(RefCell::new(term)));
		ui.set_style(handle.root(), "width:800px;height:600px");
		let block = handle
			.with_grid(&mut ui, |grid, ui| grid.block(ui, key))
			.expect("mounted");
		let column = ui.create(stencil_ui::Tag::Div);
		ui.set_style(column, "display:flex;flex-direction:column");
		ui.append(block, column);
		let children = (0..20)
			.map(|_| {
				let el = ui.create(stencil_ui::Tag::Div);
				ui.append(column, el);
				el
			})
			.collect();
		ui.sync_items(column, stencil_ui::ItemSelection::Widget, (0..20).map(|k| (k, 0)), |_, _| {
			100.0
		});
		let mut reader = Self { ui, handle, key, column, children, heights: Vec::new() };
		reader.style(|_| 100.0);
		reader.mount();
		reader.settle();
		assert!(reader.grid().view.pos.follow, "a surface first shown follows its end");
		handle
			.with(&mut reader.ui, |grid, ui, term| {
				let to = grid.block_y(key).expect("the block laid out") + 1000.0;
				grid.scroll_to(ui, term.expect("terminal"), to);
			})
			.expect("mounted");
		reader.settle();
		assert!(!reader.grid().view.pos.follow);
		assert_eq!(reader.read(), 1000.0);
		assert_eq!(reader.held(), 1000.0);
		reader
	}

	/// Styles child `i` `h(i)` px tall.
	fn style(&mut self, h: impl Fn(usize) -> f32) {
		self.heights = (0..self.children.len()).map(h).collect();
		for (&el, px) in self.children.iter().zip(&self.heights) {
			self.ui.set_style(el, format!("height:{px}px;flex:none"));
		}
	}

	/// Reports every child mounted, as the view does after a sync.
	fn mount(&mut self) {
		self.ui.set_mounted_items(self.column, 0, &self.children);
	}

	fn grid(&self) -> &Grid {
		self.handle.get(&self.ui).expect("mounted")
	}

	/// Fit after layout and draw when the host would, including when a
	/// held line moves without changing the block's height.
	fn settle(&mut self) {
		let handle = self.handle;
		for _ in 0..4 {
			self.ui.begin_layout_batch();
			self.ui.update(self.ui.now);
			self.ui.finish_layout(|ui| {
				handle
					.with(ui, |grid, ui, term| {
						let term = term.expect("terminal");
						let fit = grid.fit(ui, term);
						if let Some(resize) = fit.resize {
							resize.apply(term);
						}
						if fit.draw || !grid.laid_out(ui) {
							grid.draw(ui, term);
						}
					})
					.expect("mounted");
			});
			if self.grid().laid_out(&self.ui) {
				return;
			}
		}
		panic!("the grid never laid out");
	}

	/// How far down the block the view's top is (px).
	fn read(&self) -> f32 {
		self.grid().block_view(self.key).expect("the block shown").0
	}

	/// The line the reading position is held on, in the block (px).
	fn held(&self) -> f32 {
		let hold = self.grid().view.spot.expect("held in the block");
		self.ui.scroll_anchor(hold.el).expect("the engine holds it")
	}
}

#[test]
fn an_inline_transcript_scrolls_even_when_the_console_tracks_the_mouse() {
	let mut r = Reader::with_output(b"\x1b[?9001h\x1b[?1003;1006h\x1b_tsp;o;{\"id\":\"s1\"}\x1b\\");
	for (dy, expected) in [(-120.0, 880.0), (120.0, 1000.0)] {
		r.handle
			.with(&mut r.ui, |grid, ui, term| {
				let term = term.expect("terminal");
				assert!(term.screen().mouse_reporting());
				grid.options.smooth_scroll = false;
				let ev = Event::new(EventKind::Wheel, grid.root());
				wheel::scroll_by(ui, grid, term, &ev, dy, false);
			})
			.expect("mounted");
		r.settle();
		assert_eq!(r.read(), expected);
	}
}

#[test]
fn a_block_shrinking_for_a_moment_clamps_the_view_and_gives_back_the_content_read() {
	let mut r = Reader::new();
	// The children below the one read collapse: the content ends above
	// where the view was read.
	r.style(|i| if i > 10 { 10.0 } else { 100.0 });
	r.settle();
	let max = r.grid().view.layout.max_scroll(r.grid().view.view_h);
	assert_eq!(r.grid().view.scroll, max, "clamped to the content's end");
	assert!(r.read() < 1000.0);
	assert!(!r.grid().view.pos.follow, "a clamp is no reason to follow the end");
	assert_eq!(r.held(), 1000.0, "the hold stays on what was read");
	r.settle();
	assert_eq!(r.held(), 1000.0);
	assert!(!r.grid().view.pos.follow);
	// The children grow back: on the content read, not at the end the
	// view was clamped to.
	r.style(|_| 100.0);
	r.settle();
	assert_eq!(r.read(), 1000.0);
	assert!(!r.grid().view.pos.follow);
	assert_eq!(r.held(), 1000.0);
}

#[test]
fn wake_without_matching_items_keeps_the_distance_from_the_end() {
	let mut r = Reader::with_output(b"\x1b_tsp;o;{\"id\":\"cold\",\"chat\":true}\x1b\\");
	r.handle
		.with(&mut r.ui, |grid, ui, term| {
			let term = term.unwrap();
			assert!(term.screen_mut().hibernate_live_surfaces());
			grid.draw(ui, term);
		})
		.unwrap();
	r.settle();
	let gap = r.grid().tail() - r.grid().view.scroll;
	let cold = r.key;
	r.key = r
		.handle
		.with(&mut r.ui, |grid, ui, term| {
			let term = term.unwrap();
			term
				.screen_mut()
				.feed(b"\x1b_tsp;o;{\"id\":\"live\",\"chat\":true}\x1b\\");
			let (_, key) = term.screen().owning_anchor().unwrap();
			assert_ne!(key, cold);
			grid.drop_block(ui, cold);
			let block = grid.block(ui, key);
			let child = ui.create(Tag::Div);
			ui.append(block, child);
			ui.set_style(child, "height:2300px");
			// The first draw sees a new block with no measured height.
			grid.draw(ui, term);
			key
		})
		.unwrap();
	r.settle();
	assert_eq!(r.read(), 1300.0);
	assert_eq!(r.grid().tail() - r.grid().view.scroll, gap);
	assert!(!r.grid().follows());
}

#[test]
fn the_reading_position_holds_through_content_settling_and_children_remounting() {
	let mut r = Reader::new();
	// A child above settles taller: the view stays on child 10.
	r.style(|i| if i == 5 { 300.0 } else { 100.0 });
	for _ in 0..3 {
		r.settle();
		assert_eq!(r.read(), 1200.0, "on child 10, moved down with it");
	}
	// The view remounts child 10 (a new element) while child 4 settles
	// shorter: still on child 10.
	let read = r.children[10];
	let remounted = r.ui.create(stencil_ui::Tag::Div);
	r.ui
		.insert_before(r.column, remounted, Some(r.children[11]));
	r.ui.remove(read);
	r.children[10] = remounted;
	r.style(|i| match i {
		4 => 50.0,
		5 => 300.0,
		_ => 100.0,
	});
	r.mount();
	r.settle();
	assert_eq!(r.read(), 1150.0);
	assert!(!r.grid().view.pos.follow);
}

#[test]
fn another_document_in_the_block_starts_at_its_end() {
	let mut r = Reader::new();
	// The view shows another list in its place: every child it held
	// went.
	r.ui.sync_items(
		r.column,
		stencil_ui::ItemSelection::Widget,
		(100..120).map(|k| (k, 0)),
		|_, _| 100.0,
	);
	for el in std::mem::take(&mut r.children) {
		r.ui.remove(el);
	}
	r.children = (0..20)
		.map(|_| {
			let el = r.ui.create(stencil_ui::Tag::Div);
			r.ui.append(r.column, el);
			el
		})
		.collect();
	r.style(|_| 100.0);
	r.mount();
	r.settle();
	assert!(r.grid().view.pos.follow, "tail-locked, as a document first shown");
}

#[test]
fn a_scaled_grid_maps_the_pointer_to_the_cell_it_shows() {
	use stencil_ui::css::Keyword;
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut ui = Document::new();
	ui.add_compiled(&SHEET);
	ui.set_viewport(800.0, 600.0, 1.0);
	let body = ui.body();
	// A host that shows its grid at half size, as a zoomed-out canvas does.
	let host = ui.create(Tag::Div);
	ui.append(body, host);
	ui.set_style(
		host,
		InlineStyle::new()
			.with(P::Position, Keyword::Absolute)
			.with(P::Left, 40.0)
			.with(P::Top, 20.0)
			.with(P::Width, 640.0)
			.with(P::Height, 400.0)
			.with(P::Transform, Transform::scale(0.5)),
	);
	let mut grid = Grid::mount(&mut ui, host);
	let inbox = stencil_term::Inbox::new();
	let term = Terminal::remote(stencil_term::Screen::new(80, 24), Silent, &inbox);
	// The cell as a fit measures it.
	let m = Metrics { font: grid.sizing.font, w: 8.0, h: 16.0, advance: 8.0 };
	grid.sizing.metrics = Some(m);
	ui.update_painted::<Cells, _>(grid.drawn.rows_el, |cells| cells.frame.metrics = Some(m));
	let origin = ui.rect(grid.drawn.rows_el).raw();
	// The middle of cell (3, 10) where it shows: half its laid-out offset.
	let at = Vec2::new(origin.x + 10.5 * m.w * 0.5, origin.y + 3.5 * m.h * 0.5);
	let cell = grid
		.cell_at(&mut ui, &term, at.x, at.y)
		.map(|(cell, _)| cell);
	assert_eq!(cell, Some((3, 10)));
	let shown = grid.cell_rect(&mut ui, 3, 10, 1).expect("a measured cell");
	assert!((shown.center() - at).length() < 0.01, "the cell shows under the pointer: {shown:?}");
	assert!((shown.w - m.w * 0.5).abs() < 0.01, "at half its width: {shown:?}");
	// A completion belongs to this grid, but paints beyond its clipped pane,
	// at the projected cell rather than its unscaled layout coordinates.
	use stencil_ui::top_layer::{Anchor, AnchorPlacement, InputTrap, LayerTier};
	let (source, rect) = grid.cell_anchor(&ui, 3, 10, 1).unwrap();
	let pop = ui.create(Tag::Div);
	ui.append(host, pop);
	ui.set_style(pop, "width:40px;height:20px");
	ui.show_top_layer(pop, LayerTier::Popover, InputTrap::None);
	ui.set_layer_anchor(
		pop,
		Some(AnchorPlacement {
			anchor: Anchor::Local { node: source, rect, offset: Vec2::ZERO },
			prefer: stencil_ui::placement::Side::Below,
			gap:    4.0,
			margin: 0.0,
		}),
	);
	ui.update(1.0);
	let box_ = ui.rect_now(pop).raw();
	assert!((box_.x - shown.x).abs() < 1.0 && (box_.y - shown.bottom() - 4.0).abs() < 1.0);
	assert_eq!(ui.hit_test(box_.center().x, box_.center().y), Some(pop));
}

/// Mode 1016 offsets divided by the cell size programs are told name the cell
/// mode 1006 reports, however far the drawn cell is from whole device pixels.
#[test]
fn pixel_mouse_reports_land_in_the_cell_programs_are_told() {
	const COLS: u16 = 382;
	const ROWS: u16 = 24;
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let cell = stencil_term::CellSize::new(16, 33);
	let m = Metrics { font: 13, w: 7.8, h: 16.6, advance: 7.8 };
	// The alternate screen shows whole rows; the main one, scrolled by pixels
	// over its history, starts inside one.
	for setup in ["\x1b[?1049h".to_owned(), "line\r\n".repeat(100)] {
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		doc.set_viewport(3008.0, 720.0, 2.0);
		let body = doc.body();
		let sent = Arc::new(Mutex::new(Vec::new()));
		let mut screen = stencil_term::Screen::new(COLS, ROWS);
		screen.set_cell_size(cell);
		screen.feed(setup.as_bytes());
		screen.feed(b"\x1b[?1000h");
		let inbox = stencil_term::Inbox::new();
		let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
		let handle = GridHandle::mount(&mut doc, body, term.clone());
		let root = handle.root();
		doc.set_style(root, "width:3008px;height:420px");
		doc.update(0.0);
		handle.with_grid(&mut doc, |grid, doc| {
			grid.adopt_cell(doc, Cell(m));
			grid.draw(doc, &mut term.borrow_mut());
		});
		doc.update(0.0);
		let origin = handle
			.with_grid(&mut doc, |grid, doc| doc.rect_now(grid.drawn.rows_el).raw())
			.unwrap();
		// The numbers of the press reported at `at` under `mode`.
		let mut press = |mode: &str, at: Vec2| -> (u32, u32) {
			term
				.borrow_mut()
				.screen_mut()
				.feed(format!("\x1b[?{mode}h").as_bytes());
			sent.lock().clear();
			let mut ev = Event::new(EventKind::PointerDown, root);
			ev.button = PointerButton::Primary;
			ev.clicks = 1;
			(ev.x, ev.y) = (at.x, at.y);
			pointerdown(&mut doc, root, &mut ev);
			let report = String::from_utf8(sent.lock().clone()).unwrap();
			pointerup(&mut doc, root, &ev);
			let (x, y) = report
				.strip_circumfix("\x1b[<0;", "M")
				.and_then(|r| r.split_once(';'))
				.unwrap_or_else(|| panic!("a press under {mode}: {report:?}"));
			(x.parse().unwrap(), y.parse().unwrap())
		};
		// Inside cells near both their edges, then past the last column and row.
		let points = [0u16, 47, 107, 160, 285, 350, 381]
			.into_iter()
			.flat_map(|col| [0.05, 0.5, 0.95].map(|into| (f32::from(col) + into) * m.w))
			.zip([3.0, 60.0, 130.0, 251.0, 333.0, 390.0].into_iter().cycle())
			.chain([(3000.0, 200.0), (100.0, 600.0)]);
		for (x, y) in points {
			let at = Vec2::new(origin.x + x, origin.y + y);
			let (col, row) = press("1006", at);
			let (px, py) = press("1016", at);
			assert_eq!(
				(px / cell.width + 1, py / cell.height + 1),
				(col, row),
				"({px}, {py}) for a press at {x}, {y}"
			);
		}
	}
}

#[test]
fn drawing_while_unboxed_keeps_dock_styles_and_reading_hold_until_laid_out() {
	let mut r = Reader::new();
	let handle = r.handle;
	let dock = r.grid().dock();
	let head = r.ui.create(Tag::Div);
	r.ui.set_style(head, "height:40px;flex:none");
	let floor = r.ui.create(Tag::Div);
	r.ui.set_style(floor, "height:80px;flex:none");
	r.ui.append(dock, head);
	r.ui.append(dock, floor);
	handle
		.with_grid(&mut r.ui, |grid, _| {
			grid.set_underlap(Some(24.0));
			grid.set_floor(Some(floor));
		})
		.expect("mounted");
	r.settle();
	r.ui.now += 500.0;
	handle
		.with(&mut r.ui, |grid, ui, term| {
			grid.tick(ui, term, true);
		})
		.expect("mounted");
	let docked_before = r.grid().dock.docked.expect("docked");
	assert!(docked_before.floor >= 39.5, "dock floor measured: {docked_before:?}");
	assert!(!r.grid().dock.rise.live, "scroll-edge rise settled before hiding");

	// Hide the pane (as a hidden tab's `.off` does) so `layout().has_box`
	// clears.
	r.ui
		.set_style(handle.root(), "display:none;width:800px;height:600px");
	r.ui.update(r.ui.now + 16.0);
	assert!(!r.ui.node(handle.root()).layout().has_box);

	// Returning tab removes `display:none` and draws before layout runs.
	r.ui.set_style(handle.root(), "width:800px;height:600px");
	handle
		.with(&mut r.ui, |grid, ui, term| {
			grid.draw(ui, term.expect("terminal"));
		})
		.expect("mounted");
	assert_eq!(
		r.grid().dock.docked,
		Some(docked_before),
		"unboxed pre-layout draw must not clobber dock geometry"
	);
	assert!(!r.grid().dock.rise.live, "unboxed pre-layout draw must not restart rise");
	assert!(!r.grid().view.pos.follow, "unboxed pre-layout draw must keep reading hold");
	assert!(!r.grid().laid_out(&r.ui), "unboxed draw must stay stale until laid out");

	// Post-layout settle restores the exact geometry and reading position.
	r.settle();
	assert!(r.grid().laid_out(&r.ui));
	assert_eq!(r.grid().dock.docked, Some(docked_before));
	assert!(!r.grid().view.pos.follow);
	assert_eq!(r.held(), 1000.0);
}

#[test]
fn conpty_multi_row_block_spans_scrollback_and_keeps_tail_visible() {
	use stencil_term::{Invocation, Lens, LensValue, Lenses, OutputLine, SurfaceEnv};

	struct KeepLens;
	impl Lens for KeepLens {
		fn id(&self) -> &'static str {
			"test.keep"
		}

		fn keeps(&self) -> bool {
			true
		}

		fn line(&mut self, _: &OutputLine) {}

		fn finish(&mut self, _: i32) {}

		fn view(&mut self) -> Option<LensValue> {
			None
		}
	}

	struct KeepLenses;
	impl Lenses for KeepLenses {
		fn open(&self, _: &Invocation<'_>) -> Option<Box<dyn Lens>> {
			Some(Box::new(KeepLens))
		}
	}

	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut ui = Document::new();
	ui.add_compiled(&SHEET);
	ui.set_viewport(800.0, 600.0, 1.0);
	let body = ui.body();

	let config = stencil_term::Config {
		scrollback_lines: 200,
		surfaces: true,
		lenses: Some(Arc::new(KeepLenses)),
		..stencil_term::Config::default()
	};
	let mut screen = stencil_term::Screen::with_config(80, 24, config);
	screen.set_surface_env(SurfaceEnv { enabled: true, lenses: true, ..SurfaceEnv::default() });
	screen.feed(b"\x1b[?9001hTOP_PROMPT\r\n");
	screen.feed(b"\x1b]133;C;cmdline=ls\x07");
	for i in 0..50 {
		screen.feed(format!("line-{i:02}\r\n").as_bytes());
	}
	screen.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ hit_here");

	let anchors = screen.anchors();
	assert_eq!(anchors.len(), 1, "expected single ConPTY lens anchor");
	let (anchor_row, key) = anchors[0];
	let covered = screen
		.surfaces()
		.get(key)
		.expect("surface present")
		.covered_rows();
	assert!(covered >= 50, "expected >= 50 covered rows, got {covered}");
	let bottom_row = screen.cursor_cell_range().0;
	assert!(bottom_row - anchor_row > 24, "block must span more than one 24-row viewport");

	let term = Rc::new(RefCell::new(Terminal::remote(screen, Silent, &stencil_term::Inbox::new())));
	let handle = GridHandle::mount(&mut ui, body, term.clone());
	ui.set_style(handle.root(), "width:800px;height:600px");
	let child = handle
		.with_grid(&mut ui, |grid, ui| {
			grid.adopt_cell(ui, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
			let block = grid.block(ui, key);
			let child = ui.create(Tag::Div);
			ui.set_style(child, "height:60px;flex:none");
			ui.append(block, child);
			child
		})
		.expect("mounted");

	let settle_layout = |ui: &mut Document| {
		for _ in 0..4 {
			ui.begin_layout_batch();
			ui.update(ui.now);
			ui.finish_layout(|ui| {
				handle
					.with(ui, |grid, ui, term| {
						let term = term.expect("terminal");
						let fit = grid.fit(ui, term);
						if fit.draw || !grid.laid_out(ui) {
							grid.draw(ui, term);
						}
					})
					.expect("mounted");
			});
			if handle.get(ui).is_some_and(|g| g.laid_out(ui)) {
				return;
			}
		}
		panic!("grid never settled");
	};

	settle_layout(&mut ui);
	handle
		.with(&mut ui, |grid, ui, term| {
			let to = grid.view.layout.top(anchor_row - 1);
			grid.scroll_to(ui, term.expect("terminal"), to);
		})
		.expect("mounted");
	settle_layout(&mut ui);

	// 1) Visible drawn.ranges includes TOP_PROMPT, the block anchor, and the
	//    bottom prompt,
	// skipping every covered trailing row in (anchor_row + 1)..bottom_row.
	// 2) The bottom prompt renders at its slot and carries the cursor caret.
	// 3) Search hit highlight, hit_rect, and pointer range_at all resolve to
	//    bottom_row.
	let (hit_center, slot) = handle
		.with(&mut ui, |grid, ui, term| {
			let term = term.expect("terminal");
			assert!(grid.drawn.ranges.contains(&(anchor_row - 1)));
			assert!(grid.drawn.ranges.contains(&anchor_row));
			assert!(grid.drawn.ranges.contains(&bottom_row));
			for hidden in (anchor_row + 1)..bottom_row {
				assert!(
					!grid.drawn.ranges.contains(&hidden),
					"covered trailing row {hidden} must not be drawn"
				);
			}

			let slot = grid
				.slot_of(bottom_row)
				.expect("bottom_row mapped to a slot");
			{
				let cells = ui
					.painted::<Cells>(grid.drawn.rows_el)
					.expect("painted cells");
				let row_text: String = cells.frame.rows[usize::from(slot)]
					.runs
					.as_deref()
					.expect("slot runs")
					.iter()
					.map(|run| run.text.as_str())
					.collect();
				assert!(row_text.contains("$ hit_here"), "unexpected slot text: {row_text:?}");
			}
			assert_eq!(
				grid
					.cursor
					.caret
					.as_ref()
					.and_then(|c| c.at)
					.map(|(r, _)| r),
				Some(slot),
				"cursor caret must sit on bottom_row slot"
			);

			grid.set_hit(ui, term, Some((bottom_row, 2, 8)));
			let cells = ui
				.painted::<Cells>(grid.drawn.rows_el)
				.expect("painted cells");
			assert_eq!(cells.frame.hit, Some((slot, 2, 8)));
			drop(cells);

			let rect = grid.hit_rect(ui).expect("hit_rect present");
			let center = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
			let ((hit_row, hit_col), _) = grid
				.range_at(ui, term, center.0, center.1)
				.expect("range_at hits bottom_row");
			assert_eq!(hit_row, bottom_row);
			assert!((2..10).contains(&hit_col), "expected col inside 'hit_here', got {hit_col}");
			(center, slot)
		})
		.expect("mounted");

	// Re-verify hit_center from outside and range selection on bottom_row.
	let _ = (hit_center, slot);
	term
		.borrow_mut()
		.screen_mut()
		.select_range((bottom_row, 2), (bottom_row, 9));
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("hit_here"));

	// 5) Expand the block taller than the viewport so scroll > 0 is valid, then
	//    scroll
	// into the middle of the multi-row block and confirm it settles past covered
	// trailing rows without falling into any hidden row or snapping back.
	ui.set_style(child, "height:620px;flex:none");
	settle_layout(&mut ui);
	handle
		.with(&mut ui, |grid, ui, term| {
			let term = term.expect("terminal");
			let mid = grid.tail() - 5.0;
			assert!(mid > grid.view.layout.top(anchor_row));
			grid.scroll_to(ui, term, mid);
			grid.draw(ui, term);
			assert!(!grid.view.pos.follow);
			assert_eq!(grid.view.layout.at(grid.view.scroll).0, anchor_row);
			assert_eq!(term.screen().display_offset(), 0);
			assert_eq!(grid.view.pos.lead, anchor_row);
			assert!(grid.drawn.ranges.contains(&anchor_row));
			assert!(grid.drawn.ranges.contains(&bottom_row));
			for hidden in (anchor_row + 1)..bottom_row {
				assert!(!grid.drawn.ranges.contains(&hidden));
			}
		})
		.expect("mounted");
}

/// Two dark rows of 13 px text, drawn as a program prints on the second.
struct Strip {
	doc:   Document,
	grid:  Grid,
	inbox: stencil_term::Inbox,
	term:  Terminal,
	gfx:   (gfx::Gpu, gfx::Renderer),
}

impl Strip {
	const CELL: Metrics = Metrics { font: 13, w: 7.8, h: 20.0, advance: 7.8 };
	const COLS: u16 = 12;
	/// The blank (px) around the rows.
	const PAD: f32 = 10.0;

	/// On a display of `scale` device pixels per px; `None` without a GPU to
	/// draw on.
	fn new(scale: f32) -> Option<Self> {
		let gpu = gfx::Gpu::new().ok()?;
		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		let pad = Self::PAD;
		let w = f32::from(Self::COLS) * Self::CELL.w + 2.0 * pad;
		let h = 2.0 * Self::CELL.h + 2.0 * pad;
		doc.set_viewport(w, h, scale);
		let body = doc.body();
		let mut grid = Grid::mount(&mut doc, body);
		let style = format!(
			"color-scheme:dark;position:absolute;inset:0;--tv-px:{pad}px;--tv-py:{pad}px;width:{w}px;\
			 height:{h}px"
		);
		doc.set_style(grid.root(), &style);
		grid.adopt_cell(&mut doc, Cell(Self::CELL));
		doc.update(0.0);
		grid.focus(&mut doc);
		let inbox = stencil_term::Inbox::new();
		let term = Terminal::remote(stencil_term::Screen::new(Self::COLS, 2), Silent, &inbox);
		let renderer = gfx::Renderer::new(&gpu);
		Some(Self { doc, grid, inbox, term, gfx: (gpu, renderer) })
	}

	/// The program prints `output`.
	fn feed(&mut self, output: &str) {
		self.inbox.push(output.as_bytes());
		self.term.pump();
	}

	/// The program starts over with `text` alone, the cursor hidden; the
	/// columns it takes.
	fn print(&mut self, text: &str) -> u16 {
		self.feed(&format!("\x1bc\n{text}"));
		let cols = self.term.screen().cursor().expect("a cursor").1;
		assert!(cols > 1, "{text:?} takes several cells");
		self.feed("\x1b[?25l");
		cols
	}

	/// An input method composes `text` at the cursor.
	fn compose(&mut self, text: &str) {
		let preedit = stencil_ui::InputEvent::Preedit { text: text.to_owned(), cursor: None };
		self.doc.handle_input(preedit);
	}

	/// The find's current match is what the second row shows in `cols`, none
	/// of it when that is empty.
	fn find(&mut self, cols: std::ops::Range<u16>) {
		let screen = self.term.screen_mut();
		screen.set_marker(None);
		let runs = screen.runs(1);
		let text: String = cols.clone().map(|col| cell_text(&runs, col).0).collect();
		let marker = (!cols.is_empty()).then(|| stencil_term::Marker::text(&text, 1));
		screen.set_marker(marker.and_then(Result::ok));
		let hit = (!cols.is_empty()).then_some((1, cols.start, cols.end - cols.start));
		self.grid.set_hit(&mut self.doc, &mut self.term, hit);
	}

	/// Where the second row shows ink (light) and where paper (dark), by
	/// device pixel; `None` between the two. In the cells `inverse` it is the
	/// other way round, and `None` along their edges.
	fn shapes(&mut self, inverse: std::ops::Range<u16>) -> Vec<Option<bool>> {
		self.row_shapes(1.0, inverse)
	}

	/// The drawn column logical column `col` of painted row `row` is at.
	fn shown(&self, row: usize, col: u16) -> u16 {
		let cells = self
			.doc
			.painted::<Cells>(self.grid.drawn.rows_el)
			.expect("cells");
		cells.frame.rows[row].shown(col)
	}

	/// The drawn column spans logical `cols` from `col` cover on row `row`.
	fn spans(&self, row: usize, col: u16, cols: u16) -> Vec<(u16, u16)> {
		let cells = self
			.doc
			.painted::<Cells>(self.grid.drawn.rows_el)
			.expect("cells");
		cells.frame.rows[row].spans(col, cols)
	}

	/// The drawn column of each pixel in [`Strip::shapes`], row-major.
	fn shape_columns(&self) -> Vec<u16> {
		let scale = self.doc.scale;
		let edge = |col: u16| (Self::PAD + f32::from(col) * Self::CELL.w) * scale;
		let below = |rows: f32| ((Self::PAD + rows * Self::CELL.h) * scale) as u32;
		let (left, right) = (edge(0) as u32, edge(Self::COLS) as u32);
		let (top, bottom) = (below(1.0), below(2.0));
		let mut columns = Vec::new();
		for _ in top + 4..bottom - 4 {
			for x in left..right {
				let at = x as f32 + 0.5;
				let col = (at - edge(0)) / (Self::CELL.w * scale);
				let col = u16::try_from(col.floor().max(0.0) as u32)
					.unwrap_or(Self::COLS - 1)
					.min(Self::COLS - 1);
				columns.push(col);
			}
		}
		columns
	}

	fn row_shapes(&mut self, row: f32, inverse: std::ops::Range<u16>) -> Vec<Option<bool>> {
		self.grid.draw(&mut self.doc, &mut self.term);
		self.doc.update(0.0);
		self.grid.tick(&mut self.doc, Some(&mut self.term), true);
		self.doc.update(0.0);
		let (gpu, renderer) = &mut self.gfx;
		let scene = self.doc.scene(gpu, renderer).clone();
		let scale = self.doc.scale;
		let edge = |col: u16| (Self::PAD + f32::from(col) * Self::CELL.w) * scale;
		let (start, end) = (edge(inverse.start), edge(inverse.end));
		let below = |rows: f32| ((Self::PAD + rows * Self::CELL.h) * scale) as u32;
		let (left, right) = (edge(0) as u32, edge(Self::COLS) as u32);
		let (top, bottom) = (below(row), below(row + 1.0));
		let fonts = &mut self.doc.fonts;
		let black = stencil_ui::color::Rgba::BLACK;
		let image = renderer.render_to_image(gpu, &scene, fonts, right, bottom, scale, black);
		let mut out = Vec::new();
		// At its top and bottom are the corners of what lies over the cells.
		for y in top + 4..bottom - 4 {
			for x in left..right {
				let shade = image.pixel(x, y).0[1];
				let at = x as f32 + 0.5;
				let clear = (at - start).abs() > 1.0 && (at - end).abs() > 1.0;
				let ink = (clear && !(80..160).contains(&shade)).then_some(shade >= 160);
				out.push(ink.map(|ink| ink != (start..end).contains(&at)));
			}
		}
		out
	}
}

/// Whether ink of one is paper of the other anywhere.
fn differ(a: &[Option<bool>], b: &[Option<bool>]) -> bool {
	a.iter()
		.zip(b)
		.any(|(a, b)| a.is_some_and(|a| b.is_some_and(|b| a != b)))
}

const WORDS: [&str; 6] = ["नमस्ते", "ಕನ್ನಡ", "বাংলা", "தமிழ்", "తెలుగు", "മലയാളം"];

#[test]
fn a_word_whose_letters_join_draws_alike_however_it_is_split() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	for word in WORDS {
		let cols = strip.print(word);
		let plain = strip.shapes(0..0);
		assert!(plain.contains(&Some(true)), "{word}: drawn");
		// Every letter in a color of its own, barely apart.
		strip.print(word);
		strip.feed("\r");
		for (blue, c) in (200..).zip(word.chars()) {
			strip.feed(&format!("\x1b[38;2;230;230;{blue}m{c}"));
		}
		assert!(!differ(&plain, &strip.shapes(0..0)), "{word}: colored");
		// A selection dragged across it.
		for to in 0..cols {
			strip.print(word);
			strip.term.screen_mut().select((1, 0), (1, to));
			assert!(!differ(&plain, &strip.shapes(0..0)), "{word}: selected to {to}");
		}
	}
}

#[test]
fn letters_a_program_gives_two_columns_each_stay_apart() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	strip.print("क म");
	let apart = strip.shapes(0..0);
	strip.print("\x1b]66;w=2;क\x07\x1b]66;w=2;म\x07");
	assert!(!differ(&apart, &strip.shapes(0..0)));
}

#[test]
fn osc66_scaled_text_draws_into_lower_row_and_survives_top_scroll() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	// `s=2` glyphs and background reach row 1; fractional `n=1/d=2` stays in row
	// 0 at `v=0`, moves to row 1 at `v=1`.
	strip.feed("\x1bc\x1b[?25l\x1b]66;s=2;Big\x07");
	assert!(strip.shapes(0..0).contains(&Some(true)), "2x glyphs reach row 1");
	strip.feed("\x1bc\x1b[?25l\x1b[7m\x1b]66;s=2; \x07");
	assert!(strip.shapes(0..0).contains(&Some(true)), "2x background reaches row 1");
	strip.feed("\x1bc\x1b[?25l\x1b]66;s=2:n=1:d=2:v=0;A\x07");
	assert!(!strip.shapes(0..0).contains(&Some(true)), "top-aligned 1/2 stays in row 0");
	strip.feed("\x1bc\x1b[?25l\x1b]66;s=2:n=1:d=2:v=1;A\x07");
	assert!(strip.shapes(0..0).contains(&Some(true)), "bottom-aligned 1/2 reaches row 1");
	// A cursor over the origin cannot add a second A above the real one
	// or repaint the real one in the cursor's ink below its box.
	let top = strip.row_shapes(0.0, 0..0);
	let bottom = strip.shapes(0..0);
	strip.feed("\r\x1b[?25h");
	assert!(!differ(&top, &strip.row_shapes(0.0, 0..1)));
	strip.feed("\x1b[?25l\x1b[>1;2:1:1 q");
	assert!(!differ(&bottom, &strip.shapes(0..0)));
	// A prompt bar gap on row 2 of a 3-row screen pushes the tail down by one
	// row (`top[0] = -m.h`), so row 0's origin scrolls above the viewport and
	// `Grid::shows` clears it while row 1 becomes the first visible row.
	strip.term = Terminal::remote(stencil_term::Screen::new(Strip::COLS, 3), Silent, &strip.inbox);
	let bar = r#"{"v":1,"left":[{"k":"dir","t":[{"t":"~","s":"anchor"}]}]}"#;
	let prompt = format!("\x1b_npp;p;{bar}\x1b\\\x1b]133;A\x07$ \x1b]133;B\x07");
	for (label, head) in [
		("scrolled 2x glyphs", "\x1b]66;s=2;Big\x07"),
		("scrolled 2x background", "\x1b[7m\x1b]66;s=2; \x07\x1b[0m"),
	] {
		strip.feed(&format!("\x1bc\x1b[?25l{head}\r\n\r\n{prompt}"));
		assert!(strip.row_shapes(0.0, 0..0).contains(&Some(true)), "{label} stay visible");
		strip
			.grid
			.set_hit(&mut strip.doc, &mut strip.term, Some((0, 0, 2)));
		let cells = strip
			.doc
			.painted::<Cells>(strip.grid.drawn.rows_el)
			.unwrap();
		assert!(cells.frame.tops[0] <= -Strip::CELL.h + 0.5, "{label}: row 0 is offscreen");
		assert!(
			cells.frame.rows[0]
				.runs
				.as_deref()
				.is_none_or(<[_]>::is_empty),
			"{label}: origin slot was cleared"
		);
		assert!(
			cells.frame.hit.is_some_and(|(slot, ..)| slot >= 3),
			"{label}: hit maps to carried row"
		);
		drop(cells);
		let rect = strip.grid.hit_rect(&strip.doc).expect("carried match");
		assert_eq!(rect.h, 2.0 * Strip::CELL.h);
	}
}

#[test]
fn a_covering_cursor_shows_the_ink_of_the_word_under_it() {
	// The row starts on a whole device pixel at one scale, on half of one at
	// the other.
	for scale in [2.0, 1.25] {
		let Some(mut strip) = Strip::new(scale) else {
			return;
		};
		for word in WORDS {
			let cols = strip.print(word);
			let plain = strip.shapes(0..0);
			// On each of its cells and on the blank after it.
			for col in 0..=cols {
				let at = col + 1;
				let own = format!("\x1b[{at}G\x1b[?25h");
				let extra = format!("\x1b[>1;2:2:{at} q");
				for cursor in [own, extra] {
					strip.print(word);
					strip.feed(&cursor);
					let shapes = strip.shapes(col..at);
					assert!(!differ(&plain, &shapes), "{word} at {scale}: {cursor:?}");
				}
			}
			// On the blank after it as an input method composes it.
			strip.feed("\x1bc\n\x1b[?25l");
			strip.compose(word);
			let plain = strip.shapes(0..0);
			strip.feed("\x1b[?25h");
			let shapes = strip.shapes(cols..cols + 1);
			assert!(!differ(&plain, &shapes), "{word} at {scale}: composed");
			strip.compose("");
		}
	}
}

#[test]
fn a_right_to_left_word_draws_alike_however_it_is_split() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	for word in ["שלום", "مرحبا", "سلام", "پژوهش", "لا", "م\u{064e}ر"] {
		let cols = strip.print(word);
		let plain = strip.shapes(0..0);
		assert!(plain.contains(&Some(true)), "{word}: drawn");
		// Every letter in a color of its own.
		strip.print(word);
		strip.feed("\r");
		for (blue, c) in (200..).zip(word.chars()) {
			strip.feed(&format!("\x1b[38;2;230;230;{blue}m{c}"));
		}
		assert!(!differ(&plain, &strip.shapes(0..0)), "{word}: colored");
		// A selection dragged across it.
		for to in 0..cols {
			strip.print(word);
			strip.term.screen_mut().select((1, 0), (1, to));
			assert!(!differ(&plain, &strip.shapes(0..0)), "{word}: selected to {to}");
		}
	}
}

#[test]
fn a_mixed_direction_row_draws_alike_however_it_is_split() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	for row in ["אב xy", "שלום src", "مرحبا 123", "אב│גד"] {
		let cols = strip.print(row);
		let plain = strip.shapes(0..0);
		assert!(plain.contains(&Some(true)), "{row}: drawn");
		strip.print(row);
		strip.feed("\r");
		for (blue, c) in (200..).zip(row.chars()) {
			strip.feed(&format!("\x1b[38;2;230;230;{blue}m{c}"));
		}
		assert!(!differ(&plain, &strip.shapes(0..0)), "{row}: colored");
		for to in 0..cols {
			strip.print(row);
			strip.term.screen_mut().select((1, 0), (1, to));
			assert!(!differ(&plain, &strip.shapes(0..0)), "{row}: selected to {to}");
		}
	}
}

#[test]
fn a_right_to_left_cursor_and_find_draw_in_drawn_columns() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	for word in ["שלום", "مرحبا", "سلام", "م\u{064e}ر"] {
		let cols = strip.print(word);
		let plain = strip.shapes(0..0);
		assert!(plain.contains(&Some(true)), "{word}: drawn");
		let shown: Vec<u16> = (0..cols).map(|col| strip.shown(1, col)).collect();
		for logical in 0..cols {
			let drawn = shown[usize::from(logical)];
			strip.print(word);
			strip.feed(&format!("\x1b[{}G\x1b[?25h", logical + 1));
			let shapes = strip.shapes(drawn..drawn + 1);
			assert!(!differ(&plain, &shapes), "{word}: cursor on logical {logical}, drawn at {drawn}");
		}
	}
	// A find across right-to-left and left-to-right cells: logical columns
	// 0..4 of `אב xy` (`אב x`) draw in columns 0..1 and 2..5.
	strip.print("אב xy");
	strip.find(0..0);
	let plain = strip.shapes(0..0);
	let columns = strip.shape_columns();
	assert_eq!(columns.len(), plain.len());
	// Mark the same range first and render it with no hit: ink that changes
	// when the hit is set comes from the hit plate alone, not the mark.
	strip
		.term
		.screen_mut()
		.set_marker(stencil_term::Marker::text("אב x", 1).ok());
	let marked = strip.shapes(0..0);
	assert_ne!(marked, plain, "the mark shows over the range");
	strip
		.grid
		.set_hit(&mut strip.doc, &mut strip.term, Some((1, 0, 4)));
	let hit = strip.shapes(0..0);
	let spans = strip.spans(1, 0, 4);
	assert_eq!(spans, [(0, 1), (2, 3)]);
	let inside = |col: u16| {
		spans
			.iter()
			.any(|&(from, n)| (from..from + n).contains(&col))
	};
	let mut changed_in = vec![false; spans.len()];
	for (i, &col) in columns.iter().enumerate() {
		let changed = hit[i] != marked[i];
		if !inside(col) {
			assert!(!changed, "hit ink outside the drawn spans at column {col}");
			continue;
		}
		for (at, &(from, n)) in spans.iter().enumerate() {
			if (from..from + n).contains(&col) && changed {
				changed_in[at] = true;
			}
		}
	}
	assert!(
		changed_in.iter().all(|&changed| changed),
		"the current hit plate shows in every drawn piece: {changed_in:?}"
	);
}

#[test]
fn a_link_underline_on_a_right_to_left_row_draws_its_drawn_pieces() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	strip.print("אב xy");
	let plain = strip.shapes(0..0);
	let columns = strip.shape_columns();
	assert_eq!(columns.len(), plain.len());
	let spans = strip.spans(1, 0, 2);
	assert_eq!(spans, [(3, 2)], "the Hebrew word draws at columns 3 and 4");
	strip.grid.set_links(&mut strip.doc, &[(1, 0, 2)]);
	let linked = strip.shapes(0..0);
	let inside = |col: u16| {
		spans
			.iter()
			.any(|&(from, n)| (from..from + n).contains(&col))
	};
	let mut changed_cols = Vec::new();
	for (i, &col) in columns.iter().enumerate() {
		let changed = linked[i] != plain[i];
		if !inside(col) {
			assert!(!changed, "underline ink outside the drawn span at column {col}");
		} else if changed && !changed_cols.contains(&col) {
			changed_cols.push(col);
		}
	}
	changed_cols.sort_unstable();
	let drawn: Vec<u16> = spans.iter().flat_map(|&(from, n)| from..from + n).collect();
	assert_eq!(changed_cols, drawn, "underline ink under every drawn column");
}

#[test]
fn the_current_match_darkens_a_word_on_its_plate_only() {
	let Some(mut strip) = Strip::new(2.0) else {
		return;
	};
	for word in WORDS {
		let cols = strip.print(word);
		let plain = strip.shapes(0..0);
		for from in 0..cols {
			for to in from + 1..=cols {
				strip.find(from..to);
				let shapes = strip.shapes(from..to);
				assert!(!differ(&plain, &shapes), "{word}: matched from {from} to {to}");
			}
		}
		strip.find(0..0);
	}
}

/// Command blocks: a line above every prompt after the first, and a toolbar
/// on each command that says how it ended and copies it, none on an empty
/// prompt; blocks follow their commands as output arrives, and a full-screen
/// program or the option going off takes them away.
#[test]
fn command_blocks_divide_the_commands_and_copy_the_one_pressed() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.set_surface_env(stencil_term::SurfaceEnv { keep_commands: true, ..screen.surface_env() });
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Silent, &stencil_term::Inbox::new())));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	doc.set_style(handle.root(), "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { command_blocks: true, ..Options::default() });
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	});
	// Each shown block: its prompt's status text and shown buttons' names,
	// `first` for one no line divides from what is above.
	let shown = |doc: &mut Document, output: &str| -> Vec<(String, usize, bool)> {
		term.borrow_mut().screen_mut().feed(output.as_bytes());
		for _ in 0..2 {
			handle.with(doc, |grid, doc, term| grid.draw(doc, term.expect("a terminal")));
			doc.update(0.0);
		}
		let mut blocks = doc.query_all(".tv-cmd:not(.gone)").expect("selector");
		blocks.sort_by(|&a, &b| doc.rect(a).raw().y.total_cmp(&doc.rect(b).raw().y));
		blocks
			.into_iter()
			.map(|el| {
				let within = |class: &str| -> Vec<NodeId> {
					doc.query_all(class)
						.expect("selector")
						.into_iter()
						.filter(|&n| doc.ancestors(n).any(|a| a == el))
						.collect()
				};
				let meta: String = within(".tv-cmd-meta:not(.gone)")
					.into_iter()
					.map(|n| doc.text_content(n))
					.collect();
				(meta, within(".tv-cmd-btn:not(.gone)").len(), doc.has_class(el, "first"))
			})
			.collect()
	};
	let prompt =
		|ms: &str| format!("\x1b_npp;s;{{\"status\":0{ms}}}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07");
	let one = format!(
		"{}make\r\n\x1b]133;C;cmdline=make\x07oops\r\n\x1b]133;D;2\x07{}",
		prompt(""),
		prompt(r#","duration_ms":1400"#)
	);
	let failed = ("✕ 2 · 1.4s".to_owned(), 2, true);
	let empty = (String::new(), 0, false);
	assert_eq!(shown(&mut doc, &one), [failed.clone(), empty.clone()]);
	let running = "ls\r\n\x1b]133;C;cmdline=ls\x07file\r\n";
	assert_eq!(shown(&mut doc, running), [failed.clone(), (String::new(), 2, false)]);
	let blocks = shown(&mut doc, &format!("\x1b]133;D;0\x07{}", prompt("")));
	assert_eq!(blocks, [failed, (String::new(), 2, false), empty]);

	let press = |doc: &mut Document, name: &str, nth: usize| {
		let mut buttons = doc
			.query_all(&format!(".tv-cmd:not(.gone) .tv-cmd-btn[title='{name}']:not(.gone)"))
			.expect("selector");
		buttons.sort_by(|&a, &b| doc.rect(a).raw().y.total_cmp(&doc.rect(b).raw().y));
		doc.click(buttons[nth]);
		doc.copied().map(str::to_owned)
	};
	assert_eq!(press(&mut doc, "Copy command", 0).as_deref(), Some("make"));
	assert_eq!(press(&mut doc, "Copy output", 1).as_deref(), Some("file\n"));

	assert!(shown(&mut doc, "\x1b[?1049h").is_empty(), "a full-screen program");
	assert_eq!(shown(&mut doc, "\x1b[?1049l").len(), 3);
	handle.with_grid(&mut doc, |grid, doc| grid.set_options(doc, Options::default()));
	assert!(shown(&mut doc, "").is_empty(), "off");
}

/// A command copies with what Copy output gives on the lines after it, or
/// alone when there is no output. Copy output gives the output only.
#[test]
fn a_command_copies_with_its_output_under_it() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	// What a command block copies: the output, and both.
	let copied = |run: &str| {
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		doc.set_viewport(800.0, 408.0, 1.0);
		let body = doc.body();
		let mut screen = stencil_term::Screen::new(80, 24);
		screen
			.set_surface_env(stencil_term::SurfaceEnv { keep_commands: true, ..screen.surface_env() });
		let prompt = "\x1b_npp;s;{\"status\":0}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07";
		screen.feed(format!("{prompt}{}", run.replace("PROMPT", prompt)).as_bytes());
		let term =
			Rc::new(RefCell::new(Terminal::remote(screen, Silent, &stencil_term::Inbox::new())));
		let handle = GridHandle::mount(&mut doc, body, term);
		doc.set_style(handle.root(), "width:800px;height:408px");
		handle.with_grid(&mut doc, |grid, doc| {
			grid.set_options(doc, Options { command_blocks: true, ..Options::default() });
			grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		});
		for _ in 0..2 {
			handle.with(&mut doc, |grid, doc, term| grid.draw(doc, term.expect("a terminal")));
			doc.update(0.0);
		}
		let mut copy = |part| {
			let done = handle.with(&mut doc, |grid, doc, term| {
				let offered = grid.has_command(part);
				let done = grid.copy_command(doc, term.expect("a terminal"), part);
				assert_eq!(offered, done, "offered as it copies: {part:?}");
				done
			});
			done
				.expect("mounted")
				.then(|| doc.copied().expect("copied").to_owned())
		};
		(copy(CommandPart::Output), copy(CommandPart::Both))
	};
	let some = |output: &str, both: &str| (Some(output.to_owned()), Some(both.to_owned()));
	let only = |both: &str| (None, Some(both.to_owned()));

	let ended = "\x1b]133;D;0\x07PROMPT";
	let ls = "ls\r\n\x1b]133;C;cmdline=ls\x07";
	assert_eq!(copied(&format!("{ls}a\r\nb\r\n{ended}")), some("a\nb\n", "ls\na\nb\n"));
	assert_eq!(copied(&format!("{ls}{ended}")), only("ls"), "no output");
	let typed = "for i in 1\r\ndo echo $i\r\ndone\r\n";
	let url = "for%20i%20in%201%0Ado%20echo%20%24i%0Adone";
	let lines = format!("{typed}\x1b]133;C;cmdline_url={url}\x07");
	assert_eq!(
		copied(&format!("{lines}1\r\n{ended}")),
		some("1\n", "for i in 1\ndo echo $i\ndone\n1\n"),
		"as typed"
	);
	assert_eq!(copied(ls), only("ls"), "running, nothing printed yet");
	assert_eq!(copied(&format!("{ls}a\r\n")), some("a\n", "ls\na\n"), "running");
	let unknown = format!("ls\r\n\x1b]133;C\x07a\r\n{ended}");
	assert_eq!(copied(&unknown), (Some("a\n".to_owned()), None), "no command line");
}

/// A command whose prompt scrolled above the view keeps its toolbar at the
/// view's top, and a host's copy and fold commands act on the command a
/// reader is at: the last one at the live end, the one at the view's top
/// while scrolled back.
#[test]
fn command_blocks_keep_the_toolbar_of_a_command_whose_prompt_is_above_the_view() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 408.0, 1.0);
	let body = doc.body();
	let config = stencil_term::Config { fold_long_output: true, ..stencil_term::Config::default() };
	let mut screen = stencil_term::Screen::with_config(80, 24, config);
	screen.set_surface_env(stencil_term::SurfaceEnv { keep_commands: true, ..screen.surface_env() });
	let prompt = "\x1b_npp;s;{\"status\":0}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07";
	let run = |line: &str, n: usize| {
		let output: String = (1..=n).map(|i| format!("{line} {i}\r\n")).collect();
		format!("{prompt}{line}\r\n\x1b]133;C;cmdline={line}\x07{output}\x1b]133;D;0\x07")
	};
	screen.feed(format!("{}{}{prompt}", run("first", 60), run("second", 60)).as_bytes());
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Silent, &stencil_term::Inbox::new())));
	let handle = GridHandle::mount(&mut doc, body, term);
	doc.set_style(handle.root(), "width:800px;height:408px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { command_blocks: true, ..Options::default() });
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	});
	let draw = |doc: &mut Document| {
		for _ in 0..2 {
			handle.with(doc, |grid, doc, term| grid.draw(doc, term.expect("a terminal")));
			doc.update(0.0);
		}
	};
	let copy = |doc: &mut Document, part: CommandPart| {
		handle.with(doc, |grid, doc, term| {
			assert!(grid.has_command(part), "{part:?}");
			assert!(grid.copy_command(doc, term.expect("a terminal"), part), "{part:?}");
		});
		doc.copied().map(str::to_owned).expect("copied")
	};
	draw(&mut doc);
	let bars = doc
		.query_all(".tv-cmd:not(.gone):not(.bare) .tv-cmd-bar")
		.expect("selector");
	let [bar] = bars[..] else {
		panic!("the one command in view has a toolbar: {}", bars.len());
	};
	let (at, view) = (doc.rect(bar).raw(), doc.rect(handle.root()).raw());
	assert!(at.y >= view.y && at.y < view.y + 34.0, "{at:?} in the top row of {view:?}");
	assert_eq!(copy(&mut doc, CommandPart::Line), "second");
	assert!(copy(&mut doc, CommandPart::Output).starts_with("second 1\nsecond 2\n"));

	handle.with(&mut doc, |grid, doc, term| {
		grid.scroll_by(doc, term.expect("a terminal"), 70);
	});
	draw(&mut doc);
	assert_eq!(copy(&mut doc, CommandPart::Line), "first");
	let folded = handle.with(&mut doc, |grid, doc, term| {
		let term = term.expect("a terminal");
		assert!(grid.toggle_fold(doc, term));
		term.screen().scrollback_text()
	});
	let folded = folded.expect("mounted");
	assert!(folded.contains("first 10\n▸ 40 more lines\nfirst 51\n"), "{folded}");
	assert!(folded.contains("second 30\n"), "only that one folds");

	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options::default());
		assert!(!grid.has_command(CommandPart::Line), "off");
	});
}

/// A focused grid on a Linux keyboard whose program printed `output`, and
/// what the program was sent.
fn keyboard_grid(doc: &mut Document, output: &[u8]) -> (GridHandle, Arc<Mutex<Vec<u8>>>) {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(output);
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(doc, body, term);
	handle.with_grid(doc, |grid, doc| {
		grid.set_options(doc, Options { keyboard: Keyboard::Linux, ..Options::default() });
	});
	let input = handle.get(doc).unwrap().input();
	doc.focus(input);
	(handle, sent)
}

/// What `sent` holds, emptied.
fn taken(sent: &Mutex<Vec<u8>>) -> String {
	String::from_utf8(std::mem::take(&mut *sent.lock())).unwrap()
}

/// The key at `code`, typing `alone` without modifiers and `key` with `mods`.
fn key_input(
	down: bool,
	repeat: bool,
	key: Key,
	mods: Modifiers,
	code: stencil_ui::Code,
	alone: Option<char>,
) -> stencil_ui::InputEvent {
	use stencil_ui::{InputEvent, Physical};
	let physical = Physical { code, unshifted: alone };
	if down {
		InputEvent::KeyDown { key, mods, repeat, physical }
	} else {
		InputEvent::KeyUp { key, mods, physical }
	}
}

/// A program that asked for event types hears a held key as one press, its
/// repeats and one release; one that asked for every key as an escape code
/// hears typed letters and bare modifiers that way too.
#[test]
fn held_keys_are_released_to_the_program() {
	use stencil_ui::{Code, InputEvent};
	let none = Modifiers::default();
	let shift = Modifiers { shift: true, ..none };
	let mut doc = Document::new();
	let (_grid, sent) = keyboard_grid(&mut doc, b"\x1b[>31u");
	let w = |down, repeat| key_input(down, repeat, Key::Char('w'), none, Code::KeyW, Some('w'));

	doc.handle_input(w(true, false));
	doc.handle_input(InputEvent::Text("w".into()));
	assert_eq!(taken(&sent), "\x1b[119;;119u");
	doc.handle_input(w(true, true));
	doc.handle_input(InputEvent::Text("w".into()));
	assert_eq!(taken(&sent), "\x1b[119;1:2;119u");
	doc.handle_input(w(false, false));
	assert_eq!(taken(&sent), "\x1b[119;1:3u");
	doc.handle_input(w(false, false));
	assert_eq!(taken(&sent), "", "released once");

	// Shift alone, then ⇧2 held past Shift: the release names the same key.
	doc.handle_input(key_input(
		true,
		false,
		Key::Other(Code::ShiftLeft),
		none,
		Code::ShiftLeft,
		None,
	));
	assert_eq!(taken(&sent), "\x1b[57441;2u");
	let two = |down, key, mods| key_input(down, false, key, mods, Code::Digit2, Some('2'));
	doc.handle_input(two(true, Key::Char('@'), shift));
	doc.handle_input(InputEvent::Text("@".into()));
	assert_eq!(taken(&sent), "\x1b[50:64;2;64u");
	doc.handle_input(key_input(
		false,
		false,
		Key::Other(Code::ShiftLeft),
		shift,
		Code::ShiftLeft,
		None,
	));
	assert_eq!(taken(&sent), "\x1b[57441;1:3u");
	doc.handle_input(two(false, Key::Char('2'), none));
	assert_eq!(taken(&sent), "\x1b[50;1:3u");

	// Ctrl is the shortcut key, which reports ⌘'s code on a PC.
	let ctrl = Modifiers { primary: true, ..none };
	doc.handle_input(key_input(true, false, Key::Other(Code::MetaLeft), ctrl, Code::MetaLeft, None));
	assert_eq!(taken(&sent), "\x1b[57442;5u");
}

/// A key typed for the user (`tern send`, a forwarded Copy) is not left down
/// in a program that hears releases, and is a press alone to any other.
#[test]
fn a_key_typed_for_the_user_comes_up_again() {
	use stencil_term::Mods;
	let sent = Arc::new(Mutex::new(Vec::new()));
	let screen = stencil_term::Screen::new(80, 24);
	let inbox = stencil_term::Inbox::new();
	let mut term = Terminal::remote(screen, Recorder(sent.clone()), &inbox);
	for (flags, copy, letter) in [
		("\x1b[=31u", "\x1b[99;9u\x1b[99;9:3u", "\x1b[119;;119u\x1b[119;1:3u"),
		("\x1b[=1u", "\x1b[99;9u", "w"),
		("\x1b[=0u", "\x1b[99;9u", "w"),
	] {
		term.screen_mut().feed(flags.as_bytes());
		assert!(term.press(TermKey::Char('c'), Mods::SUPER));
		assert_eq!(taken(&sent), copy, "{flags:?}");
		assert!(term.press(TermKey::Char('w'), Mods::EMPTY));
		assert_eq!(taken(&sent), letter, "{flags:?}");
	}
}

/// A program that only wants its keys told apart gets what it always did, and
/// one without the protocol nothing for a release.
#[test]
fn releases_go_only_to_programs_that_ask() {
	use stencil_ui::{Code, InputEvent};
	let none = Modifiers::default();
	for (output, press, release) in [
		(&b""[..], "\x1b[A", ""),
		(b"\x1b[>1u", "\x1b[A", ""),
		(b"\x1b[>3u", "\x1b[A", "\x1b[1;1:3A"),
	] {
		let mut doc = Document::new();
		let (_grid, sent) = keyboard_grid(&mut doc, output);
		doc.handle_input(key_input(true, false, Key::Up, none, Code::ArrowUp, None));
		assert_eq!(taken(&sent), press);
		doc.handle_input(key_input(false, false, Key::Up, none, Code::ArrowUp, None));
		assert_eq!(taken(&sent), release);
		doc.handle_input(key_input(true, false, Key::Char('a'), none, Code::KeyA, Some('a')));
		doc.handle_input(InputEvent::Text("a".into()));
		assert_eq!(taken(&sent), "a");
		doc.handle_input(key_input(
			true,
			false,
			Key::Other(Code::ShiftLeft),
			none,
			Code::ShiftLeft,
			None,
		));
		assert_eq!(taken(&sent), "", "a bare modifier");
	}
}

/// Every key as an escape code, but not its text: a character the key alone
/// does not name (`AltGr`, Caps Lock, an input method's) goes as it is.
#[test]
fn characters_a_key_does_not_name_go_as_text() {
	use stencil_ui::{Code, InputEvent};
	let none = Modifiers::default();
	let mut doc = Document::new();
	let (_grid, sent) = keyboard_grid(&mut doc, b"\x1b[>11u");
	doc.handle_input(key_input(true, false, Key::Char('@'), none, Code::KeyQ, Some('q')));
	doc.handle_input(InputEvent::Text("@".into()));
	assert_eq!(taken(&sent), "@");
	doc.handle_input(key_input(false, false, Key::Char('@'), none, Code::KeyQ, Some('q')));
	assert_eq!(taken(&sent), "", "its press was never told");
	doc.handle_input(InputEvent::Text("你好".into()));
	assert_eq!(taken(&sent), "你好");
	doc.handle_input(key_input(true, false, Key::Char('a'), none, Code::KeyA, Some('a')));
	doc.handle_input(InputEvent::Text("a".into()));
	assert_eq!(taken(&sent), "\x1b[97u");
}

/// Hosts name a letter in lowercase with Shift held too. A program that asked
/// for every key but not its text still hears it as one key held.
#[test]
fn shifted_letters_are_held_and_released() {
	use stencil_ui::{Code, InputEvent};
	let shift = Modifiers { shift: true, ..Modifiers::default() };
	for (flags, held) in [
		("3", ["W", "W", "\x1b[119;2:3u"]),
		("11", ["\x1b[119;2u", "\x1b[119;2:2u", "\x1b[119;2:3u"]),
		("15", ["\x1b[119:87;2u", "\x1b[119:87;2:2u", "\x1b[119:87;2:3u"]),
	] {
		let mut doc = Document::new();
		let (_grid, sent) = keyboard_grid(&mut doc, format!("\x1b[>{flags}u").as_bytes());
		let w = |down, repeat| key_input(down, repeat, Key::Char('w'), shift, Code::KeyW, Some('w'));
		for (repeat, told) in [(false, held[0]), (true, held[1])] {
			doc.handle_input(w(true, repeat));
			doc.handle_input(InputEvent::Text("W".into()));
			assert_eq!(taken(&sent), told, "flags {flags}");
		}
		doc.handle_input(w(false, false));
		assert_eq!(taken(&sent), held[2], "flags {flags}");
	}
}

/// With Shift held, what Caps Lock or `AltGr` made of a letter is not what
/// the key and Shift say: it goes as it is.
#[test]
fn shifted_characters_a_key_does_not_name_go_as_text() {
	use stencil_ui::{Code, InputEvent};
	let shift = Modifiers { shift: true, ..Modifiers::default() };
	let mut doc = Document::new();
	let (_grid, sent) = keyboard_grid(&mut doc, b"\x1b[>11u");
	for (key, code, alone, text) in
		[('w', Code::KeyW, 'w', "w"), ('ω', Code::KeyQ, 'q', "Ω"), ('¡', Code::KeyR, 'r', "¡")]
	{
		doc.handle_input(key_input(true, false, Key::Char(key), shift, code, Some(alone)));
		doc.handle_input(InputEvent::Text(text.into()));
		doc.handle_input(key_input(false, false, Key::Char(key), shift, code, Some(alone)));
		assert_eq!(taken(&sent), text);
	}
}

/// A chord with Shift names the key and what Shift makes of it, for letters
/// and symbols alike.
#[test]
fn shifted_chords_keep_their_shifted_key() {
	use stencil_ui::Code;
	let ctrl_shift = Modifiers { shift: true, primary: true, ..Modifiers::default() };
	let alt_shift = Modifiers { shift: true, alt: true, ..Modifiers::default() };
	for (flags, key, mods, code, alone, told) in [
		("5", 'y', ctrl_shift, Code::KeyY, 'y', "\x1b[121:89;6u"),
		("5", '@', ctrl_shift, Code::Digit2, '2', "\x1b[50:64;6u"),
		("2", 'b', alt_shift, Code::KeyB, 'b', "\x1bB"),
	] {
		let mut doc = Document::new();
		let (_grid, sent) = keyboard_grid(&mut doc, format!("\x1b[>{flags}u").as_bytes());
		doc.handle_input(key_input(true, false, Key::Char(key), mods, code, Some(alone)));
		assert_eq!(taken(&sent), told, "flags {flags}, {key}");
	}

	// Released as it was pressed.
	let mut doc = Document::new();
	let (_grid, sent) = keyboard_grid(&mut doc, b"\x1b[>7u");
	let two = |down| key_input(down, false, Key::Char('@'), ctrl_shift, Code::Digit2, Some('2'));
	doc.handle_input(two(true));
	doc.handle_input(two(false));
	assert_eq!(taken(&sent), "\x1b[50:64;6u\x1b[50:64;6:3u");
}

/// The window or the pane losing the keyboard releases every key held, so
/// none stays down in the program for good.
#[test]
fn losing_the_keyboard_releases_held_keys() {
	use stencil_ui::Code;
	let none = Modifiers::default();
	let shift = Modifiers { shift: true, ..none };
	let mut doc = Document::new();
	let (grid, sent) = keyboard_grid(&mut doc, b"\x1b[>31u");
	doc.handle_input(key_input(
		true,
		false,
		Key::Other(Code::ShiftLeft),
		none,
		Code::ShiftLeft,
		None,
	));
	doc.handle_input(key_input(true, false, Key::Up, shift, Code::ArrowUp, None));
	taken(&sent);
	grid.with(&mut doc, |grid, doc, term| grid.tick(doc, term, false));
	assert_eq!(taken(&sent), "\x1b[1;1:3A\x1b[57441;1:3u");
	doc.handle_input(key_input(false, false, Key::Up, none, Code::ArrowUp, None));
	assert_eq!(taken(&sent), "", "already released");
}

/// Caps Lock types nothing: the view stays where the user scrolled it.
#[test]
fn a_lock_leaves_the_view_where_it_was_scrolled() {
	use stencil_ui::Code;
	let mut doc = Document::new();
	let mut output = b"\x1b[>31u".to_vec();
	output.extend("line\r\n".repeat(60).bytes());
	let (grid, sent) = keyboard_grid(&mut doc, &output);
	grid.with(&mut doc, |_, _, term| term.unwrap().scroll(10));
	let caps = |down| {
		let none = Modifiers::default();
		key_input(down, false, Key::Other(Code::CapsLock), none, Code::CapsLock, None)
	};
	doc.handle_input(caps(true));
	doc.handle_input(caps(false));
	assert_eq!(taken(&sent), "\x1b[57358u\x1b[57358;1:3u");
	let offset = grid.with(&mut doc, |_, _, term| term.unwrap().screen().display_offset());
	assert_eq!(offset, Some(10));
}

/// [`keyboard_grid`] laid out, for a pointer to press its cells.
fn pointer_grid(doc: &mut Document, output: &[u8]) -> (GridHandle, Arc<Mutex<Vec<u8>>>) {
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let (handle, sent) = keyboard_grid(doc, output);
	doc.set_style(handle.root(), "width:800px;height:600px");
	handle.with(doc, |grid, doc, term| {
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, term.unwrap());
	});
	doc.update(0.0);
	(handle, sent)
}

/// `button` going `down` or up in the grid's top left corner.
fn button_input(doc: &mut Document, button: PointerButton, down: bool) {
	use stencil_ui::{InputEvent, Pointer};
	let (x, y, pointer, mods) = (12.0, 12.0, Pointer::MOUSE, Modifiers::default());
	doc.handle_input(if down {
		InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods }
	} else {
		InputEvent::PointerUp { x, y, button, pointer, mods }
	});
}

/// Each of two mouse buttons held together is released to the program by its
/// own release, in either order.
#[test]
fn two_held_buttons_are_released_one_by_one() {
	let (left, right) = ((PointerButton::Primary, 0), (PointerButton::Secondary, 2));
	for (first, second) in [(left, right), (right, left)] {
		let mut doc = Document::new();
		let (_grid, sent) = pointer_grid(&mut doc, b"\x1b[?1000h\x1b[?1006h");
		button_input(&mut doc, left.0, true);
		button_input(&mut doc, right.0, true);
		assert_eq!(taken(&sent), "\x1b[<0;1;1M\x1b[<2;1;1M");
		button_input(&mut doc, first.0, false);
		assert_eq!(taken(&sent), format!("\x1b[<{};1;1m", first.1));
		button_input(&mut doc, second.0, false);
		assert_eq!(taken(&sent), format!("\x1b[<{};1;1m", second.1));
	}
}

/// A drawn grid showing what `output` prints, its touch selection on.
fn drawn_grid(output: &str) -> (Document, GridHandle, Rc<RefCell<Terminal>>) {
	drawn_grid_on(output, 1.0)
}

/// [`drawn_grid`] at device scale `scale` device pixels per px.
fn drawn_grid_on(output: &str, scale: f32) -> (Document, GridHandle, Rc<RefCell<Terminal>>) {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, scale);
	let body = doc.body();
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed(output.as_bytes());
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Silent, &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	doc.set_style(handle.root(), "width:800px;height:600px");
	doc.update(0.0);
	handle.with_grid(&mut doc, |grid, doc| {
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	(doc, handle, term)
}

#[test]
fn a_composition_and_its_caret_on_a_mixed_direction_row_follow_the_drawn_column() {
	// Drawn `xy בא`, the cursor on `ב`, drawn at column 3.
	let (mut doc, handle, term) = drawn_grid("אב xy\x1b[2G");
	let caret = |grid: &Grid| {
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		(caret.at, caret.field)
	};
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert_eq!(row.shown(1), 3, "the letter draws at column 3");
		assert_eq!(caret(grid), (Some((0, 3)), Some((0, 3))));
		assert!(
			matches!(grid.cursor.covered, paint::Covered::Word { col: 3, .. }),
			"the letter as its row draws it"
		);
	});
	let input = handle.get(&doc).unwrap().input();
	doc.focus(input);
	doc.handle_input(stencil_ui::InputEvent::Preedit { text: String::from("xy"), cursor: None });
	handle.with_grid(&mut doc, |grid, doc| {
		grid.draw(doc, &mut term.borrow_mut());
		assert_eq!(caret(grid), (Some((0, 5)), Some((0, 5))), "after `xy`");
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let own = cells.frame.composed.expect("a composition");
		let runs = cells.frame.rows[own].runs.as_deref().expect("its runs");
		assert_eq!((runs[0].text.as_str(), runs[0].col), ("xy", 3));
	});
}

#[test]
fn a_covering_cursor_on_a_right_to_left_row_marks_its_drawn_word() {
	let (mut doc, handle, _term) = drawn_grid("אב xy\x1b[2G");
	handle.with_grid(&mut doc, |grid, doc| {
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		assert_eq!(caret.at, Some((0, 3)));
		assert_eq!(caret.ch, "ב");
		assert_eq!(caret.cols, 1);
		assert!(
			matches!(grid.cursor.covered, paint::Covered::Word { row: 0, col: 3, .. }),
			"the word at the drawn cell"
		);
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert!(row.in_word(3));
		assert_eq!(row.logical(3), 1);
	});
	// The same over a word whose letters a color change splits runs.
	let (mut doc, handle, _term) = drawn_grid("\x1b[31mאב\x1b[32mגד\x1b[0m\x1b[3G");
	handle.with_grid(&mut doc, |grid, doc| {
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		assert_eq!(caret.at, Some((0, 1)));
		assert_eq!(caret.ch, "ג");
		assert!(
			matches!(grid.cursor.covered, paint::Covered::Word { row: 0, col: 1, .. }),
			"the split word at the drawn cell"
		);
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert!(row.in_word(1));
		assert_eq!(row.logical(1), 2);
		assert_eq!(row.runs.as_ref().map(Vec::len), Some(2), "two colored runs");
	});
}

#[test]
fn grid_selection_find_and_links_follow_drawn_columns() {
	let (mut doc, handle, term) = drawn_grid("  אב xy");
	// Drawn `  xy בא`: the Hebrew word moves to columns 5 and 6.
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert_eq!(row.spans(2, 2), [(5, 2)]);
	});
	term.borrow_mut().screen_mut().select((0, 2), (0, 3));
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("אב"));
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		let runs = row.runs.as_deref().expect("runs");
		let selected: Vec<(u16, u16)> = runs
			.iter()
			.filter(|run| run.selected)
			.map(|run| (run.col, run.cols))
			.collect();
		assert_eq!(selected, [(5, 2)], "selected runs at their drawn columns");
		assert!(
			runs
				.iter()
				.filter(|run| run.selected)
				.all(|run| run.col >= 5),
			"no selected run over logical columns 2..4"
		);
	});
	term.borrow_mut().screen_mut().clear_selection();
	term
		.borrow_mut()
		.screen_mut()
		.set_marker(stencil_term::Marker::text("אב", 1).ok());
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		let runs = row.runs.as_deref().expect("runs");
		let marked: Vec<(u16, u16)> = runs
			.iter()
			.filter(|run| run.mark == 1)
			.map(|run| (run.col, run.cols))
			.collect();
		assert_eq!(marked, row.spans(2, 2));
		assert_eq!(marked, [(5, 2)]);
	});
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_hit(doc, &mut term.borrow_mut(), Some((0, 2, 2)));
	});
	handle.with_grid(&mut doc, |grid, doc| {
		let rect = grid.hit_rect(doc).expect("a hit rect");
		let cell = grid.cell_rect(doc, 0, 2, 2).expect("a cell rect");
		let origin = doc.rect(grid.drawn.rows_el).raw();
		let m = grid.sizing.metrics.expect("metrics");
		assert!((rect.x - cell.x).abs() < 0.01 && (rect.w - cell.w).abs() < 0.01);
		assert!((rect.x - (origin.x + 5.0 * m.w)).abs() < 0.01, "{rect:?}");
		assert!((rect.w - 2.0 * m.w).abs() < 0.01, "{rect:?}");
		assert!((rect.y - origin.y).abs() < 0.01, "the slot row: {rect:?}");
		assert!((rect.h - m.h).abs() < 0.01, "{rect:?}");
	});
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_links(doc, &[(0, 2, 2)]);
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		assert_eq!(cells.frame.links, [(0, 2, 2)]);
	});
}

#[test]
fn a_mixed_row_pointer_and_cell_rects_map_both_ways() {
	// Drawn `  xy בא`: each drawn column reads the logical column here, and
	// each logical column draws there.
	const DRAWN_TO_LOGICAL: [u16; 7] = [0, 1, 5, 6, 4, 3, 2];
	const LOGICAL_TO_DRAWN: [u16; 7] = [0, 1, 6, 5, 4, 2, 3];
	for scale in [1.0, 2.0] {
		let (mut doc, handle, term) = drawn_grid_on("  אב xy", scale);
		handle.with_grid(&mut doc, |grid, doc| {
			let origin = doc.rect(grid.drawn.rows_el).raw();
			let m = grid.sizing.metrics.expect("metrics");
			{
				let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
				let row = &cells.frame.rows[0];
				let logicals: Vec<u16> = (0..7).map(|col| row.logical(col)).collect();
				let showns: Vec<u16> = (0..7).map(|col| row.shown(col)).collect();
				assert_eq!(logicals, DRAWN_TO_LOGICAL, "scale {scale} drawn to logical");
				assert_eq!(showns, LOGICAL_TO_DRAWN, "scale {scale} logical to drawn");
				for col in 0..7u16 {
					assert_eq!(row.shown(row.logical(col)), col, "scale {scale} round trip");
					assert_eq!(row.logical(row.shown(col)), col, "scale {scale} round trip");
				}
			}
			for drawn in 0..7u16 {
				let x = origin.x + (f32::from(drawn) + 0.5) * m.w;
				let y = origin.y + 0.5 * m.h;
				let expected = DRAWN_TO_LOGICAL[usize::from(drawn)];
				assert_eq!(
					grid.range_at(doc, &term.borrow(), x, y).map(|(at, _)| at),
					Some((0, expected)),
					"scale {scale} drawn column {drawn}"
				);
				assert_eq!(
					grid.cell_at(doc, &term.borrow(), x, y).map(|(at, _)| at),
					Some((0, expected)),
					"scale {scale} drawn column {drawn}"
				);
			}
			for logical in 0..7u16 {
				let shown = LOGICAL_TO_DRAWN[usize::from(logical)];
				let rect = grid.cell_rect(doc, 0, logical, 1).expect("a cell rect");
				let center = origin.x + (f32::from(shown) + 0.5) * m.w;
				assert!(
					(rect.center().x - center).abs() < 0.01,
					"scale {scale} logical column {logical} drawn at {shown}: {rect:?}"
				);
			}
		});
	}
	// Drawn `日本 בא`: columns 0..7 read logical 3,4 (日), 5,6 (本), 2 (space),
	// 1 (ב), 0 (א).
	const WIDE_DRAWN_TO_LOGICAL: [u16; 7] = [3, 4, 5, 6, 2, 1, 0];
	const WIDE_LOGICAL_TO_DRAWN: [u16; 7] = [6, 5, 4, 0, 1, 2, 3];
	let (mut doc, handle, term) = drawn_grid("אב 日本");
	handle.with_grid(&mut doc, |grid, doc| {
		let origin = doc.rect(grid.drawn.rows_el).raw();
		let m = grid.sizing.metrics.expect("metrics");
		{
			let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
			let row = &cells.frame.rows[0];
			assert_eq!(row.spans(3, 2), [(0, 2)], "日 spans its drawn columns");
			assert_eq!(row.spans(5, 2), [(2, 2)], "本 spans its drawn columns");
			let logicals: Vec<u16> = (0..7).map(|col| row.logical(col)).collect();
			let showns: Vec<u16> = (0..7).map(|col| row.shown(col)).collect();
			assert_eq!(logicals, WIDE_DRAWN_TO_LOGICAL, "wide drawn to logical");
			assert_eq!(showns, WIDE_LOGICAL_TO_DRAWN, "wide logical to drawn");
			for col in 0..7u16 {
				assert_eq!(row.shown(row.logical(col)), col, "wide round trip");
				assert_eq!(row.logical(row.shown(col)), col, "wide round trip");
			}
		}
		for drawn in 0..7u16 {
			let x = origin.x + (f32::from(drawn) + 0.5) * m.w;
			let y = origin.y + 0.5 * m.h;
			let expected = WIDE_DRAWN_TO_LOGICAL[usize::from(drawn)];
			assert_eq!(
				grid.range_at(doc, &term.borrow(), x, y).map(|(at, _)| at),
				Some((0, expected)),
				"wide drawn column {drawn}"
			);
			assert_eq!(
				grid.cell_at(doc, &term.borrow(), x, y).map(|(at, _)| at),
				Some((0, expected)),
				"wide drawn column {drawn}"
			);
		}
		for logical in 0..7u16 {
			let shown = WIDE_LOGICAL_TO_DRAWN[usize::from(logical)];
			let rect = grid.cell_rect(doc, 0, logical, 1).expect("a cell rect");
			assert!(
				(rect.x - (origin.x + f32::from(shown) * m.w)).abs() < 0.01,
				"logical {logical} drawn at {shown}: {rect:?}"
			);
			assert!(
				(rect.w - m.w).abs() < 0.01,
				"logical {logical} is one drawn column wide: {rect:?}"
			);
		}
	});
}

#[test]
fn mouse_reports_logical_columns_on_a_right_to_left_row() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.feed("אב xy".as_bytes());
	screen.feed(b"\x1b[?1000h\x1b[?1006h");
	let inbox = stencil_term::Inbox::new();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	let root = handle.root();
	doc.set_style(root, "width:800px;height:600px");
	doc.update(0.0);
	handle.with_grid(&mut doc, |grid, doc| {
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	doc.update(0.0);
	let click = |doc: &mut Document, root: NodeId, at: Vec2, shift: bool| {
		let mut down = Event::new(EventKind::PointerDown, root);
		down.button = PointerButton::Primary;
		down.clicks = 1;
		down.mods.shift = shift;
		down.x = at.x;
		down.y = at.y;
		pointerdown(doc, root, &mut down);
		let up = Event::new(EventKind::PointerUp, root);
		pointerup(doc, root, &up);
	};
	let at = |doc: &mut Document, handle: GridHandle, logical: u16| -> Vec2 {
		handle
			.with_grid(doc, |grid, doc| grid.cell_rect(doc, 0, logical, 1).unwrap().center())
			.unwrap()
	};
	for (logical, bytes) in [(0u16, b"\x1b[<0;1;1M".as_slice()), (4u16, b"\x1b[<0;5;1M".as_slice())]
	{
		sent.lock().clear();
		let center = at(&mut doc, handle, logical);
		click(&mut doc, root, center, false);
		assert!(
			sent.lock().starts_with(bytes),
			"logical {logical}: {:?}",
			String::from_utf8_lossy(&sent.lock())
		);
	}
	// ⇧+click stays a local selection: the program sees no mouse report.
	sent.lock().clear();
	term.borrow_mut().screen_mut().select((0, 0), (0, 0));
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	let center = at(&mut doc, handle, 4);
	click(&mut doc, root, center, true);
	assert!(sent.lock().is_empty(), "no mouse report with shift");
	assert_eq!(
		term.borrow().screen().selection_text().as_deref(),
		Some("אב xy"),
		"the local selection follows logical columns"
	);
}

#[test]
fn touch_handles_sit_at_drawn_edges_for_a_partial_selection() {
	// Drawn `הדג בא ab`: a word spans drawn columns 0 to 2.
	let (mut doc, handle, term) = drawn_grid("ab אב גדה");
	let word = handle
		.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, 0, 7, 1).unwrap().center())
		.unwrap();
	touchsel::hold(&mut doc, handle.root(), word.x, word.y);
	doc.update(0.0);
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("גדה"));
	// Select a sub-range of the word: logical columns 6 and 7 (`גד`).
	term.borrow_mut().screen_mut().select((0, 6), (0, 7));
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(0.0);
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("גד"));
	let (start, end, shown_start, shown_end) = handle
		.with_grid(&mut doc, |grid, doc| {
			let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
			let row = &cells.frame.rows[0];
			let start = grid.shown_cell(doc, 0, 6);
			let end = grid.shown_cell(doc, 0, 7);
			assert_eq!(start.0, row.shown(6));
			assert_eq!(end.0, row.shown(7));
			(start, end, row.shown(6), row.shown(7))
		})
		.unwrap();
	assert!(start.1 && end.1, "both cells read right to left");
	let w = handle
		.with_grid(&mut doc, |grid, _| grid.sizing.metrics.expect("metrics").w)
		.unwrap();
	let mut middle = |selector: &str| {
		let node = doc.query_all(selector).expect("a selector")[0];
		doc.rect(node).raw().center().x
	};
	let left = middle(".tv-tsel");
	let start_edge = f32::from(shown_start + u16::from(start.1)) * w;
	let end_edge = f32::from(shown_end + u16::from(!end.1)) * w;
	assert!(
		(middle(".tv-handle.start") - left - start_edge).abs() < 0.01,
		"at the right edge of the first drawn cell"
	);
	assert!(
		(middle(".tv-handle.end") - left - end_edge).abs() < 0.01,
		"at the left edge of the last drawn cell"
	);
}

#[test]
fn row_bidi_cache_updates_when_a_row_changes_or_clears() {
	let (mut doc, handle, term) = drawn_grid("אב");
	let texts =
		|runs: &[stencil_term::Run]| runs.iter().map(|run| run.text.as_str()).collect::<String>();
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert_eq!(texts(row.logical_runs().unwrap_or_default()), "אב");
		assert_eq!(row.shown(0), 1);
		assert_eq!(row.shown(1), 0);
		assert_eq!(row.logical(0), 1);
		assert!(row.reads_rtl(0));
	});
	term.borrow_mut().screen_mut().feed(b"\r\x1b[2Kplain");
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert_eq!(texts(row.runs.as_deref().unwrap_or_default()), "plain");
		assert_eq!(row.logical_runs(), row.runs.as_deref());
		assert_eq!(row.shown(0), 0);
		assert_eq!(row.shown(1), 1);
		assert_eq!(row.logical(0), 0);
		assert!(!row.reads_rtl(0));
	});
	term
		.borrow_mut()
		.screen_mut()
		.feed("\r\x1b[2Kשלום".as_bytes());
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		assert_eq!(texts(row.logical_runs().unwrap_or_default()), "שלום");
		assert_eq!(row.shown(0), 3);
		assert_eq!(row.shown(3), 0);
		assert_eq!(row.logical(0), 3);
		assert!(row.reads_rtl(0));
	});
	term.borrow_mut().screen_mut().feed(b"\x1b[2J");
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	handle.with_grid(&mut doc, |grid, doc| {
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let row = &cells.frame.rows[0];
		let runs = row.runs.as_deref().expect("set to the empty row");
		assert!(runs.is_empty(), "no stale runs");
		assert_eq!(row.logical_runs(), Some(runs));
		assert_eq!(row.shown(0), 0);
		assert_eq!(row.shown(2), 2);
		assert!(!row.reads_rtl(0));
	});
}

#[test]
fn prompt_bar_rows_do_not_reorder() {
	let mut screen = stencil_term::Screen::new(10, 1);
	screen.feed("אב".as_bytes());
	let runs = screen.runs(0);
	let plates = shape::Plates {
		strips: vec![shape::Strip {
			col:      0,
			cols:     1,
			mirrored: false,
			blocks:   Vec::new(),
		}],
		..shape::Plates::default()
	};
	let mut row = paint::Row::default();
	assert!(row.set_shaped(runs.clone(), plates.clone()));
	assert_eq!(row.runs.as_deref(), Some(runs.as_slice()));
	assert_eq!(row.logical_runs(), Some(runs.as_slice()));
	for col in 0..4 {
		assert_eq!(row.shown(col), col, "column {col}");
	}
	assert_eq!(row.plates(), &plates);
	assert!(!row.reads_rtl(0));
	// Clearing the plates makes it an ordinary row again: it reorders.
	assert!(row.set(runs.clone()));
	assert!(row.plates().strips.is_empty());
	assert_eq!(row.logical_runs(), Some(runs.as_slice()));
	assert_eq!(row.shown(0), 1);
	assert_eq!(row.shown(1), 0);
	assert!(row.reads_rtl(0));
}

#[test]
fn bidi_modes_reorder_main_screen_and_leave_alt_screen_visual_order() {
	let (mut doc, handle, _term) = drawn_grid("בא");
	let main = handle
		.with_grid(&mut doc, |grid, doc| {
			let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
			let row = &cells.frame.rows[0];
			(row.shown(0), row.shown(1))
		})
		.expect("mounted");
	assert_eq!(main, (1, 0), "automatic reorders the main screen");

	let (mut doc, handle, term) = drawn_grid("\x1b[?1049hבא");
	let alt = |doc: &mut Document, handle: GridHandle| {
		handle
			.with_grid(doc, |grid, doc| {
				let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
				let row = &cells.frame.rows[0];
				(row.shown(0), row.shown(1), row.logical(0), row.reads_rtl(0))
			})
			.expect("mounted")
	};
	assert_eq!(
		alt(&mut doc, handle),
		(0, 1, 0, false),
		"automatic leaves alternate-screen programs in their drawn order"
	);
	handle
		.with_grid(&mut doc, |grid, doc| {
			grid.set_options(doc, Options { bidi: BidiMode::Always, ..Options::default() });
			grid.draw(doc, &mut term.borrow_mut());
		})
		.expect("mounted");
	assert_eq!(alt(&mut doc, handle).0, 1, "always reorders every row");

	let (mut doc, handle, term) = drawn_grid("בא");
	handle
		.with_grid(&mut doc, |grid, doc| {
			grid.set_options(doc, Options { bidi: BidiMode::Off, ..Options::default() });
			grid.draw(doc, &mut term.borrow_mut());
		})
		.expect("mounted");
	let off = handle
		.with_grid(&mut doc, |grid, doc| {
			let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
			let row = &cells.frame.rows[0];
			(row.shown(0), row.shown(1))
		})
		.expect("mounted");
	assert_eq!(off, (0, 1), "off leaves every row in the program's order");
}

#[test]
fn a_composition_and_its_caret_show_where_the_cursor_is_drawn() {
	// Drawn `דגבא`, the cursor on `ב`, the second letter from the right.
	let (mut doc, handle, term) = drawn_grid("אבגד\x1b[2G");
	let caret = |grid: &Grid| {
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		(caret.at, caret.field)
	};
	handle.with_grid(&mut doc, |grid, _| {
		assert_eq!(caret(grid), (Some((0, 2)), Some((0, 2))));
		assert!(
			matches!(grid.cursor.covered, paint::Covered::Word { col: 2, .. }),
			"the letter as its row draws it"
		);
	});
	let input = handle.get(&doc).unwrap().input();
	doc.focus(input);
	doc.handle_input(stencil_ui::InputEvent::Preedit { text: String::from("xy"), cursor: None });
	handle.with_grid(&mut doc, |grid, doc| {
		grid.draw(doc, &mut term.borrow_mut());
		assert_eq!(caret(grid), (Some((0, 4)), Some((0, 4))), "after `xy`");
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let own = cells.frame.composed.expect("a composition");
		let runs = cells.frame.rows[own].runs.as_deref().expect("its runs");
		assert_eq!((runs[0].text.as_str(), runs[0].col), ("xy", 2));
	});
}

#[test]
fn cell_hit_rejects_points_outside_the_cells() {
	let (mut doc, handle, term) = drawn_grid("אב xy");
	handle.with_grid(&mut doc, |grid, doc| {
		let term = term.borrow();
		// Drawn `xy בא`: logical column 3 (`x`) shows at drawn column 0.
		let cell = grid.cell_rect(doc, 0, 3, 1).expect("a cell");
		let center = cell.center();
		assert_eq!(grid.cell_hit(doc, &term, center.x, center.y), Some((0, 3)));
		let origin = doc.rect(grid.drawn.rows_el).raw();
		let (cols, rows) = (term.screen().cols(), term.screen().rows());
		assert_eq!(grid.cell_hit(doc, &term, origin.x - 1.0, center.y), None);
		let right = origin.x + f32::from(cols) * cell.w + 0.5;
		assert_eq!(grid.cell_hit(doc, &term, right, center.y), None);
		let below = origin.y + f32::from(rows) * cell.h + 0.5;
		assert_eq!(grid.cell_hit(doc, &term, center.x, below), None);
	});
}

#[test]
fn a_right_to_left_preedit_caret_and_field_follow_its_leading_edge() {
	let (mut doc, handle, term) = drawn_grid("אבגד\x1b[1;6H");
	let input = handle.get(&doc).unwrap().input();
	doc.focus(input);
	doc.handle_input(stencil_ui::InputEvent::Preedit { text: String::from("אבג"), cursor: None });
	handle.with_grid(&mut doc, |grid, doc| {
		grid.draw(doc, &mut term.borrow_mut());
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		assert_eq!((caret.at, caret.field), (Some((0, 5)), Some((0, 5))));
		let cells = doc.painted::<Cells>(grid.drawn.rows_el).expect("cells");
		let own = cells.frame.composed.expect("a composition");
		let row = &cells.frame.rows[own];
		assert_eq!((row.shown(5), row.shown(6), row.shown(7)), (7, 6, 5));
		let runs = row.runs.as_deref().expect("drawn runs");
		assert_eq!(runs[0].col, 5);
		assert_eq!(row.logical_runs().expect("logical runs")[0].text, "אבג");
		assert_eq!(row.caret(5, 8), 5);
	});
	doc.handle_input(stencil_ui::InputEvent::Preedit {
		text:   String::from("אבג"),
		cursor: Some((2, 2)),
	});
	handle.with_grid(&mut doc, |grid, doc| {
		grid.draw(doc, &mut term.borrow_mut());
		let caret = grid.cursor.caret.as_ref().expect("a caret");
		assert_eq!(caret.at, Some((0, 7)));
		assert_eq!(caret.field, Some((0, 7)));
	});
}

#[test]
fn touch_handles_stand_at_the_ends_of_right_to_left_text() {
	// Drawn `הדג בא ab`: the last word shows first, at columns 0 to 2.
	let (mut doc, handle, term) = drawn_grid("ab אב גדה");
	let word = handle
		.with_grid(&mut doc, |grid, doc| grid.cell_rect(doc, 0, 7, 1).unwrap().center())
		.unwrap();
	touchsel::hold(&mut doc, handle.root(), word.x, word.y);
	doc.update(0.0);
	assert_eq!(term.borrow().screen().selection_text().as_deref(), Some("גדה"));
	let mut middle = |selector: &str| {
		let node = doc.query_all(selector).expect("a selector")[0];
		doc.rect(node).raw().center().x
	};
	let left = middle(".tv-tsel");
	assert!((middle(".tv-handle.start") - left - 3.0 * 8.0).abs() < 0.01, "its right edge");
	assert!((middle(".tv-handle.end") - left).abs() < 0.01, "its left edge");
}

/// A prompt Tern draws a bar above.
const BARRED_PROMPT: &str = "\x1b_npp;s;{\"status\":0}\x1b\\\x1b]133;A\x07  \x1b]133;B\x07";

/// `command` run at a prompt, its line drawn as `rows`, and `lines` lines of
/// its output.
fn running(command: &str, rows: &str, lines: usize) -> String {
	let cmdline = command.replace(' ', "%20").replace('\n', "%0A");
	let output = "a line\r\n".repeat(lines);
	format!("{BARRED_PROMPT}{rows}\r\n\x1b]133;C;cmdline_url={cmdline}\x07{output}")
}

/// 24 rows of 17 px with command blocks on, drawn after `output`.
fn command_blocks_grid(output: &str) -> (Document, GridHandle, Rc<RefCell<Terminal>>) {
	command_blocks_on(stencil_term::Screen::new(80, 24), Silent, output)
}

/// [`command_blocks_grid`] on `screen`, 24 rows of 80 columns, its program
/// behind `link`.
fn command_blocks_on(
	mut screen: stencil_term::Screen,
	link: impl stencil_term::Link + 'static,
	output: &str,
) -> (Document, GridHandle, Rc<RefCell<Terminal>>) {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 408.0, 1.0);
	let body = doc.body();
	screen.set_surface_env(stencil_term::SurfaceEnv { keep_commands: true, ..screen.surface_env() });
	screen.feed(output.as_bytes());
	let term = Rc::new(RefCell::new(Terminal::remote(screen, link, &stencil_term::Inbox::new())));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	doc.set_style(handle.root(), "width:800px;height:408px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.set_options(doc, Options { command_blocks: true, ..Options::default() });
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
	});
	draw_settled(&mut doc, handle);
	(doc, handle, term)
}

/// Draws the grid and lays it out, twice: the second on settled sizes.
fn draw_settled(doc: &mut Document, handle: GridHandle) {
	for _ in 0..2 {
		handle.with(doc, |grid, doc, term| grid.draw(doc, term.expect("a terminal")));
		doc.update(doc.now);
	}
}

/// The commands leading a toolbar.
fn pinned_commands(doc: &Document) -> Vec<NodeId> {
	doc.query_all(".tv-cmd:not(.gone):not(.bare) .tv-cmd-line:not(.gone)")
		.expect("selector")
}

/// Plays `frames` frames 16 ms apart, `before` ahead of each.
fn play(doc: &mut Document, handle: GridHandle, frames: usize, mut before: impl FnMut(usize)) {
	for frame in 0..frames {
		before(frame);
		doc.update(doc.now + 16.0);
		handle.with(doc, |grid, doc, term| grid.tick(doc, term, true));
	}
	draw_settled(doc, handle);
}

/// The view's top is the prompt the scrollback starts with, and no toolbar
/// stands in for its command.
#[track_caller]
fn assert_at_first_prompt(doc: &mut Document, handle: GridHandle) {
	handle.with_grid(doc, |grid, _| {
		let layout = &grid.view.layout;
		let prompt = layout.y(layout.first);
		assert!((grid.view.scroll - prompt).abs() < 1.0, "{} at {prompt}", grid.view.scroll);
	});
	assert!(pinned_commands(doc).is_empty(), "the command shows itself");
}

/// The toolbar at the view's top leads with its command once no row of the
/// command shows: on one line that keeps both its ends, whole in the
/// accessible name, its buttons in place however narrow the pane, and a press
/// goes back to it.
#[test]
fn a_pinned_toolbar_names_its_command_once_none_of_it_shows() {
	let long = format!("echo {}", "word  ".repeat(60).trim_end());
	let command = format!("{long}\necho two");
	let ran = running(&command, "first row\r\nsecond row", 80);
	let (mut doc, handle, term) =
		command_blocks_grid(&format!("{ran}\x1b]133;D;0\x07{BARRED_PROMPT}"));
	let first = i64::from(term.borrow().screen().rows()) - 1 - 82;
	let draw = |doc: &mut Document| draw_settled(doc, handle);
	// The view's top on range row `row`.
	let top = |doc: &mut Document, row: i64| {
		handle.with(doc, |grid, doc, term| {
			let to = grid.view.layout.y(row);
			grid.scroll_to(doc, term.expect("a terminal"), to);
		});
		draw(doc);
	};
	let lines = pinned_commands;
	let [line] = lines(&doc)[..] else {
		panic!("the command leads the toolbar");
	};
	let text = doc.text_content(line);
	assert!(text.starts_with("echo word word ") && text.ends_with(" word echo two"), "{text}");
	assert!(text.contains('…') && !text.contains('\n'), "{text}");
	let drawn = doc
		.node(doc.children(line)[0])
		.layout()
		.inline
		.as_deref()
		.expect("a line of text");
	let runs = &drawn.paragraph.lines[0].runs;
	assert_eq!(runs.first().map(|run| run.text_range.start), Some(0), "its start is drawn");
	assert_eq!(runs.last().map(|run| run.text_range.end), Some(text.len()), "and its end");
	let label = doc
		.attr(line, "aria-label")
		.and_then(stencil_ui::AttrValue::text);
	assert_eq!(label.as_deref(), Some(command.as_str()));

	top(&mut doc, first + 2);
	assert_eq!(lines(&doc).len(), 1, "its output's first row is the view's top one");
	top(&mut doc, first + 1);
	assert!(lines(&doc).is_empty(), "its second row still shows");
	top(&mut doc, first);
	assert!(lines(&doc).is_empty(), "its prompt shows");

	for width in [800.0_f32, 120.0] {
		doc.style(handle.root())
			.set(stencil_ui::css::Property::Width, width);
		handle.with(&mut doc, |grid, doc, term| {
			grid.scroll_to_end(doc, term.expect("a terminal"));
		});
		draw(&mut doc);
		let view = doc.rect(handle.root()).raw();
		let row = doc.rect(lines(&doc)[0]).raw();
		assert!(row.h <= 18.0, "one line: {row:?}");
		assert!(row.x >= view.x, "cut to the pane: {row:?} in {view:?}");
		let buttons = doc
			.query_all(".tv-cmd:not(.gone):not(.bare) .tv-cmd-btn:not(.gone)")
			.expect("selector");
		assert_eq!(buttons.len(), 2);
		for button in buttons {
			let at = doc.rect(button).raw();
			assert!((at.w - 16.0).abs() < 0.1, "{at:?} at {width}");
			assert!(at.x >= view.x && at.x + at.w <= view.x + view.w, "{at:?} in {view:?}");
			assert!(row.x + row.w <= at.x + 0.1, "the command ends before {at:?}: {row:?}");
		}
	}

	term.borrow_mut().screen_mut().feed(b"\x1b[?1049h");
	draw(&mut doc);
	assert!(lines(&doc).is_empty(), "a full-screen program");
	term.borrow_mut().screen_mut().feed(b"\x1b[?1049l");
	draw(&mut doc);

	let line = lines(&doc)[0];
	doc.click(line);
	play(&mut doc, handle, 60, |_| {});
	assert_at_first_prompt(&mut doc, handle);
}

/// A press on the command goes back to its prompt while it still prints,
/// whether its output is drawn before the glide's first step or not yet
/// drawn at one of them.
#[test]
fn a_pinned_command_pressed_while_it_prints_goes_back_to_its_prompt() {
	let (mut doc, handle, term) = command_blocks_grid(&running("make", "make", 100));
	let [line] = pinned_commands(&doc)[..] else {
		panic!("the command leads the toolbar");
	};
	doc.click(line);
	let print = |lines: usize| {
		let output = "a line\r\n".repeat(lines);
		term.borrow_mut().screen_mut().feed(output.as_bytes());
	};
	print(30);
	draw_settled(&mut doc, handle);
	play(&mut doc, handle, 60, |_| print(1));
	assert_at_first_prompt(&mut doc, handle);
}

/// So it does when output past its budget leaves the scrollback on the way,
/// or the command ends and its output folds: both take lines out between the
/// prompt and the view.
#[test]
fn a_pinned_command_is_reached_while_its_output_leaves_the_scrollback() {
	for ends in [false, true] {
		let config =
			stencil_term::Config { fold_long_output: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		let fold_lines = std::num::NonZeroU32::new(1000);
		screen.set_surface_env(stencil_term::SurfaceEnv { fold_lines, ..screen.surface_env() });
		let (mut doc, handle, term) =
			command_blocks_on(screen, Silent, &running("make", "make", 1200));
		let [line] = pinned_commands(&doc)[..] else {
			panic!("the command leads the toolbar");
		};
		let feed = |output: &str| term.borrow_mut().screen_mut().feed(output.as_bytes());
		doc.click(line);
		play(&mut doc, handle, 1, |_| {});
		handle.with(&mut doc, |grid, _, term| {
			let offset = term.expect("a terminal").screen().display_offset();
			assert!(offset > 0 && grid.scrolling.glide.is_some(), "on its way, {offset} lines back");
		});
		let generation = term.borrow().screen().history_generation();
		if ends {
			feed(&format!("\x1b]133;D;0\x07{}", running("next", "next", 100)));
		} else {
			feed(&"a line\r\n".repeat(300));
		}
		assert_ne!(term.borrow().screen().history_generation(), generation, "lines left");
		play(&mut doc, handle, 60, |_| {
			if !ends {
				feed(&"a line\r\n".repeat(300));
			}
		});
		assert_at_first_prompt(&mut doc, handle);
	}
}

/// Older scrollback arriving on the way gives the prompt another line number
/// and may put another prompt on its old one: the glide ends rather than go
/// there, and a second press goes on.
#[test]
fn a_pinned_command_pressed_as_older_scrollback_arrives_never_goes_to_another() {
	let first = running("first", "first", 30);
	let (mut doc, handle, term) =
		command_blocks_grid(&format!("{first}\x1b]133;D;0\x07{}", running("make", "make", 100)));
	let press = |doc: &mut Document| {
		let [line] = pinned_commands(doc)[..] else {
			panic!("the command leads the toolbar");
		};
		let label = doc.attr(line, "aria-label");
		assert_eq!(label.and_then(stencil_ui::AttrValue::text).as_deref(), Some("make"));
		doc.click(line);
	};
	let prompt = {
		let term = term.borrow();
		let row = term.screen().last_prompt(-1000..0).expect("make's prompt");
		term.screen().abs_row_at_range(row)
	};
	press(&mut doc);
	play(&mut doc, handle, 1, |_| {});
	handle.with_grid(&mut doc, |grid, _| assert!(grid.scrolling.glide.is_some(), "on its way"));

	// Another command's prompt, as many lines down the older page.
	let mut older = stencil_term::Screen::new(80, 24);
	let above = "a line\r\n".repeat(usize::try_from(prompt).expect("a row"));
	older.feed(format!("{above}{}", running("other", "other", 100)).as_bytes());
	let added = {
		let mut term = term.borrow_mut();
		let screen = term.screen_mut();
		let pushed = screen.lines_pushed();
		screen
			.restore_history(&older.save_history())
			.expect("a page");
		let row = prompt.wrapping_sub(screen.lines_pushed()).cast_signed();
		assert_eq!(screen.prompt_rows(row..row + 1).count(), 1, "another prompt has its number");
		screen.lines_pushed() - pushed
	};
	play(&mut doc, handle, 60, |_| {});

	press(&mut doc);
	play(&mut doc, handle, 60, |_| {});
	assert!(pinned_commands(&doc).is_empty(), "the command shows itself");
	let row = (prompt + added)
		.wrapping_sub(term.borrow().screen().lines_pushed())
		.cast_signed();
	handle.with_grid(&mut doc, |grid, _| {
		let to = grid.view.layout.y(row);
		assert!((grid.view.scroll - to).abs() < 1.0, "{} at {to}", grid.view.scroll);
	});
}

/// The command pressed from the keyboard hands the keys back to the program
/// as it goes; a pointer's press leaves them where they were.
#[test]
fn a_pinned_command_gives_the_keyboard_back_once_it_goes() {
	use stencil_ui::{InputEvent, Physical, Pointer};
	for keyboard in [true, false] {
		let sent = Arc::new(Mutex::new(Vec::new()));
		let screen = stencil_term::Screen::new(80, 24);
		let (mut doc, handle, _term) =
			command_blocks_on(screen, Recorder(sent.clone()), &running("make", "make", 100));
		let [line] = pinned_commands(&doc)[..] else {
			panic!("the command leads the toolbar");
		};
		let enter = InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Physical::default(),
		};
		if keyboard {
			doc.focus(line);
			doc.handle_input(enter.clone());
		} else {
			let other = doc.create(Tag::Button);
			doc.append(doc.body(), other);
			doc.focus(other);
			let at = doc.rect(line).raw().center();
			let (x, y, pointer, mods) = (at.x, at.y, Pointer::MOUSE, Modifiers::default());
			let button = PointerButton::Primary;
			doc.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
			doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
			doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
			play(&mut doc, handle, 60, |_| {});
			assert_at_first_prompt(&mut doc, handle);
			assert_eq!(doc.focused(), Some(other), "a click moves no focus");
			continue;
		}
		play(&mut doc, handle, 60, |_| {});
		assert_at_first_prompt(&mut doc, handle);
		sent.lock().clear();
		doc.handle_input(InputEvent::Text("ls".into()));
		doc.handle_input(enter);
		assert_eq!(String::from_utf8_lossy(&sent.lock()), "ls\r");
	}
}

/// A toolbar's button that goes while its block stays, as Fold does once an
/// image is placed, or with every block as they are turned off, hands the
/// keys back to the program; one that still shows keeps them.
#[test]
fn a_toolbar_button_gives_the_keyboard_back_once_it_goes() {
	use stencil_ui::{InputEvent, Physical};
	let image = "\x1b_Ga=T,q=2,f=32,s=1,v=1,c=4,r=1,C=1,i=1;AP8A/w==\x1b\\";
	for (button, off, goes) in [(2, false, true), (1, false, false), (1, true, true)] {
		let config =
			stencil_term::Config { fold_long_output: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		let fold_lines = std::num::NonZeroU32::new(1000);
		screen.set_surface_env(stencil_term::SurfaceEnv { fold_lines, ..screen.surface_env() });
		let sent = Arc::new(Mutex::new(Vec::new()));
		let output =
			format!("{}\x1b]133;D;0\x07{}", running("make", "make", 80), running("next", "next", 5));
		let (mut doc, handle, term) = command_blocks_on(screen, Recorder(sent.clone()), &output);
		let [line] = pinned_commands(&doc)[..] else {
			panic!("the finished command leads the toolbar");
		};
		let bar = doc.ancestors(line).next().expect("its toolbar");
		let buttons: Vec<_> = doc
			.children(bar)
			.iter()
			.copied()
			.filter(|&el| doc.has_class(el, "tv-cmd-btn"))
			.collect();
		assert!(!doc.has_class(buttons[2], "gone"), "its output can fold");
		doc.focus(buttons[button]);
		assert_eq!(doc.focused(), Some(buttons[button]));

		if off {
			handle.with_grid(&mut doc, |grid, doc| grid.set_options(doc, Options::default()));
		} else {
			term.borrow_mut().screen_mut().feed(image.as_bytes());
		}
		draw_settled(&mut doc, handle);
		if !off {
			assert_eq!(pinned_commands(&doc), [line], "its block stays");
			assert!(doc.has_class(buttons[2], "gone"), "it can't fold beside an image");
		}
		if !goes {
			assert_eq!(doc.focused(), Some(buttons[button]), "a button that shows keeps the keys");
			continue;
		}
		sent.lock().clear();
		doc.handle_input(InputEvent::Text("ls".into()));
		doc.handle_input(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Physical::default(),
		});
		assert_eq!(String::from_utf8_lossy(&sent.lock()), "ls\r", "button {button}, off: {off}");
	}
}

/// A press on the command while a flick still coasts ends the flick and goes
/// back to the prompt.
#[test]
fn a_pinned_command_pressed_while_a_flick_coasts_goes_back_to_its_prompt() {
	let (mut doc, handle, _term) = command_blocks_grid(&running("make", "make", 1000));
	handle.with_grid(&mut doc, |grid, doc| {
		let mut lift = Event::new(EventKind::PointerUp, grid.root);
		lift.momentum = ScrollPhase::Changed;
		grid.fingers.coast = Some(Coast { speed: -1.0, last: doc.now, lift });
	});
	play(&mut doc, handle, 3, |_| {});
	handle.with_grid(&mut doc, |grid, _| {
		assert!(!grid.follows() && grid.fingers.coast.is_some(), "the flick coasts");
	});
	let [line] = pinned_commands(&doc)[..] else {
		panic!("the command leads the toolbar");
	};
	doc.click(line);
	play(&mut doc, handle, 60, |_| {});
	assert_at_first_prompt(&mut doc, handle);
}

/// A finger never hovers, so it finds no toolbar: its tap where the command
/// would be is the output's, on a screen of any width. A mouse's press there
/// goes back.
#[test]
fn a_tap_does_not_press_a_pinned_command_that_does_not_show() {
	let (mut doc, handle, _term) = command_blocks_grid(&running("make", "make", 100));
	let [line] = pinned_commands(&doc)[..] else {
		panic!("the command leads the toolbar");
	};
	let at = doc.rect(line).raw().center();
	let finger = stencil_ui::Pointer {
		kind: stencil_ui::PointerType::Touch,
		id: 7,
		..stencil_ui::Pointer::MOUSE
	};
	let press = |doc: &mut Document, pointer: stencil_ui::Pointer| {
		let (x, y) = (at.x, at.y);
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		doc.handle_input(stencil_ui::InputEvent::PointerDown {
			x,
			y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		doc.handle_input(stencil_ui::InputEvent::PointerUp { x, y, button, pointer, mods });
		handle
			.with_grid(doc, |grid, _| grid.scrolling.glide.is_some())
			.expect("a grid")
	};
	assert!(!press(&mut doc, finger), "the tap leaves the view");
	doc.handle_input(stencil_ui::InputEvent::PointerMove {
		x:       at.x,
		y:       at.y,
		pointer: stencil_ui::Pointer::MOUSE,
		mods:    Modifiers::default(),
	});
	assert!(press(&mut doc, stencil_ui::Pointer::MOUSE), "the shown command takes the press");
}

/// Resting on the command shows a tooltip only for what its line leaves out.
#[test]
fn a_pinned_command_has_a_tooltip_only_while_its_line_leaves_some_out() {
	let wide = format!("cargo test {}--last", "word ".repeat(30));
	let past = format!("cargo test {}--last", "word ".repeat(80));
	let cases = [
		("seq 1 120", None),
		(wide.as_str(), Some(wide.as_str())),
		(past.as_str(), Some(past.as_str())),
		("echo one\necho  two", Some("echo one\necho \u{a0}two")),
	];
	for (command, want) in cases {
		let (mut doc, ..) = command_blocks_grid(&running(command, "typed", 80));
		let [line] = pinned_commands(&doc)[..] else {
			panic!("{command} leads the toolbar");
		};
		let at = doc.rect(line).raw().center();
		// Onto the command's block, which shows the toolbar, then on it.
		for x in [at.x - 1.0, at.x] {
			doc.handle_input(stencil_ui::InputEvent::PointerMove {
				x,
				y: at.y,
				pointer: stencil_ui::Pointer::MOUSE,
				mods: Modifiers::default(),
			});
		}
		assert!(doc.hovered_within(line).is_some(), "{command}: the pointer is on it");
		doc.update(doc.now + 1000.0);
		let tip = doc.input().tooltip().map(|tip| tip.text.as_str());
		assert_eq!(tip, want, "{command}");
	}
}

/// A middle press scrolls the scrollback where the host has the gesture; a
/// program tracking the mouse gets the button instead, and one that starts
/// tracking it during a scroll ends that without being sent its travel.
#[test]
fn a_middle_press_scrolls_the_scrollback_unless_the_program_takes_the_mouse() {
	use stencil_ui::{HostRequest, InputEvent, Pointer};
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let inbox = stencil_term::Inbox::new();
	let mut screen = stencil_term::Screen::new(80, 24);
	for i in 0..200 {
		screen.feed(format!("line {i}\r\n").as_bytes());
	}
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent.clone()), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	doc.set_style(handle.root(), "width:800px;height:600px");
	handle.with_grid(&mut doc, |grid, doc| {
		grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
		grid.draw(doc, &mut term.borrow_mut());
	});
	let mut now = 0.0;
	doc.update(now);
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(now);
	let mut play = |doc: &mut Document| {
		for _ in 0..30 {
			now += 16.0;
			doc.update(now);
			doc.run_callbacks();
		}
	};
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Auxiliary);
	let press = InputEvent::PointerDown { x: 200.0, y: 300.0, button, clicks: 1, pointer, mods };
	let release = InputEvent::PointerUp { x: 200.0, y: 300.0, button, pointer, mods };
	let up = InputEvent::PointerMove { x: 200.0, y: 150.0, pointer, mods };
	let scrolled = || term.borrow().screen().display_offset();
	let mut requests = Vec::new();

	// Without the gesture the press asks for the primary selection.
	doc.handle_input(press.clone());
	doc.handle_input(release.clone());
	doc.drain_host_requests(&mut requests);
	assert!(requests.contains(&HostRequest::PastePrimary));
	assert!(!doc.middle_scrolling());

	let mut config = *doc.host_config();
	config.caps.middle_scroll = true;
	doc.set_host_config(config);
	requests.clear();
	doc.handle_input(press.clone());
	doc.handle_input(release.clone());
	doc.handle_input(up.clone());
	play(&mut doc);
	assert!(scrolled() > 0, "back into the scrollback");
	doc.drain_host_requests(&mut requests);
	assert!(!requests.contains(&HostRequest::PastePrimary));
	assert!(sent.lock().is_empty());

	// The program turns on mouse tracking meanwhile.
	term
		.borrow_mut()
		.screen_mut()
		.feed(b"\x1b[?1000h\x1b[?1006h");
	play(&mut doc);
	assert!(!doc.middle_scrolling());
	assert!(sent.lock().is_empty(), "no wheel reports: {:?}", sent.lock());

	// Its own middle click.
	doc.handle_input(press);
	doc.handle_input(release);
	assert!(!doc.middle_scrolling());
	let reports = String::from_utf8(sent.lock().clone()).unwrap();
	assert!(reports.starts_with("\x1b[<1;") && reports.ends_with('m'), "{reports:?}");
}

#[test]
fn gone_surface_block_hides_layout_and_drops_windowed_retention() {
	<stencil_effects::Effects as stencil_ui::Plugin>::register();
	<stencil_kit::Kit as stencil_ui::Plugin>::register();
	let mut doc = Document::new();
	doc.add_compiled(&SHEET);
	doc.set_viewport(800.0, 600.0, 1.0);
	let body = doc.body();
	let sent = Arc::new(Mutex::new(Vec::new()));
	let inbox = stencil_term::Inbox::new();
	let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
	let mut screen = stencil_term::Screen::with_config(80, 24, config);
	// Create an inline surface at row 0, then enter alt-screen so its block
	// becomes `.gone`.
	screen.feed(b"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"flow\"}\x1b\\");
	let key = screen
		.surfaces()
		.iter()
		.next()
		.expect("inline surface")
		.key();
	let term = Rc::new(RefCell::new(Terminal::remote(screen, Recorder(sent), &inbox)));
	let handle = GridHandle::mount(&mut doc, body, term.clone());
	doc.set_style(handle.root(), "width:800px;height:600px");

	let (block_el, child_el) = handle
		.with_grid(&mut doc, |grid, doc| {
			let block = grid.block(doc, key);
			let child = doc.create(Tag::Div);
			doc.set_style(child, "width:600px;height:120px;background:#234");
			doc.append(block, child);
			grid.adopt_cell(doc, Cell(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 }));
			grid.draw(doc, &mut term.borrow_mut());
			(block, child)
		})
		.expect("grid");
	doc.update(0.0);
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(16.0);
	assert!(!doc.has_class(block_el, "gone"), "anchored block is shown");
	assert!(doc.node(block_el).layout().has_box, "shown block is laid out");
	let gpu = stencil_ui::gfx::Gpu::new().ok();
	let mut renderer = gpu.as_ref().map(stencil_ui::gfx::Renderer::new);
	if let (Some(gpu), Some(renderer)) = (gpu.as_ref(), renderer.as_mut()) {
		doc.scene(gpu, renderer);
		assert!(doc.fragment(child_el).is_some(), "shown block child records a windowed fragment");
	}

	// Switch to alt screen: the inline block has no anchor and becomes `.gone`.
	term.borrow_mut().screen_mut().feed(b"\x1b[?1049h");
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(32.0);
	assert!(doc.has_class(block_el, "gone"), "unanchored block gets .gone");
	assert!(!doc.node(block_el).layout().has_box, ".tv-block.gone is display: none");
	if let (Some(gpu), Some(renderer)) = (gpu.as_ref(), renderer.as_mut()) {
		doc.scene(gpu, renderer);
		assert!(doc.fragment(child_el).is_none(), "gone block drops fragment retention");
	}

	// Leave alt screen: the block restores layout and windowed retention.
	term.borrow_mut().screen_mut().feed(b"\x1b[?1049l");
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(48.0);
	handle.with_grid(&mut doc, |grid, doc| grid.draw(doc, &mut term.borrow_mut()));
	doc.update(64.0);
	assert!(!doc.has_class(block_el, "gone"), "returning to main screen clears .gone");
	assert!(doc.node(block_el).layout().has_box, "restored block lays out again");
	if let (Some(gpu), Some(renderer)) = (gpu.as_ref(), renderer.as_mut()) {
		doc.scene(gpu, renderer);
		assert!(doc.fragment(child_el).is_some(), "restored block regains fragment retention");
	}
}

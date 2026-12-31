//! ui-bench on StencilKit: the six pages of `bench/perf/SPEC.md` built on
//! `stencil-ui`'s retained DOM, styled by `shared/bench.css` alone and run by
//! the standard app runtime (`#[stencil_window::app]`).
//!
//! ```text
//! ui-bench-stencil --case <startup|list|list-idiomatic|text|grid|anim> [--frames N]
//!                  [--idle-ms MS] [--unthrottled] [--shot PATH]
//! ```
//!
//! Every per-frame state comes from `shared/data.rs`; protocol events go to
//! standard output as JSON lines (SPEC "Protocol").

use std::{path::Path, rc::Rc, time::Instant};

use serde_json::json;
use stencil_trace::{errln, outln};
use stencil_ui::{
	Document, ItemSelection, Items, NodeId, NodeKind, Tag,
	css::{Property, Transform},
	sheet,
};
use stencil_window::{
	Chrome, Doc, GpuPolicy, Mode, RenderOptions, Size, Vec2, WindowOptions, perf,
};

#[allow(dead_code, reason = "the data contract serves every app; this one reads part of it")]
#[allow(
	clippy::decimal_bitwise_operands,
	reason = "mulberry32's constants are written as in data.js, which the port mirrors"
)]
#[path = "../../shared/data.rs"]
mod data;

/// Geist, upright (variable weight).
const GEIST: &[u8] = include_bytes!("../../../../lib/theme-geist/fonts/GeistVariable.ttf");
/// Geist, italic (variable weight).
const GEIST_ITALIC: &[u8] =
	include_bytes!("../../../../lib/theme-geist/fonts/GeistItalicVariable.ttf");

/// `.avatar` with each palette class.
const AVATARS: [&str; 8] = [
	"avatar c0",
	"avatar c1",
	"avatar c2",
	"avatar c3",
	"avatar c4",
	"avatar c5",
	"avatar c6",
	"avatar c7",
];
/// `.card` with each palette class.
const CARDS: [&str; 8] =
	["card c0", "card c1", "card c2", "card c3", "card c4", "card c5", "card c6", "card c7"];
/// The palette classes.
const PALETTE: [&str; 8] = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"];

/// A benchmark page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
	/// A settings page; measures launch and idle.
	Startup,
	/// 10,000 rows, all in the tree, scrolled.
	List,
	/// 10,000 rows in the engine's virtual container, scrolled.
	ListIdiomatic,
	/// Styled prose reflowed to a new width every frame.
	Text,
	/// A ticker grid updated in place.
	Grid,
	/// Cards moved by transform and opacity.
	Anim,
}

impl Case {
	/// The case named `name` on the command line.
	fn parse(name: &str) -> Option<Self> {
		Some(match name {
			"startup" => Self::Startup,
			"list" => Self::List,
			"list-idiomatic" => Self::ListIdiomatic,
			"text" => Self::Text,
			"grid" => Self::Grid,
			"anim" => Self::Anim,
			_ => return None,
		})
	}

	/// Its command-line name.
	const fn name(self) -> &'static str {
		match self {
			Self::Startup => "startup",
			Self::List => "list",
			Self::ListIdiomatic => "list-idiomatic",
			Self::Text => "text",
			Self::Grid => "grid",
			Self::Anim => "anim",
		}
	}
}

/// What a case changes per frame.
enum Scene {
	/// Nothing: `startup` idles.
	Still,
	/// The scrolling `.list`.
	List(NodeId),
	/// The `.doc` whose width follows the frame.
	Text(NodeId),
	/// The ticker: its state, each cell's element and text node, and the
	/// cells the last step touched.
	Grid {
		/// Cell values and directions.
		state:   data::Grid,
		/// Each `.cell`, row-major.
		cells:   Vec<NodeId>,
		/// Each cell's text node.
		texts:   Vec<NodeId>,
		/// Indices the last step touched.
		changed: Vec<usize>,
	},
	/// Every `.card`.
	Anim(Vec<NodeId>),
}

impl Scene {
	/// Applies frame `k`'s state.
	fn apply(&mut self, ui: &mut Document, k: u32) {
		match self {
			Self::Still => {},
			Self::List(list) => ui.set_scroll(*list, 0.0, data::list_scroll(k) as f32),
			Self::Text(doc) => {
				ui.style(*doc)
					.set(Property::Width, data::text_width(k) as f32);
			},
			Self::Grid { state, cells, texts, changed } => {
				state.step(k, changed);
				for &i in changed.iter() {
					ui.set_text(texts[i], &data::cents(state.cents[i]));
					let dir = state.dirs[i];
					ui.toggle_class(cells[i], "up", dir > 0);
					ui.toggle_class(cells[i], "down", dir < 0);
				}
			},
			Self::Anim(cards) => {
				for (i, &card) in (0..).zip(cards.iter()) {
					pose(ui, card, &data::anim_pose(i, k));
				}
			},
		}
	}
}

/// Where the run is.
enum Phase {
	/// Waiting for the first frame to be presented.
	Launching,
	/// Applying frames: the next frame, when frame 0's callback ran, when
	/// the last callback ran, and the gaps between callbacks.
	Running {
		/// The next frame to apply.
		next:      u32,
		/// Frame 0's callback.
		t0:        Instant,
		/// The previous callback.
		last:      Instant,
		/// Gaps between consecutive callbacks (ms).
		intervals: Vec<f64>,
	},
	/// `startup` idling until document time `until` (ms) since `t0`.
	Idling {
		/// Document time the idle ends.
		until: f64,
		/// When it started.
		t0:    Instant,
	},
	/// `done` printed: idle until SIGTERM.
	Done,
}

/// Runs frames without vsync (`--unthrottled`): unpaced, presenting without
/// blocking.
struct Unthrottled;

impl GpuPolicy for Unthrottled {
	fn render_options(&mut self) -> RenderOptions {
		RenderOptions { vsync: false, paced: false, ..RenderOptions::default() }
	}
}

/// The benchmark app: one page and its run.
pub struct Bench {
	/// The document.
	ui:          Document,
	/// The page.
	case:        Case,
	/// What changes per frame.
	scene:       Scene,
	/// Frames to run.
	frames:      u32,
	/// `startup`'s idle time after the first frame (ms).
	idle_ms:     f64,
	/// A headless session (`--shot`): frame 0 only, no events.
	headless:    bool,
	/// `--unthrottled`.
	unthrottled: Option<Unthrottled>,
	/// Where the run is.
	phase:       Phase,
	/// `first_frame` was printed.
	announced:   bool,
}

impl Bench {
	/// Prints `first_frame` in the first callback after the launch turned
	/// interactive; whether it was printed.
	fn announce(&mut self) -> bool {
		if !self.announced && !self.headless && perf::interactive() {
			self.announced = true;
			// The window's own size and scale, as its last resize gave
			// them to the document.
			emit(&json!({
				"ev": "first_frame",
				"scale": self.ui.scale,
				"width": self.ui.viewport.w,
				"height": self.ui.viewport.h,
			}));
		}
		self.announced
	}

	/// Advances the run at callback time `at`; whether to draw the next frame.
	fn run(&mut self, at: Instant) -> bool {
		if !self.announce() {
			return true;
		}
		match &mut self.phase {
			Phase::Launching => {
				if self.case == Case::Startup {
					let until = self.ui.now + self.idle_ms;
					self.ui.wake_at(until);
					self.phase = Phase::Idling { until, t0: at };
					return false;
				}
				self.phase = Phase::Running {
					next:      0,
					t0:        at,
					last:      at,
					intervals: Vec::with_capacity(self.frames as usize),
				};
				self.run(at)
			},
			Phase::Running { next, t0, last, intervals } => {
				if *next == 0 {
					*t0 = at;
					emit(&json!({ "ev": "start" }));
				} else {
					intervals.push(ms(at - *last));
				}
				*last = at;
				if *next == self.frames {
					let mut done = json!({
						"ev": "done",
						"frames": self.frames,
						"wall_ms": ms(at - *t0),
						"intervals_ms": intervals,
					});
					if let Scene::Grid { texts, .. } = &self.scene {
						done["final"] = json!(data::fnv1a(texts.iter().map(|&t| text_of(&self.ui, t))));
					}
					emit(&done);
					self.phase = Phase::Done;
					return false;
				}
				self.scene.apply(&mut self.ui, *next);
				*next += 1;
				true
			},
			Phase::Idling { until, t0 } => {
				if self.ui.now >= *until {
					emit(
						&json!({ "ev": "done", "frames": 0, "wall_ms": ms(at - *t0), "intervals_ms": [] }),
					);
					self.phase = Phase::Done;
				}
				false
			},
			Phase::Done => false,
		}
	}
}

impl Doc for Bench {
	fn ui(&mut self) -> &mut Document {
		&mut self.ui
	}

	fn gpu(&mut self) -> Option<&mut dyn GpuPolicy> {
		self.unthrottled.as_mut().map(|u| u as &mut dyn GpuPolicy)
	}

	/// A wake: the launch may turn interactive on one, before the next frame.
	fn refresh(&mut self) {
		self.announce();
	}

	/// The frame callback: once per produced frame while the run asks for
	/// the next.
	fn tick(&mut self, _now_ms: f64) -> bool {
		!self.headless && self.run(Instant::now())
	}
}

/// Milliseconds in `d`, to the microsecond.
fn ms(d: std::time::Duration) -> f64 {
	(d.as_secs_f64() * 1e6).round() / 1e3
}

/// Prints one protocol event (stdout is line-buffered: flushed per line).
fn emit(event: &serde_json::Value) {
	outln!("{event}");
}

/// The text of text node `id`.
fn text_of(ui: &Document, id: NodeId) -> &str {
	match &ui.node(id).kind {
		NodeKind::Text(text) => text,
		NodeKind::Element(_) => "",
	}
}

/// Every text node's text under `id`, in document order.
fn dom_texts<'a>(ui: &'a Document, id: NodeId, out: &mut Vec<&'a str>) {
	match &ui.node(id).kind {
		NodeKind::Text(text) => out.push(text),
		NodeKind::Element(_) => {
			for &child in ui.children(id) {
				dom_texts(ui, child, out);
			}
		},
	}
}

/// Elements in the subtree at `id`.
fn elements(ui: &Document, id: NodeId) -> usize {
	match ui.node(id).kind {
		NodeKind::Text(_) => 0,
		NodeKind::Element(_) => {
			1 + ui
				.children(id)
				.iter()
				.map(|&c| elements(ui, c))
				.sum::<usize>()
		},
	}
}

/// Appends a `div` of `classes` to `parent`.
fn div(ui: &mut Document, parent: NodeId, classes: &str) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.add_classes(node, classes);
	ui.append(parent, node);
	node
}

/// Appends a `div` of `classes` holding one text node to `parent`.
fn label(ui: &mut Document, parent: NodeId, classes: &str, text: &str) -> NodeId {
	let node = div(ui, parent, classes);
	let text = ui.create_text(text);
	ui.append(node, text);
	node
}

/// Moves `card` to `pose` (`transform: translate(x, y); opacity: o`).
fn pose(ui: &mut Document, card: NodeId, pose: &data::Pose) {
	ui.style(card)
		.set(Property::Transform, Transform::translate(pose.x as f32, pose.y as f32))
		.set(Property::Opacity, pose.opacity as f32);
}

/// Builds the `startup` page into `app`.
fn build_startup(ui: &mut Document, app: NodeId) {
	let page = data::startup();
	label(ui, app, "titlebar", page.title);
	let body = div(ui, app, "body");
	let sidebar = div(ui, body, "sidebar");
	for (i, nav) in page.nav.iter().enumerate() {
		label(ui, sidebar, if i == 0 { "nav active" } else { "nav" }, nav);
	}
	let content = div(ui, body, "content");
	for section in &page.sections {
		label(ui, content, "section-title", section.title);
		for setting in &section.settings {
			let row = div(ui, content, "setting");
			let text = div(ui, row, "setting-text");
			label(ui, text, "setting-label", &setting.label);
			label(ui, text, "setting-desc", &setting.desc);
			let toggle = div(ui, row, if setting.on { "toggle on" } else { "toggle" });
			div(ui, toggle, "knob");
		}
	}
}

/// A detached `.row` showing `row`.
fn build_row(ui: &mut Document, row: &data::Row) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.add_class(node, "row");
	label(ui, node, AVATARS[row.color], &row.initials);
	let main = div(ui, node, "row-main");
	label(ui, main, "row-title", &row.title);
	label(ui, main, "row-sub", &row.sub);
	if let Some(badge) = row.badge {
		label(ui, node, "badge", badge);
	}
	label(ui, node, "time", &row.time);
	node
}

/// Rewrites mounted `.row` `node` in place to show `row` (the virtual
/// list's recycling): texts, the avatar's color and the badge's presence.
fn rebind_row(ui: &mut Document, node: NodeId, row: &data::Row) {
	let kids = ui.children(node);
	let (avatar, main, time) = (kids[0], kids[1], kids[kids.len() - 1]);
	let badge = (kids.len() == 4).then(|| kids[2]);
	ui.set_text(avatar, &row.initials);
	for (c, class) in PALETTE.iter().enumerate() {
		ui.toggle_class(avatar, class, c == row.color);
	}
	let (title, sub) = (ui.children(main)[0], ui.children(main)[1]);
	ui.set_text(title, &row.title);
	ui.set_text(sub, &row.sub);
	match (badge, row.badge) {
		(Some(badge), Some(text)) => ui.set_text(badge, text),
		(Some(badge), None) => ui.remove(badge),
		(None, Some(text)) => {
			let badge = ui.create(Tag::Div);
			ui.add_class(badge, "badge");
			let text = ui.create_text(text);
			ui.append(badge, text);
			ui.insert_before(node, badge, Some(time));
		},
		(None, None) => {},
	}
	ui.set_text(time, &row.time);
}

/// Builds the `list` page into `app`: every row in the tree.
fn build_list(ui: &mut Document, app: NodeId) -> NodeId {
	let list = div(ui, app, "list");
	for row in &data::list() {
		let node = build_row(ui, row);
		ui.append(list, node);
	}
	list
}

/// Builds the `list-idiomatic` page into `app`: the rows in an engine
/// virtual container of uniform 56 px items inside the same `.list`, which
/// mounts the rows near the viewport and rebinds rows that scroll out to
/// the ones scrolling in.
fn build_virtual_list(ui: &mut Document, app: NodeId) -> NodeId {
	let list = div(ui, app, "list");
	let items = ui.create(Tag::Div);
	ui.set_style(items, "position:relative;width:100%");
	ui.append(list, items);
	let rows = Rc::new(data::list());
	ui.set_uniform_items_css(items, ItemSelection::Widget, rows.len(), data::ROW_HEIGHT as f32);
	ui.set_item_overscan(items, 2);
	let (mount, rebind) = (Rc::clone(&rows), rows);
	ui.set_rebinding_items(
		items,
		Items {
			mount:   Box::new(move |ui, i| build_row(ui, &mount[i])),
			unmount: Box::new(|ui, _, node| ui.remove(node)),
		},
		move |ui, i, node| {
			rebind_row(ui, node, &rebind[i]);
			true
		},
	);
	list
}

/// Builds the `text` page into `app`; returns the `.doc`.
fn build_text(ui: &mut Document, app: NodeId) -> NodeId {
	let scroll = div(ui, app, "doc-scroll");
	let doc = div(ui, scroll, "doc");
	ui.style(doc)
		.set(Property::Width, data::text_width(0) as f32);
	for section in data::text() {
		label(ui, doc, "doc-h", &section.heading);
		for paragraph in &section.paragraphs {
			let p = div(ui, doc, "doc-p");
			for run in paragraph {
				let text = ui.create_text(&run.text);
				let class = match run.style {
					data::Style::Plain => {
						ui.append(p, text);
						continue;
					},
					data::Style::Bold => "bold",
					data::Style::Italic => "italic",
					data::Style::Code => "code",
				};
				let span = ui.create(Tag::Span);
				ui.add_class(span, class);
				ui.append(span, text);
				ui.append(p, span);
			}
		}
	}
	doc
}

/// Builds the `grid` page into `app`.
fn build_grid(ui: &mut Document, app: NodeId) -> Scene {
	let grid = div(ui, app, "grid");
	let head = div(ui, grid, "grid-row grid-head");
	for h in data::GRID_HEAD {
		label(ui, head, "cell", h);
	}
	let state = data::grid();
	let len = state.cents.len();
	let (mut cells, mut texts) = (Vec::with_capacity(len), Vec::with_capacity(len));
	for r in 0..data::GRID_ROWS {
		let row = div(ui, grid, "grid-row");
		for c in 0..data::GRID_COLS {
			let cell = div(ui, row, "cell");
			let text = ui.create_text(&data::cents(state.cents[(r * data::GRID_COLS + c) as usize]));
			ui.append(cell, text);
			cells.push(cell);
			texts.push(text);
		}
	}
	Scene::Grid { state, cells, texts, changed: Vec::with_capacity(data::GRID_UPDATES as usize) }
}

/// Builds the `anim` page into `app`, every card at frame 0's pose.
fn build_anim(ui: &mut Document, app: NodeId) -> Vec<NodeId> {
	let stage = div(ui, app, "stage");
	(0..data::CARDS)
		.map(|i| {
			let card = label(ui, stage, CARDS[(i % 8) as usize], &data::card_label(i));
			pose(ui, card, &data::anim_pose(i, 0));
			card
		})
		.collect()
}

/// The parsed command line.
struct Args {
	/// The page.
	case:        Case,
	/// Frames to run.
	frames:      u32,
	/// `startup`'s idle (ms).
	idle_ms:     f64,
	/// `--unthrottled`.
	unthrottled: bool,
}

/// Parses the app's arguments (the runtime took its own).
fn parse_args(args: &[String]) -> Result<Args, String> {
	let mut case = None;
	let (mut frames, mut idle_ms, mut unthrottled) = (None, 3000.0, false);
	let mut it = args.iter();
	while let Some(arg) = it.next() {
		let mut value = || it.next().ok_or_else(|| format!("{arg} needs a value"));
		match arg.as_str() {
			"--case" => {
				let name = value()?;
				case = Some(Case::parse(name).ok_or_else(|| format!("unknown case {name:?}"))?);
			},
			"--frames" => frames = Some(value()?.parse().map_err(|e| format!("--frames: {e}"))?),
			"--idle-ms" => idle_ms = value()?.parse().map_err(|e| format!("--idle-ms: {e}"))?,
			"--unthrottled" => unthrottled = true,
			other => return Err(format!("unexpected argument {other:?}")),
		}
	}
	let case = case.ok_or(
		"usage: ui-bench-stencil --case <startup|list|list-idiomatic|text|grid|anim> [--frames N] \
		 [--idle-ms MS] [--unthrottled] [--shot PATH]",
	)?;
	let frames = frames.unwrap_or_else(|| data::frames(case.name()).unwrap_or_default());
	Ok(Args { case, frames, idle_ms, unthrottled })
}

/// `--shot PATH` becomes the harness's `shot` of a one-line scenario that
/// shoots the page as booted (frame 0) at 1280×800 at scale 1, written flat to
/// `PATH`'s directory as `<stem>.png` (plus `<stem>.layout.json`).
fn argv(mut args: Vec<String>) -> Vec<String> {
	let Some(at) = args.iter().position(|a| a == "--shot") else {
		return args;
	};
	if at + 1 >= args.len() {
		return args;
	}
	let path = args.remove(at + 1);
	args.remove(at);
	let path = Path::new(&path);
	let name = path
		.file_stem()
		.map_or_else(|| String::from("shot"), |s| s.to_string_lossy().into_owned());
	let dir = path
		.parent()
		.filter(|d| !d.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."));
	// Named by the shot alone: a later shot of the same name rewrites the
	// same line instead of leaving another file behind.
	let scenario = std::env::temp_dir().join(format!("ui-bench-stencil-{name}.txt"));
	if let Err(err) = std::fs::write(&scenario, format!("shot {name}\n")) {
		errln!("ui-bench-stencil: {}: {err}", scenario.display());
		return args;
	}
	let mut shot: Vec<String> = [
		"shot",
		&scenario.to_string_lossy(),
		"--flat",
		"--out",
		&dir.to_string_lossy(),
		"--size",
		"1280x800@1",
		"--theme",
		"light",
	]
	.into_iter()
	.map(str::to_owned)
	.collect();
	shot.extend(args);
	shot
}

/// The window: 1280×800 at the top-left, not resizable, titled
/// `ui-bench stencil <case>`.
fn options() -> WindowOptions {
	let case = std::env::args()
		.skip_while(|a| a != "--case")
		.nth(1)
		.unwrap_or_default();
	let size = Size::new(data::WINDOW.0 as f32, data::WINDOW.1 as f32);
	WindowOptions {
		title: format!("ui-bench stencil {case}"),
		size,
		min_size: size,
		chrome: Chrome::System,
		resizable: false,
		position: Some(Vec2::new(0.0, 0.0)),
		..WindowOptions::default()
	}
}

/// Builds the page of `--case` at frame 0's state and prints `ready`.
#[stencil_window::app(
	name = "ui-bench-stencil",
	id = "so.stencil.ui-bench",
	window = options,
	value_flags = ["--case", "--frames", "--idle-ms"],
	argv = argv,
	harness
)]
fn boot(args: &[String], mode: Mode) -> Result<Bench, String> {
	let args = parse_args(args)?;
	let mut ui = <Bench as stencil_window::App>::new_ui();
	ui.fonts
		.add_face_data("Geist", GEIST, (100.0, 900.0), false)
		.map_err(|e| e.to_string())?;
	ui.fonts
		.add_face_data("Geist", GEIST_ITALIC, (100.0, 900.0), true)
		.map_err(|e| e.to_string())?;
	ui.add_style(sheet!("../../shared/bench.css"));
	let app = ui.create(Tag::Div);
	ui.add_class(app, "app");
	let scene = match args.case {
		Case::Startup => {
			build_startup(&mut ui, app);
			Scene::Still
		},
		Case::List => Scene::List(build_list(&mut ui, app)),
		Case::ListIdiomatic => Scene::List(build_virtual_list(&mut ui, app)),
		Case::Text => Scene::Text(build_text(&mut ui, app)),
		Case::Grid => build_grid(&mut ui, app),
		Case::Anim => Scene::Anim(build_anim(&mut ui, app)),
	};
	let body = ui.body();
	ui.append(body, app);
	let checksum = data::checksum(args.case.name()).unwrap_or_default();
	// The virtual list holds only the rows near the viewport; every other
	// page must hold exactly the data's text.
	if args.case != Case::ListIdiomatic {
		let mut texts = Vec::new();
		dom_texts(&ui, app, &mut texts);
		let dom = data::fnv1a(texts);
		if dom != checksum {
			errln!("ui-bench-stencil: the page's text ({dom}) is not the data's ({checksum})");
		}
	}
	emit(&json!({
		"ev": "ready",
		"case": args.case.name(),
		"checksum": checksum,
		"nodes": elements(&ui, app),
	}));
	Ok(Bench {
		ui,
		case: args.case,
		scene,
		frames: args.frames,
		idle_ms: args.idle_ms,
		headless: mode == Mode::Headless,
		unthrottled: args.unthrottled.then_some(Unthrottled),
		phase: Phase::Launching,
		announced: false,
	})
}

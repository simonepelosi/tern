//! `canvas …` world commands: canvas blocks in scenarios and goldens.
//!
//! They open a canvas (a new one, or a second block on the focused one),
//! pick a tool, drag the pointer through points with it (ink, shapes,
//! arrows), add a rectangle or a text box, run any canvas chord or press a
//! key the canvas takes itself, select everything, set the look, and wait
//! until every edit reached the host. Points are the canvas's view px, from
//! its top-left. `state.canvas_blocks` describes the blocks.

use std::{fmt, str::FromStr};

use stencil_canvas::{
	editor::{Button, Command, Pointer},
	model::Look,
};
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_math::{DVec2, Vec2};
use stencil_ui::{Key, Modifiers, PointerType};
use stencil_window::grammar::{Arg, Grammar};

use super::Phase;
use crate::{
	session::{Pane, canvas::CanvasBlock, file::Where, hosts},
	view::{Tern, keymap::CanvasChord},
};

/// How long a command's effect gets to show (ms).
const SETTLE_MS: f64 = 350.0;

/// Pointer samples along a drag are at most this far apart (view px).
const STEP: f64 = 6.0;

/// A `canvas` world command.
#[derive(Clone, Debug, PartialEq, Grammar)]
pub enum Script {
	/// Opens a new canvas block beside the focused block.
	#[op("canvas new")]
	New,
	/// Opens another block on the focused block's canvas.
	#[op("canvas second")]
	Second,
	/// Picks a tool by its command's id without `tool_` (`draw`, `rect`,
	/// `arrow`, `highlight`, …).
	#[op("canvas tool {tool}")]
	Tool(ToolId),
	/// Presses at the first point and drags through the rest with the
	/// current tool.
	#[op("canvas draw {points...}")]
	Draw(Points),
	/// Draws a rectangle at a point with a width and a height.
	#[op("canvas rect {x} {y} {w} {h}")]
	Rect {
		/// Left edge.
		x: f64,
		/// Top edge.
		y: f64,
		/// Width.
		w: f64,
		/// Height.
		h: f64,
	},
	/// Writes a text box at a point.
	#[op("canvas text {x} {y} {text}")]
	Text {
		/// Where it is clicked, across.
		x:    f64,
		/// Where it is clicked, down.
		y:    f64,
		/// What it says.
		text: String,
	},
	/// Presses a key the canvas takes itself or runs a canvas chord.
	#[op("canvas key {key}")]
	Key(KeyName),
	/// Selects everything on the focused canvas.
	#[op("canvas select-all")]
	SelectAll,
	/// Sets the focused canvas's look.
	#[op("canvas look {look}")]
	Look(LookName),
	/// Waits until every canvas block shows and the hosts took every edit.
	#[op("canvas wait")]
	Wait,
}

/// A tool named by its command's id without `tool_` (`draw` for
/// `tool_draw`): what `canvas tool` picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolId(pub Command);

impl FromStr for ToolId {
	type Err = String;

	fn from_str(name: &str) -> Result<Self, String> {
		Command::from_id(&format!("tool_{name}"))
			.map(Self)
			.ok_or_else(|| tr!("blocks.canvas.not_a_tool_draw_rect_arrow_text").into_owned())
	}
}

impl fmt::Display for ToolId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.0.id().trim_start_matches("tool_"))
	}
}

impl Arg for ToolId {}

/// The view points `X,Y` a drag goes through, two or more: what `canvas
/// draw` takes.
#[derive(Clone, Debug, PartialEq)]
pub struct Points(pub Vec<DVec2>);

impl FromStr for Points {
	type Err = String;

	fn from_str(line: &str) -> Result<Self, String> {
		let points: Option<Vec<DVec2>> = line
			.split_whitespace()
			.map(|word| {
				let (x, y) = word.split_once(',')?;
				Some(DVec2::new(x.parse().ok()?, y.parse().ok()?))
			})
			.collect();
		match points {
			Some(points) if points.len() >= 2 => Ok(Self(points)),
			_ => Err(tr!("blocks.canvas.not_two_or_more_x_y_points").into_owned()),
		}
	}
}

impl fmt::Display for Points {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (i, p) in self.0.iter().enumerate() {
			if i > 0 {
				f.write_str(" ")?;
			}
			write!(f, "{},{}", p.x, p.y)?;
		}
		Ok(())
	}
}

impl Arg for Points {}

/// What `canvas key` presses: a key the canvas takes itself, else a canvas
/// chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum KeyName {
	/// Presses a key the canvas takes itself.
	#[op("{key}")]
	Key(Press),
	/// Runs a canvas chord by its id (`undo`, `group`, `copy`).
	#[op("{chord}")]
	Chord(Chord),
}

/// A key the canvas takes itself rather than through a chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Press {
	/// Escape.
	#[op("escape")]
	Escape,
	/// Backspace, which deletes the selection.
	#[op("delete")]
	Delete,
	/// Return.
	#[op("enter")]
	Enter,
	/// Space.
	#[op("space")]
	Space,
	/// Tab.
	#[op("tab")]
	Tab,
	/// The left arrow.
	#[op("left")]
	Left,
	/// The right arrow.
	#[op("right")]
	Right,
	/// The up arrow.
	#[op("up")]
	Up,
	/// The down arrow.
	#[op("down")]
	Down,
}

impl Press {
	/// The key it presses.
	const fn key(self) -> Key {
		match self {
			Self::Escape => Key::Escape,
			Self::Delete => Key::Backspace,
			Self::Enter => Key::Enter,
			Self::Space => Key::Space,
			Self::Tab => Key::Tab,
			Self::Left => Key::Left,
			Self::Right => Key::Right,
			Self::Up => Key::Up,
			Self::Down => Key::Down,
		}
	}
}

/// A canvas chord named by its id ([`CanvasChord::id`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord(pub CanvasChord);

impl FromStr for Chord {
	type Err = String;

	fn from_str(id: &str) -> Result<Self, String> {
		CanvasChord::from_id(id)
			.map(Self)
			.ok_or_else(|| tr!("blocks.canvas.not_a_canvas_chord_s_id_undo_group_copy").into_owned())
	}
}

impl fmt::Display for Chord {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.0.id())
	}
}

impl Arg for Chord {}

/// A canvas look by name: what `canvas look` sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum LookName {
	/// Clean lines.
	#[op("clean")]
	Clean,
	/// Clean lines in one ink.
	#[op("mono")]
	Mono,
	/// Hand-drawn lines.
	#[op("sketch")]
	Sketch,
}

impl LookName {
	/// The look it names.
	const fn look(self) -> Look {
		match self {
			Self::Clean => Look::Clean,
			Self::Mono => Look::Mono,
			Self::Sketch => Look::Sketch,
		}
	}
}

impl Script {
	/// Runs it (`new`, `second`: a new block; the rest in the focused canvas
	/// block).
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		match self {
			Self::New => {
				super::open(app);
				return Ok(Settle::Until { done: ready, then: SETTLE_MS });
			},
			Self::Second => {
				let id = focused(app)?;
				let block = app
					.session
					.pane(id)
					.and_then(Pane::canvas)
					.cloned()
					.ok_or_else(gone)?;
				app.session
					.open_canvas(hosts::host_of(id), CanvasBlock::new(block.canvas), Where::Beside)
					.ok_or_else(|| {
						CommandError::Failed(tr!("blocks.canvas.the_host_is_not_attached").into_owned())
					})?;
				app.render();
				return Ok(Settle::Until { done: ready, then: SETTLE_MS });
			},
			Self::Wait => return Ok(Settle::Until { done: synced, then: SETTLE_MS }),
			_ => {},
		}
		let id = focused(app)?;
		match self {
			Self::New | Self::Second | Self::Wait => {},
			Self::Tool(ToolId(command)) => run(app, id, *command),
			Self::Draw(Points(points)) => drag(app, id, points),
			Self::Rect { x, y, w, h } => {
				run(
					app,
					id,
					Command::Tool(stencil_canvas::editor::Tool::Geo(stencil_canvas::model::Form::Rect)),
				);
				drag(app, id, &[DVec2::new(*x, *y), DVec2::new(x + w, y + h)]);
			},
			Self::Text { x, y, text } => {
				run(app, id, Command::Tool(stencil_canvas::editor::Tool::Text));
				let at = &DVec2::new(*x, *y);
				let now = app.ui.now;
				let editing = super::view_edit(app, id, |e, m| {
					e.pointer_down(&pointer(*at, now));
					e.pointer_up(&pointer(*at, now + 16.0));
					let editing = e.editing().is_some();
					if editing {
						e.commit_edit(text.as_str(), m);
					}
					editing
				});
				if editing != Some(true) {
					return Err(CommandError::Failed(
						tr!("blocks.canvas.the_click_started_no_text").into_owned(),
					));
				}
			},
			Self::Key(KeyName::Chord(Chord(chord))) => super::run_chord(app, *chord),
			Self::Key(KeyName::Key(press)) => {
				let key = press.key();
				super::view_edit(app, id, |e, _| {
					e.key_down(&key, Modifiers::default());
					e.key_up(&key, Modifiers::default());
				});
			},
			Self::SelectAll => run(app, id, Command::SelectAll),
			Self::Look(look) => run(app, id, Command::Look(look.look())),
		}
		app.render();
		Ok(Settle::After(SETTLE_MS))
	}
}

/// The focused canvas block.
fn focused(app: &Tern) -> Result<u64, CommandError> {
	super::focused(app).ok_or_else(|| {
		CommandError::Failed(tr!("blocks.canvas.no_canvas_block_has_focus").into_owned())
	})
}

/// The error for a focused canvas block whose view went away.
fn gone() -> CommandError {
	CommandError::Failed(tr!("blocks.canvas.the_canvas_block_has_no_view").into_owned())
}

/// Runs `command` in block `id` (one that changes nothing, a tool already
/// picked, is no error).
fn run(app: &mut Tern, id: u64, command: Command) {
	super::view_run(app, id, command);
}

/// A mouse press or move at view point `pos`, time `time`.
fn pointer(pos: DVec2, time: f64) -> Pointer {
	Pointer {
		id: 1,
		device: PointerType::Mouse,
		button: Button::Primary,
		pos,
		pressure: 0.5,
		tilt: Vec2::ZERO,
		mods: Modifiers::default(),
		time,
		clicks: 1,
		primary: true,
		predicted: Vec::new(),
	}
}

/// Presses at `points[0]`, moves through the rest in small steps and lets
/// go at the last, a sample every 8 ms (never resting: no hold-to-snap).
fn drag(app: &mut Tern, id: u64, points: &[DVec2]) {
	let mut time = app.ui.now;
	super::view_edit(app, id, |e, _| {
		e.pointer_down(&pointer(points[0], time));
		for &[a, b] in points.array_windows() {
			let steps = (a.distance(b) / STEP).ceil().max(1.0) as u32;
			for step in 1..=steps {
				time += 8.0;
				e.pointer_move(&pointer(a.lerp(b, f64::from(step) / f64::from(steps)), time));
			}
		}
		e.pointer_up(&pointer(points[points.len() - 1], time));
	});
}

/// Whether the focused canvas block shows its canvas.
fn ready(app: &Tern) -> bool {
	super::focused(app)
		.and_then(|id| {
			app.stage
				.registered::<crate::view::canvas::CanvasBlockView>(id)
		})
		.is_some_and(|v| v.phase != Phase::Loading)
}

/// Whether every canvas block shows and its host took every edit.
fn synced(app: &Tern) -> bool {
	app.stage
		.registered_views::<crate::view::canvas::CanvasBlockView>()
		.all(|v| v.phase != Phase::Loading && v.doc.is_some_and(|d| app.canvases.client.synced(d)))
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use serde_json::Value;

	use super::Script;
	use crate::{
		session::Session,
		settings::Settings,
		view::{Tern, canvas::Phase},
	};

	#[test]
	fn world_commands_print_back_as_they_parse() {
		for text in [
			"canvas new",
			"canvas second",
			"canvas tool draw",
			"canvas tool rect",
			"canvas draw 10,20 30.5,40 50,60",
			"canvas rect 10 20 120 80",
			"canvas text 40 50 \"Hello there\"",
			"canvas key undo",
			"canvas key escape",
			"canvas select-all",
			"canvas look sketch",
			"canvas wait",
		] {
			let script: Script = text.parse().expect(text);
			assert_eq!(script.to_string(), text);
		}
	}

	/// A window on an ephemeral session (its canvases in a hub of its own).
	fn app() -> Tern {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		// A window's wake settles this machine without a daemon: its
		// canvases go to a hub in this process.
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.canvases.set_wake(stencil_thread::Wake::Noop);
		app.render();
		app
	}

	/// Polls `app` until `done` holds (the in-process hub answers on its
	/// own thread).
	fn until(app: &mut Tern, what: &str, done: impl Fn(&Tern) -> bool) {
		let start = Instant::now();
		loop {
			app.poll();
			app.render();
			if done(app) {
				return;
			}
			assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	fn run(app: &mut Tern, line: &str) {
		line
			.parse::<Script>()
			.expect(line)
			.run(app)
			.unwrap_or_else(|e| panic!("{line}: {e:?}"));
	}

	fn blocks(app: &Tern) -> Vec<Value> {
		super::super::state(app)
			.as_array()
			.cloned()
			.unwrap_or_default()
	}

	#[test]
	fn a_canvas_copy_pastes_back_as_its_shapes_not_its_picture() {
		use stencil_canvas::{editor::CLIP_TYPE, model::Kind};
		use stencil_window::ClipboardData;

		let mut app = app();
		run(&mut app, "canvas new");
		until(&mut app, "the canvas to open", |a| {
			a.stage
				.registered_views::<crate::view::canvas::CanvasBlockView>()
				.any(|v| v.phase == Phase::Ready)
		});
		run(&mut app, "canvas text 40 50 \"Hello there\"");
		let id = blocks(&app)[0]["id"].as_u64().expect("block id");
		let clip = super::super::editor(&app, id)
			.expect("ready")
			.copy()
			.expect("text selected");
		// What a copy puts on the pasteboard: text, its picture and the
		// canvas's own flavor (the picture first, as macOS lists it).
		let mut png = Vec::new();
		stencil_image::encode_png(1, 1, &[stencil_color::Rgba8::new(0, 0, 0, 255)], &mut png)
			.expect("png encodes");
		let pasteboard = ClipboardData {
			text: clip.text.clone(),
			custom: vec![(String::from("public.png"), png), (CLIP_TYPE.to_owned(), clip.data)],
			..ClipboardData::default()
		};
		assert!(super::super::paste(&mut app, &pasteboard), "something landed");
		let editor = super::super::editor(&app, id).expect("ready");
		let pasted = editor.selection().to_vec();
		assert_eq!(pasted.len(), 1);
		let kind = &editor.doc().shape(pasted[0]).expect("pasted shape").kind;
		assert!(matches!(kind, Kind::Text(t) if t.text == "Hello there"), "{kind:?}");
	}

	#[test]
	fn a_web_copy_pastes_back_as_shapes_and_paste_in_place_keeps_their_spot() {
		use stencil_canvas::model::Kind;
		use stencil_window::{ClipboardData, Image};

		let mut app = app();
		run(&mut app, "canvas new");
		until(&mut app, "the canvas to open", |a| {
			a.stage
				.registered_views::<crate::view::canvas::CanvasBlockView>()
				.any(|v| v.phase == Phase::Ready)
		});
		run(&mut app, "canvas text 40 50 \"Hello there\"");
		let id = blocks(&app)[0]["id"].as_u64().expect("block id");
		let (clip, original) = {
			let editor = super::super::editor(&app, id).expect("ready");
			let original = editor.selection()[0];
			(editor.copy().expect("text selected"), editor.doc().shape(original).expect("shape").x)
		};
		// What the browser hands back: no custom flavor, the clip in the HTML.
		let pasteboard = ClipboardData {
			text: clip.text.clone(),
			html: Some(format!("<meta charset='utf-8'>{}", clip.html())),
			image: Some(Image {
				width:    1,
				height:   1,
				scale:    1.0,
				pixels:   std::sync::Arc::from([stencil_color::Rgba8::new(0, 0, 0, 255)].as_slice()),
				template: false,
			}),
			..ClipboardData::default()
		};
		let pasted = |app: &Tern| {
			let editor = super::super::editor(app, id).expect("ready");
			editor
				.doc()
				.shape(editor.selection()[0])
				.expect("pasted")
				.clone()
		};
		assert!(super::super::paste(&mut app, &pasteboard), "something landed");
		let shape = pasted(&app);
		assert!(matches!(&shape.kind, Kind::Text(t) if t.text == "Hello there"), "{shape:?}");
		assert!((shape.x - original - 16.0).abs() < 1e-6, "a step aside from the original");
		super::super::ask_paste(&mut app, id, true);
		assert!(super::super::paste(&mut app, &pasteboard));
		assert!((pasted(&app).x - original).abs() < 1e-6, "pasted in place");
	}

	#[test]
	fn edits_reach_the_host_and_a_second_block_on_the_canvas_sees_them() {
		let mut app = app();
		run(&mut app, "canvas new");
		until(&mut app, "the canvas to open", |a| {
			a.stage
				.registered_views::<crate::view::canvas::CanvasBlockView>()
				.any(|v| v.phase == Phase::Ready)
		});
		run(&mut app, "canvas tool draw");
		run(&mut app, "canvas draw 20,20 60,40 100,30 140,70");
		run(&mut app, "canvas rect 200 40 120 80");
		let state = &blocks(&app)[0];
		assert_eq!(state["shapes"], 2, "{state}");
		assert_eq!(state["canUndo"], true);
		run(&mut app, "canvas key undo");
		let state = &blocks(&app)[0];
		assert_eq!(state["shapes"], 1, "undo took the rectangle back: {state}");
		assert_eq!(state["canRedo"], true);
		until(&mut app, "the host to take every edit", |a| {
			blocks(a).iter().all(|b| b["synced"] == true)
		});
		// Another block on the same canvas opens what the host holds.
		run(&mut app, "canvas second");
		until(&mut app, "the second block to open", |a| {
			a.stage
				.registered_views::<crate::view::canvas::CanvasBlockView>()
				.count()
				== 2
				&& a
					.stage
					.registered_views::<crate::view::canvas::CanvasBlockView>()
					.all(|v| v.phase == Phase::Ready)
		});
		let state = blocks(&app);
		assert_eq!(state.len(), 2);
		assert_eq!(state[0]["canvas"], state[1]["canvas"]);
		for block in &state {
			assert_eq!(block["shapes"], 1, "{block}");
		}
		// An edit in one reaches the other.
		run(&mut app, "canvas rect 40 160 80 60");
		until(&mut app, "the edit to reach the first block", |a| {
			blocks(a).iter().all(|b| b["shapes"] == 2)
		});
	}
}

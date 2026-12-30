//! A standalone canvas: one [`CanvasView`] filling the window, with its
//! chrome and its own keys, on the standard app runtime.
//!
//! ```text
//! cango run -p stencil-canvas --example canvas_app                  # a window
//! cango run -p stencil-canvas --example canvas_app -- shot demo --theme both
//! ```
//!
//! Scenarios live in `lib/canvas/goldens/canvas_app/`; their world
//! commands are [`World`] (`canvas_app help dev` lists them).

#[path = "common/mod.rs"]
mod common;

use std::{cell::RefCell, fmt, rc::Rc};

use serde_json::{Value, json};
use stencil_canvas::{
	editor::{CLIP_TYPE, Command, Editor, MenuFacts},
	export,
	model::{
		Align, BoldSpans, Color, Form, Image, Kind, Look, Meta, Paper, Pen, Route, Snapshot, Swatch,
		Text, TextStyle, VAlign,
	},
	view::{self, CanvasEvent, CanvasView, Export, ImageFormat, Options},
};
use stencil_harness::{CommandError, Settle, scenario::World as WorldCommand};
use stencil_kit::Theme;
use stencil_math::{DVec2, Vec2};
use stencil_ui::{
	Document, InputEvent, Modifiers, Pencil, PencilAction, PencilGesture, Pointer, PointerButton,
	PointerType, Preferences, ScrollPhase,
};
use stencil_window::{
	Chrome, Clipboard, ClipboardData, Doc, Host, Mode, Size, WindowOptions,
	grammar::{Arg, Grammar},
	system::{DialogResult, FileFilter, HasSystem, OpenDialog, SaveDialog, System},
};

/// The scenario pen's pointer id.
const PEN_ID: u32 = 2;
/// A scenario pen's pressure when the command gives none.
const PEN_PRESSURE: f32 = 0.5;

/// A paste the object menu asked for.
struct MenuPaste {
	/// Where, view px (`None`: where the editor puts it).
	at: Option<DVec2>,
}

/// Deferred app callbacks queued by `Document` handlers.
type Actions = Rc<RefCell<Vec<Box<dyn FnOnce(&mut App)>>>>;

/// The app: one canvas.
pub struct App {
	/// The document.
	ui:      Document,
	/// The canvas.
	view:    Option<CanvasView>,
	/// Dialogs, clipboard writes.
	system:  System,
	/// Callbacks queued by `Document` action/picture handlers.
	actions: Actions,
	/// The object menu asked to paste; the window reads the clipboard in
	/// [`Doc::sync`].
	paste:   Option<MenuPaste>,
	/// Edits made (what a host would persist).
	edits:   usize,
	/// The last object menu's facts (for `state`).
	menu:    Option<MenuFacts>,
	/// The scenario pen (`pen` commands), once it came near.
	pen:     Option<ScenarioPen>,
}

/// Where the scenario pen is and what it does.
#[derive(Clone, Copy)]
struct ScenarioPen {
	/// Viewport point.
	at:       Vec2,
	/// Pressure while down.
	pressure: f32,
	/// Touching the surface.
	down:     bool,
}

impl App {
	fn drain_actions(&mut self) {
		loop {
			let pending: Vec<_> = self.actions.borrow_mut().drain(..).collect();
			if pending.is_empty() {
				break;
			}
			for action in pending {
				action(self);
			}
		}
	}

	fn on_canvas_event(&mut self, event: &CanvasEvent) {
		match event {
			CanvasEvent::Changed(changes) => self.edits += changes.len(),
			CanvasEvent::Menu { x, y, facts } => {
				self.menu = Some(*facts);
				if let Some(view) = self.view.clone() {
					view.open_menu(&mut self.ui, *x, *y, facts);
				}
			},
			CanvasEvent::Copied(clip) => self.system.set_clipboard(ClipboardData {
				text: clip.text.clone(),
				custom: vec![(CLIP_TYPE.to_owned(), clip.data.clone())],
				..ClipboardData::default()
			}),
			CanvasEvent::CopyAs(format) => {
				if let Err(e) = self.copy_as(*format) {
					tracing::warn!(%e, "copy as failed");
				}
			},
			CanvasEvent::Paste { at } => self.paste = Some(MenuPaste { at: *at }),
			CanvasEvent::PickImage { at } => {
				let at = *at;
				let dialog = OpenDialog {
					title: Some("Insert image".to_owned()),
					multiple: true,
					filters: vec![FileFilter {
						name:       "Images".to_owned(),
						extensions: ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tiff"]
							.map(str::to_owned)
							.to_vec(),
					}],
					..OpenDialog::default()
				};
				// The picked images go in at `at`.
				self
					.system
					.open_dialog_then(dialog, move |app: &mut Self, result| {
						let DialogResult::Open { files, blobs } = result else {
							return;
						};
						let bytes = blobs
							.iter()
							.map(|b| b.bytes.to_vec())
							.chain(files.iter().filter_map(|f| std::fs::read(f).ok()))
							.collect();
						if let Some(view) = app.view.clone() {
							view.paste_images(&mut app.ui, bytes, Some(at));
						}
					});
			},
			CanvasEvent::Export(kind) => {
				let kind = *kind;
				let ext = match kind {
					Export::Png => "png",
					Export::Svg => "svg",
					Export::Canvas => export::EXTENSION,
				};
				let dialog = SaveDialog {
					title: Some("Export".to_owned()),
					name: Some(format!("Canvas.{ext}")),
					filters: vec![FileFilter {
						name:       ext.to_uppercase(),
						extensions: vec![ext.to_owned()],
					}],
					..SaveDialog::default()
				};
				self
					.system
					.save_dialog_then(dialog, move |app: &mut Self, result| {
						if let DialogResult::Save(Some(path)) = result
							&& let Err(e) = app.export(kind, path)
						{
							tracing::warn!(%e, "export failed");
						}
					});
			},
			CanvasEvent::Focus(_)
			| CanvasEvent::Minimap(_)
			| CanvasEvent::Styling(_)
			| CanvasEvent::Feel(_)
			| CanvasEvent::More(_) => {},
		}
	}
}

impl Doc for App {
	const SERVICES: &'static [stencil_window::Service] =
		&[stencil_window::system::service::<Self>()];

	fn ui(&mut self) -> &mut Document {
		&mut self.ui
	}

	fn app_frame_pending(&self) -> bool {
		!self.actions.borrow().is_empty()
	}

	fn tick(&mut self, _now_ms: f64) -> bool {
		self.drain_actions();
		false
	}

	fn fit(&mut self, _now_ms: f64) -> bool {
		self.drain_actions();
		false
	}

	fn preferences(&mut self, system: Preferences) -> Preferences {
		let theme = if system.dark {
			Theme::Dark
		} else {
			Theme::Light
		};
		theme.apply(&mut self.ui);
		if let Some(view) = self.view.clone() {
			view.refresh(&mut self.ui);
		}
		system
	}

	fn paste(&mut self, clipboard: &dyn Clipboard) -> bool {
		let Some(view) = self.view.clone() else {
			return false;
		};
		if !view.holds_focus(&self.ui) {
			return false;
		}
		view.paste_board(&mut self.ui, clipboard, None, false)
	}

	fn sync(&mut self, host: &mut Host) {
		self.drain_actions();
		if let Some(MenuPaste { at }) = self.paste.take()
			&& let Some(view) = self.view.clone()
		{
			view.paste_board(&mut self.ui, &*host, at, false);
		}
	}
}

impl HasSystem for App {
	fn system(&mut self) -> &mut System {
		&mut self.system
	}
}

impl App {
	/// Feeds `event` to the document as the window would.
	fn input(&mut self, event: InputEvent) {
		self.ui.handle_input(event);
		self.ui.dispatch_pending();
		self.drain_actions();
	}

	/// The scenario pen touching with `pressure` (0 hovering), tilted
	/// `[tiltX, tiltY]` degrees.
	const fn pen_pointer(pressure: f32, tilt: Vec2) -> Pointer {
		Pointer {
			kind: PointerType::Pen,
			id: PEN_ID,
			pressure,
			tilt,
			primary: true,
			eraser: false,
			activating: false,
		}
	}

	/// The pen down, or the error a command that needs it down gives.
	fn pen_down(&self, command: &str) -> Result<ScenarioPen, CommandError> {
		self
			.pen
			.filter(|p| p.down)
			.ok_or_else(|| CommandError::Failed(format!("{command}: the pen is not down")))
	}

	/// Writes `kind` of the selection (else the document) to `path`: a PNG
	/// once it is drawn.
	fn export(&mut self, kind: Export, path: std::path::PathBuf) -> Result<(), String> {
		let dark = Theme::current(&self.ui) == Theme::Dark;
		let Self { ui, view, .. } = self;
		let view = view.as_ref().ok_or("no canvas")?;
		let bytes = match kind {
			Export::Png => {
				let picture = view
					.picture(dark, &mut ui.fonts)
					.map_err(|e| e.to_string())?;
				let size = picture.size;
				ui.picture_for(view.root(), picture, move |_, pixels| {
					let written = export::png(size, pixels)
						.map_err(|e| e.to_string())
						.and_then(|bytes| std::fs::write(&path, bytes).map_err(|e| e.to_string()));
					if let Err(e) = written {
						tracing::warn!(%e, "export failed");
					}
				});
				return Ok(());
			},
			Export::Svg => view.svg(dark, &mut ui.fonts).map(String::into_bytes),
			Export::Canvas => Ok(export::file(view.editor().doc())),
		}
		.map_err(|e| e.to_string())?;
		std::fs::write(path, bytes).map_err(|e| e.to_string())
	}

	/// Puts the selection (else the document) on the clipboard as `format`:
	/// SVG as its markup (text) and an SVG image, PNG as a bitmap once it is
	/// drawn.
	fn copy_as(&mut self, format: ImageFormat) -> Result<(), String> {
		let dark = Theme::current(&self.ui) == Theme::Dark;
		let actions = Rc::clone(&self.actions);
		let Self { ui, view, system, .. } = self;
		let view = view.as_ref().ok_or("no canvas")?;
		match format {
			ImageFormat::Svg => {
				let svg = view.svg(dark, &mut ui.fonts).map_err(|e| e.to_string())?;
				system.set_clipboard(ClipboardData {
					custom: vec![("public.svg-image".to_owned(), svg.clone().into_bytes())],
					text: Some(svg),
					..ClipboardData::default()
				});
			},
			ImageFormat::Png => {
				let picture = view
					.picture(dark, &mut ui.fonts)
					.map_err(|e| e.to_string())?;
				let scale = f64::from(export::SCALE);
				let data = ClipboardData::default();
				stencil_ui::picture::copy(ui, view.root(), picture, scale, data, move |_, data| {
					actions.borrow_mut().push(Box::new(move |app: &mut App| {
						if let Some(data) = data {
							app.system.set_clipboard(data);
						} else {
							tracing::warn!("copy as PNG not drawn");
						}
					}));
				});
			},
		}
		Ok(())
	}

	/// What tests and agents check.
	#[expect(clippy::needless_pass_by_ref_mut, reason = "the runtime's `state` hook signature")]
	fn state(&mut self) -> Value {
		let editor = self
			.view
			.as_ref()
			.map_or(Value::Null, |v| v.editor().state());
		json!({
			"editor": editor,
			"edits": self.edits,
			"focused": self.view.as_ref().is_some_and(|v| v.holds_focus(&self.ui)),
			"minimap": self.view.as_ref().is_some_and(CanvasView::minimap),
			"menu": self.menu.map(|m| json!({"selected": m.selected, "several": m.several})),
		})
	}

	/// Loads `snapshot` into the canvas and fits it.
	fn load(&mut self, snapshot: Snapshot) {
		if let Some(view) = self.view.clone() {
			view.reset(&mut self.ui, snapshot);
			view.run(&mut self.ui, Command::ZoomToFit);
		}
	}
}

/// The window.
fn options() -> WindowOptions {
	WindowOptions {
		title: "Canvas".into(),
		size: Size::new(1440.0, 900.0),
		min_size: Size::new(640.0, 480.0),
		titlebar_height: 56.0,
		traffic_lights_x: 18.0,
		chrome: Chrome::Integrated,
		..Default::default()
	}
}

/// Boots the app with an empty canvas.
#[stencil_window::app(
	name = "canvas_app",
	id = "so.stencil.canvas-app",
	world = World,
	window = options,
	goldens = "goldens/canvas_app",
	appearances = [false, true],
	extensions = [
		stencil_kit::chrome::Chrome,
		stencil_devtools::Devtools,
		stencil_window::system::Integration,
		stencil_spelling::Spelling
	],
	plugins = [stencil_effects::Effects],
	state = App::state
)]
pub fn boot(_args: &[String], _mode: Mode) -> Result<App, String> {
	let mut ui = <App as stencil_window::App>::new_ui();
	stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST]);
	ui.fonts
		.add_private_use_fallback(stencil_fonts_symbols::SYMBOLS);
	ui.add_compiled(&view::SHEET);
	ui.add_sheet("canvas_app.css", "body{margin:0;overflow:hidden;background:var(--bg-2)}");
	let editor = Editor::new(Snapshot::default(), stencil_time::clock::seed());
	let body = ui.body();
	let view = CanvasView::mount(&mut ui, body, editor, Options { keys: true, chrome: true });
	let actions = Actions::default();
	let sink = Rc::clone(&actions);
	ui.on_action::<CanvasEvent>(view.root(), move |_, event| {
		let event = event.clone();
		sink
			.borrow_mut()
			.push(Box::new(move |app: &mut App| app.on_canvas_event(&event)));
		true
	});
	view.focus(&mut ui);
	Ok(App {
		ui,
		view: Some(view),
		system: System::default(),
		actions,
		paste: None,
		edits: 0,
		menu: None,
		pen: None,
	})
}

/// A board with every kind of shape: boxes with labels, an arrow between
/// them, ink, a highlight and text.
fn demo(look: Look) -> Snapshot {
	let mut rng = common::Rng::new(5);
	let pale = Some(Color::Swatch(Swatch::PALE));
	let blue = Some(Color::Swatch(Swatch::SKY));
	let note = |text: &str, w: f64, size: f32| {
		Kind::Text(Text {
			text: text.to_owned(),
			w,
			h: f64::from(size) * 1.2,
			style: TextStyle {
				size,
				align: Align::Start,
				valign: VAlign::Top,
				..TextStyle::default()
			},
			autosize: true,
			bold: BoldSpans::NONE,
		})
	};
	let kinds = vec![
		(DVec2::new(0.0, -90.0), 0.0, note("Launch plan", 300.0, 32.0)),
		(DVec2::new(0.0, 0.0), 0.0, common::geo(Form::Rect, 200.0, 110.0, pale, "Research")),
		(DVec2::new(330.0, 0.0), 0.0, common::geo(Form::Ellipse, 190.0, 110.0, blue, "Prototype")),
		(DVec2::new(650.0, -10.0), 0.0, common::geo(Form::Diamond, 160.0, 130.0, None, "Ship?")),
		(DVec2::new(205.0, 55.0), 0.0, common::arrow(DVec2::new(120.0, 0.0), "", Route::Straight)),
		(DVec2::new(525.0, 55.0), 0.0, common::arrow(DVec2::new(120.0, 0.0), "then", Route::Curve)),
		(
			DVec2::new(20.0, 200.0),
			0.0,
			common::ink(
				common::scribble(&mut rng, 180, 160.0),
				Color::Swatch(Swatch::BLUE),
				5.0,
				Pen::Ink,
			),
		),
		(
			DVec2::new(300.0, 214.0),
			0.0,
			common::ink(
				(0..50)
					.map(|i| stencil_canvas::model::InkPoint {
						x:        i as f32 * 4.0,
						y:        (i as f32 * 0.3).sin() * 2.0,
						pressure: 0.5,
					})
					.collect(),
				Color::Swatch(Swatch::YELLOW),
				22.0,
				Pen::Highlighter,
			),
		),
		(DVec2::new(300.0, 200.0), 0.0, note("Talk to five users", 220.0, 18.0)),
		(
			DVec2::new(560.0, 190.0),
			-0.06,
			common::geo(
				Form::Rect,
				180.0,
				90.0,
				Some(Color::Swatch(Swatch::YELLOW)),
				"Remember the demo",
			),
		),
	];
	Snapshot {
		meta: Meta { look, paper: Paper::Dots },
		shapes: common::place(kinds, 3),
		..Snapshot::default()
	}
}

/// A 480×360 picture beside a labelled box.
fn picture_board() -> Snapshot {
	let asset = common::picture();
	let image = Kind::Image(Image { asset: asset.id, w: 480.0, h: 360.0, crop: None });
	let kinds = vec![
		(DVec2::ZERO, 0.0, image),
		(DVec2::new(560.0, 120.0), 0.0, common::geo(Form::Rect, 200.0, 120.0, None, "Caption")),
	];
	Snapshot {
		meta: Meta { look: Look::Clean, paper: Paper::Dots },
		shapes: common::place(kinds, 3),
		assets: vec![asset],
		..Snapshot::default()
	}
}

/// The app's scenario commands.
#[derive(Grammar)]
pub enum World {
	/// Loads the demo board.
	#[op("seed demo")]
	SeedDemo,
	/// Loads an empty board.
	#[op("seed empty")]
	SeedEmpty,
	/// Loads a picture beside a box.
	#[op("seed image")]
	SeedImage,
	/// Sets the look.
	#[op("look {look}")]
	Look(LookName),
	/// Runs a canvas command by its id.
	#[op("run {command}")]
	Run(CommandId),
	/// Selects every shape.
	#[op("select all")]
	SelectAll,
	/// Selects nothing.
	#[op("select none")]
	SelectNone,
	/// Selects the Nth shape in paint order.
	#[op("select {n}")]
	Select(usize),
	/// Opens the object menu popover at a viewport point.
	#[op("object-menu {x} {y}")]
	ObjectMenu(f32, f32),
	/// Touches the pen down at a viewport point (pressure 0.5 unless given).
	#[op("pen down {x} {y} [pressure {pressure}]")]
	PenDown {
		/// Viewport x.
		x:        f32,
		/// Viewport y.
		y:        f32,
		/// `0..=1`.
		pressure: Option<f32>,
	},
	/// Drags the pen to a viewport point in `steps` even moves (default 1),
	/// its pressure easing to `pressure` (default: unchanged).
	#[op("pen move {x} {y} [pressure {pressure}] [steps {steps}]")]
	PenMove {
		/// Viewport x.
		x:        f32,
		/// Viewport y.
		y:        f32,
		/// `0..=1` at the end of the move.
		pressure: Option<f32>,
		/// Moves to get there.
		steps:    Option<usize>,
	},
	/// Lifts the pen where it is.
	#[op("pen up")]
	PenUp,
	/// Hovers the pen over a viewport point without touching, upright
	/// unless tilted `tx` `ty` degrees (DOM tiltX/tiltY: its top toward +x,
	/// +y).
	#[op("pen hover {x} {y} [tilt {tx} {ty}]")]
	PenHover {
		/// Viewport x.
		x:  f32,
		/// Viewport y.
		y:  f32,
		/// tiltX, degrees `-90..=90`.
		tx: Option<f32>,
		/// tiltY, degrees `-90..=90`.
		ty: Option<f32>,
	},
	/// Squeezes the Apple Pencil (Pro), the user preferring the tool palette.
	#[op("pencil squeeze")]
	PencilSqueeze,
	/// Double-taps the Apple Pencil, the user preferring to switch to the
	/// eraser.
	#[op("pencil double-tap")]
	PencilDoubleTap,
}

/// A [`Look`] by its word.
#[derive(Clone, Copy, Grammar)]
pub enum LookName {
	/// [`Look::Clean`].
	#[op("clean")]
	Clean,
	/// [`Look::Mono`].
	#[op("mono")]
	Mono,
	/// [`Look::Sketch`].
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

/// A [`Command`] by its id ([`Command::id`]).
#[derive(Clone, Copy)]
pub struct CommandId(Command);

impl std::str::FromStr for CommandId {
	type Err = String;

	fn from_str(id: &str) -> Result<Self, String> {
		Command::from_id(id)
			.map(Self)
			.ok_or_else(|| format!("unknown command {id}"))
	}
}

impl fmt::Display for CommandId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.0.id())
	}
}

impl Arg for CommandId {}

impl WorldCommand for World {
	type App = App;

	fn run(&self, app: &mut App) -> Result<Settle<App>, CommandError> {
		match *self {
			Self::SeedDemo => app.load(demo(Look::Clean)),
			Self::SeedEmpty => app.load(Snapshot::default()),
			Self::SeedImage => app.load(picture_board()),
			Self::Look(look) => {
				if let Some(view) = app.view.clone() {
					view.run(&mut app.ui, Command::Look(look.look()));
				}
			},
			Self::Run(CommandId(command)) => {
				let view = app
					.view
					.clone()
					.ok_or_else(|| CommandError::Failed("no canvas".into()))?;
				if !view.run(&mut app.ui, command) {
					return Err(CommandError::Failed(format!("{} did not apply", command.id())));
				}
			},
			Self::SelectAll | Self::SelectNone | Self::Select(_) => {
				let view = app
					.view
					.clone()
					.ok_or_else(|| CommandError::Failed("no canvas".into()))?;
				let ids = {
					let editor = view.editor();
					let doc = editor.doc();
					let top = doc.children(None).to_vec();
					match *self {
						Self::Select(n) => top.get(n).copied().into_iter().collect(),
						Self::SelectNone => Vec::new(),
						_ => top,
					}
				};
				view.edit(&mut app.ui, |e, _| e.select(&ids));
			},
			Self::ObjectMenu(x, y) => {
				if let Some(view) = app.view.clone() {
					let facts = view.editor().menu();
					view.open_menu(&mut app.ui, x, y, &facts);
				}
			},
			Self::PenDown { x, y, pressure } => {
				let pressure = pressure.unwrap_or(PEN_PRESSURE);
				app.pen = Some(ScenarioPen { at: Vec2::new(x, y), pressure, down: true });
				app.input(InputEvent::PointerDown {
					x,
					y,
					button: PointerButton::Primary,
					clicks: 1,
					pointer: App::pen_pointer(pressure, Vec2::ZERO),
					mods: Modifiers::default(),
				});
				return Ok(Settle::After(16.0));
			},
			Self::PenMove { x, y, pressure, steps } => {
				let from = app.pen_down("pen move")?;
				let to = pressure.unwrap_or(from.pressure);
				let steps = steps.unwrap_or(1).max(1);
				for i in 1..=steps {
					let t = i as f32 / steps as f32;
					let lerp = |a: f32, b: f32| a + (b - a) * t;
					app.input(InputEvent::PointerMove {
						x:       lerp(from.at.x, x),
						y:       lerp(from.at.y, y),
						pointer: App::pen_pointer(lerp(from.pressure, to), Vec2::ZERO),
						mods:    Modifiers::default(),
					});
				}
				app.pen = Some(ScenarioPen { at: Vec2::new(x, y), pressure: to, down: true });
				return Ok(Settle::After(16.0));
			},
			Self::PenUp => {
				let pen = app.pen_down("pen up")?;
				app.pen = Some(ScenarioPen { down: false, ..pen });
				app.input(InputEvent::PointerUp {
					x:       pen.at.x,
					y:       pen.at.y,
					button:  PointerButton::Primary,
					pointer: App::pen_pointer(0.0, Vec2::ZERO),
					mods:    Modifiers::default(),
				});
				return Ok(Settle::After(16.0));
			},
			Self::PenHover { x, y, tx, ty } => {
				if app.pen.is_some_and(|p| p.down) {
					return Err(CommandError::Failed("pen hover: the pen is down".into()));
				}
				app.pen =
					Some(ScenarioPen { at: Vec2::new(x, y), pressure: 0.0, down: false });
				app.input(InputEvent::PointerMove {
					x,
					y,
					pointer: App::pen_pointer(0.0, Vec2::new(tx.unwrap_or(0.0), ty.unwrap_or(0.0))),
					mods: Modifiers::default(),
				});
				return Ok(Settle::After(16.0));
			},
			Self::PencilSqueeze | Self::PencilDoubleTap => {
				let (gesture, preferred) = match *self {
					Self::PencilSqueeze => (PencilGesture::Squeeze, PencilAction::ShowContextualPalette),
					_ => (PencilGesture::DoubleTap, PencilAction::SwitchEraser),
				};
				let hover = app.pen.map(|p| p.at);
				app.input(InputEvent::Pencil {
					pencil: Pencil { gesture, preferred, hover },
					phase:  ScrollPhase::Ended,
				});
			},
		}
		Ok(Settle::After(120.0))
	}
}

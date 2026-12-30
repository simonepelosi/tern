//! The editor: the document and everything about editing it that is not
//! persisted, and the input handling that turns into [`Change`]s.
//!
//! Besides the document it holds the selection, camera, tool, current
//! style and undo history.
//!
//! A host (a stencil-ui view, a test) feeds it input in view px
//! ([`Editor::pointer_down`], [`Editor::key_down`], [`Editor::run`]), ticks
//! it while it animates ([`Editor::tick`]), drains the local edits it made
//! ([`Editor::take_changes`]) to persist or sync them, and feeds back edits
//! from elsewhere ([`Editor::receive`]). The renderer reads
//! [`Editor::doc`], [`Editor::camera`] and [`Editor::overlay`]. A host that
//! scripts the canvas (an assistant) edits shapes by id through a [`Batch`]
//! ([`Editor::batch`]), one undo step at a time.
//!
//! # Structure
//!
//! [`Core`] holds the state every gesture shares and the helpers that change
//! it (commit with history and binding upkeep, hit testing, selection).
//! Each [`Tool`] is a [`Gesture`] state machine over [`Core`]; the editor
//! routes input to the active gesture, to a transient one (Space or the
//! middle button pans, a pen's eraser end erases), or to the camera
//! (trackpad, touch pinch).

mod arrange;
mod clipboard;
mod commands;
mod core;
mod crop;
mod edit;
mod navigate;
mod note;
mod rotate_cursor;
mod script;
mod snap;
mod style;
#[cfg(test)]
mod tests;
pub mod tools;
mod transform;

use stencil_macros::keymap;
use stencil_math::{DVec2, Vec2};
use stencil_ui::{Cursor, Key, Modifiers, PointerType};

#[cfg(all(test, target_os = "macos"))]
pub(crate) use self::clipboard::tests::svg_markup_draws_at_twice_its_size;
pub use self::{
	clipboard::{Decoded, Picture, SvgPicture},
	core::Core,
	note::{NOTE_SIZE, Side},
	script::{Batch, End, Make, ScriptError},
};
use crate::{
	camera::{Camera, Frame, Scrolling},
	doc::{Doc, History},
	geom::DRect,
	ink::Brush,
	model::{
		Align, Asset, Bold, Change, Color, Dash, FillStyle, Form, Head, Heads, Id, Kind, Look, Op,
		Paper, Route, Shape, Snapshot, Styled, Swatch, TextStyle, VAlign,
	},
	overlay::{self, Overlay},
};

/// The outline widths the style panel offers, thinnest first; a figure
/// snapped from ink takes the one nearest the ink's width.
pub const WIDTHS: [f32; 4] = [1.0, 2.0, 4.0, 8.0];

/// The pasteboard type of the canvas's own copied shapes (JSON of a
/// [`crate::model::Snapshot`]-like clip: shapes, assets, their bounds).
pub const CLIP_TYPE: &str = "so.stencil.canvas.clip";

/// The tool the pointer draws with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tool {
	/// Select, move, resize, rotate; double-click edits text, enters groups
	/// or crops images.
	#[default]
	Select,
	/// Select by drawing a freeform loop around shapes (drags on empty
	/// canvas lasso instead of marquee); otherwise [`Tool::Select`].
	Lasso,
	/// Pan the camera.
	Hand,
	/// Pressure ink.
	Draw,
	/// The highlighter.
	Highlight,
	/// Erase what the eraser passes over: whole shapes, or only the ink
	/// under it ([`Style::erase`]).
	Eraser,
	/// A laser pointer: a glowing trail that fades, never part of the
	/// document (presenting, pointing things out).
	Laser,
	/// Arrows that attach to shapes.
	Arrow,
	/// Straight lines.
	Line,
	/// Box shapes.
	Geo(Form),
	/// Click vertices, close to finish.
	Polygon,
	/// Click anchors of a smooth curve.
	Curve,
	/// Click to type.
	Text,
}

/// Which button a pointer event is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Button {
	/// Left click, pen tip, finger.
	#[default]
	Primary,
	/// The middle button (pans).
	Middle,
	/// Right click or ⌃-click (context menu).
	Secondary,
	/// A pen's eraser end (erases from any tool).
	Eraser,
}

/// A predicted future sample of a pen (view px), to draw ahead of latency.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Predicted {
	/// View position.
	pub pos:      DVec2,
	/// Pressure, `0..=1`.
	pub pressure: f32,
}

/// One pointer event, in view px (from the canvas surface's top-left).
#[derive(Clone, Debug, PartialEq)]
pub struct Pointer {
	/// Which contact (touch and pen ids differ per contact).
	pub id:        u32,
	/// Mouse, pen or touch.
	pub device:    PointerType,
	/// The button this event is about (the held one, for moves).
	pub button:    Button,
	/// Where.
	pub pos:       DVec2,
	/// Pressure, `0..=1` (mouse: 0.5 while pressed).
	pub pressure:  f32,
	/// Pen tilt, degrees.
	pub tilt:      Vec2,
	/// Modifiers held.
	pub mods:      Modifiers,
	/// The host's input timestamp, ms.
	pub time:      f64,
	/// Click count of a press (2 for a double click).
	pub clicks:    u32,
	/// The primary contact of its kind (the first finger).
	pub primary:   bool,
	/// Predicted samples after this one (pens that report them).
	pub predicted: Vec<Predicted>,
}

/// A trackpad gesture phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Phase {
	/// Fingers down.
	Began,
	/// Moving.
	#[default]
	Changed,
	/// Lifted.
	Ended,
	/// A step with no gesture around it (a pinch the host reports as
	/// Ctrl+wheel, on the web and Windows).
	Step,
}

/// An Apple Pencil gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pencil {
	/// A double tap on the Pencil: toggles the eraser and back.
	DoubleTap,
	/// A squeeze: the pen palette at the Pencil's last position.
	Squeeze,
}

/// Measures text the way the renderer lays it out ([`crate::text`]); the
/// host implements it over its font system so the editor stays font-free.
pub trait Measure {
	/// The laid-out size of `text` in page units, wrapped at `width` when
	/// given.
	fn measure(&mut self, text: Styled<'_>, look: Look, width: Option<f64>) -> DVec2;
}

/// What an in-place edit has in its field: what [`Editor::edit_text`]
/// shows in the shape.
#[derive(Clone, Copy, Debug)]
pub struct Draft<'a> {
	/// The text.
	pub text: &'a str,
	/// What of it is bold; `None` keeps the shape's bold words, those the
	/// text changed between them following it.
	pub bold: Option<&'a Bold>,
}

impl<'a> From<&'a str> for Draft<'a> {
	fn from(text: &'a str) -> Self {
		Self { text, bold: None }
	}
}

/// Text being edited in place: the host shows an editor over it, hands
/// each change to [`Editor::edit_text`] and ends it with
/// [`Editor::commit_edit`].
#[derive(Clone, Debug, PartialEq)]
pub struct Editing {
	/// The shape (a text box, a labelled shape or an arrow).
	pub id:      Id,
	/// The text when editing began.
	pub text:    String,
	/// What of it was bold then.
	pub bold:    Bold,
	/// Its style.
	pub style:   TextStyle,
	/// The document look (the face).
	pub look:    Look,
	/// The box the text lays out in, page corners clockwise from its own
	/// top-left (rotated with the shape), following the shape as it grows.
	pub corners: [DVec2; 4],
	/// The wrap width in page units; `None` grows with the text (autosize).
	pub width:   Option<f64>,
	/// A shape label: the text shrinks to fit its box ([`crate::text::fit`])
	/// rather than laying out at the style size.
	pub fit:     bool,
	/// The shape was created for this edit (an empty commit deletes it).
	pub fresh:   bool,
}

/// Something only the host can do.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
	/// Show the object menu ([`Editor::menu`]) at a view point.
	Menu {
		/// View px.
		at: DVec2,
	},
	/// Show the pen palette at a view point (a Pencil squeeze or a long
	/// press with the pen).
	Palette {
		/// View px.
		at: DVec2,
	},
	/// Pick an image to insert (the image tool's click).
	PickImage {
		/// Where to put it, page.
		at: DVec2,
	},
}

/// The fill a hollow shape (or the current style) takes when a fill style
/// is picked for it: the pale slot, a quiet ground in both themes.
pub const DEFAULT_FILL: Color = Color::Swatch(Swatch::PALE);

/// The style new shapes take and the inspector shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
	/// Stroke and ink color.
	pub color:       Color,
	/// Fill for box shapes, polygons, closed curves and closed pen strokes;
	/// `None` for hollow.
	pub fill:        Option<Color>,
	/// How the fill paints.
	pub fill_style:  FillStyle,
	/// Outline width.
	pub width:       f32,
	/// Outline dash.
	pub dash:        Dash,
	/// Shape opacity.
	pub opacity:     f32,
	/// Text and label style.
	pub text:        TextStyle,
	/// Pen diameter.
	pub ink:         f32,
	/// What the pen draws with: pen, monoline or fountain pen.
	pub brush:       Brush,
	/// Highlighter diameter.
	pub highlighter: f32,
	/// Highlighter color (its own, so marking up stays yellow while the
	/// pen draws in ink).
	pub marker:      Color,
	/// Sticky note color (the note tool's own, so notes stay yellow while
	/// shapes take other colors).
	pub note:        Color,
	/// Sticky notes' label size (larger than other labels').
	pub note_size:   f32,
	/// Arrow and line heads.
	pub heads:       Heads,
	/// Arrow routing.
	pub route:       Route,
	/// New lines run as one smooth curve through their points.
	pub spline:      bool,
	/// Eraser diameter, view px.
	pub eraser:      f32,
	/// What the eraser removes.
	pub erase:       EraseMode,
}

/// What the eraser removes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EraseMode {
	/// Every shape it touches, whole.
	#[default]
	Object,
	/// Only the ink under it: strokes it crosses split around the gap;
	/// other shapes stay.
	Partial,
}

/// One edit to the current [`Style`]: applied to the selection (one undo
/// step) and remembered for new shapes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StyleEdit {
	/// Stroke, ink and text color.
	Color(Color),
	/// Fill.
	Fill(Option<Color>),
	/// How the fill paints; `None` takes the fill away, a style gives a
	/// hollow shape [`DEFAULT_FILL`].
	FillStyle(Option<FillStyle>),
	/// Outline width.
	Width(f32),
	/// Outline dash.
	Dash(Dash),
	/// Opacity.
	Opacity(f32),
	/// Font size.
	FontSize(f32),
	/// Horizontal text alignment.
	Align(Align),
	/// Vertical text alignment.
	VAlign(VAlign),
	/// Bold.
	Bold(bool),
	/// Italic.
	Italic(bool),
	/// Underline.
	Underline(bool),
	/// Pen or highlighter diameter (whichever the tool or selection is).
	InkSize(f32),
	/// The pen's brush (pen strokes take it; the highlighter has none).
	Brush(Brush),
	/// The start head.
	StartHead(Head),
	/// The end head.
	EndHead(Head),
	/// Arrow routing.
	Route(Route),
	/// A line's run: one smooth curve through its points, or straight
	/// segments.
	Spline(bool),
	/// Eraser diameter.
	Eraser(f32),
	/// What the eraser removes.
	EraseMode(EraseMode),
	/// A closed box shape's outline (a rectangle becomes an ellipse); not
	/// remembered: the shape tools pick the form of new shapes.
	Form(Form),
}

/// What the inspector shows for the selection (or the tool when nothing is
/// selected): each field `Some` when every selected shape that has it
/// agrees, `None` when they differ or none has it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Inspect {
	/// Stroke, ink or text color.
	pub color:      Option<Color>,
	/// Fill (`Some(None)`: hollow).
	pub fill:       Option<Option<Color>>,
	/// How the fill paints (`Some(None)`: hollow).
	pub fill_style: Option<Option<FillStyle>>,
	/// Outline width.
	pub width:      Option<f32>,
	/// Dash.
	pub dash:       Option<Dash>,
	/// Opacity.
	pub opacity:    Option<f32>,
	/// Text style fields.
	pub size:       Option<f32>,
	/// Alignment.
	pub align:      Option<Align>,
	/// Vertical alignment.
	pub valign:     Option<VAlign>,
	/// Bold, all of the text.
	pub bold:       Option<bool>,
	/// Italic.
	pub italic:     Option<bool>,
	/// Underline.
	pub underline:  Option<bool>,
	/// Ink diameter.
	pub ink:        Option<f32>,
	/// The pen strokes' brush.
	pub brush:      Option<Brush>,
	/// Heads.
	pub heads:      Option<Heads>,
	/// Routing.
	pub route:      Option<Route>,
	/// A line's smooth curve through its points.
	pub spline:     Option<bool>,
	/// A closed box shape's outline.
	pub form:       Option<Form>,
	/// Which controls apply: any shape with an outline, a fill, text, ink,
	/// heads, a route.
	pub has:        Has,
}

/// Which style controls apply to an [`Inspect`]ed selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "independent capability flags")]
pub struct Has {
	/// Outline width and dash.
	pub stroke: bool,
	/// Fill.
	pub fill:   bool,
	/// Text style.
	pub text:   bool,
	/// Ink diameter.
	pub ink:    bool,
	/// The pen's brush (pen strokes, the Draw tool).
	pub brush:  bool,
	/// Heads.
	pub heads:  bool,
	/// Routing.
	pub route:  bool,
	/// A line's run ([`StyleEdit::Spline`]).
	pub spline: bool,
	/// A label placed in a box (vertical alignment).
	pub label:  bool,
	/// A closed box outline to swap ([`StyleEdit::Form`]).
	pub form:   bool,
}

/// Everything the editor does on request: tools, edits, arrangement, view.
/// Hosts bind keys and menus to these ([`Command::id`] names them).
#[keymap]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
	/// Switch tool.
	#[key(of = Tool::Select, id = "tool_select", label = "command.select", keys = ["v"])]
	#[key(of = Tool::Lasso, id = "tool_lasso", label = "command.lasso", keys = ["s"])]
	#[key(of = Tool::Hand, id = "tool_hand", label = "command.hand", keys = ["h"])]
	#[key(of = Tool::Draw, id = "tool_draw", label = "command.draw", keys = ["d"])]
	#[key(of = Tool::Highlight, id = "tool_highlight", label = "command.highlight", keys = ["shift+d"])]
	#[key(of = Tool::Eraser, id = "tool_eraser", label = "command.eraser", keys = ["e", "x"])]
	#[key(of = Tool::Laser, id = "tool_laser", label = "command.laser_pointer", keys = ["k"])]
	#[key(of = Tool::Arrow, id = "tool_arrow", label = "command.arrow", keys = ["a"])]
	#[key(of = Tool::Line, id = "tool_line", label = "command.line", keys = ["l"])]
	#[key(of = Tool::Geo(Form::Rect), id = "tool_rect", label = "command.rectangle", keys = ["r"])]
	#[key(of = Tool::Geo(Form::Ellipse), id = "tool_ellipse", label = "command.ellipse", keys = ["o"])]
	#[key(of = Tool::Geo(Form::Diamond), id = "tool_diamond", label = "command.diamond")]
	#[key(of = Tool::Geo(Form::Triangle), id = "tool_triangle", label = "command.triangle")]
	#[key(of = Tool::Geo(Form::Hexagon), id = "tool_hexagon", label = "command.hexagon")]
	#[key(of = Tool::Geo(Form::Parallelogram), id = "tool_parallelogram", label = "command.parallelogram")]
	#[key(of = Tool::Geo(Form::Star), id = "tool_star", label = "command.star")]
	#[key(of = Tool::Geo(Form::Cylinder), id = "tool_cylinder", label = "command.cylinder")]
	#[key(of = Tool::Geo(Form::Pill), id = "tool_pill", label = "command.pill")]
	#[key(of = Tool::Geo(Form::Bracket), id = "tool_bracket", label = "command.bracket")]
	#[key(of = Tool::Geo(Form::Brace), id = "tool_brace", label = "command.brace")]
	#[key(of = Tool::Polygon, id = "tool_polygon", label = "command.polygon", keys = ["p"])]
	#[key(of = Tool::Curve, id = "tool_curve", label = "command.curve")]
	#[key(of = Tool::Text, id = "tool_text", label = "command.text", keys = ["t"])]
	#[key(of = Tool::Geo(Form::Note), id = "tool_note", label = "command.note", keys = ["n"])]
	Tool(Tool),
	/// Keep creation tools armed after a shape (else they return to select).
	#[key(label = "command.keep_tool_selected", keys = ["q"])]
	ToggleToolLock,
	/// Undo.
	#[key(label = "command.undo", keys = ["cmd+z"])]
	Undo,
	/// Redo.
	#[key(label = "command.redo", keys = ["apple:shift+cmd+z", "pc:ctrl+y"])]
	Redo,
	/// Delete the selection.
	#[key(label = "command.delete")]
	Delete,
	/// Duplicate the selection (offset 16, 16).
	#[key(label = "command.duplicate", keys = ["cmd+d"])]
	Duplicate,
	/// Select every shape at the current group level.
	#[key(label = "command.select_all", keys = ["cmd+a"])]
	SelectAll,
	/// Leave the entered group, else clear the selection.
	#[key(label = "command.deselect")]
	Deselect,
	/// Group the selection; a lone selected group ungroups (⌘G toggles).
	#[key(label = "command.group", keys = ["cmd+g"])]
	Group,
	/// Ungroup the selected groups.
	#[key(label = "command.ungroup", keys = ["shift+cmd+g"])]
	Ungroup,
	/// Lock the selection (it deselects: locked shapes ignore the
	/// pointer), or unlock it when every selected shape is locked.
	#[key(label = "command.lock", keys = ["shift+l", "shift+cmd+l"])]
	ToggleLock,
	/// Unlock every locked shape on the canvas.
	#[key(label = "command.unlock_all")]
	UnlockAll,
	/// Copy the first selected shape's style.
	#[key(label = "command.copy_style")]
	CopyStyle,
	/// Apply the copied style to the selection.
	#[key(label = "command.paste_style")]
	PasteStyle,
	/// To the front.
	#[key(label = "command.bring_to_front", keys = ["cmd+]"])]
	BringToFront,
	/// One step forward.
	#[key(label = "command.bring_forward", keys = ["]"])]
	BringForward,
	/// One step back.
	#[key(label = "command.send_backward", keys = ["["])]
	SendBackward,
	/// To the back.
	#[key(label = "command.send_to_back", keys = ["cmd+["])]
	SendToBack,
	/// Align the selection's left edges (two or more).
	#[key(label = "command.align_left", keys = ["alt+a"])]
	AlignLeft,
	/// Align centers horizontally.
	#[key(label = "command.align_centers", keys = ["alt+h"])]
	AlignCenter,
	/// Align right edges.
	#[key(label = "command.align_right", keys = ["alt+d"])]
	AlignRight,
	/// Align top edges.
	#[key(label = "command.align_top", keys = ["alt+w"])]
	AlignTop,
	/// Align middles vertically.
	#[key(label = "command.align_middles", keys = ["alt+v"])]
	AlignMiddle,
	/// Align bottom edges.
	#[key(label = "command.align_bottom", keys = ["alt+s"])]
	AlignBottom,
	/// Even horizontal spacing (three or more).
	#[key(id = "distribute_horizontally", label = "command.distribute_horizontally", keys = ["alt+shift+h"])]
	DistributeH,
	/// Even vertical spacing (three or more).
	#[key(id = "distribute_vertically", label = "command.distribute_vertically", keys = ["alt+shift+v"])]
	DistributeV,
	/// Widen two or more shapes to the selection's full width.
	#[key(id = "stretch_horizontally", label = "command.stretch_horizontally")]
	StretchH,
	/// Heighten two or more shapes to the selection's full height.
	#[key(id = "stretch_vertically", label = "command.stretch_vertically")]
	StretchV,
	/// Line two or more shapes up left to right with an even gap.
	#[key(id = "stack_horizontally", label = "command.stack_horizontally")]
	StackH,
	/// Line two or more shapes up top to bottom with an even gap.
	#[key(id = "stack_vertically", label = "command.stack_vertically")]
	StackV,
	/// Pack two or more shapes into a compact block about their center.
	#[key(label = "command.pack")]
	Pack,
	/// Turn the selection 15° clockwise (to the next multiple of 15°).
	#[key(id = "rotate_clockwise", label = "command.rotate_clockwise", keys = ["shift+."])]
	RotateCw,
	/// Turn the selection 15° counterclockwise.
	#[key(id = "rotate_counterclockwise", label = "command.rotate_counterclockwise", keys = ["shift+,"])]
	RotateCcw,
	/// Mirror horizontally.
	#[key(id = "flip_horizontally", label = "command.flip_horizontally", keys = ["shift+h"])]
	FlipH,
	/// Mirror vertically.
	#[key(id = "flip_vertically", label = "command.flip_vertically", keys = ["shift+v"])]
	FlipV,
	/// Edit the selected shape's text.
	#[key(label = "command.edit_text")]
	EditText,
	/// Crop the selected image: its crop box takes handles and its picture
	/// moves under it ([`Editor::cropping`]).
	#[key(label = "command.crop")]
	Crop,
	/// Show the selected cropped image's whole picture again, about the same
	/// center at the same scale.
	#[key(label = "command.reset_crop")]
	ResetCrop,
	/// Ask the host for an image to insert at the view center.
	#[key(label = "command.insert_image")]
	InsertImage,
	/// Zoom in a step about the view center.
	#[key(label = "command.zoom_in", keys = ["cmd+=", "="])]
	ZoomIn,
	/// Zoom out a step.
	#[key(label = "command.zoom_out", keys = ["cmd+-", "-"])]
	ZoomOut,
	/// Fit everything.
	#[key(label = "command.zoom_to_fit", keys = ["shift+1"])]
	ZoomToFit,
	/// Fit the selection.
	#[key(label = "command.zoom_to_selection", keys = ["shift+2"])]
	ZoomToSelection,
	/// Back to 100%.
	#[key(label = "command.zoom_to_100", keys = ["shift+0"])]
	ZoomReset,
	/// Set the document look.
	#[key(of = Look::Clean, id = "look_clean", label = "command.clean")]
	#[key(of = Look::Mono, id = "look_mono", label = "command.mono")]
	#[key(of = Look::Sketch, id = "look_sketch", label = "command.sketch")]
	Look(Look),
	/// Set the paper.
	#[key(of = Paper::Dots, id = "paper_dots", label = "command.dots")]
	#[key(of = Paper::Grid, id = "paper_grid", label = "command.grid")]
	#[key(of = Paper::Lines, id = "paper_lines", label = "command.lines")]
	#[key(of = Paper::None, id = "paper_none", label = "command.none")]
	Paper(Paper),
	/// Set the fill style of the selection and of new shapes
	/// ([`StyleEdit::FillStyle`]; `None` takes the fill away).
	#[key(of = None, id = "fill_none", label = "command.no_fill")]
	#[key(of = Some(FillStyle::Semi), id = "fill_semi", label = "command.semi_fill")]
	#[key(of = Some(FillStyle::Solid), id = "fill_solid", label = "command.solid_fill", keys = ["alt+f"])]
	#[key(of = Some(FillStyle::Pattern), id = "fill_pattern", label = "command.pattern_fill", keys = ["alt+shift+f"])]
	Fill(Option<FillStyle>),
}

/// What [`Editor::paste`] gets.
#[derive(Clone, Debug)]
pub enum Paste {
	/// The canvas's own clip ([`CLIP_TYPE`] bytes).
	Clip(Vec<u8>),
	/// Shapes decoded from another app's copy.
	Shapes(Import),
	/// Plain text: a text box.
	Text(String),
	/// Pictures, laid out together ([`Decoded::read`] reads image files).
	Pictures(Vec<Picture>),
}

/// Shapes decoded from another app's copy ([`crate::freeform`],
/// [`crate::tldraw`]): what [`Paste::Shapes`] lands, centered where the
/// paste goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Import {
	/// The shapes, parents before their children. Top-level shapes have no
	/// parent and keys ordered back to front.
	pub shapes: Vec<Shape>,
	/// The image assets the shapes show, one per distinct
	/// [`AssetId`](crate::model::AssetId).
	pub assets: Vec<Asset>,
}

impl Import {
	/// Fits imported text to the canvas font before inserting or rendering the
	/// shapes.
	pub fn fit_text(&mut self, look: Look, measure: &mut dyn Measure) {
		for shape in &mut self.shapes {
			if matches!(&shape.kind, Kind::Text(t) if t.autosize || t.h == 0.0) {
				edit::fit(shape, look, measure);
			}
		}
	}
}

/// What [`Editor::copy`] gives the host for the pasteboard.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
	/// The [`CLIP_TYPE`] flavor.
	pub data:   Vec<u8>,
	/// The copied text boxes' and labels' text, for other apps.
	pub text:   Option<String>,
	/// The copied shapes' page bounds (for an image flavor the host renders).
	pub bounds: DRect,
	/// The copied shapes.
	pub ids:    Vec<Id>,
}

/// An edit-free summary for menus: what the object menu offers here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "independent menu facts")]
pub struct MenuFacts {
	/// Something is selected.
	pub selected:   bool,
	/// Two or more selected (align, stack, stretch, pack).
	pub several:    bool,
	/// Three or more selected (distribute).
	pub many:       bool,
	/// A selected group (ungroup).
	pub group:      bool,
	/// Every selected shape is locked (unlock).
	pub locked:     bool,
	/// Some shape on the canvas is locked (unlock all).
	pub unlockable: bool,
	/// A style was copied.
	pub style:      bool,
	/// The canvas holds a shape (copy as, export as).
	pub shapes:     bool,
	/// The lone selection is an image that can be cropped (crop).
	pub image:      bool,
	/// …and it is cropped (reset crop).
	pub cropped:    bool,
}

/// The editor of one canvas.
pub struct Editor {
	core:    Core,
	tools:   tools::Tools,
	/// The style [`Command::CopyStyle`] took.
	copied:  Option<Vec<StyleEdit>>,
	/// A run of arrow-key nudges is open in history.
	nudging: bool,
	/// The text box hidden while its editor shows.
	hidden:  Option<Id>,
}

/// Labelled shape `id` placed on the page with its label emptied (drawn
/// while its label is edited); `None` for text boxes and other kinds.
fn unlabelled(core: &Core, id: Id) -> Option<overlay::Preview> {
	let mut shape = core.doc.shape(id)?.clone();
	match &mut shape.kind {
		Kind::Geo(g) => g.label.clear(),
		Kind::Polygon(p) => p.label.clear(),
		Kind::Arrow(a) => a.label.clear(),
		_ => return None,
	}
	let m = core.doc.transform(id);
	shape.parent = None;
	shape.x = m.translation.x;
	shape.y = m.translation.y;
	shape.rotation = m.matrix2.x_axis.y.atan2(m.matrix2.x_axis.x);
	Some(overlay::Preview { shape, alpha: 1.0 })
}

impl Editor {
	/// An editor over `snapshot`, minting ids from `seed` (random in a
	/// window, constant in headless runs).
	#[must_use]
	pub fn new(snapshot: Snapshot, seed: u64) -> Self {
		Self {
			core:    Core::new(snapshot, seed),
			tools:   tools::Tools::default(),
			copied:  None,
			nudging: false,
			hidden:  None,
		}
	}

	/// The document.
	#[must_use]
	pub const fn doc(&self) -> &Doc {
		&self.core.doc
	}

	/// The camera.
	#[must_use]
	pub const fn camera(&self) -> Camera {
		self.core.camera
	}

	/// The camera once the flight or zoom glide under way lands (after
	/// [`Self::show`], say); the camera itself while it rests.
	#[must_use]
	pub const fn landing(&self) -> Camera {
		self.core.motion.landing(&self.core.camera)
	}

	/// The view's size, CSS px ([`Self::set_view`]).
	#[must_use]
	pub const fn view(&self) -> DVec2 {
		self.core.view
	}

	/// Flies the camera to show page area `area` whole, at 100% at most.
	pub fn show(&mut self, area: DRect) {
		commands::frame(&mut self.core, area, 1.0);
	}

	/// The undo history of this editor's own edits.
	#[must_use]
	pub const fn history(&self) -> &History {
		&self.core.history
	}

	/// The page box of shape `id`'s frame (a group's: its leaves'); `None`
	/// when it is absent or an empty group.
	#[must_use]
	pub fn frame(&self, id: Id) -> Option<DRect> {
		self.core.page_frame(id)
	}

	/// Whether the camera is animating (a glide, inertia, a pinch): the
	/// renderer holds its raster zoom meanwhile.
	#[must_use]
	pub fn moving(&self) -> bool {
		self.core.motion.moving()
	}

	/// Tells the editor the view's size (CSS px) and device scale.
	pub const fn set_view(&mut self, size: DVec2) {
		self.core.view = size;
	}

	/// The chrome to draw over the document.
	#[must_use]
	pub const fn overlay(&self) -> &Overlay {
		&self.core.overlay
	}

	/// The selected shapes, in selection order.
	#[must_use]
	pub fn selection(&self) -> &[Id] {
		&self.core.selection
	}

	/// Replaces the selection (ids not selectable at the current group level
	/// select their selectable ancestor).
	pub fn select(&mut self, ids: &[Id]) {
		let ids = ids
			.iter()
			.filter(|&&id| self.core.doc.shape(id).is_some())
			.map(|&id| self.core.selectable(id))
			.collect();
		self.core.set_selection(ids);
		self.sync();
	}

	/// The active tool.
	#[must_use]
	pub const fn tool(&self) -> Tool {
		self.tools.tool()
	}

	/// Whether creation tools stay armed.
	#[must_use]
	pub const fn tool_locked(&self) -> bool {
		self.tools.locked()
	}

	/// Whether only pens draw while fingers select and pan (a pen was seen,
	/// or the user chose it).
	#[must_use]
	pub fn pencil_only(&self) -> bool {
		self.tools.router().pencil_only()
	}

	/// Chooses pencil-only drawing explicitly (`None`: automatic).
	pub const fn set_pencil_only(&mut self, on: Option<bool>) {
		self.tools.router_mut().set_pencil_only(on);
	}

	/// The style new shapes take.
	#[must_use]
	pub const fn style(&self) -> &Style {
		&self.core.style
	}

	/// The selection's style for the inspector (the tool's when nothing is
	/// selected).
	#[must_use]
	pub fn inspect(&self) -> Inspect {
		style::inspect(&self.core, self.tools.tool())
	}

	/// Changes the style: the selection's shapes as one undo step, and the
	/// style new shapes take. Text boxes whose font size or weight changes
	/// are resized to their text with `measure`.
	pub fn set_style(&mut self, edit: StyleEdit, measure: &mut dyn Measure) {
		self.settle();
		crop::end(&mut self.core);
		style::set(&mut self.core, self.tools.tool(), edit, Some(measure));
		self.sync();
	}

	/// Seals a run of nudges before anything else happens.
	fn settle(&mut self) {
		if self.nudging {
			self.nudging = false;
			self.core.mark();
		}
	}

	/// Brings the chrome up to date with the selection and the edit.
	fn sync(&mut self) {
		let core = &mut self.core;
		edit::follow(core);
		core.overlay.selection = core.selection_chrome();
		crop::sync(core);
		core.overlay.selected.clear();
		// Several selected, or a lasso still drawn (it shows no box): each
		// one outlined.
		if core.selection.len() > 1 || !core.overlay.lasso.is_empty() {
			core.overlay.selected.extend_from_slice(&core.selection);
		}
		// The shape being edited: a text box is hidden (the host's editor
		// shows its text); a labelled shape draws from a preview without
		// its label.
		let hidden = core
			.editing
			.as_ref()
			.map(|e| e.id)
			.filter(|&id| core.doc.shape(id).is_some());
		if let Some(old) = self.hidden.take() {
			core.overlay.hidden.retain(|&id| id != old);
			core.overlay.previews.retain(|p| p.shape.id != old);
		}
		if let Some(id) = hidden {
			core.overlay.hidden.push(id);
			if let Some(preview) = unlabelled(core, id) {
				core.overlay.previews.push(preview);
			}
			self.hidden = Some(id);
		}
	}

	/// A press. It ends the in-place edit, keeping the text (hosts hand
	/// over what was typed first, [`Self::edit_text`]); with a tool that
	/// marks the page, that press only ends it.
	pub fn pointer_down(&mut self, p: &Pointer) {
		self.settle();
		self.tools.down(&mut self.core, p);
		self.sync();
	}

	/// A move (pressed or hovering).
	pub fn pointer_move(&mut self, p: &Pointer) {
		self.tools.moved(&mut self.core, p);
		self.sync();
	}

	/// A release.
	pub fn pointer_up(&mut self, p: &Pointer) {
		self.tools.up(&mut self.core, p);
		self.sync();
	}

	/// The host took contact `id` away (a palm, a system gesture, blur):
	/// abandon what it was doing.
	pub fn pointer_cancel(&mut self, id: u32) {
		self.tools.pointer_cancel(&mut self.core, id);
		self.sync();
	}

	/// Refits the text boxes a gesture just resized to their text: a box
	/// whose width changed takes its wrapped height, one that scaled its
	/// font its new size (the editor is font-free). Hosts call it after
	/// every input with the measurer their renderer lays text out with; it
	/// joins the open undo step.
	pub fn refit(&mut self, measure: &mut dyn Measure) {
		if self.core.refit.is_empty() {
			return;
		}
		let look = self.core.doc.meta().look;
		let ops = std::mem::take(&mut self.core.refit)
			.into_iter()
			.filter_map(|id| {
				let shape = self.core.doc.shape(id)?;
				let mut next = shape.clone();
				edit::fit(&mut next, look, measure);
				(next != *shape).then_some(Op::Put(next))
			})
			.collect();
		self.core.commit(Change { ops });
		self.sync();
	}

	/// The pointer left the view (hover ends).
	pub fn pointer_leave(&mut self) {
		self.tools.leave(&mut self.core);
	}

	/// A wheel or trackpad scroll at view point `at` (`delta` in view px, a
	/// mouse wheel's lines already counted as px): pans, sideways for a
	/// vertical wheel turned with Shift; with ⌘, ⌃ or ⌥ (or a pinch the host
	/// reports as a wheel) zooms about `at`. Mouse-wheel notches glide in
	/// when [`Scrolling::smooth`].
	pub fn wheel(&mut self, at: DVec2, delta: DVec2, precise: bool, mods: Modifiers, time: f64) {
		self.core.now = time;
		let zoom = mods.primary || mods.secondary || mods.alt;
		// macOS turns Shift+wheel sideways itself; elsewhere it arrives
		// vertical.
		let delta = if mods.shift && !zoom && delta.x == 0.0 {
			DVec2::new(delta.y, 0.0)
		} else {
			delta
		};
		let room = self.core.room();
		self
			.core
			.motion
			.wheel(&mut self.core.camera, at, delta, precise, zoom, time, &room);
		self.tools.replay(&mut self.core);
		self.sync();
	}

	/// A trackpad pinch step about view point `at` (`scale` multiplies the
	/// zoom); a [`Phase::Step`] glides there.
	pub fn magnify(&mut self, at: DVec2, scale: f64, phase: Phase, time: f64) {
		self.core.now = time;
		let room = self.core.room();
		let motion = &mut self.core.motion;
		if phase == Phase::Step {
			motion.zoom_step(&self.core.camera, at, scale, time, &room);
		} else {
			motion.pinch(&mut self.core.camera, at, scale, phase == Phase::Ended, time, &room);
		}
		self.tools.replay(&mut self.core);
		self.sync();
	}

	/// An Apple Pencil gesture.
	pub fn pencil(&mut self, gesture: Pencil) {
		self.settle();
		self.tools.pencil(&mut self.core, gesture);
		self.sync();
	}

	/// Takes the user's scrolling preferences: whether mouse-wheel notches
	/// glide and whether the view stretches past the edge of its room (hosts
	/// pass their own, as they change).
	pub const fn set_scrolling(&mut self, scrolling: Scrolling) {
		self.core.motion.set_scrolling(scrolling);
	}

	/// Takes the host document's input tuning: the touch slop a finger's
	/// press drags past and the long press it holds after (the canvas view
	/// passes its document's with every pointer event).
	pub const fn set_tuning(&mut self, tuning: stencil_ui::InputTuning) {
		self.core.tuning = tuning;
	}

	/// Makes the resize handles round touch dots that a finger reaches from
	/// 44 CSS px around (the phone), or the pointer's small squares.
	pub const fn set_dots(&mut self, dots: bool) {
		self.core.dots = dots;
	}

	/// Whether the resize handles are touch dots ([`Self::set_dots`]).
	#[must_use]
	pub const fn dots(&self) -> bool {
		self.core.dots
	}

	/// Puts the camera at `camera` at once (zoom clamped), stopping any
	/// glide (a host restoring a saved view). It stays there, near the
	/// content or not, until the user moves it; with a frame
	/// ([`Self::set_frame`]) it is held on it.
	pub fn set_camera(&mut self, camera: Camera) {
		let scrolling = self.core.motion.scrolling();
		self.core.motion = crate::camera::Motion::default();
		self.core.motion.set_scrolling(scrolling);
		let room = self.core.room();
		self.core.camera = if room.frame.is_some() {
			room.hold(camera)
		} else {
			Camera {
				zoom: camera
					.zoom
					.clamp(crate::camera::MIN_ZOOM, crate::camera::MAX_ZOOM),
				..camera
			}
		};
		self.tools.replay(&mut self.core);
		self.sync();
	}

	/// Holds the camera on `frame` (a host whose page is one picture: Tern's
	/// image annotator): drags, scrolls, pinches and flights zoom no further
	/// out than shows it whole nor in than its `max_zoom`, and pan only
	/// within it, rubber-banding at its edges; `None` lets the camera roam
	/// the page again. A camera off the frame jumps onto it at once.
	pub fn set_frame(&mut self, frame: Option<Frame>) {
		self.core.frame = frame;
		if frame.is_some() {
			self.set_camera(self.core.camera);
		}
	}

	/// Moves the view, keeping its zoom, so page point `center` sits in its
	/// middle: a glide, or a jump when `instant` (the minimap's press and
	/// drag). The camera stays where it lands, near the content or not.
	pub fn center_on(&mut self, center: DVec2, instant: bool, time: f64) {
		self.core.now = time;
		let zoom = self.landing().zoom;
		let target = Camera { origin: center - self.core.view * 0.5 / zoom, zoom };
		if instant {
			self.set_camera(target);
		} else {
			let room = self.core.room();
			self
				.core
				.motion
				.fly(&self.core.camera, target, false, time, &room);
		}
	}

	/// A two-finger double tap: fit ↔ 100% about `at` (with a frame: its fit
	/// ↔ twice that, at least 100%).
	pub fn smart_magnify(&mut self, at: DVec2, time: f64) {
		self.core.now = time;
		let target = commands::smart_target(&self.core, at);
		let room = self.core.room();
		self
			.core
			.motion
			.fly(&self.core.camera, target, false, time, &room);
	}

	/// A key press the host did not bind to a [`Command`] (Space, Escape,
	/// Enter, Delete, Backspace, arrows, Tab, modifier changes); whether
	/// the editor used it.
	///
	/// With the select tools, Tab and ⇧Tab step through the shapes in
	/// reading order, ⌘ (PCs: Ctrl) with an arrow selects the nearest shape
	/// that way, and ⌘⇧↓/↑ go into the selected group and back out; the
	/// arrows alone nudge.
	pub fn key_down(&mut self, key: &Key, mods: Modifiers) -> bool {
		let arrow = match key {
			Key::Left => Some(DVec2::NEG_X),
			Key::Right => Some(DVec2::X),
			Key::Up => Some(DVec2::NEG_Y),
			Key::Down => Some(DVec2::Y),
			_ => None,
		};
		let accel = mods.primary || mods.secondary;
		if arrow.is_none() || accel {
			self.settle();
		}
		let selecting = matches!(self.tools.tool(), Tool::Select | Tool::Lasso);
		let used = match key {
			Key::Escape => self.escape(),
			Key::Space => self.tools.key(&mut self.core, key, mods, true),
			_ if self.tools.key(&mut self.core, key, mods, true) => true,
			Key::Delete | Key::Backspace => commands::run(&mut self.cx(), Command::Delete),
			Key::Enter => self.enter(),
			Key::Tab if selecting && !accel && !mods.alt => {
				navigate::step(&mut self.core, !mods.shift)
			},
			_ => match arrow {
				Some(dir) if !accel => self.nudge(dir, mods.shift),
				_ if !selecting => false,
				Some(_) if mods.shift => match key {
					Key::Up => navigate::out_of_group(&mut self.core),
					Key::Down => navigate::into_group(&mut self.core),
					_ => false,
				},
				Some(dir) => navigate::toward(&mut self.core, dir),
				None => false,
			},
		};
		self.sync();
		used
	}

	/// The [`commands::Cx`] over this editor.
	const fn cx(&mut self) -> commands::Cx<'_> {
		commands::Cx { core: &mut self.core, tools: &mut self.tools, copied: &mut self.copied }
	}

	/// Escape: cancels the gesture, else clears the laser's trail, else the
	/// edit, else leaves the entered group, else clears the selection, else
	/// returns to select — one layer per press.
	fn escape(&mut self) -> bool {
		let core = &mut self.core;
		if self.tools.busy() {
			self.tools.cancel(core);
			core.mark();
		} else if crop::end(core) {
			// Crop mode ends before anything else goes.
		} else if tools::laser::clear(core) {
			// The trail went at once; the next Escape goes on.
		} else if core.editing.is_some() {
			edit::end(core);
		} else if let Some(group) = core.focus {
			core.focus = core.parent(group);
			core.set_selection(vec![group]);
		} else if !core.selection.is_empty() {
			core.set_selection(Vec::new());
		} else if self.tools.tool() != Tool::Select {
			self.tools.set_tool(core, Tool::Select);
		} else {
			return false;
		}
		true
	}

	/// Enter: leaves crop mode, enters a selected group, crops a selected
	/// image, or edits the selected shape's text.
	fn enter(&mut self) -> bool {
		let core = &mut self.core;
		if crop::end(core) {
			return true;
		}
		let [id] = core.selection.as_slice() else {
			return false;
		};
		let id = *id;
		if matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Group)) {
			let kids: Vec<Id> = core.doc.children(Some(id)).to_vec();
			core.focus = Some(id);
			core.set_selection(kids);
			return true;
		}
		if matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Image(_))) {
			return commands::run(&mut self.cx(), Command::Crop);
		}
		commands::run(&mut self.cx(), Command::EditText)
	}

	/// Moves the selection a page unit (ten with Shift; more when zoomed
	/// out); a run of nudges is one undo step.
	fn nudge(&mut self, dir: DVec2, big: bool) -> bool {
		let ids: Vec<Id> = {
			let core = &self.core;
			core
				.roots(&core.selection)
				.into_iter()
				.filter(|&id| !core.locked(id))
				.collect()
		};
		if ids.is_empty() {
			return false;
		}
		if self.tools.busy() {
			self.tools.finish(&mut self.core);
		}
		let core = &mut self.core;
		if !self.nudging {
			core.mark();
			self.nudging = true;
		}
		let step = if big { 10.0 } else { 1.0 } / core.camera.zoom.min(1.0);
		// In crop mode the picture moves under the crop box.
		if crop::nudge(core, dir * step) {
			return true;
		}
		let ops = ids
			.iter()
			.filter_map(|&id| core.doc.shape(id))
			.map(|s| Op::Put(transform::translate(core, s, dir * step)))
			.collect();
		core.commit(Change { ops });
		true
	}

	/// A key release; whether the editor used it.
	pub fn key_up(&mut self, key: &Key, mods: Modifiers) -> bool {
		let used = self.tools.key(&mut self.core, key, mods, false);
		self.sync();
		used
	}

	/// Runs `command`; whether it applied (hosts fall through otherwise).
	/// A gesture in progress finishes first.
	pub fn run(&mut self, command: Command) -> bool {
		self.settle();
		let done = commands::run(&mut self.cx(), command);
		self.sync();
		done
	}

	/// [`Editor::run`], refitting text boxes to `measure` when the command
	/// changes the document look (in the same undo step). Hosts with a
	/// font system run commands through this.
	pub fn run_measured(&mut self, command: Command, measure: &mut dyn Measure) -> bool {
		let Command::Look(look) = command else {
			return self.run(command);
		};
		if !self.can(command) {
			return false;
		}
		self.settle();
		self.core.mark();
		edit::set_look(&mut self.core, look, measure);
		self.core.mark();
		self.sync();
		true
	}

	/// Whether `command` would do something now.
	#[must_use]
	pub fn can(&self, command: Command) -> bool {
		match command {
			Command::Undo => self.core.history.can_undo() || self.core.editing.is_some(),
			Command::Redo => self.core.history.can_redo(),
			_ => commands::can(&self.core, self.copied.is_some(), command),
		}
	}

	/// What the object menu offers.
	#[must_use]
	pub fn menu(&self) -> MenuFacts {
		commands::menu(&self.core, self.copied.is_some())
	}

	/// Advances animations and timers to `now` (ms); whether another frame
	/// is wanted.
	pub fn tick(&mut self, now: f64) -> bool {
		self.core.now = now;
		let before = self.core.camera;
		let room = self.core.room();
		let moving = self.core.motion.tick(&mut self.core.camera, now, &room);
		if self.core.camera != before {
			self.tools.replay(&mut self.core);
		}
		let timers = self.tools.tick(&mut self.core);
		let glowing = tools::laser::tick(&mut self.core, now);
		self.sync();
		moving || timers || glowing
	}

	/// When the editor next needs a frame though nothing animates now (the
	/// laser's idle session starting to fade), ms.
	#[must_use]
	pub fn wake(&self) -> Option<f64> {
		self.core.laser.wake(self.core.now)
	}

	/// The local edits made since the last call, oldest first.
	pub fn take_changes(&mut self) -> Vec<Change> {
		std::mem::take(&mut self.core.outbox)
	}

	/// Applies an edit made elsewhere (another window): never recorded in
	/// undo history; a gesture on a shape it removed is abandoned.
	pub fn receive(&mut self, change: &Change) {
		let removed: Vec<Id> = change
			.ops
			.iter()
			.filter_map(|op| match op {
				Op::Remove(id) => Some(*id),
				_ => None,
			})
			.collect();
		let core = &mut self.core;
		let hit = removed.iter().any(|id| {
			core.selection.contains(id)
				|| core
					.selection
					.iter()
					.any(|&s| core.ancestors(s).any(|a| a == *id))
				|| core.editing.as_ref().is_some_and(|e| e.id == *id)
		});
		core.doc.apply(change);
		if hit && self.tools.busy() {
			self.tools.abandon(core);
		}
		core.prune();
		self.sync();
	}

	/// Replaces the document (a resync), keeping the camera and the tool.
	pub fn reset(&mut self, snapshot: Snapshot) {
		let core = &mut self.core;
		core.history.clear();
		self.tools.abandon(core);
		core.doc = Doc::new(snapshot);
		core.history.clear();
		core.outbox.clear();
		self.nudging = false;
		core.prune();
		self.sync();
	}

	/// The text being edited in place.
	#[must_use]
	pub const fn editing(&self) -> Option<&Editing> {
		self.core.editing.as_ref()
	}

	/// The image in crop mode: its crop box shows handles, its whole
	/// picture shows dimmed around it.
	#[must_use]
	pub const fn cropping(&self) -> Option<Id> {
		self.core.cropping
	}

	/// Puts image `id` in crop mode with the select tool, locked or not: a
	/// host keeping a picture locked against the pointer (Tern's image
	/// annotator) crops it here, where [`Command::Crop`] takes only an
	/// unlocked one. The picture stays where it is: a drag moves the box
	/// over it, and the box reaches past it as far as the camera's frame
	/// ([`Self::set_frame`]) shows. Whether `id` is an image whose pixels
	/// the document holds.
	pub fn crop(&mut self, id: Id) -> bool {
		self.settle();
		if !matches!(self.tools.tool(), Tool::Select | Tool::Lasso) {
			self.tools.set_tool(&mut self.core, Tool::Select);
		}
		let began = crop::begin_held(&mut self.core, id);
		self.sync();
		began
	}

	/// Leaves crop mode, keeping the crop as it is; whether it was on.
	pub fn end_crop(&mut self) -> bool {
		let ended = crop::end(&mut self.core);
		self.sync();
		ended
	}

	/// Shows `draft` in the shape being edited as it is typed (text boxes
	/// refit through `measure`, labelled shapes grow to fit), in the edit's
	/// one undo step: its selection box, bound arrows and other windows
	/// follow live.
	pub fn edit_text<'a>(&mut self, draft: impl Into<Draft<'a>>, measure: &mut dyn Measure) {
		edit::retype(&mut self.core, draft.into(), measure);
		self.sync();
	}

	/// Ends the in-place edit with `draft` (an emptied text box is deleted,
	/// a fresh one without a trace); the edit undoes as one step.
	pub fn commit_edit<'a>(&mut self, draft: impl Into<Draft<'a>>, measure: &mut dyn Measure) {
		edit::commit(&mut self.core, draft.into(), measure);
		self.sync();
	}

	/// Whether the in-place edit is a sticky note's label, whose keys go to
	/// its neighbours ([`Editor::edit_beside`]).
	#[must_use]
	pub fn editing_note(&self) -> bool {
		self
			.core
			.editing
			.as_ref()
			.and_then(|e| self.core.doc.shape(e.id))
			.is_some_and(note::is_note)
	}

	/// Ends a note's label edit with `draft` and edits the note on `side`
	/// of it (tldraw's note keys: Tab right, ⇧Tab left, ⌘⏎ below, ⇧⌘⏎
	/// above): the note already there, else a new one like it a gap away.
	/// Whether the edit was a note's.
	pub fn edit_beside<'a>(
		&mut self,
		draft: impl Into<Draft<'a>>,
		side: Side,
		measure: &mut dyn Measure,
	) -> bool {
		if !self.editing_note() {
			return false;
		}
		let Some(id) = self.core.editing.as_ref().map(|e| e.id) else {
			return false;
		};
		edit::commit(&mut self.core, draft.into(), measure);
		note::step(&mut self.core, id, side);
		self.sync();
		true
	}

	/// What the editor needs the host for, oldest first.
	pub fn take_requests(&mut self) -> Vec<Request> {
		std::mem::take(&mut self.core.requests)
	}

	/// The selection as a clip; `None` when nothing is selected.
	#[must_use]
	pub fn copy(&self) -> Option<Clip> {
		clipboard::copy(&self.core)
	}

	/// Copies the selection's unlocked shapes and deletes them, as one undo
	/// step; `None` when none is selected.
	pub fn cut(&mut self) -> Option<Clip> {
		self.settle();
		self.tools.finish(&mut self.core);
		crop::end(&mut self.core);
		let clip = clipboard::cut(&mut self.core);
		self.sync();
		clip
	}

	/// Pastes centered at view point `at` (the object menu's, a drop's),
	/// selecting what landed; whether anything did. Without a point a clip
	/// whose copied place is in view lands there, a step aside from its
	/// originals or the last paste of them, and the rest lands centered in
	/// the view.
	pub fn paste(&mut self, paste: Paste, at: Option<DVec2>, measure: &mut dyn Measure) -> bool {
		let spot = at.map_or(clipboard::Spot::Auto, |v| clipboard::Spot::At(self.core.page(v)));
		self.put(paste, spot, measure)
	}

	/// Pastes a clip exactly where it was copied, wherever the view is
	/// (Paste in Place); anything else as [`Editor::paste`] without a point.
	pub fn paste_in_place(&mut self, paste: Paste, measure: &mut dyn Measure) -> bool {
		self.put(paste, clipboard::Spot::InPlace, measure)
	}

	/// Pastes at `spot` once any gesture finished.
	fn put(&mut self, paste: Paste, spot: clipboard::Spot, measure: &mut dyn Measure) -> bool {
		self.settle();
		self.tools.finish(&mut self.core);
		crop::end(&mut self.core);
		let done = clipboard::paste(&mut self.core, paste, spot, measure);
		self.sync();
		done
	}

	/// The cursor for the view.
	#[must_use]
	pub fn cursor(&self) -> Cursor {
		self.tools.cursor(&self.core)
	}

	/// The editor's state for tests and automation: tool, selection,
	/// camera, counts, editing, history flags.
	#[must_use]
	pub fn state(&self) -> serde_json::Value {
		let core = &self.core;
		let ids = |ids: &[Id]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
		let meta = core.doc.meta();
		serde_json::json!({
			"tool": Command::Tool(self.tools.tool()).id().trim_start_matches("tool_"),
			"toolLocked": self.tools.locked(),
			"selection": ids(&core.selection),
			"focus": core.focus.map(|f| f.to_string()),
			"camera": { "x": core.camera.origin.x, "y": core.camera.origin.y, "zoom": core.camera.zoom },
			"shapes": core.doc.records().shapes().len(),
			"canUndo": core.history.can_undo(),
			"canRedo": core.history.can_redo(),
			"editing": core.editing.as_ref().map(|e| e.id.to_string()),
			"cropping": core.cropping.map(|id| id.to_string()),
			"look": serde_json::to_value(meta.look).unwrap_or_default(),
			"paper": serde_json::to_value(meta.paper).unwrap_or_default(),
		})
	}
}

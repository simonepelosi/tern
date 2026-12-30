//! The canvas chrome in the house style (floating glass bars): the tool
//! bar (bottom center), the zoom and history pill with the "…" menu
//! (bottom left), the style panel (top right, for the selection or the
//! tool). Built once; [`sync`] only flips classes, attributes and the zoom
//! readout when what they show changed. The Pencil palette is
//! [`super::palette`]'s.
//!
//! The view's width picks the layout ([`fit`]): below [`NARROW`] px the
//! pill moves to the top left, Line, the laser pointer and Insert image
//! leave the tool bar (for the shapes flyout and the "…" menu) and the
//! style panel becomes a popover over the tool bar that its Style button
//! toggles and input outside closes (`.cv-narrow`); below [`TINY`] px the
//! Hand tool, the highlighter, the tool lock and the zoom steps leave too,
//! for the "…" menu (`.cv-tiny`). The "…" button is marked while the active
//! tool is one that went into it ([`in_more`]). The menu buttons toggle
//! their menus.
//!
//! A press by a finger or the Pencil sizes the chrome for touch
//! ([`pointer`], `.cv-touch`), whose wider bars take the narrow layouts
//! sooner ([`NARROW_TOUCH`], [`TINY_TOUCH`]); a mouse press sizes it back.
//! The zoom readout opens the zoom menu, and "Back to content" shows while
//! the view holds none of the canvas's shapes ([`lost`]). The pill's map
//! button and the zoom menu's last row toggle the minimap ([`minimap`]).

use std::rc::Rc;

use stencil_i18n::tr;
use stencil_icons::{Icon, IconHandle};
use stencil_kit::{
	IconButton, Segmented, SegmentedAction, SegmentedHandle,
	popup::{MenuClose, MenuItemSpec, MenuRow, MenuSpec, PopupAction, PopupHandle, PopupPlace},
};
use stencil_math::DSize;
use stencil_ui::{
	Bound, Document, EventKind, NodeId, PointerType, Tag,
	css::Property,
	gfx,
	placement::{Overflow, Side},
	top_layer::{Anchor, AnchorPlacement, AnchorSizing, InputTrap, LayerTier},
	ui,
};

use super::{CanvasEvent, CanvasView, Export, Feel, Inner, inner_of, minimap, textedit};
use crate::{
	editor::{Command, Editor, EraseMode, Has, Inspect, StyleEdit, Tool, WIDTHS},
	geom::DRect,
	ink::Brush,
	model::{
		Align, Color, Dash, FillStyle, Form, Head, Id, Kind, Look, Paper, Route, Swatch, VAlign,
	},
	theme::InkColor,
};

/// Opacity presets.
const OPACITIES: [f32; 4] = [0.25, 0.5, 0.75, 1.0];
/// Font size presets.
const SIZES: [f32; 5] = [14.0, 18.0, 24.0, 32.0, 48.0];
/// Pen and highlighter diameters (the old pen palette's).
pub(super) const INKS: [f32; 6] = [2.0, 4.0, 8.0, 12.0, 18.0, 24.0];
/// The pen's brushes with their illustrations and names.
pub(super) const BRUSHES: [(Brush, Icon, &str); 3] = [
	(Brush::Pen, Icon::BrushPen, "chrome.pen"),
	(Brush::Monoline, Icon::BrushMonoline, "chrome.monoline"),
	(Brush::Fountain, Icon::BrushFountain, "chrome.fountain_pen"),
];
/// The fill styles with their icons and names (`None`: no fill).
const FILLS: [(Option<FillStyle>, Icon, &str); 4] = [
	(None, Icon::FillNone, "chrome.no_fill"),
	(Some(FillStyle::Semi), Icon::FillSemi, "chrome.semi_fill"),
	(Some(FillStyle::Solid), Icon::FillSolid, "chrome.solid_fill"),
	(Some(FillStyle::Pattern), Icon::FillPattern, "chrome.pattern_fill"),
];
/// Eraser diameters, view px.
pub(super) const ERASERS: [f32; 4] = [12.0, 24.0, 40.0, 64.0];
/// Eraser modes with their button text and accessible name.
const ERASE_MODES: [(EraseMode, &str, &str); 2] = [
	(EraseMode::Object, "chrome.object", "chrome.object_eraser_erases_whole_shapes"),
	(EraseMode::Partial, "chrome.partial", "chrome.partial_eraser_erases_only_the_ink_under_it"),
];
/// Arrowheads in menu order with their names.
const HEADS: [(Head, &str); 6] = [
	(Head::None, "chrome.none"),
	(Head::Open, "chrome.open"),
	(Head::Filled, "chrome.filled"),
	(Head::Bar, "chrome.bar"),
	(Head::Dot, "chrome.dot"),
	(Head::Diamond, "chrome.diamond"),
];
/// The tool bar's plain tools before the shapes button.
const DRAWING: [(Tool, Icon, &str); 7] = [
	(Tool::Select, Icon::Cursor, "chrome.select"),
	(Tool::Lasso, Icon::Lasso, "chrome.lasso"),
	(Tool::Hand, Icon::Hand, "chrome.hand"),
	(Tool::Draw, Icon::Pen, "chrome.draw"),
	(Tool::Highlight, Icon::Highlighter, "chrome.highlighter"),
	(Tool::Eraser, Icon::Eraser, "chrome.eraser"),
	(Tool::Laser, Icon::Laser, "chrome.laser_pointer"),
];
/// The shapes flyout, in groups split by separators: the basic forms, the
/// diagram forms, the open ones, then the tools that place points.
const SHAPES: [&[(Tool, Icon, &str)]; 4] = [
	&[
		(Tool::Geo(Form::Rect), Icon::Rect, "chrome.rectangle"),
		(Tool::Geo(Form::Ellipse), Icon::Ellipse, "chrome.ellipse"),
		(Tool::Geo(Form::Diamond), Icon::Diamond, "chrome.diamond"),
		(Tool::Geo(Form::Triangle), Icon::Triangle, "chrome.triangle"),
	],
	&[
		(Tool::Geo(Form::Hexagon), Icon::Hexagon, "chrome.hexagon"),
		(Tool::Geo(Form::Parallelogram), Icon::Parallelogram, "chrome.parallelogram"),
		(Tool::Geo(Form::Star), Icon::Star, "chrome.star"),
		(Tool::Geo(Form::Cylinder), Icon::Cylinder, "chrome.cylinder"),
		(Tool::Geo(Form::Pill), Icon::Pill, "chrome.pill"),
	],
	&[
		(Tool::Geo(Form::Bracket), Icon::Bracket, "chrome.bracket"),
		(Tool::Geo(Form::Brace), Icon::Brace, "chrome.brace"),
	],
	&[(Tool::Polygon, Icon::Polygon, "chrome.polygon"), (Tool::Curve, Icon::Curve, "chrome.curve")],
];
/// The closed box forms a selected box shape can become, in flyout order.
const FORMS: [(Form, Icon, &str); 9] = [
	(Form::Rect, Icon::Rect, "chrome.rectangle"),
	(Form::Ellipse, Icon::Ellipse, "chrome.ellipse"),
	(Form::Diamond, Icon::Diamond, "chrome.diamond"),
	(Form::Triangle, Icon::Triangle, "chrome.triangle"),
	(Form::Hexagon, Icon::Hexagon, "chrome.hexagon"),
	(Form::Parallelogram, Icon::Parallelogram, "chrome.parallelogram"),
	(Form::Star, Icon::Star, "chrome.star"),
	(Form::Cylinder, Icon::Cylinder, "chrome.cylinder"),
	(Form::Pill, Icon::Pill, "chrome.pill"),
];
/// Vertical label placements with their icons and names.
const VALIGNS: [(VAlign, Icon, &str); 3] = [
	(VAlign::Top, Icon::ValignTop, "chrome.label_at_the_top"),
	(VAlign::Middle, Icon::ValignMiddle, "chrome.label_in_the_middle"),
	(VAlign::Bottom, Icon::ValignBottom, "chrome.label_at_the_bottom"),
];
/// Room between the shapes flyout and the tool bar, CSS px.
const FLYOUT_GAP: f32 = 8.0;
/// The tool bar's tools after the shapes button.
const CONNECT: [(Tool, Icon, &str); 4] = [
	(Tool::Arrow, Icon::ArrowDiag, "chrome.arrow"),
	(Tool::Line, Icon::Line, "chrome.line"),
	(Tool::Text, Icon::Type, "chrome.text"),
	(Tool::Geo(Form::Note), Icon::StickyNote, "chrome.note"),
];
/// Views narrower than this (CSS px) take the narrow layout: the
/// centered tool bar would run into the pill beside it.
const NARROW: f32 = 1080.0;
/// Views narrower than this (CSS px) take the tiny layout.
const TINY: f32 = 480.0;
/// [`NARROW`] for the touch-sized chrome (`.cv-touch`): its wider bars
/// meet sooner (an 11-inch iPad in landscape is narrow, a 13-inch wide).
const NARROW_TOUCH: f32 = 1340.0;
/// [`TINY`] for the touch-sized chrome.
const TINY_TOUCH: f32 = 540.0;

/// How the chrome lays out for the view's width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Layout {
	/// The pill bottom left, the style panel top right.
	#[default]
	Wide,
	/// The pill top left, a shorter tool bar, the style panel a popover.
	Narrow,
	/// [`Layout::Narrow`] with the fewest tools.
	Tiny,
}

impl Layout {
	/// The layout for a view `width` CSS px wide, its chrome touch-sized or
	/// not.
	pub(super) fn of(width: f32, touch: bool) -> Self {
		let (tiny, narrow) = if touch {
			(TINY_TOUCH, NARROW_TOUCH)
		} else {
			(TINY, NARROW)
		};
		if width < tiny {
			Self::Tiny
		} else if width < narrow {
			Self::Narrow
		} else {
			Self::Wide
		}
	}

	/// Whether the style panel is a popover.
	const fn narrow(self) -> bool {
		!matches!(self, Self::Wide)
	}
}

/// What the style panel's swatches set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Target {
	/// Stroke, ink and text color.
	#[default]
	Stroke,
	/// Fill.
	Fill,
}

/// The chrome's own state.
#[derive(Debug, Default)]
pub(super) struct Local {
	/// What the chrome shows now; `None` forces a refresh.
	pub shown:  Option<Shown>,
	/// What the swatches set.
	target:     Target,
	/// The shape tool the shapes button shows (the last one used).
	shape:      Option<Tool>,
	/// The layout.
	pub layout: Layout,
	/// The view's width the layout was picked for (layout px).
	width:      f32,
	/// The style popover is open (narrow layouts).
	styling:    bool,
	/// The last menu a chrome button opened, with that button: its next
	/// click closes the menu instead of opening another.
	menu:       Option<(NodeId, PopupHandle)>,
	/// Scratch for the shapes in view ([`lost`]).
	hits:       Vec<Id>,
	/// The last press was a finger or the Pencil ([`pointer`]).
	touch:      bool,
}

/// The facts the chrome shows.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Shown {
	/// The tool.
	tool:     Tool,
	/// Tool lock.
	locked:   bool,
	/// Undo is possible.
	undo:     bool,
	/// Redo is possible.
	redo:     bool,
	/// Zoom, percent.
	zoom:     i64,
	/// The tool or the selection has a style to show.
	panel:    bool,
	/// The layout.
	layout:   Layout,
	/// The style popover is open (narrow layouts).
	styling:  bool,
	/// The selection's (or tool's) style.
	inspect:  Inspect,
	/// The eraser diameter.
	eraser:   f32,
	/// What the eraser removes.
	erase:    EraseMode,
	/// What the swatches set.
	target:   Target,
	/// The eraser panel shows.
	erasing:  bool,
	/// Something is selected.
	selected: bool,
	/// The canvas has shapes but none is in view ([`lost`]).
	lost:     bool,
}

impl Shown {
	/// Something selected has a style to set (the phone's style sheet).
	pub(super) const fn styles_selection(&self) -> bool {
		self.selected && self.panel && !self.erasing
	}
}

/// The chrome's nodes.
pub(super) struct Chrome {
	/// Tool buttons.
	pub(super) tools:   Vec<(Tool, NodeId)>,
	/// The shapes button and its icon.
	shapes:             (NodeId, IconHandle),
	/// The tool lock button and its icon.
	lock:               (NodeId, IconHandle),
	/// Undo.
	pub(super) undo:    NodeId,
	/// Redo.
	redo:               NodeId,
	/// The zoom readout (opens the zoom menu).
	zoom:               NodeId,
	/// "Back to content", shown while no shape is in view.
	back:               NodeId,
	/// The "…" button.
	pub(super) more:    NodeId,
	/// `.cv-chrome`.
	pub(super) root:    NodeId,
	/// `.cv-tools`, the tool bar.
	pub(super) bar:     NodeId,
	/// `.cv-nav`, the pill the "…" button ends.
	nav:                NodeId,
	/// `.cv-more`, the "…" button's own pill on the phone ([`phone`]).
	more_bar:           NodeId,
	/// The Style button (narrow layouts).
	pub(super) styler:  NodeId,
	/// The Style button's dot in the current color.
	dot:                NodeId,
	/// The style panel.
	pub(super) style:   StylePanel,
	/// The minimap and its toggle.
	pub(super) minimap: minimap::Panel,
}

/// The style panel's nodes.
pub(super) struct StylePanel {
	/// `.cv-style`.
	pub(super) root: NodeId,
	/// The stroke/fill radio group.
	targets:         SegmentedHandle,
	/// The swatch section.
	colors:          NodeId,
	/// "No fill".
	nofill:          NodeId,
	/// The 16 swatches.
	swatches:        Vec<NodeId>,
	/// Fill row: none, semi, solid, pattern.
	fills:           (NodeId, Vec<NodeId>),
	/// Width row and buttons.
	width:           (NodeId, Vec<NodeId>),
	/// Dash row and buttons (solid, dashed, dotted).
	dash:            (NodeId, Vec<NodeId>),
	/// Opacity row and buttons.
	opacity:         (NodeId, Vec<NodeId>),
	/// Font size row and buttons.
	size:            (NodeId, Vec<NodeId>),
	/// Text format row: align start/center/end, bold, italic, underline.
	format:          (NodeId, Vec<NodeId>),
	/// Label row: top, middle, bottom.
	valign:          (NodeId, Vec<NodeId>),
	/// Shape row, its form picker button and the button's icon and name.
	form:            (NodeId, NodeId, IconHandle, NodeId),
	/// Heads row: start, end.
	heads:           (NodeId, Vec<NodeId>),
	/// Route row: straight, curve, elbow.
	route:           (NodeId, Vec<NodeId>),
	/// A line's spline row: straight segments, one smooth curve.
	spline:          (NodeId, Vec<NodeId>),
	/// The pen's brush row: pen, monoline, fountain pen.
	brush:           (NodeId, Vec<NodeId>),
	/// Ink size row and buttons.
	ink:             (NodeId, Vec<NodeId>),
	/// Eraser size row and buttons.
	eraser:          (NodeId, Vec<NodeId>),
	/// Eraser mode row: object, partial.
	erase:           (NodeId, Vec<NodeId>),
}

/// `label` with `command`'s shortcut, as a tooltip (`"Draw  D"`).
pub(super) fn title(label: &str, command: Command) -> String {
	match command.hint() {
		Some(keys) => tr!("chrome.shortcut_title", label = label, keys = keys),
		None => label.to_owned(),
	}
}

/// Node state linking a chrome component back to `.cv`.
#[derive(Clone, Copy)]
struct ChromeOwner(NodeId);

/// Callbacks for items of a chrome popup menu, keyed by stringified index.
struct MenuCallbacks(Vec<Rc<dyn Fn(&mut Document)>>);

/// Routes `PopupAction::Menu(key)` to the chosen row's callback.
fn on_popup_action(doc: &mut Document, root: NodeId, action: &PopupAction) -> bool {
	if let PopupAction::Menu(key) = action
		&& let Ok(idx) = key.parse::<usize>()
		&& let Some(cb) = doc
			.state::<MenuCallbacks>(root)
			.and_then(|c| c.0.get(idx))
			.cloned()
	{
		cb(doc);
	}
	true
}

/// Routes `SegmentedAction` from the stroke/fill selector.
fn on_target_action(doc: &mut Document, root: NodeId, action: &SegmentedAction) -> bool {
	let SegmentedAction::Select(value) = action;
	let Some(ChromeOwner(cv_root)) = doc.state::<ChromeOwner>(root).copied() else {
		return false;
	};
	if let Some(inner) = inner_of(doc, cv_root) {
		let target = if value == "fill" {
			Target::Fill
		} else {
			Target::Stroke
		};
		set_target(doc, &inner, target);
	}
	true
}

/// Pre-built leading icon holder for [`MenuRow::lead`].
fn lead_icon(doc: &mut Document, home: NodeId, icon: Icon) -> NodeId {
	let holder = doc.create(Tag::Span);
	doc.append(home, holder);
	IconHandle::mount(icon, doc, holder);
	holder
}

/// Pre-built trailing text holder for [`MenuRow::sub`].
fn sub_text(doc: &mut Document, home: NodeId, text: &str) -> NodeId {
	let holder = doc.create(Tag::Span);
	doc.append(home, holder);
	doc.append_text(holder, text);
	holder
}

/// Opens a popup menu anchored below `anchor` and toggled by `invoker`.
fn open_below_menu(
	doc: &mut Document,
	anchor: NodeId,
	invoker: NodeId,
	label: impl Into<String>,
	items: Vec<MenuItemSpec>,
	callbacks: Vec<Rc<dyn Fn(&mut Document)>>,
) -> PopupHandle {
	let home = doc.body();
	let handle = stencil_kit::popup::open_menu(
		doc,
		PopupPlace {
			owner: home,
			home,
			tier: LayerTier::Menu,
			trap: InputTrap::None,
			place: None,
			invoker: Some(invoker),
			confine: None,
		},
		&MenuSpec {
			items,
			select: None,
			class: Some("cv-menu".to_owned()),
			label: Some(label.into()),
			unfocused: false,
			highlight_first: false,
		},
	);
	doc.observe_layer_anchor(handle.root, |doc, node, at| {
		doc.toggle_class(node, "scroll", at.constrained);
	});
	doc.set_layer_anchor_sizing(
		handle.root,
		Some(AnchorPlacement {
			anchor: Anchor::Node(anchor),
			prefer: Side::Below,
			gap:    4.0,
			margin: 8.0,
		}),
		AnchorSizing::Menu { min_room: 140.0 },
	);
	doc.set_state(handle.root, MenuCallbacks(callbacks));
	doc.receive_action::<PopupAction>(handle.root, on_popup_action);
	handle
}

/// A bare icon button running `action`; presses keep focus on the canvas.
fn icon_button(
	doc: &mut Document,
	parent: NodeId,
	icon: Icon,
	label: &str,
	title: &str,
	action: impl Fn(&mut Document) + 'static,
) -> NodeId {
	icon_button_with(doc, parent, icon, label, title, action).0
}

/// [`icon_button`] and its icon, to swap later.
fn icon_button_with(
	doc: &mut Document,
	parent: NodeId,
	icon: Icon,
	label: &str,
	title: &str,
	action: impl Fn(&mut Document) + 'static,
) -> (NodeId, IconHandle) {
	let root = IconButton::default()
		.icon(icon)
		.label(label)
		.title(title)
		.mount_in(doc, parent);
	doc.add_class(root, "cv-btn");
	doc.on_event(root, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(root, EventKind::Click, move |doc, _| action(doc));
	let handle = IconHandle { root: doc.children(root)[0] };
	(root, handle)
}

/// A text button running `action`.
fn text_button(
	doc: &mut Document,
	parent: NodeId,
	text: &str,
	label: &str,
	action: impl Fn(&mut Document) + 'static,
) -> NodeId {
	let root = doc.create(Tag::Button);
	doc.append(parent, root);
	ui!(patch doc, root =>
		<button class="cv-opt" aria-label={label.to_owned()} title={label.to_owned()}>{text}</button>
	);
	doc.on_event(root, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(root, EventKind::Click, move |doc, _| action(doc));
	root
}

/// A button that sets a style.
fn style_button(
	doc: &mut Document,
	parent: NodeId,
	cv_root: NodeId,
	label: &str,
	edit: StyleEdit,
) -> NodeId {
	let root = doc.create(Tag::Button);
	doc.append(parent, root);
	ui!(patch doc, root =>
		<button class="cv-opt" aria-label={label.to_owned()} title={label.to_owned()}/>
	);
	doc.on_event(root, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(root, EventKind::Click, move |doc, _| {
		if let Some(view) = CanvasView::from_node(doc, cv_root) {
			view.set_style(doc, edit);
		}
	});
	root
}

/// Runs `command` on canvas `cv_root`.
fn run(cv_root: NodeId, command: Command) -> impl Fn(&mut Document) + 'static {
	move |doc| {
		if let Some(view) = CanvasView::from_node(doc, cv_root) {
			view.run(doc, command);
		}
	}
}

/// A labelled row of the style panel.
fn row(doc: &mut Document, parent: NodeId, label: &str) -> (NodeId, NodeId) {
	let mut opts = NodeId::default();
	let root = doc.create(Tag::Div);
	doc.append(parent, root);
	ui!(patch doc, root =>
		<div class="cv-row" role="group" aria-label={label.to_owned()}>
			<span class="cv-lbl">{label}</span>
			<div ref={&mut opts} class="cv-opts"/>
		</div>
	);
	(root, opts)
}

/// Mounts the chrome into `cv_root`.
pub(super) fn mount(doc: &mut Document, cv_root: NodeId) -> Chrome {
	let (mut tools, mut nav, mut more_bar, mut mini, mut back, mut style) = Default::default();
	let root = doc.create(Tag::Div);
	doc.append(cv_root, root);
	ui!(patch doc, root =>
		<div class="cv-chrome">
			<div ref={&mut tools} class="cv-bar cv-tools" role="toolbar" aria-label={tr!("chrome.tools")}
				data-tip-clear="bar"/>
			<div ref={&mut nav} class="cv-bar cv-nav" role="toolbar" aria-label={tr!("chrome.view")}
				data-tip-clear="bar"/>
			<div ref={&mut more_bar} class="cv-bar cv-more" role="toolbar" aria-label={tr!("chrome.more")} hidden
				data-tip-clear="bar"/>
			<div ref={&mut mini} class="cv-bar cv-mini" role="img" aria-label={tr!("chrome.minimap")} hidden/>
			<button ref={&mut back} class="cv-bar cv-back" hidden
				data-tip-side="above" data-tip-clear="bar"
				title={title(&tr!("chrome.back_to_content"), Command::ZoomToFit)}/>
			<div ref={&mut style} class="cv-style" role="region" aria-label={tr!("chrome.style")} hidden/>
		</div>
	);
	doc.on_event(root, EventKind::PointerDown, move |doc, ev| {
		let kind = ev.pointer.kind;
		if let Some(inner) = inner_of(doc, cv_root) {
			pointer(doc, &inner, kind);
		}
	});
	IconHandle::mount(Icon::Fit, doc, back);
	let back_label = doc.create(Tag::Span);
	doc.append_text(back_label, &tr!("chrome.back_to_content"));
	doc.append(back, back_label);
	doc.on_event(back, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(back, EventKind::Click, move |doc, _| {
		if let Some(view) = CanvasView::from_node(doc, cv_root) {
			view.run(doc, Command::ZoomToFit);
		}
	});
	let style_root = style;
	doc.on_event(style_root, EventKind::Dismiss, move |doc, ev| {
		if ev.target != style_root {
			return;
		}
		ev.prevent();
		doc.hide_top_layer(style_root);
		if let Some(inner) = inner_of(doc, cv_root) {
			close_style(doc, &inner);
		}
	});
	let mut tool_buttons = Vec::new();
	for (tool, icon, label) in DRAWING {
		let label = tr!(label);
		let b = icon_button(doc, tools, icon, &label, &title(&label, Command::Tool(tool)), {
			run(cv_root, Command::Tool(tool))
		});
		if in_more(tool, Layout::Narrow) {
			doc.add_class(b, "cv-drop-narrow");
		} else if in_more(tool, Layout::Tiny) {
			doc.add_class(b, "cv-drop-tiny");
		}
		tool_buttons.push((tool, b));
	}
	let shapes_label = tr!("chrome.shapes");
	let (shapes, shapes_icon) =
		icon_button_with(doc, tools, SHAPES[0][0].1, &shapes_label, &shapes_label, move |doc| {
			if let Some(inner) = inner_of(doc, cv_root) {
				shapes_menu(doc, &inner);
			}
		});
	doc.set_attr(shapes, "aria-haspopup", "menu");
	doc.add_class(shapes, "cv-flyout");
	for (tool, icon, label) in CONNECT {
		let label = tr!(label);
		let b = icon_button(doc, tools, icon, &label, &title(&label, Command::Tool(tool)), {
			run(cv_root, Command::Tool(tool))
		});
		if tool == Tool::Line {
			doc.add_class(b, "cv-drop-narrow");
		}
		tool_buttons.push((tool, b));
	}
	let image = icon_button(
		doc,
		tools,
		Icon::Image,
		&tr!("chrome.insert_image"),
		&title(&tr!("chrome.insert_image"), Command::InsertImage),
		run(cv_root, Command::InsertImage),
	);
	doc.add_class(image, "cv-drop-narrow");
	let tools_sep = doc.create(Tag::Span);
	doc.append(tools, tools_sep);
	ui!(patch doc, tools_sep => <span class="cv-sep" aria-hidden="true"/>);
	let styler_label = tr!("chrome.style");
	let styler = icon_button(doc, tools, Icon::Palette, &styler_label, &styler_label, move |doc| {
		if let Some(inner) = inner_of(doc, cv_root) {
			toggle_style(doc, &inner);
		}
	});
	doc.add_class(styler, "cv-styler");
	doc.set_attr(styler, "aria-haspopup", "dialog");
	doc.set_attr(styler, "aria-expanded", "false");
	let dot = doc.create(Tag::Span);
	doc.append(styler, dot);
	ui!(patch doc, dot => <span class="cv-styler-dot" aria-hidden="true" hidden/>);
	let (lock, lock_icon) = icon_button_with(
		doc,
		tools,
		Icon::Unlock,
		&tr!("chrome.keep_tool"),
		&title(&tr!("chrome.keep_the_tool_after_drawing"), Command::ToggleToolLock),
		run(cv_root, Command::ToggleToolLock),
	);
	doc.add_class(lock, "cv-drop-tiny");

	let undo_label = tr!("chrome.undo");
	let undo = icon_button(
		doc,
		nav,
		Icon::Undo,
		&undo_label,
		&title(&undo_label, Command::Undo),
		run(cv_root, Command::Undo),
	);
	let redo_label = tr!("chrome.redo");
	let redo = icon_button(
		doc,
		nav,
		Icon::Redo,
		&redo_label,
		&title(&redo_label, Command::Redo),
		run(cv_root, Command::Redo),
	);
	let nav_sep_a = doc.create(Tag::Span);
	doc.append(nav, nav_sep_a);
	ui!(patch doc, nav_sep_a => <span class="cv-sep" aria-hidden="true"/>);
	let out_label = tr!("chrome.zoom_out");
	let out = icon_button(
		doc,
		nav,
		Icon::Minus,
		&out_label,
		&title(&out_label, Command::ZoomOut),
		run(cv_root, Command::ZoomOut),
	);
	// The readout opens the zoom menu; a double click goes back to 100%, as
	// tldraw's does.
	let zoom = doc.create(Tag::Button);
	doc.append(nav, zoom);
	ui!(patch doc, zoom =>
		<button class="cv-opt cv-zoom" aria-label={tr!("chrome.zoom")} title={tr!("chrome.zoom")} aria-haspopup="menu">{tr!("chrome.initial_zoom")}</button>
	);
	doc.on_event(zoom, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(zoom, EventKind::Click, move |doc, _| {
		if let Some(inner) = inner_of(doc, cv_root) {
			zoom_menu(doc, &inner);
		}
	});
	doc.on_event(zoom, EventKind::DblClick, move |doc, _| {
		if let Some(inner) = inner_of(doc, cv_root) {
			close_menus(doc, &inner);
		}
		if let Some(view) = CanvasView::from_node(doc, cv_root) {
			view.run(doc, Command::ZoomReset);
		}
	});
	let zin_label = tr!("chrome.zoom_in");
	let zin = icon_button(
		doc,
		nav,
		Icon::Plus,
		&zin_label,
		&title(&zin_label, Command::ZoomIn),
		run(cv_root, Command::ZoomIn),
	);
	let fit = icon_button(
		doc,
		nav,
		Icon::Fit,
		&tr!("chrome.zoom_to_fit"),
		&title(&tr!("chrome.zoom_to_fit"), Command::ZoomToFit),
		{ run(cv_root, Command::ZoomToFit) },
	);
	// The minimap's toggle (tldraw's sits at the end of its navigation panel).
	let map_label = tr!("chrome.minimap");
	let map = icon_button(doc, nav, Icon::Map, &map_label, &map_label, move |doc| {
		if let Some(inner) = inner_of(doc, cv_root) {
			minimap::toggle(doc, &inner);
		}
	});
	mark(doc, map, false);
	for node in [out, zin, fit, map] {
		doc.add_class(node, "cv-drop-tiny");
	}
	let nav_sep_b = doc.create(Tag::Span);
	doc.append(nav, nav_sep_b);
	ui!(patch doc, nav_sep_b => <span class="cv-sep" aria-hidden="true"/>);
	let more_label = tr!("chrome.more");
	let more = icon_button(doc, nav, Icon::More, &more_label, &more_label, move |doc| {
		if let Some(inner) = inner_of(doc, cv_root) {
			more_menu(doc, &inner);
		}
	});
	doc.set_attr(more, "aria-haspopup", "menu");

	let style = style_panel(doc, style, cv_root);
	Chrome {
		tools: tool_buttons,
		shapes: (shapes, shapes_icon),
		lock: (lock, lock_icon),
		undo,
		redo,
		zoom,
		back,
		more,
		root,
		bar: tools,
		nav,
		more_bar,
		styler,
		dot,
		style,
		minimap: minimap::Panel { root: mini, toggle: map },
	}
}

/// Phone mode on or off ([`CanvasView::set_phone`]): the "…" button
/// leaves the zoom pill for a pill of its own at the top right.
pub(super) fn phone(doc: &mut Document, inner: &Inner, on: bool) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	let into = if on { chrome.more_bar } else { chrome.nav };
	doc.append(into, chrome.more);
	doc.set_attr(chrome.more_bar, "hidden", !on);
}

/// The style panel for the phone's sheet, in `parent`
/// ([`CanvasView::mount_style`]).
pub(super) fn sheet_panel(doc: &mut Document, parent: NodeId, cv_root: NodeId) -> StylePanel {
	let root = doc.create(Tag::Div);
	doc.append(parent, root);
	ui!(patch doc, root => <div class="cv-style cv-sheet" role="region" aria-label={tr!("chrome.style")}/>);
	style_panel(doc, root, cv_root)
}

/// The selection heading for a single shape of this kind.
pub(super) fn single_selection(kind: &Kind) -> std::borrow::Cow<'static, str> {
	match kind {
		Kind::Geo(g) => match g.form {
			Form::Note => tr!("selection.1_note"),
			Form::Rect => tr!("selection.1_rectangle"),
			Form::Ellipse => tr!("selection.1_ellipse"),
			Form::Diamond => tr!("selection.1_diamond"),
			Form::Triangle => tr!("selection.1_triangle"),
			Form::Hexagon => tr!("selection.1_hexagon"),
			Form::Parallelogram => tr!("selection.1_parallelogram"),
			Form::Star => tr!("selection.1_star"),
			Form::Cylinder => tr!("selection.1_cylinder"),
			Form::Pill => tr!("selection.1_pill"),
			Form::Bracket | Form::Brace => tr!("selection.1_shape"),
		},
		Kind::Line(_) => tr!("selection.1_line"),
		Kind::Arrow(_) => tr!("selection.1_arrow"),
		Kind::Polygon(_) => tr!("selection.1_polygon"),
		Kind::Curve(_) => tr!("selection.1_curve"),
		Kind::Ink(_) => tr!("selection.1_drawing"),
		Kind::Text(_) => tr!("selection.1_text"),
		Kind::Image(_) => tr!("selection.1_image"),
		Kind::Group => tr!("selection.1_group"),
	}
}

/// Builds the style panel's sections into `root`.
fn style_panel(doc: &mut Document, root: NodeId, cv_root: NodeId) -> StylePanel {
	let seg_root = doc.mount_component::<Segmented<()>>(
		root,
		Segmented::<()>::default()
			.option("stroke", tr!("chrome.stroke"))
			.option("fill", tr!("chrome.fill"))
			.value("stroke"),
	);
	doc.set_state(seg_root, ChromeOwner(cv_root));
	doc.receive_action::<SegmentedAction>(seg_root, on_target_action);
	let tabs = SegmentedHandle { root: seg_root, thumb: doc.children(seg_root)[0] };
	doc.add_class(tabs.root, "cv-seg");
	doc.set_attr(tabs.root, "aria-label", tr!("chrome.color_of"));
	let buttons = doc.children(tabs.root).to_vec();
	for &button in buttons.iter().skip(1) {
		doc.add_class(button, "cv-tab");
		doc.on_event(button, EventKind::PointerDown, |_, ev| ev.keep_focus());
	}
	let mut nofill = NodeId::default();
	let colors = doc.create(Tag::Div);
	doc.append(root, colors);
	ui!(patch doc, colors =>
		<div class="cv-colors" role="group" aria-label={tr!("chrome.color")}>
			<button ref={&mut nofill} class="cv-sw cv-none" aria-label={tr!("chrome.no_fill")} title={tr!("chrome.no_fill")}/>
		</div>
	);
	IconHandle::mount(Icon::Slash, doc, nofill);
	doc.on_event(nofill, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(nofill, EventKind::Click, move |doc, _| {
		if let Some(view) = CanvasView::from_node(doc, cv_root) {
			view.set_style(doc, StyleEdit::Fill(None));
		}
	});
	let swatches = Swatch::ALL
		.iter()
		.map(|&s| {
			swatch_button(doc, colors, &s.label(), Color::Swatch(s), move |doc| {
				if let Some(inner) = inner_of(doc, cv_root) {
					pick_color(doc, &inner, Color::Swatch(s));
				}
			})
		})
		.collect();
	let fills = {
		let (row, opts) = row(doc, root, &tr!("chrome.fill"));
		let buttons = FILLS
			.into_iter()
			.map(|(fill, icon, label)| {
				let label = tr!(label);
				let tip = title(&label, Command::Fill(fill));
				let b = icon_button(doc, opts, icon, &label, &tip, move |doc| {
					if let Some(view) = CanvasView::from_node(doc, cv_root) {
						view.set_style(doc, StyleEdit::FillStyle(fill));
					}
				});
				doc.add_class(b, "cv-opt");
				b
			})
			.collect();
		(row, buttons)
	};
	let width = {
		let (row, opts) = row(doc, root, &tr!("chrome.width"));
		let buttons = WIDTHS
			.iter()
			.map(|&w| {
				let label = tr!("chrome.width_value", width = w);
				let b = style_button(doc, opts, cv_root, &label, StyleEdit::Width(w));
				let line = doc.create(Tag::Span);
				doc.append(b, line);
				ui!(patch doc, line => <span class="cv-line" style:height={w.min(6.0)}/>);
				b
			})
			.collect();
		(row, buttons)
	};
	let dash = {
		let (row, opts) = row(doc, root, &tr!("chrome.dash"));
		let buttons = [
			(Dash::Solid, "chrome.solid"),
			(Dash::Dashed, "chrome.dashed"),
			(Dash::Dotted, "chrome.dotted"),
		]
		.iter()
		.map(|&(d, name)| {
			let b = style_button(doc, opts, cv_root, &tr!(name), StyleEdit::Dash(d));
			let line = doc.create(Tag::Span);
			doc.append(b, line);
			ui!(patch doc, line => <span class="cv-dash"/>);
			match d {
				Dash::Solid => {},
				Dash::Dashed => doc.add_class(line, "dashed"),
				Dash::Dotted => doc.add_class(line, "dotted"),
			}
			b
		})
		.collect();
		(row, buttons)
	};
	let opacity = {
		let (row, opts) = row(doc, root, &tr!("chrome.opacity"));
		let buttons = OPACITIES
			.iter()
			.map(|&o| {
				let pct = format!("{}", (o * 100.0).round());
				let label = tr!("chrome.opacity_value", percent = &pct);
				let b = style_button(doc, opts, cv_root, &label, StyleEdit::Opacity(o));
				doc.set_text(b, &pct);
				b
			})
			.collect();
		(row, buttons)
	};
	let size = {
		// "Font", not "Size": ink sizes have that row when both show.
		let (row, opts) = row(doc, root, &tr!("chrome.font"));
		let buttons = SIZES
			.iter()
			.map(|&s| {
				let label = tr!("chrome.font_size_value", size = s);
				let b = style_button(doc, opts, cv_root, &label, StyleEdit::FontSize(s));
				doc.set_text(b, &format!("{s}"));
				b
			})
			.collect();
		(row, buttons)
	};
	let format = {
		let (row, opts) = row(doc, root, &tr!("chrome.text"));
		let mut buttons: Vec<NodeId> = [
			(Align::Start, Icon::AlignLeft, "chrome.align_left"),
			(Align::Center, Icon::AlignCenter, "chrome.align_center"),
			(Align::End, Icon::AlignRight, "chrome.align_right"),
		]
		.into_iter()
		.map(|(a, icon, label)| {
			let label = tr!(label);
			let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					view.set_style(doc, StyleEdit::Align(a));
				}
			});
			doc.add_class(b, "cv-opt");
			b
		})
		.collect();
		for (icon, label, which) in [
			(Icon::Bold, "chrome.bold", 0_u8),
			(Icon::Italic, "chrome.italic", 1),
			(Icon::Underline, "chrome.underline", 2),
		] {
			let label = tr!(label);
			let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					toggle_text(doc, &view, which);
				}
			});
			doc.add_class(b, "cv-opt");
			buttons.push(b);
		}
		(row, buttons)
	};
	let valign = {
		let (row, opts) = row(doc, root, &tr!("chrome.label"));
		let buttons = VALIGNS
			.into_iter()
			.map(|(v, icon, label)| {
				let label = tr!(label);
				let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
					if let Some(view) = CanvasView::from_node(doc, cv_root) {
						view.set_style(doc, StyleEdit::VAlign(v));
					}
				});
				doc.add_class(b, "cv-opt");
				b
			})
			.collect();
		(row, buttons)
	};
	let form = {
		let (row, opts) = row(doc, root, &tr!("chrome.shape"));
		let b = doc.create(Tag::Button);
		doc.append(opts, b);
		ui!(patch doc, b =>
			<button class="cv-opt cv-pick" aria-label={tr!("chrome.shape")} title={tr!("chrome.shape")}
				aria-haspopup="menu"/>
		);
		doc.on_event(b, EventKind::PointerDown, |_, ev| ev.keep_focus());
		doc.on_event(b, EventKind::Click, move |doc, _| {
			if let Some(inner) = inner_of(doc, cv_root) {
				form_menu(doc, &inner);
			}
		});
		let icon = IconHandle::mount(Icon::Rect, doc, b);
		let name = doc.create(Tag::Span);
		doc.append(b, name);
		ui!(patch doc, name => <span class="cv-pick-name"/>);
		(row, b, icon, name)
	};
	let heads = {
		let (row, opts) = row(doc, root, &tr!("chrome.heads"));
		let buttons = [false, true]
			.into_iter()
			.map(|end| {
				let label = if end {
					tr!("chrome.end_head")
				} else {
					tr!("chrome.start_head")
				};
				let b = text_button(doc, opts, "", &label, move |doc| {
					if let Some(inner) = inner_of(doc, cv_root) {
						heads_menu(doc, &inner, end);
					}
				});
				doc.set_attr(b, "aria-haspopup", "menu");
				doc.add_class(b, "cv-head");
				b
			})
			.collect();
		(row, buttons)
	};
	let route = {
		let (row, opts) = row(doc, root, &tr!("chrome.route"));
		let buttons = [
			(Route::Straight, Icon::Line, "chrome.straight"),
			(Route::Curve, Icon::Curve, "chrome.curved"),
			(Route::Elbow, Icon::Elbow, "chrome.elbow"),
		]
		.into_iter()
		.map(|(route, icon, label)| {
			let label = tr!(label);
			let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					view.set_style(doc, StyleEdit::Route(route));
				}
			});
			doc.add_class(b, "cv-opt");
			b
		})
		.collect();
		(row, buttons)
	};
	let spline = {
		let (row, opts) = row(doc, root, &tr!("chrome.spline"));
		let buttons =
			[(false, Icon::SplineLine, "chrome.line"), (true, Icon::SplineCubic, "chrome.cubic")]
				.into_iter()
				.map(|(on, icon, label)| {
					let label = tr!(label);
					let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
						if let Some(view) = CanvasView::from_node(doc, cv_root) {
							view.set_style(doc, StyleEdit::Spline(on));
						}
					});
					doc.add_class(b, "cv-opt");
					b
				})
				.collect();
		(row, buttons)
	};
	let brush = {
		let (row, opts) = row(doc, root, &tr!("chrome.pen"));
		let buttons = BRUSHES
			.iter()
			.map(|&(brush, icon, label)| {
				let label = tr!(label);
				let b = icon_button(doc, opts, icon, &label, &label, move |doc| {
					if let Some(view) = CanvasView::from_node(doc, cv_root) {
						view.set_style(doc, StyleEdit::Brush(brush));
					}
				});
				doc.add_class(b, "cv-opt");
				b
			})
			.collect();
		(row, buttons)
	};
	let ink = dots(doc, root, cv_root, &tr!("chrome.size"), &INKS, StyleEdit::InkSize);
	let eraser = dots(doc, root, cv_root, &tr!("chrome.eraser"), &ERASERS, StyleEdit::Eraser);
	let erase = {
		let (row, opts) = row(doc, root, &tr!("chrome.erases"));
		let buttons = ERASE_MODES
			.iter()
			.map(|&(mode, text, label)| {
				let b = style_button(doc, opts, cv_root, &tr!(label), StyleEdit::EraseMode(mode));
				doc.set_text(b, &tr!(text));
				doc.add_class(b, "cv-word");
				b
			})
			.collect();
		(row, buttons)
	};
	StylePanel {
		root,
		targets: tabs,
		colors,
		nofill,
		swatches,
		fills,
		width,
		dash,
		opacity,
		size,
		format,
		valign,
		form,
		heads,
		route,
		spline,
		brush,
		ink,
		eraser,
		erase,
	}
}

/// A row of size presets drawn as dots of their size.
pub(super) fn dots(
	doc: &mut Document,
	root: NodeId,
	cv_root: NodeId,
	label: &str,
	sizes: &[f32],
	edit: fn(f32) -> StyleEdit,
) -> (NodeId, Vec<NodeId>) {
	let (row, opts) = row(doc, root, label);
	let max = sizes.iter().copied().fold(0.0_f32, f32::max);
	let buttons = sizes
		.iter()
		.map(|&s| {
			let title = tr!("chrome.dot_size", label = label, size = s);
			let b = style_button(doc, opts, cv_root, &title, edit(s));
			// Whole CSS px, so the dot stays round at any device scale.
			let d = (3.0 + 11.0 * s / max).round();
			let dot = doc.create(Tag::Span);
			doc.append(b, dot);
			ui!(patch doc, dot => <span class="cv-dot" style:width={d} style:height={d}/>);
			b
		})
		.collect();
	(row, buttons)
}

/// A color swatch button.
pub(super) fn swatch_button(
	doc: &mut Document,
	parent: NodeId,
	name: &str,
	color: Color,
	action: impl Fn(&mut Document) + 'static,
) -> NodeId {
	let root = doc.create(Tag::Button);
	doc.append(parent, root);
	ui!(patch doc, root =>
		<button class="cv-sw" role="radio" aria-label={name.to_owned()} title={name.to_owned()}>
			<span class="cv-chip" style:background-color={Bound(InkColor(color))}/>
		</button>
	);
	doc.on_event(root, EventKind::PointerDown, |_, ev| ev.keep_focus());
	doc.on_event(root, EventKind::Click, move |doc, _| action(doc));
	root
}

/// Sets the canvas's color or fill, whichever the swatches set.
fn pick_color(doc: &mut Document, inner: &Inner, color: Color) {
	let edit = {
		let st = inner.state.borrow();
		if st.chrome.target == Target::Fill && st.editor.inspect().has.fill {
			StyleEdit::Fill(Some(color))
		} else {
			StyleEdit::Color(color)
		}
	};
	if let Some(view) = CanvasView::from_node(doc, inner.root) {
		view.set_style(doc, edit);
	}
}

/// Points the swatches at the stroke or the fill.
fn set_target(doc: &mut Document, inner: &Inner, target: Target) {
	inner.state.borrow_mut().chrome.target = target;
	sync(doc, inner);
	doc.emit(inner.root, CanvasEvent::Feel(Feel::Selection));
}

/// Opens or closes the style popover (narrow layouts); input outside it and
/// the Style button closes it (top-layer light dismiss).
fn toggle_style(doc: &mut Document, inner: &Inner) {
	let styling = {
		let mut st = inner.state.borrow_mut();
		let st = &mut *st;
		let panel = shown(&st.editor, &mut st.chrome).panel;
		st.chrome.styling = panel && !st.chrome.styling;
		st.chrome.styling
	};
	sync(doc, inner);
	if let Some(chrome) = &inner.chrome {
		if styling {
			doc.show_top_layer(chrome.style.root, LayerTier::Popover, InputTrap::None);
			doc.set_layer_light_dismiss(chrome.style.root, Some(chrome.styler));
		} else {
			doc.hide_top_layer(chrome.style.root);
		}
	}
}

/// Closes the menu `invoker` opened, when it is still open (the second click
/// on a menu button); whether it did.
fn close_menu(doc: &mut Document, inner: &Inner, invoker: NodeId) -> bool {
	let last = inner.state.borrow_mut().chrome.menu.take();
	match last {
		Some((by, menu)) if by == invoker && stencil_kit::popup::menu_is_open(doc, menu.root) => {
			stencil_kit::popup::close_menu(doc, menu.root, None, MenuClose::Silent);
			true
		},
		_ => false,
	}
}

/// Sizes the chrome for the pointer that last pressed (on the canvas or the
/// chrome): fingers and the Pencil get touch-sized targets and a hint
/// without keys (`.cv-touch`), a mouse or trackpad the compact ones, as
/// iPadOS adapts to a connected trackpad.
pub(super) fn pointer(doc: &mut Document, inner: &Inner, kind: PointerType) {
	let touch = kind != PointerType::Mouse;
	{
		let mut st = inner.state.borrow_mut();
		if st.chrome.touch == touch {
			return;
		}
		st.chrome.touch = touch;
		// Pick the layout again for the new sizes.
		st.chrome.width = 0.0;
	}
	doc.toggle_class(inner.root, "cv-touch", touch);
	let width = doc.box_size(inner.root).w;
	fit(doc, inner, width);
}

/// Closes the last menu a chrome button opened, if it is open.
fn close_menus(doc: &mut Document, inner: &Inner) {
	let last = inner.state.borrow_mut().chrome.menu.take();
	if let Some((_, menu)) = last
		&& stencil_kit::popup::menu_is_open(doc, menu.root)
	{
		stencil_kit::popup::close_menu(doc, menu.root, None, MenuClose::Silent);
	}
}

/// Closes the style popover; whether it was open.
pub(super) fn close_style(doc: &mut Document, inner: &Inner) -> bool {
	let was = std::mem::take(&mut inner.state.borrow_mut().chrome.styling);
	if was {
		if let Some(chrome) = &inner.chrome {
			doc.hide_top_layer(chrome.style.root);
		}
		sync(doc, inner);
	}
	was
}

/// Picks the layout for the view's border-box `width` (window px; see the
/// module docs): as the view resizes (its size observer, `super::resized`)
/// and when the pointer kind changes ([`pointer`]). Nothing to do while the
/// width stays within a px of the last one fitted.
pub(super) fn fit(doc: &mut Document, inner: &Inner, width: f32) {
	if inner.chrome.is_none() {
		return;
	}
	if width <= 0.0 || (width - inner.state.borrow().chrome.width).abs() < 1.0 {
		return;
	}
	let touch = inner.state.borrow().chrome.touch;
	let layout = Layout::of(width / doc.current_zoom(inner.root).max(1e-6), touch);
	let was_styling = {
		let mut st = inner.state.borrow_mut();
		st.chrome.width = width;
		if st.chrome.layout == layout {
			return;
		}
		st.chrome.layout = layout;
		std::mem::take(&mut st.chrome.styling)
	};
	if was_styling && let Some(chrome) = &inner.chrome {
		doc.hide_top_layer(chrome.style.root);
	}
	doc.toggle_class(inner.root, "cv-narrow", layout.narrow());
	doc.toggle_class(inner.root, "cv-tiny", layout == Layout::Tiny);
	sync(doc, inner);
}

/// Toggles bold (0), italic (1) or underline (2): bold on the words
/// selected in an open text edit, else each on the whole text of what is
/// selected, on unless all of it has it.
fn toggle_text(doc: &mut Document, view: &CanvasView, which: u8) {
	if which == 0 && textedit::toggle_bold(doc, &view.inner) {
		doc.emit(view.root(), CanvasEvent::Feel(Feel::Selection));
		return;
	}
	let i = view.editor().inspect();
	let edit = match which {
		0 => StyleEdit::Bold(i.bold != Some(true)),
		1 => StyleEdit::Italic(i.italic != Some(true)),
		_ => StyleEdit::Underline(i.underline != Some(true)),
	};
	view.set_style(doc, edit);
}

/// Opens the shapes flyout over its button, clear of the tool bar.
fn shapes_menu(doc: &mut Document, inner: &Inner) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	let (current, layout) = {
		let st = inner.state.borrow();
		(st.editor.tool(), st.chrome.layout)
	};
	let button = chrome.shapes.0;
	if close_menu(doc, inner, button) {
		return;
	}
	// Narrow tool bars leave Line to the flyout, with the point tools.
	let line: &[(Tool, Icon, &str)] = if layout.narrow() {
		&[(Tool::Line, Icon::Line, "chrome.line")]
	} else {
		&[]
	};
	let home = doc.body();
	let cv_root = inner.root;
	let mut callbacks: Vec<Rc<dyn Fn(&mut Document)>> = Vec::new();
	let mut push_item = |&(tool, icon, label): &(Tool, Icon, &str)| {
		let idx = callbacks.len();
		callbacks.push(Rc::new(move |doc| {
			if let Some(view) = CanvasView::from_node(doc, cv_root) {
				view.run(doc, Command::Tool(tool));
			}
		}));
		let sub = Command::Tool(tool)
			.hint()
			.map(|keys| sub_text(doc, home, &keys));
		MenuItemSpec::Row(MenuRow {
			key: idx.to_string(),
			label: tr!(label).into_owned(),
			checked: Some(current == tool),
			radio: true,
			lead: Some(lead_icon(doc, home, icon)),
			sub,
			..MenuRow::default()
		})
	};
	let mut items = Vec::new();
	for (i, group) in SHAPES.iter().enumerate() {
		if i > 0 {
			items.push(MenuItemSpec::Separator);
		}
		items.extend(group.iter().map(&mut push_item));
	}
	items.extend(line.iter().map(&mut push_item));
	let at = doc.rect(button).raw();
	let bar_top = doc.parent(button).map_or(at.y, |bar| doc.rect(bar).raw().y);
	let handle = stencil_kit::popup::open_menu(
		doc,
		PopupPlace {
			owner: home,
			home,
			tier: LayerTier::Menu,
			trap: InputTrap::None,
			place: None,
			invoker: Some(button),
			confine: None,
		},
		&MenuSpec {
			items,
			select: None,
			class: Some("cv-menu".to_owned()),
			label: Some(tr!("chrome.shapes").into_owned()),
			unfocused: false,
			highlight_first: false,
		},
	);
	let rect = stencil_ui::PxRect::new(gfx::Rect::new(
		at.x,
		bar_top,
		at.w,
		(at.y + at.h - bar_top).max(at.h),
	));
	doc.set_layer_anchor_sizing(
		handle.root,
		Some(AnchorPlacement {
			anchor: Anchor::Rect(rect),
			prefer: Side::Above,
			gap:    FLYOUT_GAP,
			margin: 8.0,
		}),
		AnchorSizing::Fixed(Overflow::Flip),
	);
	doc.set_state(handle.root, MenuCallbacks(callbacks));
	doc.receive_action::<PopupAction>(handle.root, on_popup_action);
	inner.state.borrow_mut().chrome.menu = Some((button, handle));
}

/// Opens the "…" menu: look, paper, tool lock, export. The phone asks the
/// host for its own sheet instead ([`CanvasEvent::More`]).
fn more_menu(doc: &mut Document, inner: &Inner) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	if close_menu(doc, inner, chrome.more) {
		return;
	}
	let (meta, locked, layout, tool, phone) = {
		let st = inner.state.borrow();
		(
			*st.editor.doc().meta(),
			st.editor.tool_locked(),
			st.chrome.layout,
			st.editor.tool(),
			st.phone,
		)
	};
	// The phone shows the choices in the host's sheet.
	if phone {
		let tools = DRAWING
			.into_iter()
			.filter(|&(t, ..)| in_more(t, layout))
			.map(|(tool, icon, label)| (tool, icon, tr!(label)))
			.collect();
		doc.emit(
			inner.root,
			CanvasEvent::More(super::MoreFacts {
				tools,
				tool,
				image: layout.narrow(),
				look: meta.look,
				paper: meta.paper,
				locked,
			}),
		);
		return;
	}
	// What a narrow tool bar and pill left out.
	let home = doc.body();
	let cv_root = inner.root;
	let mut callbacks: Vec<Rc<dyn Fn(&mut Document)>> = Vec::new();
	let mut push_cmd =
		|label: String, command: Command, lead: Option<Icon>, checked: Option<bool>, radio: bool| {
			let idx = callbacks.len();
			callbacks.push(Rc::new(move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					view.run(doc, command);
				}
			}));
			let sub = command.hint().map(|keys| sub_text(doc, home, &keys));
			MenuItemSpec::Row(MenuRow {
				key: idx.to_string(),
				label,
				checked,
				radio,
				lead: lead.map(|icon| lead_icon(doc, home, icon)),
				sub,
				..MenuRow::default()
			})
		};
	let mut items = Vec::new();
	for (t, icon, label) in DRAWING.into_iter().filter(|&(t, ..)| in_more(t, layout)) {
		items.push(push_cmd(
			tr!(label).into_owned(),
			Command::Tool(t),
			Some(icon),
			Some(tool == t),
			true,
		));
	}
	if layout.narrow() {
		items.push(push_cmd(
			tr!("chrome.insert_image_menu").into_owned(),
			Command::InsertImage,
			Some(Icon::Image),
			None,
			false,
		));
	}
	items.push(MenuItemSpec::Section { label: tr!("chrome.look").into_owned() });
	for (look, label) in [
		(Look::Clean, tr!("chrome.clean")),
		(Look::Mono, tr!("chrome.mono")),
		(Look::Sketch, tr!("chrome.sketch")),
	] {
		items.push(push_cmd(
			label.into_owned(),
			Command::Look(look),
			None,
			Some(meta.look == look),
			true,
		));
	}
	items.push(MenuItemSpec::Section { label: tr!("chrome.paper").into_owned() });
	for (paper, label) in [
		(Paper::Dots, tr!("chrome.dots")),
		(Paper::Grid, tr!("chrome.grid")),
		(Paper::Lines, tr!("chrome.lines")),
		(Paper::None, tr!("chrome.blank")),
	] {
		items.push(push_cmd(
			label.into_owned(),
			Command::Paper(paper),
			None,
			Some(meta.paper == paper),
			true,
		));
	}
	items.push(MenuItemSpec::Separator);
	items.push(push_cmd(
		tr!("chrome.keep_tool_after_drawing").into_owned(),
		Command::ToggleToolLock,
		None,
		Some(locked),
		false,
	));
	items.push(MenuItemSpec::Separator);
	for (export, label) in [
		(Export::Png, tr!("chrome.export_as_png")),
		(Export::Svg, tr!("chrome.export_as_svg")),
		(Export::Canvas, tr!("chrome.export_canvas_file")),
	] {
		let idx = callbacks.len();
		callbacks.push(Rc::new(move |doc| {
			doc.emit(cv_root, CanvasEvent::Export(export));
		}));
		items.push(MenuItemSpec::Row(MenuRow {
			key: idx.to_string(),
			label: label.into_owned(),
			lead: Some(lead_icon(doc, home, Icon::Download)),
			..MenuRow::default()
		}));
	}
	// Under (or over) the whole pill, clear of its rim, but toggled by the
	// button alone.
	let pill = doc.parent(chrome.more).unwrap_or(chrome.more);
	let handle = open_below_menu(doc, pill, chrome.more, tr!("chrome.canvas"), items, callbacks);
	inner.state.borrow_mut().chrome.menu = Some((chrome.more, handle));
}

/// The zoom menu's rows: tldraw's zoom menu, each with its keys. As
/// tldraw's (`noClose`), choosing one leaves the menu open, so Zoom in can
/// be pressed again while the readout counts along.
/// `minimap` is whether the minimap shows (`None`: the layout hides it).
fn zoom_items(
	doc: &mut Document,
	cv_root: NodeId,
	can_fit_selection: bool,
	minimap: Option<bool>,
) -> (Vec<MenuItemSpec>, Vec<Rc<dyn Fn(&mut Document)>>) {
	let home = doc.body();
	let mut callbacks: Vec<Rc<dyn Fn(&mut Document)>> = Vec::new();
	let mut item = |label: &str, command: Command, disabled: bool| {
		let idx = callbacks.len();
		callbacks.push(Rc::new(move |doc| {
			if let Some(view) = CanvasView::from_node(doc, cv_root) {
				view.run(doc, command);
			}
		}));
		let sub = command.hint().map(|keys| sub_text(doc, home, &keys));
		MenuItemSpec::Row(MenuRow {
			key: idx.to_string(),
			label: label.to_owned(),
			disabled,
			keep_open: true,
			sub,
			..MenuRow::default()
		})
	};
	let mut items = vec![
		item(&tr!("chrome.zoom_in"), Command::ZoomIn, false),
		item(&tr!("chrome.zoom_out"), Command::ZoomOut, false),
		MenuItemSpec::Separator,
		item(&tr!("chrome.zoom_to_100"), Command::ZoomReset, false),
		item(&tr!("chrome.zoom_to_fit"), Command::ZoomToFit, false),
		item(&tr!("chrome.zoom_to_selection"), Command::ZoomToSelection, !can_fit_selection),
	];
	if let Some(on) = minimap {
		let label = if on {
			tr!("chrome.hide_minimap")
		} else {
			tr!("chrome.show_minimap")
		};
		let idx = callbacks.len();
		callbacks.push(Rc::new(move |doc| {
			if let Some(inner) = inner_of(doc, cv_root) {
				minimap::toggle(doc, &inner);
			}
		}));
		items.push(MenuItemSpec::Separator);
		items.push(MenuItemSpec::Row(MenuRow {
			key: idx.to_string(),
			label: label.into_owned(),
			..MenuRow::default()
		}));
	}
	(items, callbacks)
}

/// Opens the zoom menu from the zoom readout, over (or under) the pill.
fn zoom_menu(doc: &mut Document, inner: &Inner) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	if close_menu(doc, inner, chrome.zoom) {
		return;
	}
	let (can, minimap) = {
		let st = inner.state.borrow();
		let shows = st.chrome.layout != Layout::Tiny;
		(st.editor.can(Command::ZoomToSelection), shows.then_some(st.minimap.on))
	};
	let (items, callbacks) = zoom_items(doc, inner.root, can, minimap);
	let pill = doc.parent(chrome.zoom).unwrap_or(chrome.zoom);
	let handle = open_below_menu(doc, pill, chrome.zoom, tr!("chrome.zoom"), items, callbacks);
	inner.state.borrow_mut().chrome.menu = Some((chrome.zoom, handle));
}

/// Opens the form picker under the style panel's Shape button.
fn form_menu(doc: &mut Document, inner: &Inner) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	let anchor = chrome.style.form.1;
	if close_menu(doc, inner, anchor) {
		return;
	}
	let current = inner.state.borrow().editor.inspect().form;
	let home = doc.body();
	let cv_root = inner.root;
	let mut callbacks: Vec<Rc<dyn Fn(&mut Document)>> = Vec::new();
	let items = FORMS
		.iter()
		.map(|&(form, icon, name)| {
			let idx = callbacks.len();
			callbacks.push(Rc::new(move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					view.set_style(doc, StyleEdit::Form(form));
				}
			}));
			MenuItemSpec::Row(MenuRow {
				key: idx.to_string(),
				label: tr!(name).into_owned(),
				checked: Some(current == Some(form)),
				radio: true,
				lead: Some(lead_icon(doc, home, icon)),
				..MenuRow::default()
			})
		})
		.collect();
	let handle = open_below_menu(doc, anchor, anchor, tr!("chrome.shape"), items, callbacks);
	inner.state.borrow_mut().chrome.menu = Some((anchor, handle));
}

/// Opens the start (or end) head picker.
fn heads_menu(doc: &mut Document, inner: &Inner, end: bool) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	let anchor = chrome.style.heads.1[usize::from(end)];
	if close_menu(doc, inner, anchor) {
		return;
	}
	let heads = inner.state.borrow().editor.inspect().heads;
	let current = heads.map(|h| if end { h.end } else { h.start });
	let home = doc.body();
	let cv_root = inner.root;
	let mut callbacks: Vec<Rc<dyn Fn(&mut Document)>> = Vec::new();
	let items = HEADS
		.iter()
		.map(|&(head, name)| {
			let idx = callbacks.len();
			callbacks.push(Rc::new(move |doc| {
				if let Some(view) = CanvasView::from_node(doc, cv_root) {
					let edit = if end {
						StyleEdit::EndHead(head)
					} else {
						StyleEdit::StartHead(head)
					};
					view.set_style(doc, edit);
				}
			}));
			MenuItemSpec::Row(MenuRow {
				key: idx.to_string(),
				label: tr!(name).into_owned(),
				checked: Some(current == Some(head)),
				radio: true,
				sub: Some(sub_text(doc, home, glyph(head, end))),
				..MenuRow::default()
			})
		})
		.collect();
	let label = if end {
		tr!("chrome.end_head")
	} else {
		tr!("chrome.start_head")
	};
	let handle = open_below_menu(doc, anchor, anchor, label, items, callbacks);
	inner.state.borrow_mut().chrome.menu = Some((anchor, handle));
}

/// A text glyph for `head` at the start (or end) of a line.
const fn glyph(head: Head, end: bool) -> &'static str {
	match (head, end) {
		(Head::None, _) => "—",
		(Head::Open, false) => "←",
		(Head::Open, true) => "→",
		(Head::Filled, false) => "◀",
		(Head::Filled, true) => "▶",
		(Head::Bar, false) => "⊢",
		(Head::Bar, true) => "⊣",
		(Head::Dot, _) => "●",
		(Head::Diamond, _) => "◆",
	}
}

/// Whether `tool` leaves the tool bar for the "…" menu in `layout`.
const fn in_more(tool: Tool, layout: Layout) -> bool {
	match tool {
		Tool::Laser => layout.narrow(),
		Tool::Hand | Tool::Highlight => matches!(layout, Layout::Tiny),
		_ => false,
	}
}

/// Whether `tool` is in the shapes flyout.
fn is_shape(tool: Tool) -> bool {
	SHAPES.iter().copied().flatten().any(|&(t, ..)| t == tool)
}

/// Whether the canvas has shapes but none of them is in view: tldraw's
/// "Back to content" moment. `hits` is scratch.
fn lost(editor: &Editor, hits: &mut Vec<Id>) -> bool {
	let doc = editor.doc();
	let size = editor.view();
	let Some(content) = doc.content() else {
		return false;
	};
	if size.x <= 0.0 || size.y <= 0.0 {
		return false;
	}
	let view = editor.camera().visible(size);
	if !content.touches(&view) {
		return true;
	}
	// Only the part of the view the content reaches can hold a shape.
	let (lo, hi) = (content.origin().max(view.origin()), content.max().min(view.max()));
	hits.clear();
	doc.query(DRect::from_origin_size(lo, DSize::from(hi - lo)), hits);
	hits.is_empty()
}

/// What the chrome should show for `editor`.
fn shown(editor: &Editor, local: &mut Local) -> Shown {
	let tool = editor.tool();
	let selected = !editor.selection().is_empty();
	let inspect = editor.inspect();
	let erasing = tool == Tool::Eraser;
	let panel = selected || !matches!(tool, Tool::Select | Tool::Lasso | Tool::Hand | Tool::Laser);
	Shown {
		tool,
		locked: editor.tool_locked(),
		undo: editor.can(Command::Undo),
		redo: editor.can(Command::Redo),
		zoom: (editor.camera().zoom * 100.0).round() as i64,
		panel,
		layout: local.layout,
		styling: panel && local.styling,
		inspect,
		eraser: editor.style().eraser,
		erase: editor.style().erase,
		target: if inspect.has.fill {
			local.target
		} else {
			Target::Stroke
		},
		erasing,
		selected,
		lost: lost(editor, &mut local.hits),
	}
}

/// Whether `a` and `b` are the same preset.
pub(super) fn same(a: Option<f32>, b: f32) -> bool {
	a.is_some_and(|a| (a - b).abs() < 1e-3)
}

/// Marks `node` chosen (`.on`, `aria-pressed`).
pub(super) fn mark(doc: &mut Document, node: NodeId, on: bool) {
	doc.toggle_class(node, "on", on);
	doc.set_attr(node, "aria-pressed", if on { "true" } else { "false" });
}

/// Brings the chrome up to date with the editor.
pub(super) fn sync(doc: &mut Document, inner: &Inner) {
	let Some(chrome) = &inner.chrome else {
		return;
	};
	let bold = textedit::is_bold(doc, inner);
	let shown = {
		let mut st = inner.state.borrow_mut();
		let st = &mut *st;
		let mut shown = shown(&st.editor, &mut st.chrome);
		shown.inspect.bold = bold.or(shown.inspect.bold);
		if st.chrome.shown.as_ref() == Some(&shown) {
			return;
		}
		if is_shape(shown.tool) {
			st.chrome.shape = Some(shown.tool);
		}
		// Nothing to style: the popover closes for good.
		st.chrome.styling &= shown.panel;
		st.chrome.shown = Some(shown.clone());
		shown
	};
	let shape = inner.state.borrow().chrome.shape;
	for &(tool, node) in &chrome.tools {
		mark(doc, node, tool == shown.tool);
	}
	let flyout = is_shape(shown.tool) || (shown.layout.narrow() && shown.tool == Tool::Line);
	mark(doc, chrome.shapes.0, flyout);
	// The active tool lives in the "…" menu: the menu's button says so.
	mark(doc, chrome.more, in_more(shown.tool, shown.layout));
	mark(doc, chrome.styler, shown.styling);
	doc.set_attr(chrome.styler, "aria-expanded", if shown.styling { "true" } else { "false" });
	doc.toggle_class(chrome.styler, "dis", !shown.panel);
	doc.set_attr(chrome.styler, "aria-disabled", if shown.panel { "false" } else { "true" });
	if let Some(icon) = shape.and_then(|s| SHAPES.iter().copied().flatten().find(|&&(t, ..)| t == s))
	{
		chrome.shapes.1.show(doc, icon.1);
		doc.set_attr(chrome.shapes.0, "title", tr!("chrome.shapes_heading", name = tr!(icon.2)));
	}
	mark(doc, chrome.lock.0, shown.locked);
	chrome.lock.1.show(
		doc,
		if shown.locked {
			Icon::Lock
		} else {
			Icon::Unlock
		},
	);
	doc.toggle_class(chrome.undo, "dis", !shown.undo);
	doc.set_attr(chrome.undo, "aria-disabled", if shown.undo { "false" } else { "true" });
	doc.toggle_class(chrome.redo, "dis", !shown.redo);
	doc.set_attr(chrome.redo, "aria-disabled", if shown.redo { "false" } else { "true" });
	doc.set_text(chrome.zoom, &tr!("chrome.zoom_percent", percent = shown.zoom));
	doc.set_attr(chrome.back, "hidden", !shown.lost);
	// The Style button wears the color the swatches would set.
	let color = shown
		.inspect
		.color
		.filter(|_| shown.panel && !shown.erasing);
	doc.set_attr(chrome.dot, "hidden", color.is_none());
	if let Some(color) = color {
		doc.style(chrome.dot)
			.bind(Property::BackgroundColor, InkColor(color));
	}
	// The phone styles in the host's sheet, never in the popover.
	let phone = inner.state.borrow().phone;
	let open = !phone && shown.panel && (!shown.layout.narrow() || shown.styling);
	if !open {
		doc.hide_top_layer(chrome.style.root);
	}
	sync_style(doc, &chrome.style, &shown, open);
	if let Some(sheet) = inner.sheet.borrow().as_ref() {
		sync_style(doc, sheet, &shown, shown.panel);
	}
}

/// Style panel `p` for `shown`, `open` or hidden.
fn sync_style(doc: &mut Document, p: &StylePanel, shown: &Shown, open: bool) {
	doc.set_attr(p.root, "hidden", !open);
	if !open {
		return;
	}
	let i = &shown.inspect;
	// The eraser's panel is its own: size and mode, whatever is selected.
	let has = if shown.erasing { Has::default() } else { i.has };
	let Has { stroke, fill, text, ink, brush, heads, route, spline, label, form } = has;
	let colored = stroke || fill || text || ink || heads;
	let show = |doc: &mut Document, node: NodeId, on: bool| doc.set_attr(node, "hidden", !on);
	show(doc, p.targets.root, fill);
	show(doc, p.colors, colored);
	show(doc, p.fills.0, fill);
	show(doc, p.width.0, stroke);
	show(doc, p.dash.0, stroke);
	show(doc, p.opacity.0, !shown.erasing);
	show(doc, p.size.0, text);
	show(doc, p.format.0, text);
	show(doc, p.valign.0, label);
	show(doc, p.form.0, form);
	show(doc, p.heads.0, heads);
	show(doc, p.route.0, route);
	show(doc, p.spline.0, spline);
	show(doc, p.brush.0, brush);
	show(doc, p.ink.0, ink);
	show(doc, p.eraser.0, shown.erasing);
	show(doc, p.erase.0, shown.erasing);
	let fill_target = shown.target == Target::Fill;
	p.targets
		.set_value(doc, if fill_target { "fill" } else { "stroke" });
	show(doc, p.nofill, fill_target);
	mark(doc, p.nofill, fill_target && i.fill == Some(None));
	for (&s, &node) in Swatch::ALL.iter().zip(&p.swatches) {
		let c = Some(Color::Swatch(s));
		let on = if fill_target {
			i.fill == Some(c)
		} else {
			i.color == c
		};
		mark(doc, node, on);
		doc.set_attr(node, "aria-checked", if on { "true" } else { "false" });
	}
	for (&(f, ..), &node) in FILLS.iter().zip(&p.fills.1) {
		mark(doc, node, i.fill_style == Some(f));
	}
	for (&w, &node) in WIDTHS.iter().zip(&p.width.1) {
		mark(doc, node, same(i.width, w));
	}
	for (d, &node) in [Dash::Solid, Dash::Dashed, Dash::Dotted]
		.iter()
		.zip(&p.dash.1)
	{
		mark(doc, node, i.dash == Some(*d));
	}
	for (&o, &node) in OPACITIES.iter().zip(&p.opacity.1) {
		mark(doc, node, same(i.opacity, o));
	}
	for (&s, &node) in SIZES.iter().zip(&p.size.1) {
		mark(doc, node, same(i.size, s));
	}
	let flags = [
		i.align == Some(Align::Start),
		i.align == Some(Align::Center),
		i.align == Some(Align::End),
		i.bold == Some(true),
		i.italic == Some(true),
		i.underline == Some(true),
	];
	for (on, &node) in flags.into_iter().zip(&p.format.1) {
		mark(doc, node, on);
	}
	for (&(v, ..), &node) in VALIGNS.iter().zip(&p.valign.1) {
		mark(doc, node, i.valign == Some(v));
	}
	if form {
		let (icon, name) = FORMS
			.iter()
			.find(|&&(f, ..)| i.form == Some(f))
			.map_or((Icon::Minus, "chrome.mixed"), |&(_, icon, name)| (icon, name));
		p.form.2.show(doc, icon);
		let name = tr!(name);
		doc.set_text(p.form.3, &name);
		doc.set_attr(p.form.1, "title", tr!("chrome.shape_heading", name = name));
	}
	for (end, &node) in [false, true].into_iter().zip(&p.heads.1) {
		let head = i.heads.map(|h| if end { h.end } else { h.start });
		doc.set_text(node, head.map_or("·", |h| glyph(h, end)));
	}
	for (r, &node) in [Route::Straight, Route::Curve, Route::Elbow]
		.iter()
		.zip(&p.route.1)
	{
		mark(doc, node, i.route == Some(*r));
	}
	for (on, &node) in [false, true].into_iter().zip(&p.spline.1) {
		mark(doc, node, i.spline == Some(on));
	}
	for (&(b, ..), &node) in BRUSHES.iter().zip(&p.brush.1) {
		mark(doc, node, i.brush == Some(b));
	}
	for (&s, &node) in INKS.iter().zip(&p.ink.1) {
		mark(doc, node, same(i.ink, s));
	}
	for (&s, &node) in ERASERS.iter().zip(&p.eraser.1) {
		mark(doc, node, same(Some(shown.eraser), s));
	}
	for (&(mode, ..), &node) in ERASE_MODES.iter().zip(&p.erase.1) {
		mark(doc, node, shown.erase == mode);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::Snapshot;

	#[test]
	fn the_panel_follows_the_tool_and_the_selection() {
		let editor = Editor::new(Snapshot::default(), 1);
		let local = &mut Local::default();
		let idle = shown(&editor, local);
		assert!(!idle.panel, "nothing to style with the select tool and no selection");
		assert_eq!(idle.zoom, 100);
		let mut editor = editor;
		editor.run(Command::Tool(Tool::Draw));
		let draw = shown(&editor, local);
		assert!(draw.panel && draw.inspect.has.ink, "pens show their sizes");
		assert!(draw.inspect.has.brush && draw.inspect.brush == Some(Brush::Pen), "and brushes");
		editor.run(Command::Tool(Tool::Highlight));
		let marker = shown(&editor, local);
		assert!(marker.inspect.has.ink && !marker.inspect.has.brush, "the highlighter has none");
		editor.run(Command::Tool(Tool::Eraser));
		let erase = shown(&editor, local);
		assert!(erase.panel && erase.erasing);
		assert_eq!(erase.inspect.has, Has::default(), "only the eraser's own rows");
	}

	#[test]
	fn swatches_target_the_stroke_unless_fills_apply() {
		let mut editor = Editor::new(Snapshot::default(), 1);
		let local = &mut Local { target: Target::Fill, ..Local::default() };
		editor.run(Command::Tool(Tool::Highlight));
		assert_eq!(shown(&editor, local).target, Target::Stroke, "the highlighter has no fill");
		editor.run(Command::Tool(Tool::Geo(Form::Rect)));
		assert_eq!(shown(&editor, local).target, Target::Fill);
	}
}

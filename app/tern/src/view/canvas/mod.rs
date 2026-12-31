//! Canvas blocks: an endless page of shapes, ink, arrows, text and images
//! among the terminals.
//!
//! `stencil_canvas`'s editor and view draw it, with its tool bar, style
//! panel and zoom pill.
//!
//! A canvas has no file: a block names `canvas:<id>` and the hub of its
//! host keeps it ([`crate::canvas`]), so it saves as it changes, comes back
//! with the session, opens in every window and works on remote hosts like
//! notes. Each block opens the canvas through the window's
//! [`crate::canvas::client::Canvases`] ([`Canvases`] links it to every
//! attached host's daemon, or to this process's hub without one), shows
//! the hub's snapshot, pushes every edit and applies other windows'
//! (another block on the same canvas included) as they arrive. Undo is the
//! block's own: it undoes this window's edits. An edit the host's hub
//! cannot read (its session daemon runs an older Tern, which does not know
//! a newer shape) is refused and goes from the block as it resyncs; an
//! error toast says so, once per canvas until the hub takes one of its
//! edits again, with Restart (session daemon) on this machine or Update
//! for a remote host.
//!
//! Keys: the canvas chords (`keymap::canvas`: tools, undo, the clipboard,
//! arrangement, zoom) apply while the canvas holds the keys outside its
//! text editor; Space, Esc, ⏎, ⌫ and the arrows reach the canvas itself.
//! ⌘C/⌘X put the selection on the pasteboard as the canvas's own flavor,
//! its text and a PNG (on the web the flavor rides in the HTML); ⌘V (and
//! Edit › Paste) takes the canvas's own shapes, Apple Freeform's, tldraw's,
//! image files, an image or text, ⇧⌘V the canvas's own shapes exactly where
//! they were copied. A secondary press opens the object menu; the pane menu
//! exports PNG, SVG or a portable canvas file. Closing a canvas keeps it
//! while its Undo toast is up (⌘Z reopens it, as a closed note), then
//! deletes it; an empty one goes at once.

pub mod script;
#[cfg(native)]
pub mod world;

use std::cell::Ref;

use serde_json::{Value, json};
use stencil_canvas::{
	camera::Camera,
	editor::{CLIP_TYPE, Clip, Command, Editor, Measure},
	export,
	geom::DRect,
	model::{Change, Ids, Look, Op, Paper, Snapshot},
	view::{CanvasEvent, CanvasView, Export, Feel, ImageFormat, MenuCommand, MoreFacts, Options},
};
use stencil_i18n::tr;
use stencil_kit::{MenuData, MenuItem, Segmented, SegmentedAction, Theme, ToastLevel};
use stencil_math::DVec2;
use stencil_ui::{
	Document, NodeId, RetainedComponent, Sheet, Tag,
	picture::{self as pictures, Picture},
	sheet, ui,
};
use stencil_window::{
	Clipboard, ClipboardData,
	system::{DialogResult, FileFilter, OpenDialog},
};
use tern_icons::Icon;

use super::{
	ShellMode, Tern,
	annotate::{self, Annotator},
	keymap::CanvasChord,
	phone_sheet::{self, Detent, Dismiss, Row, Spec},
	services::Capability,
	stage::Stage,
	touch::{self, Haptic},
};
use crate::{
	canvas::client::{self, Canvases as Client},
	daemon::client::Client as Daemon,
	session::{
		Pane,
		canvas::{self as model, CanvasBlock},
		file::Where,
		hosts::{self, HostId},
	},
};

const BLOCK: Sheet = sheet!("../../../styles/canvas-block.css");
const PHONE: Sheet = sheet!("../../../styles/canvas-phone.css");

pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Canvases], poll);
}

/// How long a closed canvas can come back (its Undo toast), ms: as long as
/// a closed note's.
const UNDO_MS: f64 = 6_500.0;

/// How long the view rests before where it looks is saved, ms.
const CAMERA_MS: f64 = 600.0;

/// The window's side of every canvas block: the links to the hosts'
/// canvases, the dialogs waiting for answers and the canvases closed
/// within their Undo.
pub struct Canvases {
	/// This window's random bits for its editors' id seeds.
	salt:                u64,
	/// The canvas client: links and documents.
	pub(crate) client:   Client,
	/// Hosts linked, with the daemon connection used (`None`: this
	/// process's hub).
	linked:              Vec<(HostId, Option<Daemon>)>,
	/// This machine's in-process hub is linked.
	local:               bool,
	/// Open documents: block, document.
	open:                Vec<(u64, u64)>,
	/// Snapshots waiting for their new block's canvas to open (Open canvas
	/// file…).
	imports:             Vec<(u64, Snapshot)>,
	/// Canvases closed within their Undo, oldest first.
	closing:             Vec<Closed>,
	/// A paste waiting for the clipboard (the object menu's, a chord's):
	/// the block, where (view px; `None`: where the editor puts it) and
	/// whether in place.
	pub(super) paste_at: Option<(u64, Option<DVec2>, bool)>,
	/// The canvas block whose selection the phone's Style sheet shows.
	styling:             Option<u64>,
}

impl Default for Canvases {
	fn default() -> Self {
		Self {
			salt:     salt(),
			client:   Client::new(),
			linked:   Vec::new(),
			local:    false,
			open:     Vec::new(),
			imports:  Vec::new(),
			closing:  Vec::new(),
			paste_at: None,
			styling:  None,
		}
	}
}

/// Random bits (the clock where the platform gives no randomness).
fn salt() -> u64 {
	#[cfg(native)]
	{
		let mut bytes = [0u8; 8];
		if getrandom::fill(&mut bytes).is_ok() {
			return u64::from_le_bytes(bytes);
		}
	}
	web_time::SystemTime::now()
		.duration_since(web_time::UNIX_EPOCH)
		.map_or_default(|d| d.as_nanos() as u64)
}

impl Canvases {
	/// Hands the window's wake to this process's hub's answers.
	pub fn set_wake(&mut self, wake: stencil_thread::Wake) {
		self.client.set_wake(wake);
	}
}

/// What a native dialog was asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
	/// Open canvas file….
	Open,
	/// An image to insert into block `.0` at page point `.1`.
	Image(u64, DVec2),
	/// Where to export block `.0` as `.1`.
	#[cfg(native)]
	Export(u64, Export),
}

/// A canvas closed within its Undo.
#[derive(Clone, Debug)]
struct Closed {
	/// Its block's host.
	host:  HostId,
	/// What the block showed.
	block: CanvasBlock,
}

/// Where a block's canvas stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
	/// Its host has not answered yet.
	Loading,
	/// It shows.
	Ready,
	/// It can't show: why.
	Failed(String),
}

impl Phase {
	/// Its name in `state` and reads.
	const fn code(&self) -> &'static str {
		match self {
			Self::Loading => "loading",
			Self::Ready => "ready",
			Self::Failed(_) => "failed",
		}
	}
}

/// Actions emitted by a canvas block's retained state card and scoped timers.
#[derive(Clone, Copy)]
enum CanvasAction {
	Retry,
	SaveCamera,
}

/// The renderer stays mounted through opening, retry and document handoff.
struct CanvasPane {
	id:   u64,
	view: CanvasView,
}

impl RetainedComponent for CanvasPane {
	type Action = CanvasAction;
	type Props<'a> = (u64, &'a CanvasBlock, u64);
	type State = Self;

	const SHEET: Option<(&'static str, &'static Sheet)> =
		Some(("tn-canvas", &stencil_canvas::view::SHEET));
	const SKINS: &'static [Sheet] = &[BLOCK, PHONE];

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self) {
		let (id, block, seed) = props;
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		let mut editor = Editor::new(Snapshot::default(), seed);
		if let Some(c) = block.camera {
			editor.set_camera(Camera { origin: DVec2::new(c.x, c.y), zoom: c.zoom });
		}
		let view = CanvasView::mount(doc, root, editor, Options { keys: false, chrome: true });
		let mut pane = Self { id, view };
		Self::patch(doc, root, &mut pane, props);
		Self::present(doc, &pane.view, &Phase::Loading);
		doc.on_action::<CanvasEvent>(root, move |doc, event| {
			let event = event.clone();
			super::defer(doc, move |app| canvas_event(app, id, event));
			true
		});
		doc.watch_context::<Theme>(pane.view.root(), |doc, node| {
			if let Some(view) = CanvasView::from_node(doc, node) {
				view.refresh(doc);
			}
		});
		(root, pane)
	}

	fn patch(doc: &mut Document, _: NodeId, pane: &mut Self, (_, block, _): Self::Props<'_>) {
		pane.view.set_minimap(doc, block.minimap);
	}

	fn render(doc: &mut Document, root: NodeId, pane: &mut Self) {
		let phone = doc
			.use_context::<ShellMode>(root)
			.is_some_and(|mode| mode.phone);
		pane.view.set_phone(doc, phone);
	}

	fn action(doc: &mut Document, _: NodeId, pane: &mut Self, action: &CanvasAction) -> bool {
		let id = pane.id;
		let action = *action;
		super::defer(doc, move |app| match action {
			CanvasAction::Retry => retry(app, id),
			CanvasAction::SaveCamera => save_camera(app, id),
		});
		true
	}
}

impl CanvasPane {
	fn present(doc: &mut Document, view: &CanvasView, phase: &Phase) {
		let root = doc.parent(view.root()).expect("mounted canvas pane");
		let failure = match phase {
			Phase::Failed(reason) => Some(reason.as_str()),
			_ => None,
		};
		ui!(patch doc, root =>
			<div class={if failure.is_some() { "tn-canvas noted" } else { "tn-canvas" }}>
				{view.root()}
				if let Some(reason) = failure {
					<div class="cb-state">
						<div class="cb-card" role="alert">
							<span class="cb-ring"><i:sketch/></span>
							<div class="cb-t">{tr!("blocks.canvas.couldn_t_open_this_canvas")}</div>
							<div class="cb-err">{reason}</div>
							<button class="btn" on:click={CanvasAction::Retry}>{tr!("blocks.canvas.try_again")}</button>
						</div>
					</div>
				}
			</div>
		);
	}
}

/// One canvas block's mounted view.
pub struct CanvasBlockView {
	/// The block.
	pub id: u64,
	/// The canvas.
	view:   CanvasView,
	/// The block's host.
	host:   HostId,
	/// The canvas the document is about.
	canvas: String,
	/// The open document ([`Client::open`]).
	doc:    Option<u64>,
	/// Where the canvas stands.
	phase:  Phase,
	/// A save of the camera is due.
	saving: bool,
	/// Edits made before the document opened.
	outbox: Vec<Change>,
}

impl CanvasBlockView {
	fn set_phase(&mut self, doc: &mut Document, phase: Phase) -> bool {
		if self.phase == phase {
			return false;
		}
		CanvasPane::present(doc, &self.view, &phase);
		self.phase = phase;
		true
	}

	/// Whether keyboard focus is inside the block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		self.view.holds_focus(ui)
	}

	/// Gives the canvas the keys.
	pub fn focus(&self, ui: &mut Document) {
		self.view.focus(ui);
	}
}

/// Canvas `key`'s view: canvas block `key`'s, or the image annotator's
/// ([`annotate::KEY`]), whose canvas the blocks' clipboard, menu and export
/// paths serve too.
fn view_of<'a>(stage: &'a Stage, annotator: &'a Annotator, key: u64) -> Option<&'a CanvasView> {
	if key == annotate::KEY {
		annotator.view()
	} else {
		stage
			.registered::<crate::view::canvas::CanvasBlockView>(key)
			.map(|v| &v.view)
	}
}

/// Cloned handle to canvas `key`'s view.
pub(super) fn view_cloned(app: &Tern, key: u64) -> Option<CanvasView> {
	view_of(&app.stage, &app.annotator, key).cloned()
}

/// Runs `f` on canvas `key`'s editor if mounted.
pub(super) fn view_edit<R>(
	app: &mut Tern,
	key: u64,
	f: impl FnOnce(&mut Editor, &mut dyn Measure) -> R,
) -> Option<R> {
	let view = view_cloned(app, key)?;
	Some(view.edit(&mut app.ui, f))
}

/// Runs `command` on canvas `key` if mounted; whether it applied.
pub(super) fn view_run(app: &mut Tern, key: u64, command: Command) -> bool {
	view_cloned(app, key).is_some_and(|v| v.run(&mut app.ui, command))
}

/// Handles a [`CanvasEvent`] emitted by canvas `key`'s mounted [`CanvasView`].
pub(super) fn canvas_event(app: &mut Tern, key: u64, event: CanvasEvent) {
	if key == annotate::KEY && annotate::canvas_event(app, &event) {
		return;
	}
	match event {
		CanvasEvent::Changed(changes) => push(app, key, changes),
		CanvasEvent::Menu { x, y, facts } => {
			let items = object_menu(key, stencil_canvas::view::menu_items(&facts));
			super::menus::open_at(app, x, y, items);
		},
		CanvasEvent::Copied(clip) => put_clip(app, key, clip, None),
		CanvasEvent::CopyAs(ImageFormat::Png) => copy_png(app, key),
		CanvasEvent::CopyAs(ImageFormat::Svg) => copy_svg(app, key),
		CanvasEvent::Paste { at } => {
			app.canvases.paste_at = Some((key, at, false));
			app.input.paste = Some(super::Paste::Pane);
		},
		CanvasEvent::PickImage { at } => pick_image(app, key, at),
		CanvasEvent::Export(what) => export_dialog(app, key, what),
		CanvasEvent::Focus(_) => {},
		CanvasEvent::Minimap(on) => {
			app.session.set_canvas_minimap(key, on);
			app.session.publish();
		},
		CanvasEvent::Styling(on) => style_sheet(app, key, on),
		CanvasEvent::Feel(feel) => touch::haptic(app, match feel {
			Feel::Selection => Haptic::Selection,
			Feel::Snap => Haptic::Light,
			Feel::Limit => Haptic::Rigid,
		}),
		CanvasEvent::More(facts) => more_sheet(app, key, facts),
	}
}

/// The phone's Style sheet for canvas block `key`'s selection: raised when
/// something with a style is selected (again for a new selection), taken
/// away when nothing is. The tool dock rides above it, lifted over the
/// sheet ([`CanvasView::lift_tools`]).
fn style_sheet(app: &mut Tern, key: u64, on: bool) {
	if !on {
		if app.canvases.styling == Some(key) {
			phone_sheet::close(app);
		}
		return;
	}
	if !super::phone::on(app) {
		return;
	}
	let sub = view_cloned(app, key)
		.map(|v| v.selection_name())
		.unwrap_or_default();
	// The dock escapes the pane while this sheet is open. Give it its own
	// phone skin without changing the renderer's host when it returns.
	let layer = app.ui.create(Tag::Div);
	let spec = Spec::new(tr!("blocks.canvas.style"))
		.skins(&[PHONE])
		.sub(sub)
		.dismiss(Dismiss::Done)
		.at(Detent::Medium)
		.class("cb-style")
		.on_close(move |app: &mut Tern| {
			if let Some(v) = view_cloned(app, key) {
				v.unmount_style();
			}
			if app.canvases.styling == Some(key) {
				app.canvases.styling = None;
			}
			let Tern { stage, ui, .. } = app;
			if let Some(view) = stage.registered::<CanvasBlockView>(key) {
				view.view.lift_tools(ui, None);
			}
			ui.remove(layer);
		});
	phone_sheet::open(app, spec, move |app, parts| {
		if let Some(v) = view_cloned(app, key) {
			v.mount_style(&mut app.ui, parts.page);
		}
		let ui = &mut app.ui;
		ui.append(ui.body(), layer);
		ui!(patch ui, layer => <div style="display:contents"/>);
		ui.attach_component_sheets(layer, "tn-canvas-tools", &[PHONE]);
		if let Some(view) = app.stage.registered::<CanvasBlockView>(key) {
			view.view.lift_tools(ui, Some(layer));
		}
		app.canvases.styling = Some(key);
	});
}

/// The looks the phone's "…" sheet offers: value, look, label.
fn looks() -> [(&'static str, Look, std::borrow::Cow<'static, str>); 3] {
	[
		("clean", Look::Clean, tr!("blocks.canvas.clean")),
		("mono", Look::Mono, tr!("blocks.canvas.mono")),
		("sketch", Look::Sketch, tr!("blocks.canvas.sketch")),
	]
}

/// The papers the phone's "…" sheet offers: value, paper, label.
fn papers() -> [(&'static str, Paper, std::borrow::Cow<'static, str>); 4] {
	[
		("dots", Paper::Dots, tr!("blocks.canvas.dots")),
		("grid", Paper::Grid, tr!("blocks.canvas.grid")),
		("lines", Paper::Lines, tr!("blocks.canvas.lines")),
		("none", Paper::None, tr!("blocks.canvas.blank")),
	]
}

/// The phone's "…" sheet for canvas block `key` (the desktop popover's
/// choices as 44 px rows and segments, no shortcuts): the tools the dock
/// leaves out, Look and Paper, Keep tool after drawing, then export and
/// copy as a picture. A tool, export or copy closes it; Look, Paper and
/// the switch apply in place.
fn more_sheet(app: &mut Tern, key: u64, facts: MoreFacts) {
	let spec = Spec::new(tr!("blocks.canvas.canvas"))
		.skins(&[PHONE])
		.class("cb-more")
		.at(Detent::Medium);
	phone_sheet::open(app, spec, move |app, parts| {
		let ui = &mut app.ui;
		if !facts.tools.is_empty() || facts.image {
			let group = phone_sheet::group(ui, parts.page, &tr!("blocks.canvas.tools"));
			for (tool, icon, label) in facts.tools {
				let row = Row::new(label)
					.icon(Icon::from(icon))
					.on_click(move |doc| {
						super::defer(doc, move |app| {
							phone_sheet::close(app);
							view_run(app, key, Command::Tool(tool));
						});
					})
					.mount(ui, group);
				if tool == facts.tool {
					ui.add_class(row, "on");
					ui.set_attr(row, "aria-current", "true");
				}
			}
			if facts.image {
				Row::new(tr!("blocks.canvas.insert_image"))
					.icon(Icon::Image)
					.on_click(move |doc| {
						super::defer(doc, move |app| {
							phone_sheet::close(app);
							view_run(app, key, Command::InsertImage);
						});
					})
					.mount(ui, group);
			}
		}
		let group = phone_sheet::group(ui, parts.page, &tr!("blocks.canvas.page"));
		let look_options = looks();
		let look = look_options
			.iter()
			.find(|l| l.1 == facts.look)
			.map_or("clean", |l| l.0);
		segment(
			ui,
			group,
			&tr!("blocks.canvas.look"),
			&look_options.map(|l| (l.0, l.2)),
			look,
			move |app, v| {
				if let Some(&(_, look, _)) = looks().iter().find(|l| l.0 == v) {
					view_run(app, key, Command::Look(look));
				}
			},
		);
		let paper_options = papers();
		let paper = paper_options
			.iter()
			.find(|p| p.1 == facts.paper)
			.map_or("dots", |p| p.0);
		segment(
			ui,
			group,
			&tr!("blocks.canvas.paper"),
			&paper_options.map(|p| (p.0, p.2)),
			paper,
			move |app, v| {
				if let Some(&(_, paper, _)) = papers().iter().find(|p| p.0 == v) {
					view_run(app, key, Command::Paper(paper));
				}
			},
		);
		Row::new(tr!("blocks.canvas.keep_tool_after_drawing"))
			.icon(Icon::Lock)
			.switch(facts.locked, move |doc, _| {
				super::defer(doc, move |app| {
					view_run(app, key, Command::ToggleToolLock);
				});
			})
			.mount(ui, group);
		let group = phone_sheet::group(ui, parts.page, &tr!("blocks.canvas.share"));
		for (label, what) in [
			(tr!("blocks.canvas.export_as_png"), Export::Png),
			(tr!("blocks.canvas.export_as_svg"), Export::Svg),
			(tr!("blocks.canvas.export_canvas_file"), Export::Canvas),
		] {
			Row::new(label)
				.icon(Icon::Download)
				.on_click(move |doc| {
					super::defer(doc, move |app| {
						phone_sheet::close(app);
						export_dialog(app, key, what);
					});
				})
				.mount(ui, group);
		}
		for (label, format) in [
			(tr!("blocks.canvas.copy_as_png"), ImageFormat::Png),
			(tr!("blocks.canvas.copy_as_svg"), ImageFormat::Svg),
		] {
			Row::new(label)
				.icon(Icon::Copy)
				.on_click(move |doc| {
					super::defer(doc, move |app| {
						phone_sheet::close(app);
						match format {
							ImageFormat::Png => copy_png(app, key),
							ImageFormat::Svg => copy_svg(app, key),
						}
					});
				})
				.mount(ui, group);
		}
	});
}

/// A segmented control in a sheet row labelled `label` (`.cb-seg`, 44 px):
/// `options` (value, label), `value` selected; `f` runs with the new value
/// and a tick.
fn segment(
	ui: &mut Document,
	group: NodeId,
	label: &str,
	options: &[(&'static str, std::borrow::Cow<'static, str>)],
	value: &'static str,
	f: impl Fn(&mut Tern, &str) + 'static,
) {
	let row = phone_sheet::control_row(ui, group, label, None);
	let mut seg = Segmented::<()>::default();
	for (v, l) in options {
		seg = seg.option(*v, l.as_ref());
	}
	let seg = seg.value(value);
	let root = ui.mount_component::<Segmented<()>>(row, seg);
	ui.add_class(root, "mode-seg");
	ui.add_class(root, "cb-seg");
	ui.set_attr(root, "aria-label", label.to_owned());
	let f = std::rc::Rc::new(f);
	ui.on_action::<SegmentedAction>(root, move |doc, action| {
		let SegmentedAction::Select(v) = action;
		let v = v.clone();
		let f = std::rc::Rc::clone(&f);
		super::defer(doc, move |app| {
			touch::haptic(app, Haptic::Selection);
			f(app, &v);
		});
		true
	});
}

/// The editor's id seed for block `id`: random in a window, the block's
/// id in headless runs (which repeat).
pub const fn seed(app: &Tern, id: u64) -> u64 {
	if app.session.ephemeral() {
		id
	} else {
		app.canvases.salt ^ id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
	}
}

/// Mounts canvas block `id`'s view into its pane `body`; the canvas opens
/// on the next sync. Where the view last looked comes back.
fn mount(
	ui: &mut Document,
	body: NodeId,
	id: u64,
	block: &CanvasBlock,
	seed: u64,
) -> CanvasBlockView {
	let root = ui.mount_component::<CanvasPane>(body, (id, block, seed));
	let pane = ui
		.component_state::<CanvasPane>(root)
		.expect("mounted canvas pane");
	CanvasBlockView {
		id,
		view: pane.view.clone(),
		host: hosts::host_of(id),
		canvas: block.canvas.clone(),
		doc: None,
		phase: Phase::Loading,
		saving: false,
		outbox: Vec::new(),
	}
}

/// The focused pane, when it is a canvas block.
pub fn focused(app: &Tern) -> Option<u64> {
	app.session
		.focused()
		.filter(|p| p.canvas().is_some())
		.map(|p| p.id)
}

/// The canvas holding the keys outside its text editor: the image
/// annotator's while it shows (over every block), else the focused canvas
/// block's (once it shows).
fn keys_in(app: &Tern) -> Option<u64> {
	if annotate::is_open(app) {
		return annotate::holds_keys(app).then_some(annotate::KEY);
	}
	let id = focused(app)?;
	let view = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)?;
	let f = app.ui.focused()?;
	(view.phase == Phase::Ready
		&& view.holds_focus(&app.ui)
		&& app.ui.closest(f, "input,textarea").is_none())
	.then_some(id)
}

/// Links every attached host's canvases through its daemon connection
/// (again when another connection replaced it), and this machine's to
/// this process's hub once it settled without a daemon, as file blocks'
/// hubs link (`file::link_hosts`).
fn link_hosts(app: &mut Tern) {
	let Tern { session, canvases, .. } = app;
	let links = session.file_links();
	for (host, daemon) in &links {
		let linked = canvases.linked.iter().find(|(h, _)| h == host);
		if linked.is_some_and(|(_, c)| c.as_ref().is_none_or(|c| c.same(daemon))) {
			continue;
		}
		canvases.client.connect(*host, daemon);
		canvases.linked.retain(|(h, _)| h != host);
		canvases.linked.push((*host, Some(daemon.clone())));
	}
	#[cfg(native)]
	if !canvases.local && !canvases.client.is_linked(hosts::LOCAL) && session.files_in_process() {
		canvases.local = true;
		if let Some(hub) = crate::canvas::hub::local(session.is_ephemeral()) {
			canvases.client.in_process(hosts::LOCAL, &hub);
			canvases.linked.push((hosts::LOCAL, None));
		}
	}
	let alive: Vec<HostId> = links.iter().map(|(h, _)| *h).collect();
	let Canvases { client, linked, local, .. } = canvases;
	linked.retain(|(h, _)| {
		let keep = alive.contains(h) || (*h == hosts::LOCAL && *local);
		if !keep {
			client.disconnect(*h);
		}
		keep
	});
}

/// Opens each block's canvas (again when another window pointed the block
/// at another one) and closes the documents no block shows.
fn bind(app: &mut Tern) {
	let Tern { session, stage, canvases, ui, .. } = app;
	let Canvases { client, open, .. } = canvases;
	open.retain(|&(block, doc)| {
		let shown = stage
			.registered::<crate::view::canvas::CanvasBlockView>(block)
			.is_some_and(|v| v.doc == Some(doc));
		if !shown {
			client.close(doc);
		}
		shown
	});
	for view in stage.registered_views_mut::<crate::view::canvas::CanvasBlockView>() {
		let name = session
			.pane(view.id)
			.and_then(Pane::canvas)
			.map(|b| b.canvas.as_str());
		if let Some(name) = name
			&& name != view.canvas
		{
			if let Some(doc) = view.doc.take() {
				client.close(doc);
				open.retain(|&(_, d)| d != doc);
			}
			view.canvas = name.to_owned();
			view.set_phase(ui, Phase::Loading);
		}
		if view.doc.is_none() {
			let doc = client.open(view.host, &view.canvas);
			view.doc = Some(doc);
			open.push((view.id, doc));
			for change in std::mem::take(&mut view.outbox) {
				client.push(doc, &change);
			}
		}
	}
}

/// The canvas block's stage registration: its views sync together, and the
/// documents of closed ones close on the sync after.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.canvas().is_some(),
	prepare: Some(|app, id| Box::new(seed(app, id)) as Box<dyn std::any::Any>),
	mount:   |mut cx| {
		cx.chrome(Icon::Sketch, "canvas");
		let seed: u64 = cx.prepared();
		let block = cx.pane.canvas().expect("a canvas block");
		Box::new(mount(cx.ui, cx.slots.body, cx.pane.id, block, seed))
	},
	sync:    None,
	detach:  Some(|app, id| {
		if app.canvases.styling == Some(id) {
			phone_sheet::close(app);
		}
	}),
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, CanvasBlockView::holds_focus, CanvasBlockView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

/// Links hosts and binds documents, including closing the last one after
/// its pane leaves the stage.
pub(in crate::view) fn sync_provider(app: &mut Tern) {
	if app.canvases.open.is_empty()
		&& app
			.stage
			.registered_views::<CanvasBlockView>()
			.next()
			.is_none()
	{
		return;
	}
	let _span = tracing::trace_span!("canvas_sync").entered();
	link_hosts(app);
	bind(app);
}

/// Opens block `id`'s canvas afresh after it failed.
fn retry(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::canvas::CanvasBlockView>(id)
	{
		view.doc = None;
		view.set_phase(&mut app.ui, Phase::Loading);
	}
	app.render();
}

/// The block showing document `doc`.
fn block_of(app: &Tern, doc: u64) -> Option<u64> {
	app.canvases
		.open
		.iter()
		.find(|&&(_, d)| d == doc)
		.map(|&(block, _)| block)
}

/// Applies what the hubs said: snapshots, other windows' edits, failures.
fn poll(app: &mut Tern) {
	let events: Vec<client::CanvasEvent> = app.canvases.client.poll().collect();
	if events.is_empty() {
		return;
	}
	let mut render = false;
	for event in events {
		render |= apply(app, event);
	}
	if render {
		app.render();
	}
}

/// Applies one hub event; whether the blocks need a render.
fn apply(app: &mut Tern, event: client::CanvasEvent) -> bool {
	use client::CanvasEvent as E;
	match event {
		E::Snapshot { doc, snapshot, replay, first, .. } => {
			let Some(id) = block_of(app, doc) else {
				return false;
			};
			if let Some(v) = view_cloned(app, id) {
				v.reset(&mut app.ui, snapshot);
				for change in &replay {
					v.receive(&mut app.ui, change);
				}
			}
			if first && let Some(at) = app.canvases.imports.iter().position(|(b, _)| *b == id) {
				let (_, snapshot) = app.canvases.imports.remove(at);
				land(app, id, doc, snapshot);
			}
			set_phase(app, id, Phase::Ready)
		},
		E::Changed { doc, change, replay, .. } => {
			if let Some(id) = block_of(app, doc)
				&& let Some(v) = view_cloned(app, id)
			{
				v.receive(&mut app.ui, &change);
				for change in &replay {
					v.receive(&mut app.ui, change);
				}
			}
			false
		},
		E::Acked { .. } => false,
		E::Refused { doc, number, error, notify } => {
			tracing::warn!(doc, number, %error, "canvas change refused; resyncing");
			if notify
				&& matches!(error, crate::canvas::wire::Error::Malformed(_))
				&& let Some(id) = block_of(app, doc)
			{
				needs_newer_daemon(app, id);
			}
			false
		},
		E::Failed { doc, error } => {
			let Some(id) = block_of(app, doc) else {
				return false;
			};
			tracing::warn!(doc, %error, "canvas cannot show");
			app.canvases.open.retain(|&(_, d)| d != doc);
			set_phase(app, id, Phase::Failed(error.to_string()))
		},
	}
}

/// Tells the user block `id`'s change is gone: its host's hub could not
/// read it, its session daemon running an older Tern. On this machine
/// Restart session daemon brings it up to date, on a remote host an update
/// of its Tern.
fn needs_newer_daemon(app: &mut Tern, id: u64) {
	let Some(host) = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)
		.map(|v| v.host)
	else {
		return;
	};
	#[cfg(native)]
	if hosts::on_this_machine(host) {
		let text = &tr!("blocks.canvas.this_canvas_change_needs_a_newer_session_daemon");
		let sub = &tr!("blocks.canvas.run_restart_session_daemon");
		if super::daemon::restartable(app) {
			stencil_kit::toast_action(
				&mut app.ui,
				ToastLevel::Error,
				text,
				sub,
				&tr!("blocks.canvas.restart"),
				"",
				|doc| super::defer(doc, super::daemon::restart),
			);
		} else {
			stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, text, sub);
		}
		return;
	}
	let name = app.session.host(host).map_or_default(|h| h.name.clone());
	let old = super::hosts::too_old(&name, &tr!("blocks.canvas.keep_this_canvas_change"));
	#[cfg(desktop)]
	stencil_kit::toast_action(
		&mut app.ui,
		ToastLevel::Error,
		&old.title,
		&old.detail,
		&tr!("blocks.canvas.update"),
		"",
		move |doc| super::defer(doc, move |app| super::hosts::update::start(app, host)),
	);
	#[cfg(not(desktop))]
	stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &old.title, &old.detail);
}

/// Moves block `id` to `phase`; whether it changed.
fn set_phase(app: &mut Tern, id: u64, phase: Phase) -> bool {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::canvas::CanvasBlockView>(id)
	else {
		return false;
	};
	view.set_phase(&mut app.ui, phase)
}

/// Puts `snapshot`'s records on block `id`'s fresh canvas (document `doc`)
/// as one edit no undo takes back.
fn land(app: &mut Tern, id: u64, doc: u64, snapshot: Snapshot) {
	let ops = std::iter::once(Op::Meta(snapshot.meta))
		.chain(snapshot.assets.into_iter().map(Op::PutAsset))
		.chain(snapshot.shapes.into_iter().map(Op::Put))
		.collect();
	let change = Change { ops };
	if let Some(v) = view_cloned(app, id) {
		v.receive(&mut app.ui, &change);
	}
	app.canvases.client.push(doc, &change);
	view_run(app, id, Command::ZoomToFit);
}

/// Block `key`'s edits go to its host (or wait for its document).
fn push(app: &mut Tern, key: u64, changes: Vec<Change>) {
	let Tern { stage, canvases, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::canvas::CanvasBlockView>(key) else {
		return;
	};
	match view.doc {
		Some(doc) => {
			for change in &changes {
				if canvases.client.push(doc, change).is_none() {
					tracing::debug!(doc, "canvas edit not pushed: the canvas is gone");
				}
			}
		},
		None => view.outbox.extend(changes),
	}
}

/// Arms a save after canvas input or whenever an app frame sees a new camera.
/// A flight may not have displaced its camera until the first paint.
pub fn tick(app: &mut Tern) {
	let Tern { stage, session, ui, .. } = app;
	for view in stage.registered_views_mut::<crate::view::canvas::CanvasBlockView>() {
		if view.saving {
			continue;
		}
		let editor = view.view.editor();
		let saved = session
			.pane(view.id)
			.and_then(Pane::canvas)
			.and_then(|b| b.camera);
		if editor.moving() || moved(saved, editor.camera()) {
			view.saving = true;
			let root = view.view.root();
			ui.after_for(root, CAMERA_MS, move |doc| {
				doc.emit(root, CanvasAction::SaveCamera);
			});
		}
	}
}

/// Whether `camera` differs from where the session says the view looks
/// (the canvas's origin at 100% when it says nothing).
fn moved(saved: Option<model::Camera>, camera: Camera) -> bool {
	saved.unwrap_or_default() != stored(camera)
}

/// `camera` as the session keeps it.
const fn stored(camera: Camera) -> model::Camera {
	model::Camera { x: camera.origin.x, y: camera.origin.y, zoom: camera.zoom }
}

/// Saves where block `id`'s view looks, unless it still moves.
fn save_camera(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::canvas::CanvasBlockView>(id)
	else {
		return;
	};
	let (camera, moving) = {
		let editor = view.view.editor();
		(editor.camera(), editor.moving())
	};
	if moving {
		let root = view.view.root();
		app.ui.after_for(root, CAMERA_MS, move |doc| {
			doc.emit(root, CanvasAction::SaveCamera);
		});
		return;
	}
	view.saving = false;
	// The structure keeps it (an unchanged one publishes nothing).
	app.session.set_canvas_camera(id, stored(camera));
	app.session.publish();
}

/// Whether `chord`'s keys run it now.
///
/// In the focused canvas block while its canvas holds the keys outside its
/// text editor. Undo and redo apply only when there is something to undo
/// or redo, and copy and cut with a selection, so the keys they share
/// reach what comes after them otherwise.
pub fn applies(app: &Tern, chord: CanvasChord) -> bool {
	let Some(view) = keys_in(app).and_then(|id| {
		app.stage
			.registered::<crate::view::canvas::CanvasBlockView>(id)
	}) else {
		return false;
	};
	let editor = view.view.editor();
	if editor.editing().is_some() {
		return false;
	}
	match chord {
		CanvasChord::Run(c @ (Command::Undo | Command::Redo)) => editor.can(c),
		CanvasChord::Copy | CanvasChord::Cut => !editor.selection().is_empty(),
		_ => true,
	}
}

/// Runs `chord` in the focused canvas block (keys, the palette).
pub fn run_chord(app: &mut Tern, chord: CanvasChord) {
	let Some(id) = focused(app) else {
		return;
	};
	let _span = tracing::debug_span!("canvas_chord", id, chord = chord.id()).entered();
	match chord {
		CanvasChord::Run(command) => {
			view_run(app, id, command);
		},
		CanvasChord::Copy => {
			copy(app, id);
		},
		CanvasChord::Cut => {
			cut(app, id);
		},
		CanvasChord::Paste => ask_paste(app, id, false),
		CanvasChord::PasteInPlace => ask_paste(app, id, true),
		CanvasChord::CopyAsPng => copy_png(app, id),
	}
}

/// The chords the palette lists while a canvas block has focus.
pub fn palette_chords(app: &Tern) -> Vec<CanvasChord> {
	let ready = focused(app)
		.and_then(|id| {
			app.stage
				.registered::<crate::view::canvas::CanvasBlockView>(id)
		})
		.is_some_and(|v| v.phase == Phase::Ready);
	if ready {
		CanvasChord::all()
	} else {
		Vec::new()
	}
}

/// Canvas block `id`'s editor once its canvas shows; why not otherwise
/// (no canvas block, still opening, failed).
pub fn editor(app: &Tern, id: u64) -> Result<Ref<'_, Editor>, String> {
	let view = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)
		.ok_or_else(|| tr!("blocks.canvas.block_id_is_no_canvas_block", id = id))?;
	match &view.phase {
		Phase::Ready => Ok(view.view.editor()),
		Phase::Loading => Err(tr!("blocks.canvas.canvas_block_id_is_still_opening", id = id)),
		Phase::Failed(reason) => Err(tr!(
			"blocks.canvas.canvas_block_id_can_t_open_reason",
			id = id,
			reason = stencil_i18n::Arg::display(&reason)
		)),
	}
}

/// The selection (empty: nothing selected) of canvas `id`.
fn selection(app: &Tern, id: u64) -> Vec<stencil_canvas::model::Id> {
	view_of(&app.stage, &app.annotator, id).map_or_default(|v| v.editor().selection().to_vec())
}

/// Page area `area` of block `id` in the window's theme, at `scale` px per
/// page unit (the shapes on the page's color), drawn and handed to `then`
/// as PNG bytes.
///
/// # Errors
/// When block `id` is no canvas block.
pub fn shot(
	app: &mut Tern,
	id: u64,
	area: DRect,
	scale: f32,
	then: impl FnOnce(&mut Tern, Result<Vec<u8>, String>) + 'static,
) -> Result<(), String> {
	let dark = app.theme == Theme::Dark;
	let picture = {
		let Tern { stage, ui, .. } = app;
		let editor = stage
			.registered::<crate::view::canvas::CanvasBlockView>(id)
			.ok_or_else(|| tr!("blocks.canvas.block_id_is_no_canvas_block", id = id))?
			.view
			.editor();
		let options = export::Options { frame: Some(area), ..export::Options::default() };
		export::picture(editor.doc(), None, dark, &options, &mut ui.fonts, scale)
			.map_err(|e| e.to_string())?
	};
	let size = picture.size;
	// The agent still needs its answer if the source pane closes before paint.
	app.ui
		.picture_for(app.stage.root(), picture, move |doc, pixels| {
			let png = export::png(size, pixels).map_err(|e| e.to_string());
			super::defer(doc, move |app| then(app, png));
		});
	Ok(())
}

/// Shapes `ids` of canvas `id` as a picture to draw in the window's theme,
/// or the whole canvas when `ids` is `None`.
fn picture(app: &mut Tern, id: u64, ids: Option<&[stencil_canvas::model::Id]>) -> Option<Picture> {
	let dark = app.theme == Theme::Dark;
	let Tern { stage, annotator, ui, .. } = app;
	let editor = view_of(stage, annotator, id)?.editor();
	let options = export::Options::default();
	export::picture(editor.doc(), ids, dark, &options, &mut ui.fonts, export::SCALE)
		.inspect_err(|error| tracing::debug!(%error, "canvas not drawn as a picture"))
		.ok()
}

/// Says the canvas made no picture to copy.
fn nothing_to_copy(app: &mut Tern) {
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Info,
		&tr!("blocks.canvas.nothing_to_copy"),
		&tr!("blocks.canvas.the_canvas_is_empty"),
	);
}

/// Puts `clip` on the pasteboard in one write: the canvas's own flavor, its
/// text and a picture (`picture`, else drawn from the clip's shapes while
/// they exist; [`pictures::copy`]): natively once the picture is drawn
/// (without it when it does not draw), in the browser at once, inside the
/// copy's gesture. The web's Clipboard API carries no custom flavor, so
/// there the clip also rides in the HTML flavor ([`Clip::html`]).
fn put_clip(app: &mut Tern, id: u64, clip: Clip, picture: Option<Picture>) {
	let picture = picture.or_else(|| self::picture(app, id, Some(&clip.ids)));
	let html = cfg!(wasm).then(|| clip.html());
	let data = ClipboardData {
		text: clip.text,
		html,
		custom: vec![(CLIP_TYPE.to_owned(), clip.data)],
		..ClipboardData::default()
	};
	let Some(picture) = picture else {
		app.system.set_clipboard(data);
		return;
	};
	#[cfg(native)]
	let plain = data.clone();
	let scale = f64::from(export::SCALE);
	pictures::copy(&mut app.ui, app.stage.root(), picture, scale, data, move |doc, data| {
		super::defer(doc, move |app| {
			#[cfg(native)]
			let data = data.or(Some(plain));
			if let Some(data) = data {
				app.system.set_clipboard(data);
			}
		});
	});
}

/// Copies canvas `id`'s selection; false when it doesn't hold the keys
/// ([`keys_in`]: its text editor has them, another canvas does, or it is
/// no canvas) or has nothing selected.
pub fn copy(app: &mut Tern, id: u64) -> bool {
	if keys_in(app) != Some(id) {
		return false;
	}
	let Some(clip) = view_cloned(app, id).and_then(|v| v.copy()) else {
		return false;
	};
	put_clip(app, id, clip, None);
	true
}

/// Cuts canvas `id`'s selection's unlocked shapes (their picture rendered
/// first); whether there were any.
fn cut(app: &mut Tern, id: u64) -> bool {
	let ids = view_of(&app.stage, &app.annotator, id).map_or_default(|v| {
		let editor = v.editor();
		let doc = editor.doc();
		editor
			.selection()
			.iter()
			.copied()
			.filter(|&s| doc.shape(s).is_some_and(|s| !s.locked))
			.collect::<Vec<_>>()
	});
	if ids.is_empty() {
		return false;
	}
	let picture = picture(app, id, Some(&ids));
	let Some(clip) = view_cloned(app, id).and_then(|v| v.cut(&mut app.ui)) else {
		return false;
	};
	put_clip(app, id, clip, picture);
	true
}

/// Edit › Copy (`cut`: Cut) while a canvas holds the keys; whether one
/// did.
pub fn edit_command(app: &mut Tern, cut_it: bool) -> bool {
	let Some(id) = keys_in(app) else {
		return false;
	};
	if cut_it { cut(app, id) } else { copy(app, id) }
}

/// Whether a paste waiting for the clipboard goes to a canvas: the object
/// menu's, or ⌘V while a canvas holds the keys.
pub fn takes_paste(app: &Tern) -> bool {
	app.canvases.paste_at.is_some() || keys_in(app).is_some()
}

/// Asks the window for the clipboard to paste into block `id`, in place
/// (where the shapes were copied) or where the editor puts it.
pub const fn ask_paste(app: &mut Tern, id: u64, in_place: bool) {
	app.canvases.paste_at = Some((id, None, in_place));
	app.input.paste = Some(super::Paste::Pane);
}

/// Pastes `clipboard` into the canvas [`takes_paste`] names.
///
/// In the order [`stencil_canvas::view::read`] gives every host: the canvas's
/// own shapes (its copies carry a picture too, which must not win), Apple
/// Freeform's, tldraw's, image files, an image, else text. Whether anything
/// landed.
pub fn paste(app: &mut Tern, clipboard: &dyn Clipboard) -> bool {
	let Some((id, at, in_place)) = app
		.canvases
		.paste_at
		.take()
		.or_else(|| keys_in(app).map(|id| (id, None, false)))
	else {
		return false;
	};
	view_cloned(app, id).is_some_and(|v| v.paste_board(&mut app.ui, clipboard, at, in_place))
}

/// The object menu `entries` of block `key` as the house popover's rows.
/// The web client saves no files, so it leaves Export As out.
fn object_menu(key: u64, mut entries: Vec<MenuData<MenuCommand>>) -> Vec<MenuItem> {
	fn prepare(entries: &mut Vec<MenuData<MenuCommand>>) {
		let exports = |e: &MenuData<MenuCommand>| matches!(e.command, Some(MenuCommand::ExportAs(_)));
		entries.retain(|entry| !cfg!(wasm) || !(exports(entry) || entry.submenu.iter().any(exports)));
		for entry in entries {
			if let Some(command) = entry.command {
				entry.keys = Some(shortcut(command));
			}
			prepare(&mut entry.submenu);
		}
	}
	prepare(&mut entries);
	stencil_kit::menu_items(entries, move |doc, command| {
		super::defer(doc, move |app| menu_command(app, key, command));
	})
}

/// The keys the object menu shows for `command`: the first the keymap runs
/// its chord by, if any.
fn shortcut(command: MenuCommand) -> String {
	let chord = match command {
		MenuCommand::Cut => CanvasChord::Cut,
		MenuCommand::Copy => CanvasChord::Copy,
		MenuCommand::Paste => CanvasChord::Paste,
		MenuCommand::CopyAs(ImageFormat::Png) => CanvasChord::CopyAsPng,
		MenuCommand::CopyAs(ImageFormat::Svg) | MenuCommand::ExportAs(_) => return String::new(),
		MenuCommand::Run(c) => CanvasChord::Run(c),
	};
	super::keymap::shown_label(&super::keymap::Action::Canvas(chord))
}

/// Runs object menu command `command` on block `key`.
fn menu_command(app: &mut Tern, key: u64, command: MenuCommand) {
	match command {
		// The picture renders before the shapes go.
		MenuCommand::Cut => {
			cut(app, key);
		},
		MenuCommand::Copy => {
			if let Some(clip) = view_cloned(app, key).and_then(|v| v.copy()) {
				put_clip(app, key, clip, None);
			}
		},
		command => {
			if let Some(v) = view_cloned(app, key) {
				v.menu_command(&mut app.ui, command);
			}
		},
	}
}

/// Asks for an image to insert into block `id` at page point `at`.
fn pick_image(app: &mut Tern, id: u64, at: DVec2) {
	app.system
		.open_dialog_then(image_dialog(), move |app: &mut Tern, result| {
			answer(app, Ask::Image(id, at), &result);
		});
}

/// The dialog asking which images to insert: several, of the types Tern shows.
pub(in crate::view) fn image_dialog() -> OpenDialog {
	OpenDialog {
		title: Some(tr!("blocks.canvas.insert_image_2").into_owned()),
		button: Some(tr!("blocks.canvas.insert").into_owned()),
		multiple: true,
		filters: vec![FileFilter {
			name:       tr!("blocks.canvas.images").into_owned(),
			extensions: stencil_image::Format::all_extensions()
				.chain(["svg"])
				.map(String::from)
				.collect(),
		}],
		..OpenDialog::default()
	}
}

/// New canvas block: an empty canvas beside the focused block, on the
/// current host.
pub fn open(app: &mut Tern) {
	tracing::debug!("canvas block opening");
	if app.session.new_canvas(Where::Beside).is_some() {
		app.render();
	}
}

/// Open canvas file…: asks which `.stx` file.
pub fn open_dialog(app: &mut Tern) {
	let dialog = OpenDialog {
		title: Some(tr!("blocks.canvas.open_canvas_file").into_owned()),
		button: Some(tr!("blocks.canvas.open").into_owned()),
		filters: vec![
			FileFilter {
				name:       tr!("blocks.canvas.canvas_files_stx").into_owned(),
				extensions: vec![String::from(export::EXTENSION), String::from("stencil")],
			},
			FileFilter {
				name:       tr!("blocks.canvas.all_files").into_owned(),
				extensions: vec![String::from("*")],
			},
		],
		..OpenDialog::default()
	};
	app.system
		.open_dialog_then(dialog, |app: &mut Tern, result| answer(app, Ask::Open, &result));
}

/// Opens canvas file `bytes` (named `name`) in a new canvas block beside
/// the focused one; a file that is no canvas says why.
pub fn import(app: &mut Tern, name: &str, bytes: &[u8]) {
	let mut ids = Ids::new(app.canvases.salt ^ app.ui.now.to_bits());
	let snapshot = match export::open(bytes, &mut ids) {
		Ok(snapshot) => snapshot,
		Err(error) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("blocks.canvas.couldn_t_open_name", name = stencil_i18n::Arg::display(&name)),
				&error.to_string(),
			);
			return;
		},
	};
	if let Some(id) = app.session.new_canvas(Where::Beside) {
		app.canvases.imports.push((id, snapshot));
		app.render();
	}
}

/// The native dialog asked for `ask` answered `result`.
fn answer(app: &mut Tern, ask: Ask, result: &DialogResult) {
	match (ask, result) {
		(Ask::Open, DialogResult::Open { files, blobs }) => {
			#[cfg(native)]
			for path in files {
				let name = path
					.file_name()
					.map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
				match std::fs::read(path) {
					Ok(bytes) => import(app, &name, &bytes),
					Err(error) => stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Error,
						&tr!(
							"blocks.canvas.couldn_t_open_name",
							name = stencil_i18n::Arg::display(&name)
						),
						&error.to_string(),
					),
				}
			}
			#[cfg(wasm)]
			let _ = files;
			for blob in blobs {
				import(app, &blob.name, &blob.bytes);
			}
		},
		(Ask::Image(block, at), DialogResult::Open { files, blobs }) => {
			#[cfg(native)]
			let read = files.iter().filter_map(|p| std::fs::read(p).ok());
			#[cfg(wasm)]
			let read = {
				let _ = files;
				std::iter::empty()
			};
			let bytes = read.chain(blobs.iter().map(|b| b.bytes.to_vec())).collect();
			if let Some(v) = view_cloned(app, block) {
				v.paste_images(&mut app.ui, bytes, Some(at));
			}
		},
		#[cfg(native)]
		(Ask::Export(block, what), DialogResult::Save(Some(path))) => {
			write_export(app, block, what, path);
		},
		_ => {},
	}
}

/// Asks where to export block `id` as `what`.
#[cfg(native)]
fn export_dialog(app: &mut Tern, id: u64, what: Export) {
	let (title, button, ext, kind) = match what {
		Export::Png => (
			tr!("blocks.canvas.export_as_png_2").into_owned(),
			tr!("blocks.canvas.export").into_owned(),
			"png",
			tr!("blocks.canvas.png_image").into_owned(),
		),
		Export::Svg => (
			tr!("blocks.canvas.export_as_svg_2").into_owned(),
			tr!("blocks.canvas.export").into_owned(),
			"svg",
			tr!("blocks.canvas.svg_image").into_owned(),
		),
		Export::Canvas => (
			tr!("blocks.canvas.save_as_canvas_file_2").into_owned(),
			tr!("blocks.canvas.save").into_owned(),
			export::EXTENSION,
			tr!("blocks.canvas.canvas_file").into_owned(),
		),
	};
	let dialog = stencil_window::system::SaveDialog {
		title:       Some(title),
		message:     None,
		button:      Some(button),
		directory:   Some(crate::session::home_dir()),
		name:        Some(format!("{}.{ext}", model::TITLE)),
		filters:     vec![FileFilter {
			name:       tr!(
				"blocks.canvas.kind_ext",
				kind = stencil_i18n::Arg::display(&kind),
				ext = stencil_i18n::Arg::display(&ext)
			),
			extensions: vec![String::from(ext)],
		}],
		show_hidden: false,
	};
	app.system
		.save_dialog_then(dialog, move |app: &mut Tern, result| {
			answer(app, Ask::Export(id, what), &result);
		});
}

/// The web client saves no files: nothing to ask.
#[cfg(wasm)]
const fn export_dialog(_: &mut Tern, _: u64, _: Export) {}

/// What an export writes: bytes, or a picture to draw first (PNG).
#[cfg(native)]
enum Exported {
	/// The file's bytes.
	Bytes(Vec<u8>),
	/// The picture whose pixels the PNG holds.
	Picture(Picture),
}

/// Canvas `id` as `what`: the selection (else the whole canvas) for the
/// pictures, the whole canvas for the canvas file.
#[cfg(native)]
fn exported(app: &mut Tern, id: u64, what: Export) -> Result<Exported, String> {
	let dark = app.theme == Theme::Dark;
	let Tern { stage, annotator, ui, .. } = app;
	let editor = view_of(stage, annotator, id)
		.ok_or_else(|| tr!("blocks.canvas.the_canvas_closed").into_owned())?
		.editor();
	let selection = editor.selection().to_vec();
	let ids = (!selection.is_empty()).then_some(selection.as_slice());
	let options = export::Options::default();
	match what {
		Export::Png => {
			export::picture(editor.doc(), ids, dark, &options, &mut ui.fonts, export::SCALE)
				.map(Exported::Picture)
		},
		Export::Svg => export::svg(editor.doc(), ids, dark, &options, &mut ui.fonts)
			.map(|svg| Exported::Bytes(svg.into_bytes())),
		Export::Canvas => Ok(Exported::Bytes(export::file(editor.doc()))),
	}
	.map_err(|error| error.to_string())
}

/// Writes block `id` as `what` to `path` (a PNG once it is drawn); a
/// failure says why.
#[cfg(native)]
fn write_export(app: &mut Tern, id: u64, what: Export, path: &std::path::Path) {
	match exported(app, id, what) {
		Ok(Exported::Bytes(bytes)) => {
			let written = save_export(path, &bytes);
			export_written(app, path, written);
		},
		Ok(Exported::Picture(picture)) => {
			let size = picture.size;
			let path = path.to_owned();
			app.ui
				.picture_for(app.stage.root(), picture, move |doc, pixels| {
					let written = export::png(size, pixels)
						.map_err(|error| error.to_string())
						.and_then(|bytes| save_export(&path, &bytes));
					super::defer(doc, move |app| export_written(app, &path, written));
				});
		},
		Err(error) => export_written(app, path, Err(error)),
	}
}

/// Saves `bytes` to `path`.
#[cfg(native)]
fn save_export(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
	crate::files::disk::save(path, [std::borrow::Cow::Borrowed(bytes)])
		.map(|_| ())
		.map_err(|error| error.to_string())
}

/// Says why writing an export to `path` failed, when it did.
#[cfg(native)]
fn export_written(app: &mut Tern, path: &std::path::Path, written: Result<(), String>) {
	if let Err(error) = written {
		let name = path
			.file_name()
			.map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("blocks.canvas.couldn_t_write_name", name = stencil_i18n::Arg::display(&name)),
			&error,
		);
	}
}

/// Copy as PNG: canvas `id`'s selection (else the whole canvas) as a
/// picture on the pasteboard.
fn copy_png(app: &mut Tern, id: u64) {
	let selection = selection(app, id);
	let ids = (!selection.is_empty()).then_some(selection.as_slice());
	let Some(picture) = picture(app, id, ids) else {
		nothing_to_copy(app);
		return;
	};
	let scale = f64::from(export::SCALE);
	let data = ClipboardData::default();
	pictures::copy(&mut app.ui, app.stage.root(), picture, scale, data, |doc, data| {
		super::defer(doc, move |app| {
			if let Some(data) = data {
				app.system.set_clipboard(data);
			} else {
				nothing_to_copy(app);
			}
		});
	});
}

/// The pane menu's canvas rows for block `id`: Export as ▸ and Copy as ▸
/// a picture. A picture of an empty canvas is left out, and everything
/// until the canvas has loaded.
pub fn pane_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	let Some(view) = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)
	else {
		return Vec::new();
	};
	if view.phase != Phase::Ready {
		return Vec::new();
	}
	let empty = view.view.editor().doc().paint_order().is_empty();
	let mut items = Vec::new();
	#[cfg(native)]
	{
		let export = |label: std::borrow::Cow<'static, str>, what: Export| {
			MenuItem::new(label)
				.on_click(move |doc| super::defer(doc, move |app| export_dialog(app, id, what)))
		};
		let mut exports = Vec::new();
		if !empty {
			exports.push(export(tr!("blocks.canvas.png_2"), Export::Png));
			exports.push(export(tr!("blocks.canvas.svg_2"), Export::Svg));
		}
		exports.push(export(tr!("blocks.canvas.canvas_file_2"), Export::Canvas));
		items.push(MenuItem::submenu(tr!("blocks.canvas.export_as"), exports).lead(Icon::Download));
	}
	if !empty {
		items.push(
			MenuItem::submenu(tr!("blocks.canvas.copy_as"), vec![
				MenuItem::new(tr!("blocks.canvas.png"))
					.on_click(move |doc| super::defer(doc, move |app| copy_png(app, id))),
				MenuItem::new(tr!("blocks.canvas.svg"))
					.on_click(move |doc| super::defer(doc, move |app| copy_svg(app, id))),
			])
			.lead(Icon::Copy),
		);
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	items
}

/// Copy as SVG: canvas `id`'s selection (else the whole canvas) as SVG
/// markup on the pasteboard, as text (what design tools and code editors
/// paste) and as an SVG image.
fn copy_svg(app: &mut Tern, id: u64) {
	let dark = app.theme == Theme::Dark;
	let svg = {
		let Tern { stage, annotator, ui, .. } = app;
		let Some(view) = view_of(stage, annotator, id) else {
			return;
		};
		let editor = view.editor();
		let selection = editor.selection().to_vec();
		let ids = (!selection.is_empty()).then_some(selection.as_slice());
		export::svg(editor.doc(), ids, dark, &export::Options::default(), &mut ui.fonts)
	};
	let Ok(svg) = svg else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("blocks.canvas.nothing_to_copy"),
			&tr!("blocks.canvas.the_canvas_is_empty"),
		);
		return;
	};
	app.system.set_clipboard(ClipboardData {
		custom: vec![(String::from("public.svg-image"), svg.clone().into_bytes())],
		text: Some(svg),
		..ClipboardData::default()
	});
}

/// Closes canvas block `id` as a note closes; false when `id` is no canvas
/// block.
///
/// An empty canvas goes at once, one with shapes hides with an Undo toast
/// and goes for good when the Undo runs out (another block on it keeps it).
pub fn close_block(app: &mut Tern, id: u64) -> bool {
	let Some(block) = app.session.pane(id).and_then(Pane::canvas).cloned() else {
		return false;
	};
	let host = hosts::host_of(id);
	let shared = app.session.canvas_blocks(host, &block.canvas).len() > 1;
	let empty = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)
		.is_some_and(|v| v.phase == Phase::Ready && v.view.editor().doc().paint_order().is_empty());
	app.session.close_pane(id);
	app.render();
	if shared {
		return true;
	}
	if empty {
		app.canvases.client.delete(host, &block.canvas);
		return true;
	}
	let canvas = block.canvas.clone();
	app.canvases.closing.retain(|c| c.block.canvas != canvas);
	app.canvases.closing.push(Closed { host, block });
	let keys = super::keymap::label(&super::keymap::shown_caps(&super::keymap::Action::Run(
		super::commands::Command::ReopenNote,
	)));
	let undo = canvas.clone();
	stencil_kit::toast_action(
		&mut app.ui,
		ToastLevel::Info,
		&tr!("blocks.canvas.canvas_closed"),
		"",
		&tr!("blocks.canvas.undo"),
		&keys,
		move |doc| {
			let undo = undo.clone();
			super::defer(doc, move |app| reopen(app, &undo));
		},
	);
	app.ui.after_for(app.stage.root(), UNDO_MS, move |doc| {
		super::defer(doc, move |app| {
			let Some(at) = app
				.canvases
				.closing
				.iter()
				.position(|c| c.block.canvas == canvas)
			else {
				return;
			};
			let Closed { host, block } = app.canvases.closing.remove(at);
			if app.session.canvas_blocks(host, &block.canvas).is_empty() {
				app.canvases.client.delete(host, &block.canvas);
			}
		});
	});
	true
}

/// Whether a closed canvas can still come back (its Undo toast is up).
pub const fn undo_pending(app: &Tern) -> bool {
	!app.canvases.closing.is_empty()
}

/// ⌘Z while a closed canvas's Undo is up: the canvas closed last comes
/// back and the toasts go; whether one did.
pub fn reopen_last(app: &mut Tern) -> bool {
	let Some(canvas) = app.canvases.closing.last().map(|c| c.block.canvas.clone()) else {
		return false;
	};
	let body = app.ui.body();
	let toasts: Vec<NodeId> = app
		.ui
		.children(body)
		.iter()
		.copied()
		.filter(|&n| app.ui.has_class(n, "toast"))
		.collect();
	for toast in toasts {
		app.ui.remove(toast);
	}
	reopen(app, &canvas);
	true
}

/// Undo of closed canvas `canvas`: it comes back beside the focused block,
/// looking where it looked.
fn reopen(app: &mut Tern, canvas: &str) {
	let Some(at) = app
		.canvases
		.closing
		.iter()
		.position(|c| c.block.canvas == canvas)
	else {
		return;
	};
	let Closed { host, block } = app.canvases.closing.remove(at);
	if app
		.session
		.open_canvas(host, block, Where::Beside)
		.is_some()
	{
		app.render();
	}
}

/// The window closes or the app quits: canvases closed within their Undo
/// go for good, and this process's hub writes what is not on disk yet.
pub fn quit(app: &mut Tern) {
	for Closed { host, block } in std::mem::take(&mut app.canvases.closing) {
		if app.session.canvas_blocks(host, &block.canvas).is_empty() {
			app.canvases.client.delete(host, &block.canvas);
		}
	}
	#[cfg(native)]
	app.canvases.client.flush();
}

/// What one canvas block shows, for reads: the canvas, its state, how
/// many shapes, the tool, the look and the selection's size.
pub fn read(app: &Tern, id: u64) -> Value {
	let Some(view) = app
		.stage
		.registered::<crate::view::canvas::CanvasBlockView>(id)
	else {
		return json!({ "phase": "loading" });
	};
	let editor = view.view.editor();
	let state = editor.state();
	let mut value = json!({
		"canvas": view.canvas,
		"phase": view.phase.code(),
		"shapes": state["shapes"],
		"selected": editor.selection().len(),
		"tool": state["tool"],
		"look": state["look"],
		"paper": state["paper"],
	});
	if let Phase::Failed(reason) = &view.phase {
		value["error"] = json!(reason);
	}
	value
}

/// Every canvas block's view for `state.canvas_blocks[]`: the canvas, its
/// state and sync, and the editor's state (tool, selection, camera, shape
/// count, editing, history flags, look).
pub fn state(app: &Tern) -> Value {
	let blocks: Vec<Value> = app
		.stage
		.registered_views::<crate::view::canvas::CanvasBlockView>()
		.map(|v| {
			let editor = v.view.editor();
			let mut value = editor.state();
			value["id"] = json!(v.id);
			value["canvas"] = json!(v.canvas);
			value["phase"] = json!(v.phase.code());
			if let Phase::Failed(reason) = &v.phase {
				value["error"] = json!(reason);
			}
			value["synced"] = json!(v.doc.is_some_and(|d| app.canvases.client.synced(d)));
			value["focused"] = json!(v.holds_focus(&app.ui));
			value["saved_camera"] = json!(
				app.session
					.pane(v.id)
					.and_then(Pane::canvas)
					.and_then(|b| b.camera)
					.map(|c| json!({ "x": c.x, "y": c.y, "zoom": c.zoom }))
			);
			value
		})
		.collect();
	Value::Array(blocks)
}

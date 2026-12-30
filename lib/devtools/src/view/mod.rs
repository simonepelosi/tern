//! [`Front`]: the devtools window's document.
//!
//! The shell (toolbar with the picker, the device toggle, the panel tabs,
//! issue counts and settings; the panels; the Elements sidebar; the Esc
//! drawer) and the [`Hosts`] each domain's panel mounts into.
//!
//! ```text
//! ┌ .dt-bar ─ [⌖] [▭] │ Elements Console Sources … ─────── ⚠3 ✖1  ⚙ ┐
//! ├ .dt-device (device toolbar, when shown) ───────────────────────────┤
//! │ .dt-panels: one section per Tab; Elements is a split:              │
//! │   tree host │ .dt-side: Styles Computed Layout … + a host each     │
//! ├ .dt-drawer (Esc): Console Animations Rendering Changes ─────── ✕ ──┤
//! └────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! Keys: ⇧⌘C picks an element, ⇧⌘M toggles the device toolbar, ⌘] / ⌘[
//! move between panels, Esc opens and closes the drawer, ⌥⌘I closes the
//! window (Ctrl on other platforms).

use std::{
	cell::{Ref, RefCell},
	path::PathBuf,
	rc::Rc,
};

use stencil_i18n::tr;
use stencil_icons::Icon;
use stencil_kit::{
	Axis, Split, SplitAction, SplitHandle, Tab as KitTab, Tabs, TabsAction, Theme,
	popup::{
		MenuClose, MenuItemSpec, MenuSpec, PopupAction, PopupHandle, PopupPlace, close_menu,
		open_menu,
	},
};
use stencil_thread::Wake;
use stencil_ui::{
	Document, Event, EventKind, Key, NodeId, ScrollBlock, Sheet, Tag,
	placement::Side,
	sheet,
	top_layer::{Anchor, AnchorPlacement, InputTrap, LayerTier},
	ui,
};

#[cfg(feature = "sources")]
use crate::sources;
use crate::{
	a11y, animations, application, audits, console, device, elements, layers,
	link::{DrawerTab, Model, Request, Shared, SideTab, Tab, View},
	memory, perf, recorder, rendering, styles,
};

/// Every devtools stylesheet, in cascade order after kit's: the shell's,
/// then the panels'.
const SHEETS: &[Sheet] = &[
	sheet!("../../styles/devtools.css"),
	sheet!("../../styles/elements.css"),
	sheet!("../../styles/styles.css"),
	sheet!("../../styles/console.css"),
	sheet!("../../styles/sources.css"),
	sheet!("../../styles/perf.css"),
	sheet!("../../styles/application.css"),
	sheet!("../../styles/recorder.css"),
	sheet!("../../styles/animations.css"),
];

/// Something the devtools window asks of its host (applied by the window
/// driver after each event, through `Front::take_effects`). Copies go
/// through the document's own clipboard request ([`Front::copy`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
	/// Shows a file in Finder / Explorer.
	Reveal(PathBuf),
	/// Opens a URL in the default browser.
	Open(String),
}

/// The elements each panel mounts into.
#[derive(Clone, Debug)]
pub struct Hosts {
	/// One per [`Tab`] (Elements: its tree pane).
	panels:     Vec<NodeId>,
	/// One per [`SideTab`].
	side:       Vec<NodeId>,
	/// One per [`DrawerTab`].
	drawer:     Vec<NodeId>,
	/// The device toolbar strip under the toolbar.
	pub device: NodeId,
	/// The toolbar's issue counters.
	pub issues: NodeId,
}

impl Hosts {
	/// `tab`'s panel (the Elements panel's tree pane).
	pub fn panel(&self, tab: Tab) -> NodeId {
		self.panels[tab.index()]
	}

	/// The Elements sidebar's `side` pane.
	pub fn side(&self, side: SideTab) -> NodeId {
		self.side[side.index()]
	}

	/// The drawer's `tab` pane.
	pub fn drawer(&self, tab: DrawerTab) -> NodeId {
		self.drawer[tab.index()]
	}
}

/// Every domain's mounted panel.
pub struct Panels {
	/// [`elements`].
	pub elements:    elements::view::Panel,
	/// [`styles`].
	pub styles:      styles::view::Panel,
	/// [`console`].
	pub console:     console::view::Panel,
	/// [`sources`].
	#[cfg(feature = "sources")]
	pub sources:     sources::view::Panel,
	/// [`perf`].
	pub perf:        perf::view::Panel,
	/// [`memory`].
	pub memory:      memory::view::Panel,
	/// [`application`].
	pub application: application::view::Panel,
	/// [`layers`].
	pub layers:      layers::view::Panel,
	/// [`a11y`].
	pub a11y:        a11y::view::Panel,
	/// [`audits`].
	pub audits:      audits::view::Panel,
	/// [`recorder`].
	pub recorder:    recorder::view::Panel,
	/// [`animations`].
	pub animations:  animations::view::Panel,
	/// [`rendering`].
	pub rendering:   rendering::view::Panel,
	/// [`device`].
	pub device:      device::view::Panel,
}

impl Panels {
	fn mount(ui: &mut Document, hosts: &Hosts) -> Self {
		Self {
			elements: elements::view::Panel::mount(ui, hosts),
			styles: styles::view::Panel::mount(ui, hosts),
			console: console::view::Panel::mount(ui, hosts),
			#[cfg(feature = "sources")]
			sources: sources::view::Panel::mount(ui, hosts),
			perf: perf::view::Panel::mount(ui, hosts),
			memory: memory::view::Panel::mount(ui, hosts),
			application: application::view::Panel::mount(ui, hosts),
			layers: layers::view::Panel::mount(ui, hosts),
			a11y: a11y::view::Panel::mount(ui, hosts),
			audits: audits::view::Panel::mount(ui, hosts),
			recorder: recorder::view::Panel::mount(ui, hosts),
			animations: animations::view::Panel::mount(ui, hosts),
			rendering: rendering::view::Panel::mount(ui, hosts),
			device: device::view::Panel::mount(ui, hosts),
		}
	}
}

/// The shell's elements.
pub(crate) struct Shell {
	/// `#dt`.
	root:     NodeId,
	/// The picker button.
	pick:     NodeId,
	/// The device toolbar toggle.
	device:   NodeId,
	/// One tab per [`Tab`] (root of mounted `Tabs<()>`).
	tabs:     NodeId,
	/// One section per [`Tab`].
	sections: Vec<NodeId>,
	/// One tab per [`SideTab`] (root of mounted `Tabs<()>`).
	side:     NodeId,
	/// One tab per [`DrawerTab`] (root of mounted `Tabs<()>`).
	drawer:   NodeId,
	/// Elements tree │ sidebar.
	sidebar:  SplitHandle,
	/// Panels │ drawer.
	body:     SplitHandle,
	/// The settings button.
	gear:     NodeId,
	/// The More panels button.
	more:     NodeId,
	/// The view last rendered.
	shown:    Option<View>,
	/// The drawer tab Esc reopens.
	last:     DrawerTab,
}

/// Shared handle to [`FrontState`] stored on the document root so `&mut
/// Document` event, action, and timer callbacks can reach the front-end state.
#[derive(Clone)]
pub(crate) struct FrontHandle(Rc<RefCell<FrontState>>);

/// Runs `f` with the devtools document and its shared [`FrontState`].
pub(crate) fn with_front(doc: &mut Document, f: impl FnOnce(&mut Document, &mut FrontState)) {
	let Some(handle) = doc.state::<FrontHandle>(doc.root()).cloned() else {
		return;
	};
	let mut state = handle.0.borrow_mut();
	f(doc, &mut state);
}

/// Front-end state shared with [`Document`] callbacks.
pub(crate) struct FrontState {
	/// Shared with the inspected window's [`crate::Inspector`].
	pub(crate) link:          Shared,
	/// The panels.
	pub panels:               Panels,
	/// The shell.
	shell:                    Shell,
	/// Host requests not yet taken.
	effects:                  Vec<Effect>,
	/// The patch to hand to the save dialog on the next tick.
	#[cfg(feature = "sources")]
	pub(crate) patch_to_save: Option<String>,
	/// The system appearance is dark.
	system_dark:              bool,
	/// The theme setting: `None` follows the system.
	theme:                    Option<bool>,
	/// The core model version last rendered.
	seen:                     u64,
	/// The translation revision last mounted.
	locale:                   u64,
	/// The open menu: one at a time, closed by input outside it (kit
	/// [`Menu`] light dismiss).
	menu:                     Option<OpenMenu>,
}

/// The devtools window's document and front-end state.
pub struct Front {
	/// The document.
	pub ui:           Document,
	/// Shared with the inspected window's [`crate::Inspector`].
	pub(crate) link:  Shared,
	/// Front-end state shared with document callbacks.
	pub(crate) state: Rc<RefCell<FrontState>>,
	/// This window's native file dialogs.
	#[cfg(any(desktop, feature = "sources"))]
	system:           stencil_window::system::System,
}

#[cfg(any(desktop, feature = "sources"))]
impl stencil_window::system::HasSystem for Front {
	fn system(&mut self) -> &mut stencil_window::system::System {
		&mut self.system
	}
}

/// A menu [`Front`] opened.
struct OpenMenu {
	/// The mounted popup menu.
	handle: PopupHandle,
	/// The button it drops from, which toggles it; `None` for a context menu.
	anchor: Option<NodeId>,
}

/// The panels' scrolling lists, which take kit's shared scrollbar
/// ([`stencil_kit::Scrollbar::adopt`]).
const LISTS: &str = ".an-rows, .dt-app-sec, .dt-ax-tree, .dt-ax-pane, .dt-au-body, .dc-list, \
                     .dt-el-tree, .dt-lay, .dt-ls, .dt-props, .perf-body, .perf-scroll, \
                     .mem-body, .lyr-tree, .lyr-side, .dt-rendering, .dt-rec-list, .dt-film-code, \
                     .dt-chg-list, .dt-st-body, .dt-cp-body";

impl Front {
	/// Mounts the devtools document over `link`.
	pub(crate) fn new(link: Shared) -> Self {
		let mut ui = Document::new();
		stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST]);
		stencil_kit::add_sheets(&mut ui, &[stencil_highlight::SHEET]);
		<stencil_highlight::Highlight as stencil_ui::Plugin>::register();
		stencil_kit::add_sheets(&mut ui, SHEETS);
		let root = ui.root();
		ui.set_state(root, Rc::clone(&link));
		let (shell, hosts) = mount_shell(&mut ui);
		let panels = Panels::mount(&mut ui, &hosts);
		stencil_kit::Scrollbar::adopt(&mut ui, root, LISTS);
		// Listen on the document root so keys also work with nothing focused.
		ui.on(root, EventKind::KeyDown, |doc, ev| with_front(doc, |doc, dt| dt.key(doc, ev)));
		let state = Rc::new(RefCell::new(FrontState {
			link: Rc::clone(&link),
			panels,
			shell,
			effects: Vec::new(),
			#[cfg(feature = "sources")]
			patch_to_save: None,
			system_dark: false,
			theme: None,
			seen: u64::MAX,
			locale: stencil_i18n::revision(),
			menu: None,
		}));
		ui.set_state(root, FrontHandle(Rc::clone(&state)));
		let mut dt = Self {
			ui,
			link,
			state,
			#[cfg(any(desktop, feature = "sources"))]
			system: stencil_window::system::System::default(),
		};
		dt.refresh();
		dt
	}

	/// The window title: `DevTools — <inspected window>`.
	pub fn title(&self) -> String {
		tr!("shell.title", title = self.link.borrow().model.title.as_str())
	}

	/// Sets how the agent wakes this window.
	pub fn set_waker(&mut self, wake: Wake) {
		let mut link = self.link.borrow_mut();
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		if let Some(peer) = &link.peer {
			peer.waker(wake.clone());
		}
		link.wake_front = wake;
	}

	/// The system appearance is (now) dark or light.
	pub fn appearance(&mut self, dark: bool) {
		self.state.borrow_mut().appearance(&mut self.ui, dark);
	}

	/// Renders what the agent published since the last refresh (on every
	/// wake).
	pub fn refresh(&mut self) {
		self.state.borrow_mut().refresh(&mut self.ui);
	}

	/// Advances frame-driven front-end work to `now_ms` (the Sources
	/// editor's caret, highlighting and layout). Returns whether a frame is
	/// needed on every refresh.
	pub fn tick(&mut self, now_ms: f64) -> bool {
		#[cfg(any(desktop, feature = "sources"))]
		let mut state = self.state.borrow_mut();
		#[cfg(desktop)]
		state.panels.recorder.export_dialog(&mut self.system);
		#[cfg(feature = "sources")]
		{
			if let Some(patch) = state.patch_to_save.take() {
				sources::save_patch(&mut self.system, patch);
			}
			state.tick(&mut self.ui, now_ms)
		}
		#[cfg(not(feature = "sources"))]
		{
			let _ = now_ms;
			false
		}
	}

	/// Host requests queued since the last call.
	pub fn take_effects(&mut self) -> Vec<Effect> {
		std::mem::take(&mut self.state.borrow_mut().effects)
	}

	/// Whether the window should close (its close button, ⌥⌘I, or the
	/// inspected window going away).
	pub fn closed(&self) -> bool {
		self.link.borrow().closed
	}

	/// Closes the devtools: the inspected window detaches the agent.
	pub fn close(&mut self) {
		self.state.borrow_mut().close();
	}

	/// What the agent published.
	pub fn model(&self) -> Ref<'_, Model> {
		Ref::map(self.link.borrow(), |link| &link.model)
	}

	/// What the window shows.
	pub fn view(&self) -> View {
		self.link.borrow().view
	}

	/// Queues `request` for the agent.
	pub fn send(&mut self, request: Request) {
		self.link.borrow_mut().send(request);
	}

	/// Queues a host request.
	pub fn effect(&mut self, effect: Effect) {
		self.state.borrow_mut().effect(effect);
	}

	/// Copies `text` to the clipboard the way a text copy does: every driver
	/// takes the document's copy request after the event (a window's
	/// pasteboard, a session's headless clipboard).
	pub fn copy(&mut self, text: String) {
		self.ui.copy(text);
	}

	/// Shows panel `tab`.
	pub fn show(&mut self, tab: Tab) {
		self.state.borrow_mut().show(&mut self.ui, tab);
	}

	/// Shows the Elements panel with sidebar pane `side`.
	pub fn show_side(&mut self, side: SideTab) {
		self.state.borrow_mut().show_side(&mut self.ui, side);
	}

	/// Opens the drawer at `tab`, or closes it.
	pub fn show_drawer(&mut self, tab: Option<DrawerTab>) {
		self.state.borrow_mut().show_drawer(&mut self.ui, tab);
	}

	/// Shows or hides the device toolbar.
	pub fn show_device(&mut self, on: bool) {
		self.state.borrow_mut().show_device(&mut self.ui, on);
	}

	/// Selects `node` and shows it in the Elements panel (a console link,
	/// an audit issue, a layer).
	pub fn reveal_node(&mut self, node: NodeId) {
		self.state.borrow_mut().reveal_node(&mut self.ui, node);
	}

	/// Opens stylesheet `sheet` in the Sources panel at `line` and `column`
	/// (1-based; a Styles rule's source link).
	#[cfg(feature = "sources")]
	pub fn reveal_source(&mut self, sheet: &str, line: u32, column: u32) {
		self
			.state
			.borrow_mut()
			.reveal_source(&mut self.ui, sheet, line, column);
	}

	/// A Styles rule's or audit's source link: without the Sources panel
	/// there is nowhere to open it, so nothing happens.
	#[cfg(not(feature = "sources"))]
	pub const fn reveal_source(&mut self, _sheet: &str, _line: u32, _column: u32) {}
}

impl FrontState {
	/// The system appearance is (now) dark or light.
	pub fn appearance(&mut self, ui: &mut Document, dark: bool) {
		self.system_dark = dark;
		self.apply_theme(ui);
	}

	/// Renders what the agent published since the last refresh (on every
	/// wake).
	pub fn refresh(&mut self, ui: &mut Document) {
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		crate::remote::receive(&mut self.link.borrow_mut());
		let revision = stencil_i18n::revision();
		if self.locale != revision {
			self.locale = revision;
			ui.sync_locale();
			self.close_menu(ui);
			styles::view::close_for_locale(ui, self);
			let drawer_fraction = self.shell.body.fraction(ui);
			let sidebar_fraction = self.shell.sidebar.fraction(ui);
			let (mut shell, hosts) = mount_shell(ui);
			shell.body.set_fraction(ui, drawer_fraction);
			shell.sidebar.set_fraction(ui, sidebar_fraction);
			shell.last = self.shell.last;
			let mut panels = Panels::mount(ui, &hosts);
			#[cfg(feature = "sources")]
			sources::view::preserve_for_locale(ui, self, &mut panels.sources);
			console::view::preserve_for_locale(ui, self, &mut panels.console);
			ui.remove(self.shell.root);
			self.shell = shell;
			self.panels = panels;
			self.seen = u64::MAX;
		}
		let version = self.link.borrow().model.version;
		if self.seen != version {
			self.seen = version;
			let (picking, title) = {
				let model = self.model();
				(model.picking, model.title.clone())
			};
			ui.toggle_class(self.shell.pick, "on", picking);
			let pressed = if picking { "true" } else { "false" };
			ui.set_attr(self.shell.pick, "aria-pressed", pressed);
			ui.set_attr(self.shell.root, "aria-label", tr!("shell.title", title = title.as_str()));
		}
		self.render_view(ui);
		elements::view::Panel::render(ui, self);
		styles::view::Panel::render(ui, self);
		console::view::Panel::render(ui, self);
		#[cfg(feature = "sources")]
		sources::view::Panel::render(ui, self);
		perf::view::Panel::render(ui, self);
		memory::view::Panel::render(ui, self);
		application::view::Panel::render(ui, self);
		layers::view::Panel::render(ui, self);
		a11y::view::Panel::render(ui, self);
		audits::view::Panel::render(ui, self);
		recorder::view::Panel::render(ui, self);
		animations::view::Panel::render(ui, self);
		rendering::view::Panel::render(ui, self);
		device::view::Panel::render(ui, self);
	}

	/// Advances frame-driven front-end work to `now_ms` (the Sources
	/// editor's caret, highlighting and layout). Returns whether a frame is
	/// needed on every refresh.
	#[cfg(feature = "sources")]
	pub fn tick(&mut self, ui: &mut Document, now_ms: f64) -> bool {
		sources::view::tick(ui, self, now_ms)
	}

	/// Closes the devtools: the inspected window detaches the agent.
	pub fn close(&mut self) {
		let mut link = self.link.borrow_mut();
		link.closed = true;
		link.wake_target();
	}

	/// What the agent published.
	pub fn model(&self) -> Ref<'_, Model> {
		Ref::map(self.link.borrow(), |link| &link.model)
	}

	/// What the window shows.
	pub fn view(&self) -> View {
		self.link.borrow().view
	}

	/// Queues `request` for the agent.
	pub fn send(&mut self, request: Request) {
		self.link.borrow_mut().send(request);
	}

	/// Queues a host request.
	pub fn effect(&mut self, effect: Effect) {
		self.effects.push(effect);
	}

	/// Copies `text` to the clipboard the way a text copy does.
	pub fn copy(&mut self, ui: &mut Document, text: String) {
		ui.copy(text);
	}

	/// Shows panel `tab`.
	pub fn show(&mut self, ui: &mut Document, tab: Tab) {
		self.set_view(ui, |v| v.tab = tab);
	}

	/// Shows the Elements panel with sidebar pane `side`.
	pub fn show_side(&mut self, ui: &mut Document, side: SideTab) {
		self.set_view(ui, |v| {
			v.tab = Tab::Elements;
			v.side = side;
		});
	}

	/// Opens the drawer at `tab`, or closes it.
	pub fn show_drawer(&mut self, ui: &mut Document, tab: Option<DrawerTab>) {
		if let Some(tab) = tab {
			self.shell.last = tab;
		}
		self.set_view(ui, |v| v.drawer = tab);
	}

	/// Shows or hides the device toolbar.
	pub fn show_device(&mut self, ui: &mut Document, on: bool) {
		self.set_view(ui, |v| v.device = on);
	}

	/// Selects `node` and shows it in the Elements panel (a console link,
	/// an audit issue, a layer).
	pub fn reveal_node(&mut self, ui: &mut Document, node: NodeId) {
		self.send(Request::Select(Some(node)));
		self.show(ui, Tab::Elements);
	}

	/// Opens stylesheet `sheet` in the Sources panel at `line` and `column`
	/// (1-based; a Styles rule's source link).
	#[cfg(feature = "sources")]
	pub fn reveal_source(&mut self, ui: &mut Document, sheet: &str, line: u32, column: u32) {
		self.show(ui, Tab::Sources);
		sources::view::reveal(ui, self, sheet, line, column);
	}

	/// A Styles rule's or audit's source link: without the Sources panel
	/// there is nowhere to open it, so nothing happens.
	#[cfg(not(feature = "sources"))]
	pub const fn reveal_source(
		&mut self,
		_ui: &mut Document,
		_sheet: &str,
		_line: u32,
		_column: u32,
	) {
	}

	/// Changes the view, tells the agent (it computes what shows) and
	/// renders the shell.
	fn set_view(&mut self, ui: &mut Document, change: impl FnOnce(&mut View)) {
		let view = {
			let mut link = self.link.borrow_mut();
			change(&mut link.view);
			link.wake_target();
			link.view
		};
		if self.shell.shown != Some(view) {
			self.refresh(ui);
		}
	}

	/// Brings tabs, sections, sidebar, drawer and device strip in line with
	/// the view.
	fn render_view(&mut self, ui: &mut Document) {
		let view = self.view();
		if self.shell.shown == Some(view) {
			return;
		}
		self.shell.shown = Some(view);
		ui.patch_component::<Tabs<()>>(self.shell.tabs, panel_tabs_props(Some(view.tab)));
		ui.patch_component::<Tabs<()>>(self.shell.side, side_tabs_props(Some(view.side)));
		for (i, tab) in Tab::ALL.iter().enumerate() {
			ui.toggle_class(self.shell.sections[i], "on", *tab == view.tab);
		}
		// A narrow window scrolls the strip: keep the shown panel's tab in it.
		if let Some(btn) = tab_button(ui, self.shell.tabs, view.tab.key()) {
			ui.scroll_into_view(btn, ScrollBlock::Nearest);
		}
		let root = self.shell.root;
		ui.set_attr(root, "data-side", side_key(view.side));
		if let Some(tab) = view.drawer {
			ui.patch_component::<Tabs<()>>(self.shell.drawer, drawer_tabs_props(Some(tab)));
		}
		ui.set_attr(root, "data-drawer", view.drawer.map_or_default(drawer_key));
		self.shell.body.set_second_shown(ui, view.drawer.is_some());
		ui.toggle_class(root, "device", view.device);
		ui.toggle_class(self.shell.device, "on", view.device);
	}

	/// Opens `spec` under toolbar button `anchor`, closing any open menu;
	/// when the open one is `anchor`'s own, only closes it (the button
	/// toggles its menu).
	pub(crate) fn open_menu_below(
		&mut self,
		ui: &mut Document,
		spec: MenuSpec,
		actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>>,
		anchor: NodeId,
	) {
		if self
			.close_menu(ui)
			.is_some_and(|m| m.anchor == Some(anchor))
		{
			return;
		}
		let home = ui.body();
		let place = PopupPlace {
			owner: self.shell.root,
			home,
			tier: LayerTier::Menu,
			trap: InputTrap::None,
			place: Some(AnchorPlacement {
				anchor: Anchor::Node(anchor),
				prefer: Side::Below,
				gap:    4.0,
				margin: 8.0,
			}),
			invoker: Some(anchor),
			confine: None,
		};
		self.mount_menu(ui, spec, actions, place, Some(anchor));
	}

	/// Opens `spec` as a context menu at viewport (`x`, `y`), kept on
	/// screen, closing any open menu.
	pub(crate) fn open_menu_at(
		&mut self,
		ui: &mut Document,
		spec: MenuSpec,
		actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>>,
		x: f32,
		y: f32,
	) {
		self.close_menu(ui);
		let home = ui.body();
		let place = PopupPlace {
			owner: self.shell.root,
			home,
			tier: LayerTier::Menu,
			trap: InputTrap::None,
			place: Some(AnchorPlacement {
				anchor: Anchor::Point([x, y].into()),
				prefer: Side::Below,
				gap:    0.0,
				margin: 8.0,
			}),
			invoker: None,
			confine: None,
		};
		self.mount_menu(ui, spec, actions, place, None);
	}

	/// Mounts `spec` as a Document-native popup menu and wires row actions.
	fn mount_menu(
		&mut self,
		ui: &mut Document,
		mut spec: MenuSpec,
		actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>>,
		place: PopupPlace,
		anchor: Option<NodeId>,
	) {
		spec.highlight_first = false;
		let handle = open_menu(ui, place, &spec);
		let root = handle.root;
		let actions = Rc::new(actions);
		ui.on_action::<PopupAction>(root, move |doc, action| {
			let action = action.clone();
			with_front(doc, |doc, dt| match action {
				PopupAction::Menu(key) => {
					if let Ok(i) = key.parse::<usize>()
						&& let Some(f) = actions.get(i)
					{
						f(doc, dt);
					}
				},
				PopupAction::MenuClosed => {
					if dt.menu.as_ref().is_some_and(|m| m.handle.root == root) {
						dt.menu = None;
					}
				},
				_ => {},
			});
			true
		});
		self.menu = Some(OpenMenu { handle, anchor });
	}

	/// Closes the open menu; returns it when one was still open.
	fn close_menu(&mut self, ui: &mut Document) -> Option<OpenMenu> {
		let open = self.menu.take().filter(|m| m.handle.is_open(ui))?;
		close_menu(ui, open.handle.root, None, MenuClose::Silent);
		Some(open)
	}

	/// Applies the theme setting over the system appearance.
	fn apply_theme(&mut self, ui: &mut Document) {
		let dark = self.theme.unwrap_or(self.system_dark);
		if dark { Theme::Dark } else { Theme::Light }.apply(ui);
	}

	/// The settings menu under the gear.
	fn settings(&mut self, ui: &mut Document) {
		use stencil_kit::popup::MenuRow;
		let theme = self.theme;
		let mut actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>> = Vec::new();
		let mut push = |f: Rc<dyn Fn(&mut Document, &mut FrontState)>| -> String {
			let key = actions.len().to_string();
			actions.push(f);
			key
		};
		let pick = |push: &mut dyn FnMut(Rc<dyn Fn(&mut Document, &mut FrontState)>) -> String,
		            label: std::borrow::Cow<'static, str>,
		            value: Option<bool>| {
			let key = push(Rc::new(move |doc, dt| {
				dt.theme = value;
				dt.apply_theme(doc);
			}));
			MenuItemSpec::Row(MenuRow {
				key,
				label: label.into_owned(),
				checked: Some(theme == value),
				radio: true,
				..Default::default()
			})
		};
		let close_key = push(Rc::new(|_, dt| dt.close()));
		let spec = MenuSpec {
			items: vec![
				MenuItemSpec::Section { label: tr!("shell.theme").into_owned() },
				pick(&mut push, tr!("shell.theme_system"), None),
				pick(&mut push, tr!("shell.theme_light"), Some(false)),
				pick(&mut push, tr!("shell.theme_dark"), Some(true)),
				MenuItemSpec::Separator,
				MenuItemSpec::Row(MenuRow {
					key: close_key,
					label: tr!("shell.close").into_owned(),
					keys: Some(stencil_kit::named_chord(if cfg!(target_os = "macos") {
						&["alt", "cmd", "i"]
					} else {
						&["cmd", "shift", "i"]
					})),
					..Default::default()
				}),
			],
			..Default::default()
		};
		self.open_menu_below(ui, spec, actions, self.shell.gear);
	}

	/// The More panels menu: every panel and drawer tab, wherever the strip
	/// cut them off.
	fn more(&mut self, ui: &mut Document) {
		use stencil_kit::popup::MenuRow;
		let view = self.view();
		let mut actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>> = Vec::new();
		let mut items = vec![MenuItemSpec::Section { label: tr!("shell.panels").into_owned() }];
		for &tab in Tab::ALL {
			let key = actions.len().to_string();
			actions.push(Rc::new(move |doc, dt| dt.show(doc, tab)));
			items.push(MenuItemSpec::Row(MenuRow {
				key,
				label: tab.label().into_owned(),
				checked: Some(view.tab == tab),
				radio: true,
				..Default::default()
			}));
		}
		items.push(MenuItemSpec::Separator);
		items.push(MenuItemSpec::Section { label: tr!("shell.drawer").into_owned() });
		for &tab in DrawerTab::ALL {
			let key = actions.len().to_string();
			actions.push(Rc::new(move |doc, dt| dt.show_drawer(doc, Some(tab))));
			items.push(MenuItemSpec::Row(MenuRow {
				key,
				label: tab.label().into_owned(),
				checked: Some(view.drawer == Some(tab)),
				..Default::default()
			}));
		}
		let spec = MenuSpec { items, ..Default::default() };
		self.open_menu_below(ui, spec, actions, self.shell.more);
	}

	/// The shell's keys (panels see theirs first).
	fn key(&mut self, ui: &mut Document, event: &mut Event) {
		let Some(key) = event.key else {
			return;
		};
		let mods = event.mods;
		let cmd = mods.primary;
		let target = event.target;
		let typing = ui
			.closest(target, "input,textarea,[contenteditable]")
			.is_some();
		let handled = match key {
			Key::Char(c) if cmd && mods.shift && c.eq_ignore_ascii_case(&'c') => {
				let picking = self.model().picking;
				self.send(Request::Pick(!picking));
				true
			},
			Key::Char(c) if cmd && mods.shift && c.eq_ignore_ascii_case(&'m') => {
				let on = !self.view().device;
				self.show_device(ui, on);
				true
			},
			// ⌥⌘I on macOS, Ctrl+Shift+I elsewhere: the inspected window's
			// toggle, here too.
			Key::Char(c)
				if cmd
					&& c.eq_ignore_ascii_case(&'i')
					&& if cfg!(target_os = "macos") {
						mods.alt
					} else {
						mods.shift
					} =>
			{
				self.close();
				true
			},
			Key::Char(']') if cmd => {
				self.step_tab(ui, 1);
				true
			},
			Key::Char('[') if cmd => {
				self.step_tab(ui, Tab::ALL.len() - 1);
				true
			},
			Key::Escape if self.model().picking => {
				self.send(Request::Pick(false));
				true
			},
			Key::Escape if !typing => {
				let drawer = self.view().drawer;
				let last = self.shell.last;
				self.show_drawer(ui, if drawer.is_some() { None } else { Some(last) });
				true
			},
			_ => false,
		};
		if handled {
			event.prevent();
			event.stop();
		}
	}

	/// Moves `by` panels along the tab strip, wrapping.
	fn step_tab(&mut self, ui: &mut Document, by: usize) {
		let at = self.view().tab.index();
		self.show(ui, Tab::ALL[(at + by) % Tab::ALL.len()]);
	}
}

/// `data-side` value for `side`.
const fn side_key(side: SideTab) -> &'static str {
	match side {
		SideTab::Styles => "styles",
		SideTab::Computed => "computed",
		SideTab::Layout => "layout",
		SideTab::Listeners => "listeners",
		SideTab::Properties => "properties",
		SideTab::Accessibility => "accessibility",
	}
}

/// `data-drawer` value for `tab`.
const fn drawer_key(tab: DrawerTab) -> &'static str {
	match tab {
		DrawerTab::Console => "console",
		DrawerTab::Animations => "animations",
		DrawerTab::Rendering => "rendering",
		#[cfg(feature = "sources")]
		DrawerTab::Changes => "changes",
	}
}

/// A section (`div.<class>`) under `parent`.
fn section(ui: &mut Document, parent: NodeId, class: &str) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.add_class(node, class);
	ui.append(parent, node);
	node
}

/// Finds a `.kit-tab` button by its `data-m` value inside a `Tabs<()>` strip.
pub(crate) fn tab_button(doc: &Document, root: NodeId, value: &str) -> Option<NodeId> {
	for &child in doc.children(root) {
		if doc.has_class(child, "kit-tab")
			&& doc.attr(child, "data-m").and_then(|v| v.text()).as_deref() == Some(value)
		{
			return Some(child);
		}
		for &inner in doc.children(child) {
			if doc.has_class(inner, "kit-tab")
				&& doc.attr(inner, "data-m").and_then(|v| v.text()).as_deref() == Some(value)
			{
				return Some(inner);
			}
		}
	}
	None
}

fn panel_tabs_props(selected: Option<Tab>) -> Tabs<()> {
	let tabs = Tabs::<()>::default()
		.tabs(
			Tab::ALL
				.iter()
				.map(|tab| {
					KitTab::new(tab.key(), tab.label()).controls(format!("dt-panel-{}", tab.index()))
				})
				.collect(),
		)
		.label(tr!("shell.panels"))
		.class("dt-tabs")
		.tab_class("dt-tab")
		.bare(true);
	if let Some(tab) = selected {
		tabs.selected(tab.key())
	} else {
		tabs
	}
}

fn side_tabs_props(selected: Option<SideTab>) -> Tabs<()> {
	let tabs = Tabs::<()>::default()
		.tabs(
			SideTab::ALL
				.iter()
				.map(|pane| {
					KitTab::new(pane.key(), pane.label())
						.controls(format!("dt-side-{}", side_key(*pane)))
				})
				.collect(),
		)
		.label(tr!("shell.element_details"))
		.class("dt-subtabs")
		.tab_class("dt-subtab")
		.bare(true);
	if let Some(pane) = selected {
		tabs.selected(pane.key())
	} else {
		tabs
	}
}

fn drawer_tabs_props(selected: Option<DrawerTab>) -> Tabs<()> {
	let tabs = Tabs::<()>::default()
		.tabs(
			DrawerTab::ALL
				.iter()
				.map(|tab| {
					KitTab::new(tab.key(), tab.label())
						.controls(format!("dt-drawer-{}", drawer_key(*tab)))
				})
				.collect(),
		)
		.label(tr!("shell.drawer"))
		.class("dt-subtabs")
		.tab_class("dt-subtab")
		.bare(true);
	if let Some(tab) = selected {
		tabs.selected(tab.key())
	} else {
		tabs
	}
}

/// Mounts the shell; returns it and the panels' hosts.
fn mount_shell(ui: &mut Document) -> (Shell, Hosts) {
	let body = ui.body();
	let root = ui.create(Tag::Div);
	ui.append(body, root);
	let (mut pick, mut device, mut tabs, mut more, mut issues, mut gear, mut device_bar, mut main) =
		Default::default();
	ui!(patch ui, root =>
		<div id="dt" class="dt" role="application">
			<header class="dt-bar" role="toolbar" aria-label={tr!("shell.name")}>
				<button ref={&mut pick} class="dt-tool" title={tr!("shell.inspection_hint", shortcut = stencil_kit::named_chord(&["shift", "cmd", "c"]))}
					aria-label={tr!("shell.inspection")} aria-pressed="false"
					on:click={|doc, _| with_front(doc, |_, dt| {
						let picking = dt.model().picking;
						dt.send(Request::Pick(!picking));
					})}><i:cursor/></button>
				<button ref={&mut device} class="dt-tool" title={tr!("shell.device_hint", shortcut = stencil_kit::named_chord(&["shift", "cmd", "m"]))}
					aria-label={tr!("shell.device")}
					on:click={|doc, _| with_front(doc, |doc, dt| {
						let on = !dt.view().device;
						dt.show_device(doc, on);
					})}><i:monitor/></button>
				<span class="dt-sep" aria-hidden="true"/>
				<span ref={&mut tabs} class="dt-tabs-host"/>
				<button ref={&mut more} class="dt-tool" title={tr!("shell.more")} aria-label={tr!("shell.more")}
					on:click={|doc, _| with_front(doc, |doc, dt| dt.more(doc))}><i:more/></button>
				<span class="dt-fill"/>
				<span ref={&mut issues} class="dt-issues"/>
				<button ref={&mut gear} class="dt-tool"
					title={tr!("shell.settings")} aria-label={tr!("shell.settings")}
					on:click={|doc, _| with_front(doc, |doc, dt| dt.settings(doc))}><i:gear/></button>
			</header>
			<div ref={&mut device_bar} class="dt-device"/>
			<div ref={&mut main} class="dt-main"/>
		</div>
	);
	let split_root = ui.mount_component::<Split<()>>(
		main,
		Split::<()>::default()
			.axis(Axis::Column)
			.fraction(0.64)
			.min(120.0, 96.0)
			.label(tr!("shell.resize_drawer")),
	);
	let split = Split::handle(ui, split_root).expect("shell split mounted");
	ui.on_action::<SplitAction>(split_root, |_, _| true);
	let panels_root = section(ui, split.first, "dt-panels");
	let tabs_root = ui.mount_component::<Tabs<()>>(tabs, panel_tabs_props(None));
	ui.on_action::<TabsAction>(tabs_root, |doc, action| {
		if let TabsAction::Select(value) = action
			&& let Some(&tab) = Tab::ALL.iter().find(|tab| tab.key() == *value)
		{
			with_front(doc, |doc, dt| dt.show(doc, tab));
		}
		true
	});
	let mut sections = Vec::new();
	let mut panels = Vec::new();
	let mut side_tabs = None;
	let mut sidebar = None;
	let mut side = Vec::new();
	for &tab in Tab::ALL {
		let sec = section(ui, panels_root, "dt-panel");
		ui.set_attr(sec, "id", format!("dt-panel-{}", tab.index()));
		ui.set_attr(sec, "role", "tabpanel");
		ui.set_attr(sec, "data-tab", tab.key());
		sections.push(sec);
		if tab == Tab::Elements {
			let side_split_root = ui.mount_component::<Split<()>>(
				sec,
				Split::<()>::default()
					.fraction(0.6)
					.min(240.0, 220.0)
					.label(tr!("shell.resize_sidebar")),
			);
			let side_split = Split::handle(ui, side_split_root).expect("sidebar split mounted");
			ui.on_action::<SplitAction>(side_split_root, |_, _| true);
			sidebar = Some(side_split);
			panels.push(section(ui, side_split.first, "dt-el-main"));
			let aside = section(ui, side_split.second, "dt-side");
			let side_root = ui.mount_component::<Tabs<()>>(aside, side_tabs_props(None));
			ui.on_action::<TabsAction>(side_root, |doc, action| {
				if let TabsAction::Select(value) = action
					&& let Some(&pane) = SideTab::ALL.iter().find(|pane| pane.key() == *value)
				{
					with_front(doc, |doc, dt| dt.show_side(doc, pane));
				}
				true
			});
			side_tabs = Some(side_root);
			let panes = section(ui, aside, "dt-side-body");
			for &pane in SideTab::ALL {
				let host = section(ui, panes, "dt-side-pane");
				ui.set_attr(host, "id", format!("dt-side-{}", side_key(pane)));
				ui.set_attr(host, "role", "tabpanel");
				ui.set_attr(host, "data-side", side_key(pane));
				side.push(host);
			}
		} else {
			panels.push(sec);
		}
	}
	let drawer_root = section(ui, split.second, "dt-drawer");
	let drawer_tabs = ui.mount_component::<Tabs<()>>(drawer_root, drawer_tabs_props(None));
	ui.on_action::<TabsAction>(drawer_tabs, |doc, action| {
		if let TabsAction::Select(value) = action
			&& let Some(&tab) = DrawerTab::ALL.iter().find(|tab| tab.key() == *value)
		{
			with_front(doc, |doc, dt| dt.show_drawer(doc, Some(tab)));
		}
		true
	});
	let strip = drawer_tabs;
	let mut drawer = Vec::new();
	let panes = section(ui, drawer_root, "dt-drawer-body");
	for &tab in DrawerTab::ALL {
		let host = section(ui, panes, "dt-drawer-pane");
		ui.set_attr(host, "id", format!("dt-drawer-{}", drawer_key(tab)));
		ui.set_attr(host, "role", "tabpanel");
		ui.set_attr(host, "data-drawer", drawer_key(tab));
		drawer.push(host);
	}
	section(ui, strip, "dt-fill");
	ui!(retain ui, strip =>
		<button class="dt-tool sm"
			title={tr!("shell.close_drawer_hint")} aria-label={tr!("shell.close_drawer")}
			on:click={|doc, _| with_front(doc, |doc, dt| dt.show_drawer(doc, None))}><i:x/></button>
	);
	let shell = Shell {
		root,
		pick,
		device,
		tabs: tabs_root,
		sections,
		side: side_tabs.expect("Elements panel provides sidebar tabs"),
		drawer: drawer_tabs,
		sidebar: sidebar.expect("Elements panel provides sidebar split"),
		body: split,
		gear,
		more,
		shown: None,
		last: DrawerTab::Console,
	};
	let hosts = Hosts { panels, side, drawer, device: device_bar, issues };
	(shell, hosts)
}

#[cfg(test)]
mod tests {
	use stencil_ui::PointerButton::Primary;

	use crate::testing::Pair;

	#[test]
	fn locale_refresh_rebuilds_shell_without_changing_panel_selection() {
		use stencil_i18n::{Locale, with_locale};

		let mut p = with_locale(Locale::EN, Pair::default);
		p.front.show(super::Tab::Memory);
		let panel = p.front.state.borrow().shell.sections[super::Tab::Memory.index()];

		with_locale(Locale::EN_XA, || {
			// Scoped locales do not advance the process-wide revision.
			p.front.state.borrow_mut().locale = stencil_i18n::revision().wrapping_add(1);
			p.front.refresh();

			let front = &p.front;
			let state = front.state.borrow();
			assert!(!front.ui.contains(panel));
			assert_eq!(front.view().tab, super::Tab::Memory);
			let panel = state.shell.sections[super::Tab::Memory.index()];
			assert_eq!(
				front
					.ui
					.attr(panel, "data-tab")
					.and_then(stencil_ui::AttrValue::text)
					.as_deref(),
				Some("Memory"),
			);
			assert_eq!(
				front
					.ui
					.attr(state.shell.gear, "aria-label")
					.and_then(stencil_ui::AttrValue::text)
					.as_deref(),
				Some(stencil_i18n::tr!("shell.settings").as_ref()),
			);
		});
	}

	#[test]
	fn a_second_press_on_a_toolbar_button_closes_its_menu() {
		let mut p = Pair::default();
		p.settle();
		let gear = p.front.state.borrow().shell.gear;
		let r = p.front.ui.rect(gear).raw();
		let (x, y) = r.center().into();
		p.press(x, y, Primary);
		assert_eq!(p.menus().len(), 1);
		p.press(x, y, Primary);
		assert!(p.menus().is_empty());
		p.press(x, y, Primary);
		assert_eq!(p.menus().len(), 1, "and a third opens it again");
	}
}

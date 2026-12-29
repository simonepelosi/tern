//! The player's document ([`Player`]) and the page's hold on it
//! ([`Handle`]).
//!
//! The document belongs to its driver (the canvas's window on the web, a
//! test's loop natively), so the page never reaches it directly: a
//! [`Handle`] queues what the page asks for (a keyframe, output, a resize)
//! and wakes the driver, and the document applies the queue at its next
//! app frame, in order, before drawing it.
//!
//! The recorded grid keeps its `cols`×`rows`; the document scales the whole
//! pane to fill the canvas instead ([`Player::zoom`]). It takes the host's
//! viewport (CSS px) and device scale and lays itself out in a viewport
//! that just holds the pane, rendered at the device scale times the zoom:
//! glyphs rasterize at the canvas's own device pixels, so text stays crisp
//! at any size, and the device pixels covered stay the canvas's.

use std::{cell::RefCell, rc::Rc, slice};

use stencil_kit::Theme;
use stencil_math::Size;
use stencil_term::{Corrupt, Screen};
use stencil_ui::{Document, EditCommand, InputEvent, Plugin, Preferences, Sheet, Tag, sheet};
use stencil_window::{Doc, Event, Host, Wake};

use crate::pane::{self, Pane};

/// The player's own sheet: the canvas shows the terminal's background, the
/// pane sits centered in it at its natural size. The pointer selects text
/// as in a Tern pane (the grid's cells, a surface's text); nothing reaches
/// the recording.
const SHEET: Sheet = sheet!("tern-player.css", "../styles/player.css");

/// How far (relative) the zoom may drift from the pane's current natural
/// size before it fits again: the cell snaps to device pixels at each
/// scale, so the natural size moves a little with the zoom itself.
const DRIFT: f32 = 0.03;

/// What the page asked for, in order.
enum Command {
	/// Show this screen (a keyframe or a blank one).
	Screen(Box<Screen>),
	/// Feed output written at this ms.
	Feed(Vec<u8>, u64),
	/// The pane resized.
	Resize(u16, u16),
}

/// What the page and the document share.
struct Shared {
	/// Commands for the next app frame.
	queue: Vec<Command>,
	/// The pane's size once the queue applies.
	size:  (u16, u16),
	/// The grid's measured cell (CSS px), once measured.
	cell:  Option<Size>,
	/// The palette.
	dark:  bool,
	/// Wakes the driver.
	wake:  Option<Wake>,
}

/// The page's hold on a [`Player`]: what `TernPlayer` calls (see the
/// crate docs).
#[derive(Clone)]
pub struct Handle(Rc<RefCell<Shared>>);

impl Handle {
	/// Replaces the screen with `snapshot` (`Screen::save`).
	///
	/// # Errors
	/// The snapshot does not decode.
	pub fn keyframe(&self, snapshot: &[u8]) -> Result<(), Corrupt> {
		let screen = Screen::restore(snapshot, pane::config())?;
		self.show(screen);
		Ok(())
	}

	/// Replaces the screen with a blank `cols`×`rows` one.
	pub fn clear(&self, cols: u16, rows: u16) {
		self.show(Screen::with_config(cols.max(1), rows.max(1), pane::config()));
	}

	/// Feeds output the program wrote `at` ms into the recording.
	pub fn feed(&self, bytes: &[u8], at: f64) {
		let at = at.max(0.0) as u64;
		self.push(Command::Feed(bytes.to_vec(), at));
	}

	/// The pane resized to `cols`×`rows`.
	pub fn resize(&self, cols: u16, rows: u16) {
		let (cols, rows) = (cols.max(1), rows.max(1));
		self.0.borrow_mut().size = (cols, rows);
		self.push(Command::Resize(cols, rows));
	}

	/// The pane's natural size (CSS px) for its current `cols`×`rows`.
	pub fn natural(&self) -> Size {
		let shared = self.0.borrow();
		pane::natural(shared.size.0, shared.size.1, shared.cell)
	}

	/// Switches the palette.
	pub fn set_dark(&self, dark: bool) {
		let mut shared = self.0.borrow_mut();
		if shared.dark != dark {
			shared.dark = dark;
			wake(&shared);
		}
	}

	/// Shows `screen` next: what was queued before it would only be
	/// replaced.
	fn show(&self, screen: Screen) {
		let mut shared = self.0.borrow_mut();
		shared.size = (screen.cols(), screen.rows());
		shared.queue.clear();
		shared.queue.push(Command::Screen(Box::new(screen)));
		wake(&shared);
	}

	/// Queues `command` and wakes the driver.
	fn push(&self, command: Command) {
		let mut shared = self.0.borrow_mut();
		shared.queue.push(command);
		wake(&shared);
	}
}

/// Wakes the driver of `shared`'s document, once it has one.
fn wake(shared: &Shared) {
	if let Some(wake) = &shared.wake {
		wake.wake();
	}
}

/// The zoom's state: the host's viewport and scale, and what the player
/// set in their place.
#[derive(Clone, Copy, Default)]
struct Zoom {
	/// The host's viewport (CSS px) and device scale.
	host: (Size, f32),
	/// The viewport and scale the player set, while the host's stand.
	set:  Option<(Size, f32)>,
	/// The grid size the zoom was fitted for.
	grid: (u16, u16),
}

/// The player's document: one replayed Tern pane.
pub struct Player {
	/// Its UI.
	ui:     Document,
	/// The pane.
	pane:   Pane,
	/// What it shares with the page.
	shared: Rc<RefCell<Shared>>,
	/// The palette shown.
	dark:   bool,
	/// The scale to fill the canvas.
	zoom:   Zoom,
	/// The pane changed since it was last drawn.
	dirty:  bool,
}

/// An empty document with the kit, its themes and the pane's fonts, still
/// lacking the pane's [`sheets`].
fn unstyled() -> Document {
	<stencil_effects::Effects as Plugin>::register();
	<stencil_kit::Kit as Plugin>::register();
	<stencil_markdown_view::Markdown as Plugin>::register();
	let mut ui = Document::new();
	<stencil_markdown_view::Markdown as Plugin>::install(&mut ui);
	stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST, &stencil_theme_geist::PRODUCT]);
	stencil_termview::add_symbols(&mut ui.fonts);
	ui
}

/// The pane's sheets, in cascade order after the kit's.
fn sheets() -> impl Iterator<Item = &'static Sheet> {
	stencil_markdown_view::SHEETS
		.iter()
		.chain([&stencil_termview::SHEET])
		.chain(tern_surface::SHEETS)
		.chain([&SHEET])
}

impl Player {
	/// A player of a blank `cols`×`rows` pane, its grid measured at device
	/// `scale`, and the page's handle on it.
	pub fn new(cols: u16, rows: u16, dark: bool, scale: f32) -> (Self, Handle) {
		let mut ui = unstyled();
		for sheet in sheets() {
			stencil_kit::add_sheets(&mut ui, slice::from_ref(sheet));
		}
		Self::styled(ui, cols, rows, dark, scale)
	}

	/// [`Self::new`] for a page that goes on moving: compiling the sheets
	/// takes many frames' time, so the page has a turn every few ms of it.
	#[cfg(wasm)]
	#[expect(clippy::future_not_send, reason = "the document lives on the page's thread")]
	pub(crate) async fn new_in_turns(
		cols: u16,
		rows: u16,
		dark: bool,
		scale: f32,
	) -> (Self, Handle) {
		let mut ui = unstyled();
		let mut turn = crate::web::Turn::start();
		for sheet in sheets() {
			turn.pass_if_spent().await;
			stencil_kit::add_sheets(&mut ui, slice::from_ref(sheet));
		}
		turn.pass().await;
		Self::styled(ui, cols, rows, dark, scale)
	}

	/// The player whose document `ui` has every sheet.
	fn styled(mut ui: Document, cols: u16, rows: u16, dark: bool, scale: f32) -> (Self, Handle) {
		let stage = ui.create(Tag::Div);
		ui.add_class(stage, "tp-stage");
		let body = ui.body();
		ui.append(body, stage);
		let (cols, rows) = (cols.max(1), rows.max(1));
		let screen = Screen::with_config(cols, rows, pane::config());
		let pane = Pane::mount(&mut ui, stage, screen, dark);
		let shared = Rc::new(RefCell::new(Shared {
			queue: Vec::new(),
			size: (cols, rows),
			cell: None,
			dark,
			wake: None,
		}));
		let mut player = Self {
			ui,
			pane,
			shared: Rc::clone(&shared),
			dark: !dark,
			zoom: Zoom::default(),
			dirty: true,
		};
		player.set_dark(dark);
		// Laid out once now, so the grid has its cell (and the page the
		// pane's natural size) before the first frame.
		let room = pane::natural(cols, rows, None);
		player.ui.set_viewport(room.w * 2.0, room.h * 2.0, scale);
		player.pane.sync(&mut player.ui);
		stencil_window::update(&mut player, 0.0);
		(player, Handle(shared))
	}

	/// Applies the page's commands; true when the pane changed.
	fn apply(&mut self) -> bool {
		let (queue, dark) = {
			let mut shared = self.shared.borrow_mut();
			(std::mem::take(&mut shared.queue), shared.dark)
		};
		let changed = !queue.is_empty() || dark != self.dark;
		self.set_dark(dark);
		for command in queue {
			match command {
				Command::Screen(screen) => self.pane.replace(&mut self.ui, *screen),
				Command::Feed(bytes, at) => self.pane.feed(&bytes, at),
				Command::Resize(cols, rows) => self.pane.resize(&mut self.ui, cols, rows),
			}
		}
		changed
	}

	/// Shows the `dark` or light palette.
	fn set_dark(&mut self, dark: bool) {
		if dark == self.dark {
			return;
		}
		self.dark = dark;
		self.pane.set_dark(dark);
		let theme = if dark { Theme::Dark } else { Theme::Light };
		theme.apply(&mut self.ui);
		let preferences = self.ui.preferences();
		self.ui.set_preferences(Preferences { dark, ..preferences });
	}

	/// Scales the pane to fill the host's viewport: the document lays out
	/// in that viewport over the zoom, rendered at the host's scale times
	/// it. A viewport the player did not set is the host's (it resized).
	fn zoom(&mut self) {
		let now = (self.ui.viewport, self.ui.scale);
		if self.zoom.set != Some(now) {
			self.zoom.host = now;
			self.zoom.set = None;
		}
		let (host, scale) = self.zoom.host;
		let natural = self.pane.natural(&self.ui);
		if host.w <= 0.0 || host.h <= 0.0 || natural.w <= 0.0 || natural.h <= 0.0 {
			return;
		}
		let grid = self.pane.cols_rows();
		let k = (host.w / natural.w).min(host.h / natural.h);
		if let Some((_, set)) = self.zoom.set
			&& self.zoom.grid == grid
			&& (set / scale - k).abs() <= k * DRIFT
		{
			return;
		}
		let view = (Size::new(host.w / k, host.h / k), scale * k);
		self.ui.set_viewport(view.0.w, view.0.h, view.1);
		self.zoom.set = Some(view);
		self.zoom.grid = grid;
	}

	/// Host px per document px: the zoom in force, 1 while the host's
	/// viewport stands (it resized since the last frame).
	fn factor(&self) -> f32 {
		match self.zoom.set {
			Some(set) if set == (self.ui.viewport, self.ui.scale) => set.1 / self.zoom.host.1,
			_ => 1.0,
		}
	}
}

/// Whether `event` carries a pointer position (in the host's px).
const fn positioned(event: &Event) -> bool {
	matches!(
		event,
		Event::PointerMove { .. }
			| Event::PointerDown { .. }
			| Event::PointerUp { .. }
			| Event::Scroll { .. }
			| Event::Magnify { .. }
			| Event::Rotate { .. }
			| Event::SmartMagnify { .. }
			| Event::Swipe { .. }
			| Event::FingerSwipe { .. }
			| Event::Pressure { .. }
	)
}

/// `input`'s position and scroll in host px as document px under zoom
/// factor `k`.
fn unzoom(input: &mut InputEvent, k: f32) {
	match input {
		InputEvent::PointerMove { x, y, .. }
		| InputEvent::PointerDown { x, y, .. }
		| InputEvent::PointerUp { x, y, .. }
		| InputEvent::Magnify { x, y, .. }
		| InputEvent::Rotate { x, y, .. }
		| InputEvent::SmartMagnify { x, y }
		| InputEvent::Swipe { x, y, .. }
		| InputEvent::Pressure { x, y, .. } => {
			*x /= k;
			*y /= k;
		},
		InputEvent::FingerSwipe { x, y, dx, dy, .. } | InputEvent::Wheel { x, y, dx, dy, .. } => {
			*x /= k;
			*y /= k;
			*dx /= k;
			*dy /= k;
		},
		_ => {},
	}
}

impl Doc for Player {
	fn ui(&mut self) -> &mut Document {
		&mut self.ui
	}

	fn locale_changed(&mut self) {
		self.ui.sync_locale();
		self.pane.locale_changed(&mut self.ui);
	}

	fn waker(&mut self, wake: Wake) {
		self.shared.borrow_mut().wake = Some(wake);
	}

	fn tick(&mut self, _now_ms: f64) -> bool {
		self.dirty |= self.apply();
		self.zoom();
		if std::mem::take(&mut self.dirty) {
			self.pane.sync(&mut self.ui);
		}
		self.pane.tick(&mut self.ui)
	}

	fn app_frame_pending(&self) -> bool {
		self.pane.frame_pending(&self.ui)
	}

	/// Copy (⌘C, Ctrl+C, the browser's Copy) copies what is selected, as in
	/// Tern: the grid's cells, else a surface's text. Pointer input arrives
	/// in the host's px, which the document lays out over the zoom
	/// ([`Player::zoom`]): it goes in as document px, or a press would land
	/// rows and columns away from what it shows.
	fn host_event(&mut self, _host: &mut Host, event: &Event) -> bool {
		if matches!(event, Event::Command(EditCommand::Copy)) {
			return self.pane.copy(&mut self.ui);
		}
		let k = self.factor();
		if k == 1.0 || !positioned(event) {
			return false;
		}
		let Some(mut input) = stencil_window::translate(event.clone()) else {
			return false;
		};
		unzoom(&mut input, k);
		self.ui.handle_input(input)
	}

	fn fit(&mut self, _now_ms: f64) -> bool {
		self.pane.fit(&mut self.ui);
		self.shared.borrow_mut().cell = self.pane.cell(&self.ui);
		false
	}

	fn preferences(&mut self, system: Preferences) -> Preferences {
		Preferences { dark: self.dark, ..system }
	}
}

//! One window and the app driving it, whichever server shows it: the app's
//! callbacks and the work queued while one runs, sizes and states, frame
//! scheduling, the window menu's accelerators, and the translation of the
//! seat's input into [`Event`]s. What the display server does for the
//! window (configures, scales, frame pacing, moves, decorations, cursors)
//! is its [`Native`] part's.

use std::{
	cell::{Cell, RefCell},
	mem,
	rc::Rc,
};

use stencil_input::Held;

#[cfg(feature = "tray")]
use super::tray;
use super::{
	event_time,
	host::Host,
	now,
	shared::{Axes, Shared, Touch},
	wayland,
	web::{WebViews, engine::WheelStep},
	x11,
};
#[cfg(feature = "tray")]
use crate::Tray;
use crate::{
	App, Backdrop, Cursor, DRect, DSize, DVec2, Decorations, EditCommand, Event, FrameTime,
	KeepAwake, Key, Keymap, Menu, Pointer, PointerButton, PointerType, Role, ScrollPhase, Vec2,
	WindowOptions,
	conventions::{self, Binding, MultiClick, Press, TextInput},
	menu::{Command, Entry, Target, find_accelerator, resolve},
};

/// GTK's default double-click time and distance.
pub const MULTI_CLICK: MultiClick = MultiClick { interval: 0.4, slop: 5.0 };
/// Points one wheel notch scrolls (Chromium's Linux wheel step).
const NOTCH: f64 = 53.0;
/// Width of the resize band inside the edges of a window that resizes from
/// within (frameless, tiled, or without a host-drawn frame), in points.
const RESIZE_BAND: f64 = 6.0;
/// Evdev codes of the mouse buttons (`BTN_LEFT`, `BTN_RIGHT`, `BTN_MIDDLE`,
/// `BTN_SIDE`, `BTN_EXTRA`) and their held bits (DOM `buttons`).
pub const BUTTONS: [(u32, PointerButton, u8); 5] = [
	(0x110, PointerButton::Primary, 1),
	(0x111, PointerButton::Secondary, 2),
	(0x112, PointerButton::Auxiliary, 4),
	(0x113, PointerButton::Back, 8),
	(0x114, PointerButton::Forward, 16),
];
/// Pointer ids of touch points start above the mouse's (1).
const TOUCH_IDS: u32 = 2;

/// The app together with the host handle it is called with.
struct Client {
	/// The application.
	app:  Box<dyn App>,
	/// The handle passed to every callback.
	host: Host,
}

/// Work that arrived while the app was already being called.
enum Queued {
	/// An event to deliver.
	Event(Event),
	/// A resize (+ synchronous frame) to run.
	Resize,
	/// A [`Proxy::wake`](crate::Proxy::wake) to deliver.
	Wake,
	/// Close the window.
	Close,
	/// End a context menu the app drew ([`Win::end_menu`]).
	Menu(Option<Command>),
}

/// The window's state as the server reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct States {
	/// Maximized.
	pub maximized:  bool,
	/// Full screen.
	pub fullscreen: bool,
	/// Being resized interactively.
	pub resizing:   bool,
	/// Active (focused).
	pub activated:  bool,
	/// Tiled against some edge (size is the server's).
	pub tiled:      bool,
	/// Hidden from view (Wayland's suspended, X11's minimized or unmapped).
	pub suspended:  bool,
}

impl States {
	/// The server dictates the size.
	pub const fn constrained(self) -> bool {
		self.maximized || self.fullscreen || self.tiled
	}
}

/// An edge or corner the window resizes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
	/// The top edge.
	Top,
	/// The bottom edge.
	Bottom,
	/// The left edge.
	Left,
	/// The right edge.
	Right,
	/// The top-left corner.
	TopLeft,
	/// The top-right corner.
	TopRight,
	/// The bottom-left corner.
	BottomLeft,
	/// The bottom-right corner.
	BottomRight,
}

impl Edge {
	/// The edge at `pos` within [`RESIZE_BAND`] of the edges of a window of
	/// `size`, if any.
	pub fn within(pos: DVec2, size: DSize) -> Option<Self> {
		let (left, right) = (pos.x < RESIZE_BAND, pos.x > size.w - RESIZE_BAND);
		let (top, bottom) = (pos.y < RESIZE_BAND, pos.y > size.h - RESIZE_BAND);
		Some(match (left, right, top, bottom) {
			(true, _, true, _) => Self::TopLeft,
			(_, true, true, _) => Self::TopRight,
			(true, _, _, true) => Self::BottomLeft,
			(_, true, _, true) => Self::BottomRight,
			(true, ..) => Self::Left,
			(_, true, ..) => Self::Right,
			(_, _, true, _) => Self::Top,
			(_, _, _, true) => Self::Bottom,
			_ => return None,
		})
	}

	/// The resize arrow shown over it.
	const fn cursor(self) -> Cursor {
		match self {
			Self::Top | Self::Bottom => Cursor::NsResize,
			Self::Left | Self::Right => Cursor::EwResize,
			Self::TopLeft | Self::BottomRight => Cursor::NwseResize,
			Self::TopRight | Self::BottomLeft => Cursor::NeswResize,
		}
	}
}

/// What the display server does for one window: Wayland's toplevel
/// ([`wayland::Toplevel`]) or X11's ([`x11::Toplevel`]).
#[expect(clippy::large_enum_variant, reason = "one per window, inside its `Rc`")]
pub enum Native {
	/// An `xdg_toplevel` on a Wayland compositor.
	Wayland(wayland::Toplevel),
	/// A top-level X window.
	X11(x11::Toplevel),
}

/// Calls the same method on whichever server's part `$native` is.
macro_rules! native {
	($native:expr, $part:ident => $call:expr) => {
		match $native {
			Native::Wayland($part) => $call,
			Native::X11($part) => $call,
		}
	};
}

/// A window and its app.
pub struct Win {
	/// Process-unique id (the user data of its protocol objects).
	pub id:            u64,
	/// What all windows share.
	pub shared:        Rc<Shared>,
	/// The server's part of the window.
	pub native:        Native,
	/// The user may resize the window.
	pub resizable:     bool,
	/// The app; `None` before attach and while a callback runs.
	client:            RefCell<Option<Client>>,
	/// The app is attached and the window not closed.
	attached:          Cell<bool>,
	/// Work that arrived during a callback.
	queued:            RefCell<Vec<Queued>>,
	/// Content size in points.
	pub size:          Cell<DSize>,
	/// The size asked for until the server dictates one.
	wanted:            Cell<DSize>,
	/// Minimum content size.
	pub min_size:      DSize,
	/// The first configure arrived: frames may be presented.
	configured:        Cell<bool>,
	/// States in effect.
	pub states:        Cell<States>,
	/// Size and scale last delivered to [`App::resized`].
	delivered:         Cell<Option<(DSize, f64)>>,
	/// The app asked for a frame.
	frame_wanted:      Cell<bool>,
	/// The user's frame ceiling in Hz.
	pub frame_limit:   Cell<Option<f64>>,
	/// Frames wait for the server's pace (`true`) or run unpaced, as soon
	/// as they are wanted (`false`).
	paced:             Cell<bool>,
	/// Spaces unpaced frames under the user's cap.
	unpaced:           crate::Unpaced,
	/// When a `request_frame_after` timer is due.
	deadline:          Cell<Option<f64>>,
	/// The app's frame is running (its commit follows).
	framing:           Cell<bool>,
	/// The server lost what the window showed (X11 expose, shown again):
	/// the app's next frame draws everything ([`Win::take_exposed`]).
	exposed:           Cell<bool>,
	/// Caret rect of the focused text field; `Some` enables text input.
	pub caret:         Cell<Option<DRect>>,
	/// Focused input element id (`0` without one), so switching inputs restarts
	/// the input method session.
	pub input_element: Cell<u64>,
	/// The input method takes text input while it is on
	/// ([`Win::set_ime`]).
	pub ime:           Cell<bool>,
	/// An input method or compose preedit is shown.
	composing:         Cell<bool>,
	/// The preedit text shown while `composing`.
	preedit:           RefCell<String>,
	/// The preedit [`Win::discard_composition`] dropped after the app
	/// committed it itself. Input methods may still commit it as they go
	/// off: fcitx5 and `IBus` engines commit their preedit when deactivated,
	/// text-input-v3 clients apply a `done`'s commit even when its serial is
	/// stale, and X11 servers may commit on focus out. So the next
	/// [`Win::ime_done`] drops a commit equal to it; that `done`, a key
	/// press or a new compose preedit forgets it.
	dropped:           RefCell<Option<String>>,
	/// The cursor the app asked for.
	pub cursor:        Cell<Cursor>,
	/// Typing hid the pointer ([`Win::hide_pointer`]) until the mouse moves.
	typing_hidden:     Cell<bool>,
	/// The pointer is locked ([`Win::set_pointer_lock`]).
	pointer_locked:    Cell<bool>,
	/// The resize edge under the pointer.
	edge:              Cell<Option<Edge>>,
	/// The pointer is over the frame the host draws around the content
	/// (Wayland's client-side shadow), which the app does not hear about.
	on_frame:          Cell<bool>,
	/// Previous press, for click counting.
	last_press:        Cell<Option<Press>>,
	/// Previous tap, for tap counting.
	last_tap:          Cell<Option<Press>>,
	/// A pointer press is being dispatched (drags and moves may start).
	pub pressing:      Cell<bool>,
	/// The resolved window menu, for its accelerators.
	menu:              RefCell<Vec<Entry>>,
	/// The app's name (the first title) for role labels.
	app_name:          String,
	/// The tray icon the app set.
	#[cfg(feature = "tray")]
	tray:              RefCell<Option<tray::Item>>,
	/// Its web views.
	pub webviews:      WebViews,
}

/// Opens window `id` with `options`, shown by `native` and driven by
/// `app`: its `attached` runs before this returns, its first `resized` and
/// `frame` once the server first configures it ([`Win::configure`]).
pub fn open(
	shared: &Rc<Shared>,
	id: u64,
	native: Native,
	options: &WindowOptions,
	app: Box<dyn App>,
) -> Rc<Win> {
	let win = Rc::new(Win {
		id,
		shared: Rc::clone(shared),
		native,
		resizable: options.resizable,
		client: RefCell::new(None),
		attached: Cell::new(false),
		queued: RefCell::new(Vec::new()),
		size: Cell::new(options.size.as_dsize()),
		wanted: Cell::new(options.size.as_dsize()),
		min_size: options.min_size.as_dsize(),
		configured: Cell::new(false),
		states: Cell::new(States::default()),
		delivered: Cell::new(None),
		frame_wanted: Cell::new(false),
		frame_limit: Cell::new(None),
		paced: Cell::new(true),
		unpaced: crate::Unpaced::default(),
		deadline: Cell::new(None),
		framing: Cell::new(false),
		exposed: Cell::new(false),
		caret: Cell::new(None),
		input_element: Cell::new(0),
		ime: Cell::new(true),
		composing: Cell::new(false),
		preedit: RefCell::new(String::new()),
		dropped: RefCell::new(None),
		cursor: Cell::new(Cursor::Default),
		typing_hidden: Cell::new(false),
		pointer_locked: Cell::new(false),
		edge: Cell::new(None),
		on_frame: Cell::new(false),
		last_press: Cell::new(None),
		last_tap: Cell::new(None),
		pressing: Cell::new(false),
		menu: RefCell::new(Vec::new()),
		app_name: options.title.clone(),
		#[cfg(feature = "tray")]
		tray: RefCell::new(None),
		webviews: WebViews::default(),
	});
	shared.windows.borrow_mut().push(Rc::clone(&win));
	let host = Host::new(Rc::clone(&win));
	win.client.replace(Some(Client { app, host }));
	win.attached.set(true);
	win.with_client(|app, host| app.attached(host));
	tracing::info!(
		id = win.id,
		width = options.size.w,
		height = options.size.h,
		scale = win.scale(),
		"window created"
	);
	win
}

impl Win {
	/// The Wayland part, on a Wayland compositor.
	pub const fn wayland(&self) -> Option<&wayland::Toplevel> {
		match &self.native {
			Native::Wayland(toplevel) => Some(toplevel),
			Native::X11(_) => None,
		}
	}

	/// The X11 part, on an X server.
	pub const fn x11(&self) -> Option<&x11::Toplevel> {
		match &self.native {
			Native::X11(toplevel) => Some(toplevel),
			Native::Wayland(_) => None,
		}
	}

	// ------------------------------------------------------------ callbacks

	/// Delivers an event to the app (queued when a callback is running);
	/// returns whether it was consumed. The answer to a drag event goes to
	/// the drag's source, and a drag out the app requested while handling
	/// it starts afterwards.
	pub fn dispatch(&self, event: Event) -> bool {
		if !self.attached.get() {
			return false;
		}
		let taken = self.client.borrow_mut().take();
		let Some(mut client) = taken else {
			self.queued.borrow_mut().push(Queued::Event(event));
			return false;
		};
		let server = &self.shared.server;
		let callback = crate::window_commands::Callback::enter();
		let drag = self.shared.drop.begin(&event);
		let consumed = client.app.event(&mut client.host, event);
		if drag {
			server.drop_answered(self, self.shared.drop.end());
		}
		self.restore_client(client, callback);
		server.start_pending_drag(self);
		consumed
	}

	/// Runs `f` with the app and host, then the work queued meanwhile.
	/// `None` when a callback is already running.
	fn with_client<R>(&self, f: impl FnOnce(&mut dyn App, &mut Host) -> R) -> Option<R> {
		let mut client = self.client.borrow_mut().take()?;
		let callback = crate::window_commands::Callback::enter();
		let result = f(client.app.as_mut(), &mut client.host);
		self.restore_client(client, callback);
		Some(result)
	}

	/// Puts the client back and drains queued work.
	fn restore_client(&self, client: Client, callback: crate::window_commands::Callback) {
		self.client.replace(Some(client));
		drop(callback);
		loop {
			let queued = mem::take(&mut *self.queued.borrow_mut());
			if queued.is_empty() {
				break;
			}
			for work in queued {
				match work {
					Queued::Event(event) => {
						self.dispatch(event);
					},
					Queued::Resize => self.notify_resize(),
					Queued::Wake => self.wake(),
					Queued::Close => self.destroy(),
					Queued::Menu(chosen) => self.end_menu(chosen),
				}
			}
		}
	}

	/// Delivers `event` after the current callback returns.
	pub fn post(&self, event: Event) {
		if self.client.borrow().is_some() {
			self.dispatch(event);
		} else {
			self.queued.borrow_mut().push(Queued::Event(event));
		}
	}

	/// Whether the window is open (its app attached).
	pub const fn is_open(&self) -> bool {
		self.attached.get()
	}

	/// Whether the app is attached and the server configured the window.
	pub const fn is_configured(&self) -> bool {
		self.configured.get() && self.attached.get()
	}

	/// Delivers a [`Proxy::wake`](crate::Proxy::wake).
	pub fn wake(&self) {
		if self.attached.get() && self.with_client(|app, host| app.wake(host)).is_none() {
			self.queued.borrow_mut().push(Queued::Wake);
		}
	}

	// ------------------------------------------------------------ lifetime

	/// The user asked to close the window: the app may keep it
	/// ([`Event::CloseRequested`]); otherwise it closes.
	pub fn request_close(&self) {
		if !self.dispatch(Event::CloseRequested) {
			self.close();
		}
	}

	/// Closes the window once no callback of its app is running.
	pub fn close(&self) {
		if self.client.borrow().is_none() && self.attached.get() {
			self.queued.borrow_mut().push(Queued::Close);
		} else {
			self.destroy();
		}
	}

	/// Drops the app (and with it the GPU surface), then the server's
	/// objects, and forgets the window.
	pub fn destroy(&self) {
		if !self.attached.replace(false) {
			return;
		}
		drop(self.client.borrow_mut().take());
		self.queued.borrow_mut().clear();
		#[cfg(feature = "global-input")]
		self.shared.set_input_monitor(self.id, false);
		#[cfg(feature = "sound")]
		crate::sound::stop_all();
		#[cfg(feature = "tray")]
		drop(self.tray.take());
		self.webviews.close_all();
		native!(&self.native, part => part.destroy());
		let seat = &self.shared.seat;
		for focus in [&seat.pointer_focus, &seat.keyboard_focus, &seat.text_focus] {
			if focus.get() == Some(self.id) {
				focus.set(None);
			}
		}
		if seat.repeat.get().is_some_and(|r| r.window == self.id) {
			seat.repeat.set(None);
		}
		seat.touches.borrow_mut().retain(|t| t.window != self.id);
		self.shared.windows.borrow_mut().retain(|w| w.id != self.id);
		tracing::info!(id = self.id, remaining = self.shared.windows.borrow().len(), "window closed");
	}

	// --------------------------------------------------------- configure

	/// The server configured the window: `size` in points (`None`: the
	/// window's own choice) and `states`. A size the server dictates (the
	/// states constrain it, or the server sized the window itself) is taken
	/// whole, else kept to the minimum size. Delivers resizes and
	/// full-screen changes; the first configure starts frames.
	pub fn configure(&self, size: Option<DSize>, states: States) {
		let was = self.states.replace(states);
		let free = self.floats();
		let size = match size {
			Some(size) if !free => size,
			Some(size) => size.max(self.min_size),
			None => self.wanted.get(),
		};
		let size = if free
			&& !self.configured.get()
			&& let Some(bounds) = self.wayland().and_then(wayland::Toplevel::bounds)
		{
			// The compositor places the first buffer at this size. Cap it to
			// the compositor's available space, not to an arbitrary output.
			size.min(bounds).max(self.min_size)
		} else {
			size
		};
		if !states.constrained() {
			self.wanted.set(size);
		}
		let shown = if free { self.floating_size(size) } else { size };
		self.size.set(shown);
		let first = !self.configured.replace(true);
		if was.fullscreen != states.fullscreen {
			self.dispatch(Event::Fullscreen(states.fullscreen));
		}
		if first || was.suspended != states.suspended {
			self.frame_wanted.set(true);
		}
		// A hidden window (minimized, suspended) is not the one the user is
		// in, though the compositor may leave it the keyboard: the app
		// hears it lose focus, and get it back as it shows again.
		if !first
			&& was.suspended != states.suspended
			&& self.shared.seat.keyboard_focus.get() == Some(self.id)
		{
			self.dispatch(Event::WindowFocus(!states.suspended));
		}
		// Shown again: the last frame may be gone (an unmapped X window
		// keeps no contents, and frames do not run while hidden).
		if was.suspended && !states.suspended {
			self.exposed.set(true);
		}
		if self.sync() {
			self.frame_wanted.set(true);
		}
		self.notify_resize();
	}

	/// Whether the window takes the size it wants: the server neither sizes
	/// it (X11) nor constrains it (maximized, full screen, tiled).
	const fn floats(&self) -> bool {
		!native!(&self.native, part => part.sizes_window()) && !self.states.get().constrained()
	}

	/// The size a floating window shows for the size it wants (points).
	fn floating_size(&self, wanted: DSize) -> DSize {
		native!(&self.native, part => part.floating_size(self, wanted))
	}

	/// The scale changed: a floating window takes the size its wanted size
	/// has at the new scale, then the app hears of both.
	pub fn rescaled(&self) {
		if self.floats() {
			self.size.set(self.floating_size(self.wanted.get()));
		}
		self.notify_resize();
	}

	/// Brings what the server shows around the content in line with the
	/// size, scale and states; returns whether anything changed (a frame
	/// carries it).
	fn sync(&self) -> bool {
		native!(&self.native, part => part.sync(self))
	}

	/// The corner radius of the window in points.
	pub const fn radius(&self) -> f64 {
		match self.edge_radius() {
			Some(radius) => radius,
			None => 0.0,
		}
	}

	/// The corner radius of the edge the app draws around the window
	/// ([`Host::edge_radius`]).
	pub const fn edge_radius(&self) -> Option<f64> {
		native!(&self.native, part => part.edge_radius(self))
	}

	/// Sets what the window shows behind its content.
	pub fn set_backdrop(&self, backdrop: Backdrop) {
		if native!(&self.native, part => part.set_backdrop(self, backdrop)) {
			self.frame_wanted.set(true);
		}
	}

	/// Asks the server for `decorations`.
	pub fn request_decorations(&self, decorations: Decorations) {
		native!(&self.native, part => part.request_decorations(self, decorations));
	}

	/// Whether the server draws the title bar and borders.
	pub const fn decorated(&self) -> bool {
		native!(&self.native, part => part.decorated())
	}

	/// Device pixels per point.
	pub fn scale(&self) -> f64 {
		native!(&self.native, part => part.scale(self))
	}

	/// Tells the app the new size and scale (once configured, when they
	/// changed), then renders synchronously so the server's configure is
	/// answered with a matching frame.
	pub fn notify_resize(&self) {
		if !self.configured.get() || !self.attached.get() {
			return;
		}
		self.sync();
		let (size, scale) = (self.size.get(), self.scale());
		if self.delivered.get() == Some((size, scale)) {
			return;
		}
		native!(&self.native, part => part.resized(self, size, scale));
		if self
			.with_client(|app, host| app.resized(host, size.as_size(), scale))
			.is_none()
		{
			self.queued.borrow_mut().push(Queued::Resize);
			return;
		}
		self.delivered.set(Some((size, scale)));
		self.webviews.rescale(self);
		self.run_frame();
	}

	// ------------------------------------------------------------ frames

	/// Requests a frame when the server is ready for one.
	pub fn request_frame(&self) {
		self.frame_wanted.set(true);
	}

	/// The server lost what the window showed (an X11 expose): a frame
	/// draws it all again, changed or not.
	pub fn expose(&self) {
		self.exposed.set(true);
		self.frame_wanted.set(true);
	}

	/// Whether the server lost what the window showed since the last call.
	pub const fn take_exposed(&self) -> bool {
		self.exposed.replace(false)
	}

	/// Requests a frame after `seconds`; an earlier pending deadline wins.
	pub fn request_frame_after(&self, seconds: f64) {
		if seconds <= 0.0 {
			self.request_frame();
			return;
		}
		let due = now() + seconds;
		if self.deadline.get().is_none_or(|deadline| due < deadline) {
			self.deadline.set(Some(due));
		}
	}

	/// When the loop must run this window next (`None`: when an event
	/// arrives).
	pub fn due(&self) -> Option<f64> {
		let own = self.own_due();
		match (own, self.webviews.due()) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	/// When the window's own frames and timers must run next.
	fn own_due(&self) -> Option<f64> {
		if !self.configured.get() || self.states.get().suspended {
			return self.deadline.get();
		}
		let frame = self.frame_wanted.get().then(|| self.frame_due());
		match (frame, self.deadline.get()) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	/// Frames wait for the server's pace (`true`) or run unpaced (`false`;
	/// X11 only: on Wayland frame callbacks are all that tells a covered
	/// window, so its frames stay paced). Turning unpaced, the user's cap
	/// counts from the current frame; back on paced, the server's pacing
	/// does already (each frame arms it).
	/// Returns whether frames now wait for the server's pace.
	pub fn set_paced(&self, paced: bool) -> bool {
		let paced = paced || self.wayland().is_some();
		if self.paced.replace(paced) != paced && !paced {
			self.unpaced.seed(now());
		}
		paced
	}

	/// A frame held for device setup or an unpaced retry didn't draw.
	pub fn frame_held(&self) {
		if let Some(wayland) = self.wayland() {
			wayland.frame_held();
		} else {
			self.unpaced.undo();
		}
	}

	/// When a wanted frame may run: at the server's pace, or unpaced as soon
	/// as the cap allows.
	fn frame_due(&self) -> f64 {
		let limit = self.frame_limit.get();
		if self.paced.get() {
			native!(&self.native, part => part.frame_due(limit))
		} else {
			self.unpaced.due(limit)
		}
	}

	/// Whether a wanted frame may run now ([`Self::frame_due`]).
	fn frame_ready(&self, now: f64) -> bool {
		if self.paced.get() {
			native!(&self.native, part => part.frame_ready(now, self.frame_limit.get()))
		} else {
			now >= self.unpaced.due(self.frame_limit.get())
		}
	}

	/// Starts a due frame: the deadline passed, or a frame is wanted and the
	/// server is ready for one.
	pub fn service(&self, now: f64) {
		if self.deadline.get().is_some_and(|due| due <= now) {
			self.deadline.set(None);
			self.frame_wanted.set(true);
		}
		if self.frame_wanted.get() && self.frame_ready(now) {
			self.run_frame();
		}
		self.webviews.service(self, now);
	}

	/// Runs the app's frame, paced by the server: the server's part arms its
	/// pacing before and presents (commits) after, even when the app drew
	/// nothing.
	fn run_frame(&self) {
		if !self.configured.get() || !self.attached.get() || self.states.get().suspended {
			return;
		}
		self.frame_wanted.set(false);
		let start = now();
		if !self.paced.get() {
			self.unpaced.ran(start, self.frame_limit.get());
		}
		let period = native!(&self.native, part => part.begin_frame(self, start));
		let time = FrameTime { now: start, target: start + period };
		self.framing.set(true);
		if self
			.with_client(|app, host| app.frame(host, time))
			.is_none()
		{
			// No frame ran: the cap charged none.
			self.unpaced.undo();
			self.frame_wanted.set(true);
		}
		self.unpaced.settle();
		self.framing.set(false);
		// Web view geometry no present carried (placed outside the frame's
		// present), committed once for the window's commit that ends it.
		self.webviews.flush();
		native!(&self.native, part => part.end_frame());
	}

	/// Changes that wait for the window's next commit (web view geometry)
	/// were made: outside the app's frame, which commits after it, one is
	/// asked for.
	#[cfg(feature = "webview")]
	pub fn commit_soon(&self) {
		if let Some(wayland) = self.wayland() {
			wayland.web_commit_needed();
		}
		if !self.framing.get() {
			self.request_frame();
		}
	}

	// ------------------------------------------------------------ window

	/// Asks for a content size (points); applied right away unless the
	/// server dictates the size (maximized, full screen, tiled).
	pub fn set_content_size(&self, size: DSize) {
		self.request_geometry(None, size);
	}

	/// Asks for a content size (points) and, with `at`, the content's
	/// top-left corner on the screen, in one request to the server: the
	/// size applies right away unless the server dictates it (maximized,
	/// full screen, tiled).
	fn request_geometry(&self, at: Option<DVec2>, size: DSize) {
		let size = size.max(self.min_size);
		self.wanted.set(size);
		let free = !self.states.get().constrained();
		let size = if free { self.floating_size(size) } else { size };
		native!(&self.native, part => part.request_geometry(self, at, free.then_some(size)));
		if free {
			self.size.set(size);
			if self.client.borrow().is_none() {
				self.queued.borrow_mut().push(Queued::Resize);
			} else {
				self.notify_resize();
			}
		}
	}

	/// Enters or leaves full screen.
	pub fn toggle_fullscreen(&self) {
		let on = !self.states.get().fullscreen;
		native!(&self.native, part => part.set_fullscreen(on));
	}

	/// Maximizes or restores.
	pub fn toggle_maximized(&self) {
		let states = self.states.get();
		if states.fullscreen {
			return;
		}
		native!(&self.native, part => part.set_maximized(!states.maximized));
	}

	/// Maximizes the window unless it is in full screen or maximized.
	pub fn maximize(&self) {
		let states = self.states.get();
		if !states.fullscreen && !states.maximized {
			native!(&self.native, part => part.set_maximized(true));
		}
	}

	/// While the window is maximized (not in full screen), where it restores
	/// to: the content size it asks for unconstrained and its content's
	/// top-left corner, as no server tells where it would put it.
	pub fn restored_place(&self) -> Option<(DSize, DVec2)> {
		let states = self.states.get();
		(states.maximized && !states.fullscreen).then(|| {
			let frame = self.frame();
			(self.wanted.get(), frame.origin())
		})
	}

	/// Minimizes the window (the server may ignore it).
	pub fn minimize(&self) {
		native!(&self.native, part => part.minimize());
	}

	/// Sets the window title.
	pub fn set_title(&self, title: &str) {
		native!(&self.native, part => part.set_title(title));
	}

	/// Asks the server to raise and focus the window; servers that refuse
	/// to move focus mark it as wanting attention.
	pub fn activate(&self) {
		native!(&self.native, part => part.activate(self));
	}

	/// Opens the server's window menu at `at` for the press being handled.
	pub fn show_window_menu(&self, at: DVec2) {
		if self.pressing.get() {
			native!(&self.native, part => part.show_window_menu(self, at));
		}
	}

	/// Moves the window with the pointer from the press being handled; the
	/// server takes the pointer, so the buttons count as released.
	pub fn begin_move(&self) {
		if !self.pressing.get() || self.states.get().fullscreen {
			return;
		}
		if native!(&self.native, part => part.begin_move(self)) {
			self.shared.seat.buttons.set(0);
		}
	}

	/// Keeps the screen awake while `keep`.
	pub fn prevent_sleep(&self, keep: Option<KeepAwake>) {
		native!(&self.native, part => part.prevent_sleep(keep));
	}

	/// Rings the system bell.
	pub fn beep(&self) {
		native!(&self.native, part => part.beep());
	}

	/// Whether the display server supports runtime window icon updates.
	pub fn supports_icon(&self) -> bool {
		native!(&self.native, part => part.supports_icon())
	}

	/// Updates the window's icon to `png` (`None` restores the default bundled
	/// app icon).
	pub fn set_icon(&self, png: Option<&'static [u8]>) {
		native!(&self.native, part => part.set_icon(png));
	}

	/// Shows the window, raising and focusing it when `activate`.
	pub fn show(&self, activate: bool) {
		native!(&self.native, part => part.show(self, activate));
	}

	/// Hides the window as far as the server lets clients.
	pub fn hide(&self) {
		native!(&self.native, part => part.hide(self));
	}

	/// Moves and resizes the window to `frame` (screen points): the server
	/// places it where it can be placed (X11, Wayland layer surfaces), and
	/// the size applies as [`set_content_size`](Self::set_content_size)'s.
	pub fn set_frame(&self, frame: DRect) {
		let at = frame.origin();
		self.request_geometry(Some(at), DSize { w: frame.w, h: frame.h });
	}

	/// Moves the content's top-left corner without requesting a size.
	pub fn set_position(&self, at: DVec2) {
		native!(&self.native, part => part.request_geometry(self, Some(at), None));
	}

	/// Gives the window the keyboard.
	pub fn make_key(&self) {
		native!(&self.native, part => part.make_key(self));
	}

	/// Gives the keyboard back after [`make_key`](Self::make_key).
	pub fn resign_key(&self) {
		native!(&self.native, part => part.resign_key(self));
	}

	/// Lets the pointer pass through the window (`on`: an empty input
	/// region) or takes it again everywhere.
	pub fn set_click_through(&self, on: bool) {
		self.set_input_region(on.then_some(&[]));
	}

	/// Where the window takes pointer and touch input (view points): the
	/// whole window (`None`) or the union of `rects`; a repeat of the
	/// current region costs nothing.
	pub fn set_input_region(&self, rects: Option<&[DRect]>) {
		native!(&self.native, part => part.set_input_region(rects));
	}

	/// The content area in screen points (at the origin where the server
	/// hides it).
	pub fn frame(&self) -> DRect {
		native!(&self.native, part => part.frame(self))
	}

	/// Whether web view changes show with the app's next presented frame.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		native!(&self.native, part => part.webviews_in_step())
	}

	/// Whether web views can show translucent.
	#[cfg(feature = "webview")]
	pub fn webview_alpha(&self) -> bool {
		native!(&self.native, part => part.webview_alpha())
	}

	/// Installs `menu`'s accelerators (Linux shows no menu bar).
	pub fn set_menu(&self, menu: Option<&Menu>) {
		*self.menu.borrow_mut() =
			menu.map_or_default(|menu| resolve(menu, Target::Linux, &self.app_name));
	}

	/// Ends a context menu the app drew in its document: runs `chosen` as
	/// [`run_command`](Self::run_command) does, then delivers
	/// [`Event::MenuClosed`]; after the current callback when one is running.
	pub fn end_menu(&self, chosen: Option<Command>) {
		if !self.attached.get() {
			return;
		}
		if self.client.borrow().is_none() {
			self.queued.borrow_mut().push(Queued::Menu(chosen));
			return;
		}
		if let Some(command) = chosen {
			self.run_command(command);
		}
		self.dispatch(Event::MenuClosed);
	}

	/// Shows `tray` as the window's tray icon in place of the one it had,
	/// or removes the icon (`None`); the icon goes with the window.
	#[cfg(feature = "tray")]
	pub fn set_tray(&self, tray: Option<&Tray>) {
		let mut shown = self.tray.borrow_mut();
		let Some(tray) = tray else {
			*shown = None;
			return;
		};
		if shown.as_ref().is_some_and(|item| item.update(tray)) {
			return;
		}
		let dark = self.shared.settings.get().dark;
		*shown = tray::Item::show(&self.shared.waker, self.id, &self.app_name, tray, dark);
	}

	/// The desktop's color scheme is `dark` or light: the tray icon's
	/// template images are drawn for it.
	#[cfg(feature = "tray")]
	pub fn tray_scheme(&self, dark: bool) {
		if let Some(item) = &*self.tray.borrow() {
			item.set_dark(dark);
		}
	}

	/// Runs a menu command: [`Event::Menu`] for app actions; roles are
	/// performed (Edit roles arrive as [`Event::Command`]).
	pub fn run_command(&self, command: Command) {
		let role = match command {
			Command::Id(id) => {
				self.dispatch(Event::Menu(id));
				return;
			},
			Command::Role(role) => role,
		};
		let edit = match role {
			Role::Undo => EditCommand::Undo,
			Role::Redo => EditCommand::Redo,
			Role::Cut => EditCommand::Cut,
			Role::Copy => EditCommand::Copy,
			Role::Paste => EditCommand::Paste,
			Role::SelectAll => EditCommand::SelectAll,
			Role::Minimize => {
				self.minimize();
				return;
			},
			Role::Close => {
				self.request_close();
				return;
			},
			Role::Quit => {
				self.shared.quitting.set(true);
				return;
			},
			Role::ToggleFullScreen => {
				self.toggle_fullscreen();
				return;
			},
			_ => return,
		};
		self.dispatch(Event::Command(edit));
	}

	// ------------------------------------------------------------ keyboard

	/// The window gained or lost keyboard focus.
	pub fn keyboard_focus(&self, focused: bool) {
		let seat = &self.shared.seat;
		if !focused {
			self.pointer_unlocked();
			if seat.repeat.get().is_some_and(|r| r.window == self.id) {
				seat.repeat.set(None);
			}
			if let Some(xkb) = seat.xkb.borrow_mut().as_mut() {
				xkb.reset_compose();
			}
			self.end_composition();
		}
		self.webviews.window_focus(focused);
		self.dispatch(Event::WindowFocus(focused));
	}

	/// A key transition of evdev key `code` (`repeat`: a repeat of the key
	/// held, the client's or the server's): [`Event::Key`] first, then
	/// (unconsumed key-downs) the menu's accelerators, the Edit-menu and
	/// clipboard equivalents, the text field's key bindings, F11 full
	/// screen, and typed text.
	pub fn key(&self, code: u32, down: bool, repeat: bool) {
		if down {
			self.dropped.take();
		}
		let seat = &self.shared.seat;
		let held = seat.held.get();
		let (key, unshifted, chars, repeats) = {
			let xkb = seat.xkb.borrow();
			let Some(xkb) = xkb.as_ref() else {
				return;
			};
			let key = xkb.key(code, held);
			(key, xkb.unshifted(code), xkb.characters(code, key), xkb.repeats(code))
		};
		if down && !repeat {
			let (rate, delay) = seat.repeat_info.get();
			seat
				.repeat
				.set((repeats && rate > 0).then(|| super::shared::Repeat {
					code,
					window: self.id,
					due: now() + f64::from(delay) / 1000.0,
					interval: 1.0 / f64::from(rate),
				}));
		} else if !down && seat.repeat.get().is_some_and(|r| r.code == code) {
			seat.repeat.set(None);
		}
		let mods = held.modifiers(Keymap::Pc);
		if self.webviews.keyed() && self.key_to_page(code, down, key, held) {
			return;
		}
		let at = super::keyboard::virtual_key(code);
		let consumed =
			self.dispatch(Event::Key { key, code: at, unshifted, chars, mods, repeat, down });
		if !down {
			return;
		}
		if consumed {
			if let Some(xkb) = seat.xkb.borrow_mut().as_mut() {
				xkb.reset_compose();
			}
			return;
		}
		// Chords by their US keys on non-Latin layouts (Ctrl+С copies).
		let chord = crate::input::latin_key(key, at);
		let accelerated = find_accelerator(&self.menu.borrow(), chord, mods, Keymap::Pc).cloned();
		let page = self.webviews.keyed();
		// A focused page edits its own text: the Edit menu's roles reach it
		// as their keys, like the first responder on macOS.
		let edits_page = page
			&& matches!(
				accelerated,
				Some(Command::Role(
					Role::Undo | Role::Redo | Role::Cut | Role::Copy | Role::Paste | Role::SelectAll
				))
			);
		if let Some(command) = accelerated
			&& !edits_page
		{
			self.run_command(command);
			return;
		}
		if page {
			if key == Key::F(11) && held == Held::default() {
				self.toggle_fullscreen();
			} else {
				self.chord_to_page(code, held);
			}
			return;
		}
		let text_input = if self.caret.get().is_some() {
			TextInput::On
		} else {
			TextInput::Off
		};
		match conventions::binding(chord, held, Keymap::Pc, text_input) {
			Some(Binding::Menu(command)) => {
				self.dispatch(Event::Command(command));
				return;
			},
			Some(Binding::Text(command)) => {
				if let Some(command) = command {
					self.dispatch(Event::Command(command));
				}
				return;
			},
			None => {},
		}
		if let Some(command) = conventions::clipboard_command(chord, held) {
			self.dispatch(Event::Command(command));
			return;
		}
		if key == Key::F(11) && held == Held::default() {
			self.toggle_fullscreen();
			return;
		}
		if text_input == TextInput::On && !held.ctrl && !held.alt && !held.meta {
			self.type_key(code);
		}
	}

	/// Hands a key to the focused page; `false` when the app takes it
	/// first: chords with Ctrl, Alt or Super and function keys go through
	/// the app's key handling and menu accelerators, reaching the page only
	/// when neither uses them. So does a plain Escape where the page's look
	/// says so ([`crate::WebViewLook::escapes`]).
	fn key_to_page(&self, code: u32, down: bool, key: Key, held: Held) -> bool {
		let seat = &self.shared.seat;
		let (sym, text) = {
			let xkb = seat.xkb.borrow();
			let Some(xkb) = xkb.as_ref() else {
				return false;
			};
			let text = xkb.characters(code, key);
			(xkb.sym(code), (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text))
		};
		let function = (xkbcommon_dl::keysyms::F1..=xkbcommon_dl::keysyms::F35).contains(&sym);
		let escape = sym == xkbcommon_dl::keysyms::Escape && !held.shift && self.webviews.escapes();
		if down && (held.ctrl || held.alt || held.meta || function || escape) {
			return false;
		}
		self.webviews.key(self, code, sym, down, text, held)
	}

	/// A chord the app left unused reaches the focused page.
	fn chord_to_page(&self, code: u32, held: Held) {
		let sym = match self.shared.seat.xkb.borrow().as_ref() {
			Some(xkb) => xkb.sym(code),
			None => return,
		};
		self.webviews.key(self, code, sym, true, None, held);
	}

	/// Types evdev key `code` into the focused field through compose
	/// sequences: a sequence in progress shows as preedit.
	fn type_key(&self, code: u32) {
		let typed = self
			.shared
			.seat
			.xkb
			.borrow_mut()
			.as_mut()
			.map(|xkb| xkb.typed(code));
		match typed {
			Some(super::keyboard::Typed::Text(text)) => {
				self.end_composition();
				self.dispatch(Event::Text(text));
			},
			Some(super::keyboard::Typed::Composing(keys)) => {
				self.composing.set(true);
				self.dropped.take();
				keys.clone_into(&mut self.preedit.borrow_mut());
				let end = keys.len();
				self.dispatch(Event::Preedit { text: keys, cursor: Some((end, end)) });
			},
			Some(super::keyboard::Typed::Nothing) | None => self.end_composition(),
		}
	}

	/// Clears a shown preedit.
	fn end_composition(&self) {
		self.preedit.borrow_mut().clear();
		if self.composing.replace(false) {
			self.dispatch(Event::Preedit { text: String::new(), cursor: None });
		}
	}

	// ------------------------------------------------------------ text input

	/// Focuses (`Some`) or blurs text input: enables the input method with
	/// the caret rect, or disables it.
	pub fn set_text_input(&self, input: Option<(u64, DRect)>) {
		let (element, caret) = match input {
			Some((element, caret)) => (element, Some(caret)),
			None => (0, None),
		};
		self.input_element.set(element);
		self.caret.set(caret);
		if caret.is_none() {
			self.end_composition();
		}
		self.sync_text_input();
	}

	/// Clears any active composition and resets compose state when the
	/// backend restarts the input method for a different field. The input
	/// method's commit of the dropped text on the way goes nowhere
	/// ([`Win::ime_done`]).
	pub fn reset_composition(&self) {
		if self.composing.get() {
			self.dropped.replace(Some(self.preedit.take()));
		}
		if let Some(xkb) = self.shared.seat.xkb.borrow_mut().as_mut() {
			xkb.reset_compose();
		}
		self.end_composition();
	}

	/// Turns the input method on (the default) or off for focused fields; a
	/// composition in progress ends.
	pub fn set_ime(&self, on: bool) {
		if self.ime.replace(on) == on {
			return;
		}
		if !on {
			self.end_composition();
		}
		self.sync_text_input();
	}

	/// Ends the composition in progress without committing it: the app
	/// committed it itself. The input method goes off and on again for the
	/// field (Wayland's text input disabled and enabled, the X11 input
	/// context's focus taken and given back, a compose sequence reset),
	/// which starts it afresh; the input method's commit of the dropped text
	/// on the way goes nowhere ([`Win::ime_done`]).
	pub fn discard_composition(&self) {
		if !self.composing.get() || !self.ime.get() {
			return;
		}
		let text = self.preedit.take();
		self.dropped.replace(Some(text));
		if let Some(xkb) = self.shared.seat.xkb.borrow_mut().as_mut() {
			xkb.reset_compose();
		}
		self.end_composition();
		self.ime.set(false);
		self.sync_text_input();
		self.ime.set(true);
		self.sync_text_input();
	}

	/// Tells the input method whether a field is focused here, and where.
	pub fn sync_text_input(&self) {
		native!(&self.native, part => part.sync_text_input(self));
	}

	/// The input method's commit, then its new preedit (byte offsets of its
	/// cursor; negative: hidden). The first `done` after
	/// [`Win::discard_composition`] drops a commit of the text it dropped:
	/// the input method's echo of what the app committed itself. A commit
	/// that was a chord ([`Win::chord_commit`]) goes through [`Win::key`]
	/// as its key instead of being typed.
	pub fn ime_done(&self, preedit: Option<(String, i32, i32)>, commit: Option<String>) {
		// An empty `done` (one per disable and enable, say) may come before
		// the echo: only one that carries something forgets the dropped text.
		let empty = commit.as_ref().is_none_or(String::is_empty)
			&& preedit.as_ref().is_none_or(|(text, ..)| text.is_empty());
		let dropped = if empty { None } else { self.dropped.take() };
		if let Some(text) = commit.filter(|t| !t.is_empty() && dropped.as_ref() != Some(t)) {
			if let Some(code) = self.chord_commit(&text) {
				self.key(code, true, false);
				self.key(code, false, false);
			} else {
				self.end_composition();
				self.dispatch(Event::Text(text));
			}
		}
		match preedit.filter(|(text, ..)| !text.is_empty()) {
			Some((text, begin, end)) => {
				self.composing.set(true);
				text.clone_into(&mut self.preedit.borrow_mut());
				let cursor = preedit_cursor(&text, begin, end);
				self.dispatch(Event::Preedit { text, cursor });
			},
			None => self.end_composition(),
		}
	}

	/// The evdev key of an input method's commit of `text` when the commit
	/// was a chord: one character, committed with no composition open while
	/// the compositor reports Ctrl, Alt or Super held. Input methods that
	/// commit the plain keys they leave alone as text (`IBus` on Wayland,
	/// ibus/ibus#2940) judge "plain" by their own view of the modifiers; when
	/// that view misses the Ctrl the compositor reports, Ctrl+X arrives as
	/// an `x` typed over the selection it was meant to cut.
	pub(super) fn chord_commit(&self, text: &str) -> Option<u32> {
		let mut chars = text.chars();
		let (Some(ch), None) = (chars.next(), chars.next()) else {
			return None;
		};
		let held = self.shared.seat.held.get();
		if self.composing.get() || !(held.ctrl || held.alt || held.meta) {
			return None;
		}
		self.shared.seat.xkb.borrow().as_ref()?.code_of(ch)
	}

	// ------------------------------------------------------------ pointer

	/// The pointer entered the content, or the host's frame around it
	/// (`on_frame`), at `pos` (relative to the content).
	pub fn pointer_enter(&self, pos: DVec2, on_frame: bool) {
		self.on_frame.set(on_frame);
		self.apply_cursor(self.shown_cursor());
		self.pointer_motion(pos);
	}

	/// The pointer left the content or the frame (the app hears only the
	/// former).
	pub fn pointer_leave(&self) {
		self.edge.set(None);
		self.typing_hidden.set(false);
		if !self.on_frame.replace(false) {
			self.dispatch(Event::PointerLeave);
		}
	}

	/// The cursor to show: none while typing hides it, a resize arrow over
	/// a resize handle, else the app's.
	pub fn shown_cursor(&self) -> Cursor {
		if self.typing_hidden.get() || self.pointer_locked.get() {
			return Cursor::None;
		}
		self
			.edge
			.get()
			.map_or_else(|| self.cursor.get(), Edge::cursor)
	}

	/// Shows `cursor` while the pointer is over the window.
	pub fn apply_cursor(&self, cursor: Cursor) {
		native!(&self.native, part => part.apply_cursor(self, cursor));
	}

	/// Hides the pointer over the window until the mouse moves (typing).
	pub fn hide_pointer(&self) {
		if !self.typing_hidden.replace(true) && self.shared.seat.pointer_focus.get() == Some(self.id)
		{
			self.apply_cursor(Cursor::None);
		}
	}

	/// Shows `cursor` over the window.
	pub fn set_cursor(&self, cursor: Cursor) {
		self.cursor.set(cursor);
		if self.shared.seat.pointer_focus.get() == Some(self.id) {
			self.apply_cursor(self.shown_cursor());
		}
	}

	/// Locks the pointer (`on`): hidden, held in the window, its moves
	/// delivered as [`Event::PointerDelta`] (X11: confined by a grab and
	/// put back in the middle after each move; Wayland: the pointer
	/// constraints and relative pointer protocols); or frees it. Whether it
	/// changed; a compositor without the protocols takes no lock.
	pub fn set_pointer_lock(&self, on: bool) -> bool {
		if self.pointer_locked.get() == on {
			return false;
		}
		if !native!(&self.native, part => part.set_pointer_lock(self, on)) && on {
			tracing::debug!("the display server takes no pointer lock");
			return false;
		}
		self.pointer_locked.set(on);
		self.apply_cursor(self.shown_cursor());
		true
	}

	/// The locked pointer moved `dx`, `dy` points.
	pub fn pointer_delta(&self, dx: f64, dy: f64) {
		if dx == 0.0 && dy == 0.0 {
			return;
		}
		let mods = self.shared.seat.held.get().modifiers(Keymap::Pc);
		self.dispatch(Event::PointerDelta { dx, dy, mods });
	}

	/// The server ended the lock (focus moved away).
	pub fn pointer_unlocked(&self) {
		if self.pointer_locked.replace(false) {
			native!(&self.native, part => part.set_pointer_lock(self, false));
			self.apply_cursor(self.shown_cursor());
			self.dispatch(Event::PointerUnlocked);
		}
	}

	/// The resize edge at `pos` (relative to the content) when the window
	/// resizes from its own edges (the server draws no decorations, the
	/// window is resizable, neither maximized nor full screen, and no
	/// button is held): where the server's part says.
	fn edge_at(&self, pos: DVec2) -> Option<Edge> {
		let states = self.states.get();
		if self.decorated()
			|| !self.resizable
			|| states.maximized
			|| states.fullscreen
			|| self.shared.seat.buttons.get() != 0
		{
			return None;
		}
		native!(&self.native, part => part.edge_at(self, pos, self.on_frame.get()))
	}

	/// Pointer motion to `pos` (relative to the content, outside it over
	/// the host's frame, which the app does not hear about).
	pub fn pointer_motion(&self, pos: DVec2) {
		if self.pointer_locked.get() {
			native!(&self.native, part => part.locked_motion(self, pos));
			return;
		}
		let seat = &self.shared.seat;
		let moved = seat.pointer_pos.replace(pos) != pos;
		let shown = moved && self.typing_hidden.replace(false);
		let edge = self.edge_at(pos);
		if self.edge.replace(edge) != edge || shown {
			self.apply_cursor(self.shown_cursor());
		}
		if edge.is_some() || self.on_frame.get() {
			return;
		}
		let mods = seat.held.get().modifiers(Keymap::Pc);
		self.dispatch(Event::PointerMove {
			pos: pos.as_vec2(),
			pressed: seat.buttons.get() != 0,
			pointer: Pointer::MOUSE,
			mods,
		});
	}

	/// A mouse button (evdev `code`) was pressed or released.
	pub fn pointer_button(&self, code: u32, pressed: bool) {
		let seat = &self.shared.seat;
		let Some(&(_, button, bit)) = BUTTONS.iter().find(|(c, ..)| *c == code) else {
			return;
		};
		let pos = seat.pointer_pos.get();
		let mods = seat.held.get().modifiers(Keymap::Pc);
		if pressed {
			if let Some(edge) = self.edge.get()
				&& button == PointerButton::Primary
			{
				native!(&self.native, part => part.begin_resize(self, edge));
				return;
			}
			if self.on_frame.get() {
				return;
			}
			// A press into the app hands the keyboard back, as on macOS; the
			// side buttons (history, even over a page) leave it where it is.
			if !matches!(button, PointerButton::Back | PointerButton::Forward) {
				self.webviews.blur();
			}
			seat.buttons.update(|held| held | bit);
			let press = Press::next(self.last_press.get(), now(), pos, button, MULTI_CLICK);
			self.last_press.set(Some(press));
			self.pressing.set(true);
			self.dispatch(Event::PointerDown {
				pos: pos.as_vec2(),
				button,
				clicks: press.clicks,
				pointer: Pointer::MOUSE,
				mods,
			});
			self.pressing.set(false);
		} else {
			if seat.buttons.get() & bit == 0 {
				return;
			}
			seat.buttons.update(|held| held & !bit);
			self.dispatch(Event::PointerUp {
				pos: pos.as_vec2(),
				button,
				pointer: Pointer::MOUSE,
				mods,
			});
		}
	}

	/// The end of a pointer frame over a page: the page takes the scroll it
	/// carried ([`page_scroll`]) when it takes the wheel, else the app.
	pub fn web_pointer_frame(&self, axes: Axes) {
		let (dx, dy, step) = page_scroll(axes);
		if !self.webviews.scroll(self, dx, dy, step) {
			self.pointer_frame(axes);
		}
	}

	/// The end of a pointer frame: the scroll it carried, stamped with the
	/// server's time of its axis events ([`Host::event_time`]), which a
	/// client's kinetic scrolling measures the fingers' velocity by.
	pub fn pointer_frame(&self, axes: Axes) {
		let seat = &self.shared.seat;
		seat.event_time.set(axes.time.and_then(event_time));
		self.scroll_frame(axes);
		seat.event_time.set(None);
	}

	/// Dispatches the scroll of a pointer frame (none over the frame); Shift
	/// turns a vertical wheel horizontal, as on Windows.
	fn scroll_frame(&self, axes: Axes) {
		if self.on_frame.get() {
			return;
		}
		let seat = &self.shared.seat;
		let pos = seat.pointer_pos.get();
		let held = seat.held.get();
		let mods = held.modifiers(Keymap::Pc);
		if axes.wheel {
			let (mut dx, mut dy) =
				(notches(axes.steps.0, axes.dx) * NOTCH, notches(axes.steps.1, axes.dy) * NOTCH);
			if held.ctrl && !held.alt && dx == 0.0 && dy != 0.0 {
				self.dispatch(Event::Magnify {
					pos:   pos.as_vec2(),
					delta: conventions::wheel_magnification(dy),
					phase: ScrollPhase::None,
				});
				return;
			}
			if held.shift && dx == 0.0 {
				(dx, dy) = (dy, 0.0);
			}
			self.dispatch(Event::Scroll {
				pos: pos.as_vec2(),
				dx,
				dy,
				precise: false,
				phase: ScrollPhase::None,
				momentum: ScrollPhase::None,
				mods,
			});
			return;
		}
		let phase = if !axes.finger {
			ScrollPhase::None
		} else if axes.stopped {
			seat.scrolling.set(false);
			ScrollPhase::Ended
		} else if seat.scrolling.replace(true) {
			ScrollPhase::Changed
		} else {
			ScrollPhase::Began
		};
		self.dispatch(Event::Scroll {
			pos: pos.as_vec2(),
			dx: axes.dx,
			dy: axes.dy,
			precise: true,
			phase,
			momentum: ScrollPhase::None,
			mods,
		});
	}

	/// A touchpad pinch began, moved or ended (`scale` and `rotation`
	/// cumulative since it began).
	pub fn pinch(&self, phase: ScrollPhase, scale: f64, rotation: f64) {
		let seat = &self.shared.seat;
		let pos = seat.pointer_pos.get();
		if phase == ScrollPhase::Began {
			seat.pinch_scale.set(1.0);
			seat.pinch_rotation.set(0.0);
		}
		let (last_scale, last_rotation) = (seat.pinch_scale.get(), seat.pinch_rotation.get());
		let (scale, rotation) = if phase == ScrollPhase::Changed {
			(scale, rotation)
		} else {
			(last_scale, last_rotation)
		};
		seat.pinch_scale.set(scale);
		seat.pinch_rotation.set(rotation);
		let pos = pos.as_vec2();
		self.dispatch(Event::Magnify { pos, delta: scale / last_scale - 1.0, phase });
		self.dispatch(Event::Rotate { pos, degrees: rotation - last_rotation, phase });
	}

	/// A three-finger touchpad swipe began, moved by `(dx, dy)` or ended.
	pub fn swipe(&self, phase: ScrollPhase, dx: f64, dy: f64) {
		let pos = self.shared.seat.pointer_pos.get();
		self.dispatch(Event::FingerSwipe { pos: pos.as_vec2(), dx, dy, phase });
	}

	// ------------------------------------------------------------ touch

	/// A finger touched down.
	pub fn touch_down(&self, id: i32, pos: DVec2) {
		let seat = &self.shared.seat;
		let primary = seat.touches.borrow().is_empty();
		seat
			.touches
			.borrow_mut()
			.push(Touch { id, window: self.id, pos, primary, web: None });
		let clicks = if primary {
			let tap = Press::next(
				self.last_tap.get(),
				now(),
				pos,
				PointerButton::Primary,
				MULTI_CLICK.for_taps(),
			);
			self.last_tap.set(Some(tap));
			tap.clicks
		} else {
			1
		};
		let mods = seat.held.get().modifiers(Keymap::Pc);
		self.dispatch(Event::PointerDown {
			pos: pos.as_vec2(),
			button: PointerButton::Primary,
			clicks,
			pointer: touch_pointer(id, primary, 0.5),
			mods,
		});
	}

	/// A finger moved.
	pub fn touch_motion(&self, touch: Touch) {
		let mods = self.shared.seat.held.get().modifiers(Keymap::Pc);
		self.dispatch(Event::PointerMove {
			pos: touch.pos.as_vec2(),
			pressed: true,
			pointer: touch_pointer(touch.id, touch.primary, 0.5),
			mods,
		});
	}

	/// A finger lifted.
	pub fn touch_up(&self, touch: Touch) {
		let mods = self.shared.seat.held.get().modifiers(Keymap::Pc);
		self.dispatch(Event::PointerUp {
			pos: touch.pos.as_vec2(),
			button: PointerButton::Primary,
			pointer: touch_pointer(touch.id, touch.primary, 0.0),
			mods,
		});
	}

	/// The server took touch `id` away.
	pub fn touch_cancel(&self, id: i32) {
		self.dispatch(Event::PointerCancel { id: TOUCH_IDS + id.unsigned_abs() });
	}

	// ------------------------------------------------------------ drags

	/// The drag out of this window ended with `op`: the button release the
	/// drag took (`buttons` held as it started) arrives first, then
	/// [`Event::DragEnded`].
	pub fn drag_ended(&self, buttons: u8, op: Option<crate::DropOp>) {
		let seat = &self.shared.seat;
		seat.buttons.set(0);
		let pos = seat.pointer_pos.get().as_vec2();
		let mods = seat.held.get().modifiers(Keymap::Pc);
		for &(_, button, bit) in &BUTTONS {
			if buttons & bit != 0 {
				self.dispatch(Event::PointerUp { pos, button, pointer: Pointer::MOUSE, mods });
			}
		}
		self.dispatch(Event::DragEnded(op));
	}
}

/// The whole device units `rect` (points) covers at `scale`, rounded
/// outward, as `[x, y, width, height]`; `None` when it covers none.
pub fn outward(rect: &DRect, scale: f64) -> Option<[i32; 4]> {
	if rect.w <= 0.0 || rect.h <= 0.0 {
		return None;
	}
	let lo = (rect.origin() * scale).floor();
	let hi = (rect.max() * scale).ceil();
	(hi.x > lo.x && hi.y > lo.y).then_some([
		lo.x as i32,
		lo.y as i32,
		(hi.x - lo.x) as i32,
		(hi.y - lo.y) as i32,
	])
}

/// Negative offsets hide the preedit cursor; otherwise both ends are byte
/// offsets into the text, including for a backwards selection.
fn preedit_cursor(text: &str, begin: i32, end: i32) -> Option<(usize, usize)> {
	let offset = |v| usize::try_from(v).ok().map(|v| text.floor_char_boundary(v));
	Some((offset(begin)?, offset(end)?))
}

/// Wheel notches of a scroll axis: its high-resolution steps (120 per
/// notch), else its value in the server's units (10 per notch).
fn notches(steps: i32, value: f64) -> f64 {
	if steps == 0 {
		value / 10.0
	} else {
		f64::from(steps) / 120.0
	}
}

/// The scroll of a pointer frame over a page, in points: a wheel's notches,
/// as far as the app would scroll them, for the engine to animate; any other
/// source's travel as it came, a gesture the page follows directly.
fn page_scroll(axes: Axes) -> (f64, f64, WheelStep) {
	if axes.wheel {
		(
			notches(axes.steps.0, axes.dx) * NOTCH,
			notches(axes.steps.1, axes.dy) * NOTCH,
			WheelStep::Notch,
		)
	} else {
		(axes.dx, axes.dy, WheelStep::Gesture)
	}
}

/// The [`Pointer`] of touch point `id`.
const fn touch_pointer(id: i32, primary: bool, pressure: f32) -> Pointer {
	Pointer {
		kind: PointerType::Touch,
		id: TOUCH_IDS + id.unsigned_abs(),
		pressure,
		tilt: Vec2::ZERO,
		primary,
		eraser: false,
		activating: false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn preedit_cursor_respects_character_boundaries_and_hidden_offsets() {
		let text = "にほん";
		assert_eq!(preedit_cursor(text, 1, 5), Some((0, 3)));
		assert_eq!(preedit_cursor(text, 12, 6), Some((text.len(), 6)));
		assert_eq!(preedit_cursor(text, -1, 3), None);
		assert_eq!(preedit_cursor(text, 3, -1), None);
	}

	#[test]
	fn high_resolution_wheel_steps_scroll_their_fraction_of_a_notch() {
		// A free-spinning or high-resolution wheel (G502, MX Master) sends
		// many small `axis_value120` steps: eight 15-step events travel one
		// notch, not eight.
		let travel: f64 = (0..8).map(|_| notches(15, 1.25) * NOTCH).sum();
		assert!((travel - NOTCH).abs() < 1e-9, "{travel}");
		assert!((notches(-240, -20.0) + 2.0).abs() < 1e-9);
		// No steps in the frame (an axis value alone): 10 a notch.
		assert!((notches(0, 10.0) - 1.0).abs() < 1e-9);
	}

	#[test]
	fn pages_get_wheels_as_notches_and_touchpads_as_gestures() {
		let wheel = Axes { dy: 10.0, steps: (0, 120), wheel: true, ..Axes::default() };
		assert_eq!(page_scroll(wheel), (0.0, NOTCH, WheelStep::Notch));
		let finger = Axes { dx: -1.5, dy: 3.25, finger: true, ..Axes::default() };
		assert_eq!(page_scroll(finger), (-1.5, 3.25, WheelStep::Gesture));
		// A knob or X11 touchpad: neither a wheel nor a finger.
		let continuous = Axes { dy: 3.25, ..Axes::default() };
		assert_eq!(page_scroll(continuous), (0.0, 3.25, WheelStep::Gesture));
	}

	#[test]
	fn the_resize_band_puts_corners_before_edges() {
		let size = DSize { w: 100.0, h: 50.0 };
		assert_eq!(Edge::within(DVec2 { x: 1.0, y: 1.0 }, size), Some(Edge::TopLeft));
		assert_eq!(Edge::within(DVec2 { x: 99.0, y: 49.0 }, size), Some(Edge::BottomRight));
		assert_eq!(Edge::within(DVec2 { x: 50.0, y: 49.0 }, size), Some(Edge::Bottom));
		assert_eq!(Edge::within(DVec2 { x: 50.0, y: 25.0 }, size), None);
	}

	#[test]
	fn input_rects_round_outward_to_whole_units() {
		let rect = DRect { x: 10.4, y: 5.5, w: 20.2, h: 0.1 };
		assert_eq!(outward(&rect, 1.0), Some([10, 5, 21, 1]));
		assert_eq!(outward(&rect, 2.0), Some([20, 11, 42, 1]));
		let empty = DRect { x: 3.0, y: 3.0, w: 0.0, h: 8.0 };
		assert_eq!(outward(&empty, 1.5), None, "an empty rect covers nothing");
	}
}

//! A window's top-level X window and what the server and window manager do
//! for it: creation with the ICCCM and EWMH properties, configures and
//! states, frame pacing, decorations through `_MOTIF_WM_HINTS`, moves and
//! resizes through `_NET_WM_MOVERESIZE`, activation, the SYNC counter of
//! interactive resizes, cursors and screen saver suspension.
//!
//! Desktop accessories ask the window manager through the EWMH: a
//! [`Level::Floating`] or [`Level::Status`] window is
//! `_NET_WM_STATE_ABOVE`, an `all_spaces` one sticky on every desktop, a
//! `non_activating` one stays out of the taskbar and pager and takes no
//! focus (ICCCM's No Input model: `WM_HINTS` input off, no
//! `WM_TAKE_FOCUS`, `_NET_WM_USER_TIME` 0) until `Window::make_key` sets
//! the focus on it. A `position` (and `Window::set_frame`) places the
//! content's top-left corner (`USPosition`, static gravity). A
//! [`Chrome::Bare`] window has a 32-bit visual where a compositing manager
//! runs and no frame; the input region (empty for click-through windows)
//! is the window's SHAPE input shape.

use std::{
	cell::{Cell, RefCell},
	num::NonZeroU32,
	rc::Rc,
};

use x11rb::{
	connection::Connection as _,
	properties::{WmHints, WmHintsState, WmSizeHints, WmSizeHintsSpecification},
	protocol::{
		screensaver::ConnectionExt as _,
		shape::{self, ConnectionExt as _},
		sync::{self, ConnectionExt as _},
		xinput::ConnectionExt as _,
		xproto::{
			AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConfigureNotifyEvent,
			ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus,
			Gravity, InputFocus, PropMode, Rectangle, UnmapNotifyEvent, Visibility, Window,
			WindowClass,
		},
	},
	wrapper::ConnectionExt as _,
};

use super::{Conn, raw};
use crate::{
	Backdrop, Chrome, Cursor, DRect, DSize, DVec2, Decorations, KeepAwake, Level, WindowOptions,
	app_identity,
	linux::{
		GpuSurface,
		window::{Edge, States, Win, outward},
	},
};

/// Largest app icon render set as `_NET_WM_ICON` (docks and switchers show
/// icons up to this size; larger ones cost the property's size squared).
const ICON_MAX: u32 = 256;
/// `_NET_WM_MOVERESIZE` direction of a keyboard-less move.
const MOVE: u32 = 8;
/// ICCCM's `IconicState`.
const ICONIC: u32 = 3;
/// `_NET_WM_DESKTOP` of a window on every desktop.
const ALL_DESKTOPS: u32 = 0xffff_ffff;
/// `_NET_WM_STATE` actions.
const REMOVE: u32 = 0;
/// See [`REMOVE`].
const ADD: u32 = 1;

/// The `_NET_WM_MOVERESIZE` direction of resizing from `edge`.
const fn direction(edge: Edge) -> u32 {
	match edge {
		Edge::TopLeft => 0,
		Edge::Top => 1,
		Edge::TopRight => 2,
		Edge::Right => 3,
		Edge::BottomRight => 4,
		Edge::Bottom => 5,
		Edge::BottomLeft => 6,
		Edge::Left => 7,
	}
}

/// A window's top-level X window and its state.
pub struct Toplevel {
	/// The connection.
	pub x:        Rc<Conn>,
	/// The X window.
	pub window:   Window,
	/// What the chrome asked for at open.
	chrome:       Chrome,
	/// The window manager is asked to frame it.
	decorated:    Cell<bool>,
	/// The window shows a material (translucent, 32-bit visual).
	material:     bool,
	/// It takes no focus until [`make_key`](Self::make_key).
	passive:      bool,
	/// The smallest content size in points.
	min_size:     DSize,
	/// The one content size of a window the user cannot resize.
	fixed:        Cell<Option<DSize>>,
	/// Where the content's top-left corner was asked to be (pixels), which
	/// `WM_NORMAL_HINTS` carries from then on.
	placed:       Cell<Option<(i32, i32)>>,
	/// A move to [`placed`](Self::placed) waits for the window manager's
	/// answer: the frame reports it meanwhile.
	moving:       Cell<bool>,
	/// The input shape's rectangles (pixels; `None`: the whole window).
	input:        RefCell<Option<Vec<[i32; 4]>>>,
	/// The focus [`make_key`](Self::make_key) took, which
	/// [`resign_key`](Self::resign_key) gives back.
	took_from:    Cell<Option<Window>>,
	/// [`make_key`](Self::make_key) ran before the window was viewable: X
	/// refuses the input focus for an unmapped window (`BadMatch`), so it is
	/// set at `MapNotify`.
	focus_on_map: Cell<bool>,
	/// Mapped (viewable).
	mapped:       Cell<bool>,
	/// Fully obscured by other windows (`VisibilityNotify` /
	/// `VisibilityFullyObscured`).
	obscured:     Cell<bool>,
	/// Iconified (ICCCM `WM_STATE`).
	iconic:       Cell<bool>,
	/// The window manager's `_NET_WM_STATE`, as states.
	wm_states:    Cell<States>,
	/// The window manager resizes the window from its edges: it lists
	/// `_NET_WM_ACTION_RESIZE` in the window's `_NET_WM_ALLOWED_ACTIONS`,
	/// or has none and supports `_NET_WM_MOVERESIZE`
	/// ([`Self::state_changed`]).
	wm_resizes:   Cell<bool>,
	/// Has keyboard focus.
	active:       Cell<bool>,
	/// Size in pixels as last configured.
	pixels:       Cell<(u16, u16)>,
	/// Position on the screen in pixels, from the window manager's
	/// synthetic configures.
	origin:       Cell<(i32, i32)>,
	/// The refresh the latest frame started on (host clock; see
	/// [`crate::refresh_slot`]).
	last_frame:   Cell<f64>,
	/// Seconds between refreshes of the monitor it is on.
	period:       Cell<f64>,
	/// Its `_NET_WM_SYNC_REQUEST_COUNTER`, when the server has SYNC.
	counter:      Option<u32>,
	/// The value the window manager asked for, waiting for the configure
	/// it announces.
	sync_asked:   Cell<Option<u64>>,
	/// The value to set the counter to once a frame drew that configure.
	sync_pending: Cell<Option<u64>>,
	/// The screen saver is suspended for it.
	awake:        Cell<bool>,
}

#[expect(
	clippy::unused_self,
	reason = "the window core calls both servers' parts with the same signatures"
)]
impl Toplevel {
	/// The top-level window of window `id` with `options`, mapped unless
	/// `options.visible` is off; its first configure follows with the
	/// `MapNotify`.
	pub fn new(x: &Rc<Conn>, id: u64, options: &WindowOptions) -> Self {
		let xcb = x.xcb;
		let scale = x.scale.get();
		let px = |v: f64| (v * scale).round().clamp(1.0, f64::from(i16::MAX)) as u16;
		let (width, height) = (px(f64::from(options.size.w)), px(f64::from(options.size.h)));
		let placed = options
			.position
			.map(|at| screen_pixels(at.as_dvec2(), scale));
		let compositing = compositing(x);
		let material = options.material.is_some() && compositing;
		let bare = options.chrome == Chrome::Bare && compositing;
		let visual = match x.argb {
			Some(argb) if material || bare => argb,
			_ => x.opaque,
		};
		let window = xcb
			.generate_id()
			.unwrap_or_else(|err| super::fail(&format!("cannot allocate an X window id: {err}")));
		let background = if visual.depth == 32 {
			0
		} else {
			pixel(options.background)
		};
		// Core key events: what other clients send with `XSendEvent` (the
		// keyboard's own keys come as `XInput` 2 events).
		let mut aux = CreateWindowAux::new()
			.background_pixel(background)
			.border_pixel(0)
			.event_mask(
				EventMask::EXPOSURE
					| EventMask::STRUCTURE_NOTIFY
					| EventMask::VISIBILITY_CHANGE
					| EventMask::PROPERTY_CHANGE
					| EventMask::FOCUS_CHANGE
					| EventMask::KEY_PRESS
					| EventMask::KEY_RELEASE,
			);
		if visual.colormap != 0 {
			aux = aux.colormap(visual.colormap);
		}
		let (left, top) = placed.unwrap_or_default();
		if let Err(err) = xcb.create_window(
			visual.depth,
			window,
			x.root,
			left as i16,
			top as i16,
			width,
			height,
			0,
			WindowClass::INPUT_OUTPUT,
			visual.id,
			&aux,
		) {
			super::fail(&format!("cannot create an X window: {err}"));
		}
		let atoms = &x.atoms;
		let app = app_identity();
		let class = format!("{0}\0{0}\0", app.id);
		let _ = xcb.change_property8(
			PropMode::REPLACE,
			window,
			AtomEnum::WM_CLASS,
			AtomEnum::STRING,
			class.as_bytes(),
		);
		let mut protocols = vec![atoms.WM_DELETE_WINDOW, atoms._NET_WM_PING];
		let counter = x
			.sync
			.then(|| xcb.generate_id().ok())
			.flatten()
			.filter(|&counter| {
				xcb.sync_create_counter(counter, sync::Int64 { hi: 0, lo: 0 })
					.is_ok()
			});
		if let Some(counter) = counter {
			protocols.push(atoms._NET_WM_SYNC_REQUEST);
			let _ = xcb.change_property32(
				PropMode::REPLACE,
				window,
				atoms._NET_WM_SYNC_REQUEST_COUNTER,
				AtomEnum::CARDINAL,
				&[counter],
			);
		}
		let _ = xcb.change_property32(
			PropMode::REPLACE,
			window,
			atoms.WM_PROTOCOLS,
			AtomEnum::ATOM,
			&protocols,
		);
		let _ = xcb.change_property32(
			PropMode::REPLACE,
			window,
			atoms._NET_WM_PID,
			AtomEnum::CARDINAL,
			&[std::process::id()],
		);
		if let Some(host) = stencil_os::user::host_name() {
			let _ = xcb.change_property8(
				PropMode::REPLACE,
				window,
				atoms.WM_CLIENT_MACHINE,
				AtomEnum::STRING,
				host.as_bytes(),
			);
		}
		let _ = xcb.change_property32(
			PropMode::REPLACE,
			window,
			atoms._NET_WM_WINDOW_TYPE,
			AtomEnum::ATOM,
			&[atoms._NET_WM_WINDOW_TYPE_NORMAL],
		);
		let mut wm = WmHints::new();
		wm.input = Some(!options.non_activating);
		wm.initial_state = Some(WmHintsState::Normal);
		let _ = wm.set(xcb, window);
		let states = net_states(&x.atoms, options);
		if !states.is_empty() {
			let _ = xcb.change_property32(
				PropMode::REPLACE,
				window,
				atoms._NET_WM_STATE,
				AtomEnum::ATOM,
				&states,
			);
		}
		if options.all_spaces {
			let _ = xcb.change_property32(
				PropMode::REPLACE,
				window,
				atoms._NET_WM_DESKTOP,
				AtomEnum::CARDINAL,
				&[ALL_DESKTOPS],
			);
		}
		if options.non_activating {
			// Not focused when mapped (EWMH).
			let _ = xcb.change_property32(
				PropMode::REPLACE,
				window,
				atoms._NET_WM_USER_TIME,
				AtomEnum::CARDINAL,
				&[0],
			);
		}
		if let Some(icon) = icon() {
			let _ = xcb.change_property32(
				PropMode::REPLACE,
				window,
				atoms._NET_WM_ICON,
				AtomEnum::CARDINAL,
				&icon,
			);
		}
		x.input.select(xcb, window);
		x.data.register(x, window);
		let decorated = matches!(options.chrome, Chrome::System | Chrome::Integrated);
		let toplevel = Self {
			x: Rc::clone(x),
			window,
			chrome: options.chrome,
			decorated: Cell::new(decorated),
			material,
			passive: options.non_activating,
			min_size: options.min_size.as_dsize(),
			fixed: Cell::new((!options.resizable).then(|| options.size.as_dsize())),
			placed: Cell::new(placed),
			moving: Cell::new(false),
			input: RefCell::new(None),
			took_from: Cell::new(None),
			focus_on_map: Cell::new(false),
			mapped: Cell::new(false),
			obscured: Cell::new(false),
			iconic: Cell::new(false),
			wm_states: Cell::new(States::default()),
			wm_resizes: Cell::new(false),
			active: Cell::new(false),
			pixels: Cell::new((width, height)),
			origin: Cell::new((0, 0)),
			last_frame: Cell::new(f64::NEG_INFINITY),
			period: Cell::new(1.0 / 60.0),
			counter,
			sync_asked: Cell::new(None),
			sync_pending: Cell::new(None),
			awake: Cell::new(false),
		};
		toplevel.set_title(&options.title);
		toplevel.set_size_hints();
		toplevel.set_motif(decorated);
		if material {
			toplevel.set_blur(true);
		}
		if options.click_through {
			toplevel.set_input_region(Some(&[]));
		}
		if options.visible {
			let _ = xcb.map_window(window);
		}
		tracing::debug!(
			id,
			window,
			width,
			height,
			depth = visual.depth,
			decorated,
			?placed,
			level = ?options.level,
			"X window created"
		);
		toplevel
	}

	/// The window on the connection, for the GPU.
	pub fn gpu_surface(&self) -> GpuSurface {
		GpuSurface::Xcb {
			connection: raw(self.x.xcb),
			screen:     self.x.screen as i32,
			window:     NonZeroU32::new(self.window).expect("X window ids are never 0"),
		}
	}

	/// Destroys the window (after the app dropped its GPU surface).
	pub fn destroy(&self) {
		let xcb = self.x.xcb;
		if self.awake.replace(false) {
			let _ = xcb.screensaver_suspend(0);
		}
		if let Some(counter) = self.counter {
			let _ = xcb.sync_destroy_counter(counter);
		}
		self.x.ime.forget(&self.x, self.window);
		let _ = xcb.destroy_window(self.window);
		let _ = xcb.flush();
	}

	// --------------------------------------------------------- configure

	/// The window's size and states in points.
	fn current(&self) -> (DSize, States) {
		let scale = self.x.scale.get();
		let (width, height) = self.pixels.get();
		let size = DSize { w: f64::from(width) / scale, h: f64::from(height) / scale };
		let wm = self.wm_states.get();
		let states = States {
			activated: self.active.get(),
			suspended: !self.mapped.get() || self.obscured.get() || self.iconic.get() || wm.suspended,
			..wm
		};
		(size, states)
	}

	/// Hands the window's size and states to `win` once it is mapped.
	fn reconfigure(&self, win: &Win) {
		if self.mapped.get() || win.is_configured() {
			let (size, states) = self.current();
			win.configure(Some(size), states);
		}
	}

	/// `ConfigureNotify`: a new size, or (synthetic, from the window manager)
	/// a new position on the screen, maybe on a monitor of another refresh
	/// rate. A size the window asked for and did not get (the window
	/// manager's synthetic answer keeps the old one) is taken back too. The
	/// frame drawing it answers a pending `_NET_WM_SYNC_REQUEST`.
	pub fn configure_notify(&self, win: &Win, event: &ConfigureNotifyEvent) {
		if event.response_type & 0x80 != 0 {
			self.origin.set((i32::from(event.x), i32::from(event.y)));
			self.moving.set(false);
			self.update_period();
		}
		if let Some(value) = self.sync_asked.take() {
			self.sync_pending.set(Some(value));
			win.request_frame();
		}
		let pixels = (event.width, event.height);
		let resized = self.pixels.replace(pixels) != pixels;
		if resized || (win.is_configured() && win.size.get() != self.current().0) {
			self.reconfigure(win);
		}
	}

	/// The window was mapped (`true`) or unmapped.
	pub fn mapped(&self, win: &Win, mapped: bool) {
		if self.mapped.replace(mapped) == mapped {
			return;
		}
		if mapped {
			self.obscured.set(false);
			self.update_period();
			if self.focus_on_map.take() {
				let _ =
					self
						.x
						.xcb
						.set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME);
			}
		}
		self.reconfigure(win);
	}

	/// `VisibilityNotify`: stops presenting while completely covered by other
	/// opaque windows (or uncomposited off-screen).
	pub fn visibility_changed(&self, win: &Win, state: Visibility) {
		let obscured = state == Visibility::FULLY_OBSCURED;
		if self.obscured.replace(obscured) != obscured {
			tracing::debug!(window = self.window, obscured, "window visibility changed");
			self.reconfigure(win);
		}
	}

	/// `_NET_WM_STATE`, `WM_STATE` or `_NET_WM_ALLOWED_ACTIONS` changed.
	pub fn state_changed(&self, win: &Win) {
		let atoms = &self.x.atoms;
		let net: Vec<u32> = self
			.x
			.xcb
			.get_property(false, self.window, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 64)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.and_then(|reply| reply.value32().map(Iterator::collect))
			.unwrap_or_default();
		let has = |atom: u32| net.contains(&atom);
		// `None`: the window manager publishes no allowed actions for it.
		let allowed = self
			.x
			.xcb
			.get_property(false, self.window, atoms._NET_WM_ALLOWED_ACTIONS, AtomEnum::ATOM, 0, 64)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.and_then(|reply| {
				reply
					.value32()
					.map(|mut v| v.any(|a| a == atoms._NET_WM_ACTION_RESIZE))
			});
		// A window manager that has no allowed actions but moves and resizes
		// through `_NET_WM_MOVERESIZE` (Weston's, so WSLg's) resizes the
		// window unless it fills the screen along an axis, as i3's tiled
		// windows mostly do (it ignores their resize requests).
		let resizes = allowed.unwrap_or_else(|| {
			!has(atoms._NET_WM_STATE_MAXIMIZED_VERT) && !has(atoms._NET_WM_STATE_MAXIMIZED_HORZ) && {
				let supported = self.x.wm_supported();
				!supported.contains(&atoms._NET_WM_ALLOWED_ACTIONS)
					&& supported.contains(&atoms._NET_WM_MOVERESIZE)
			}
		});
		self.wm_resizes.set(resizes);
		let wm = States {
			maximized: has(atoms._NET_WM_STATE_MAXIMIZED_VERT)
				&& has(atoms._NET_WM_STATE_MAXIMIZED_HORZ),
			fullscreen: has(atoms._NET_WM_STATE_FULLSCREEN),
			suspended: has(atoms._NET_WM_STATE_HIDDEN),
			..States::default()
		};
		let iconic = self
			.x
			.xcb
			.get_property(false, self.window, atoms.WM_STATE, atoms.WM_STATE, 0, 2)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.and_then(|reply| reply.value32().and_then(|mut v| v.next()))
			== Some(ICONIC);
		let changed = self.wm_states.replace(wm) != wm || self.iconic.replace(iconic) != iconic;
		if changed {
			tracing::debug!(window = self.window, ?wm, iconic, "window state changed");
			self.reconfigure(win);
		}
	}

	/// The window gained or lost keyboard focus.
	pub fn set_active(&self, win: &Win, active: bool) {
		if self.active.replace(active) != active {
			self.reconfigure(win);
		}
	}

	/// The scale changed: the same pixels are a new size in points, and the
	/// size limits are new pixels.
	pub fn rescaled(&self, win: &Win) {
		self.set_size_hints();
		self.reconfigure(win);
	}

	/// Sets `WM_NORMAL_HINTS`: the minimum size, the one size of a window
	/// the user cannot resize, in pixels at the current scale, and the
	/// position of a placed window (the content's top-left corner: static
	/// gravity).
	fn set_size_hints(&self) {
		let scale = self.x.scale.get();
		let px = |size: DSize| {
			let px = |v: f64| (v * scale).round().clamp(1.0, f64::from(i16::MAX)) as i32;
			(px(size.w), px(size.h))
		};
		let fixed = self.fixed.get();
		let mut hints = WmSizeHints::new();
		hints.min_size = Some(px(fixed.unwrap_or(self.min_size)));
		hints.max_size = fixed.map(px);
		if let Some((x, y)) = self.placed.get() {
			hints.position = Some((WmSizeHintsSpecification::UserSpecified, x, y));
			hints.win_gravity = Some(Gravity::STATIC);
		}
		let _ = hints.set_normal_hints(self.x.xcb, self.window);
	}

	/// Always: the X server resized the window before it says so, so the
	/// size it reports is the content's, even below the minimum size (a
	/// tiling window manager may ignore `WM_NORMAL_HINTS`); a swapchain of
	/// another size would not fit the window.
	pub const fn sizes_window(&self) -> bool {
		true
	}

	/// `size` itself: the window manager sizes the window.
	pub const fn floating_size(&self, _win: &Win, size: DSize) -> DSize {
		size
	}

	/// No-op: the window manager's frame needs nothing from the client.
	pub const fn sync(&self, _win: &Win) -> bool {
		false
	}

	/// 0 while the app decorates the window in the window manager's place
	/// and it floats, as no client-side frame rounds the corners; else none.
	pub const fn edge_radius(&self, win: &Win) -> Option<f64> {
		if self.chrome.is_switchable() && !self.decorated.get() && !win.states.get().constrained() {
			Some(0.0)
		} else {
			None
		}
	}

	/// Asks `KWin` to blur behind the window (`Blur(0)` and `Opaque`: not),
	/// for windows with a material. No frame needs to carry it.
	pub fn set_backdrop(&self, _win: &Win, backdrop: Backdrop) -> bool {
		if self.material {
			self.set_blur(backdrop.blurs());
		}
		false
	}

	/// Sets or removes `KWin`'s blur region (empty: the whole window).
	fn set_blur(&self, on: bool) {
		let atom = self.x.atoms._KDE_NET_WM_BLUR_BEHIND_REGION;
		let _ = if on {
			self
				.x
				.xcb
				.change_property32(PropMode::REPLACE, self.window, atom, AtomEnum::CARDINAL, &[])
		} else {
			self.x.xcb.delete_property(self.window, atom)
		};
	}

	/// Asks the window manager to frame the window (`Server`) or not.
	/// Frameless windows keep none, [`Chrome::System`] ones their frame.
	pub fn request_decorations(&self, win: &Win, decorations: Decorations) {
		if !self.chrome.is_switchable() {
			return;
		}
		let server = decorations == Decorations::Server;
		if self.decorated.replace(server) != server {
			tracing::debug!(id = win.id, ?decorations, "decorations requested");
			self.set_motif(server);
			win.request_frame();
		}
	}

	/// Sets `_MOTIF_WM_HINTS`: decorations on (`true`) or off.
	fn set_motif(&self, decorated: bool) {
		let atom = self.x.atoms._MOTIF_WM_HINTS;
		// Flags (decorations given), functions, decorations, input mode, status.
		let hints = [2, 0, u32::from(decorated), 0, 0];
		let _ = self
			.x
			.xcb
			.change_property32(PropMode::REPLACE, self.window, atom, atom, &hints);
	}

	/// The window manager frames the window.
	pub const fn decorated(&self) -> bool {
		self.decorated.get()
	}

	/// Device pixels per point.
	pub fn scale(&self, _win: &Win) -> f64 {
		self.x.scale.get()
	}

	/// No-op: the window already has the size the app is told.
	pub const fn resized(&self, _win: &Win, _size: DSize, _scale: f64) {}

	/// Asks the window manager, in one configure request, for a content
	/// size of `size` points (a window the user cannot resize changes its
	/// one size first) and to put the content's top-left corner at `at`
	/// (screen points): the position goes into `WM_NORMAL_HINTS` (static
	/// gravity, so the window manager places the content, not its frame,
	/// there) and [`frame`](Self::frame) reports it until the window
	/// manager answers.
	pub fn request_geometry(&self, _win: &Win, at: Option<DVec2>, size: Option<DSize>) {
		let scale = self.x.scale.get();
		let mut aux = ConfigureWindowAux::new();
		let mut hints = false;
		if let Some(size) = size {
			if self.fixed.get().is_some_and(|fixed| fixed != size) {
				self.fixed.set(Some(size));
				hints = true;
			}
			let px = |v: f64| (v * scale).round().clamp(1.0, f64::from(i16::MAX)) as u32;
			aux = aux.width(px(size.w)).height(px(size.h));
		}
		if let Some(at) = at {
			let placed = screen_pixels(at, scale);
			// The hints' position places the window when it maps.
			hints |= self.placed.replace(Some(placed)).is_none() || !self.mapped.get();
			self.moving.set(true);
			aux = aux.x(placed.0).y(placed.1);
		}
		if hints {
			self.set_size_hints();
		}
		if at.is_some() || size.is_some() {
			let _ = self.x.xcb.configure_window(self.window, &aux);
		}
	}

	// ------------------------------------------------------------ frames

	/// Re-reads the refresh period of the monitor the window is on.
	pub fn update_period(&self) {
		let (x, y) = self.origin.get();
		let (width, height) = self.pixels.get();
		let rect = [x, y, i32::from(width), i32::from(height)];
		self.period.set(self.x.refresh_period(rect));
	}

	/// When a wanted frame may run: at the next refresh the cap allows.
	pub fn frame_due(&self, limit: Option<f64>) -> f64 {
		let period = self.period.get();
		let n = crate::refreshes_per_frame(period.recip(), limit);
		self.last_frame.get() + f64::from(n) * period
	}

	/// Whether a frame is due, give or take a millisecond of timer slack.
	pub fn frame_ready(&self, now: f64, limit: Option<f64>) -> bool {
		now + 0.001 >= self.frame_due(limit)
	}

	/// A frame starts at `start`. Returns the refresh period.
	pub fn begin_frame(&self, _win: &Win, start: f64) -> f64 {
		let period = self.period.get();
		self
			.last_frame
			.set(crate::refresh_slot(self.last_frame.get(), start, period));
		period
	}

	/// The frame ran: a window manager waiting for a resize to be drawn
	/// hears it is.
	pub fn end_frame(&self) {
		if let (Some(counter), Some(value)) = (self.counter, self.sync_pending.take()) {
			let value = sync::Int64 { hi: (value >> 32) as i32, lo: value as u32 };
			let _ = self.x.xcb.sync_set_counter(counter, value);
		}
	}

	/// The window manager asks to hear (through the counter) when the frame
	/// after the configure it sends next is drawn (see
	/// [`configure_notify`](Self::configure_notify)).
	pub fn sync_request(&self, value: u64) {
		if self.counter.is_some() {
			self.sync_asked.set(Some(value));
		}
	}

	// ------------------------------------------------------------ window

	/// Sets the title (`_NET_WM_NAME`, and `WM_NAME` for older managers).
	pub fn set_title(&self, title: &str) {
		let atoms = &self.x.atoms;
		for property in [atoms._NET_WM_NAME, AtomEnum::WM_NAME.into()] {
			let _ = self.x.xcb.change_property8(
				PropMode::REPLACE,
				self.window,
				property,
				atoms.UTF8_STRING,
				title.as_bytes(),
			);
		}
	}

	/// Asks the window manager to iconify the window (ICCCM).
	pub fn minimize(&self) {
		self
			.x
			.send_to_root(self.window, self.x.atoms.WM_CHANGE_STATE, [ICONIC, 0, 0, 0, 0]);
	}

	/// Adds or removes `_NET_WM_STATE` atoms.
	fn wm_state(&self, on: bool, first: u32, second: u32) {
		let action = if on { ADD } else { REMOVE };
		self
			.x
			.send_to_root(self.window, self.x.atoms._NET_WM_STATE, [action, first, second, 1, 0]);
	}

	/// Enters (`true`) or leaves full screen.
	pub fn set_fullscreen(&self, on: bool) {
		self.wm_state(on, self.x.atoms._NET_WM_STATE_FULLSCREEN, 0);
	}

	/// Maximizes (`true`) or restores the window. An unmapped window is
	/// maximized through its own `_NET_WM_STATE`, which the window manager
	/// reads as it maps it (EWMH: it takes requests for mapped windows only).
	pub fn set_maximized(&self, on: bool) {
		let atoms = &self.x.atoms;
		let (vertical, horizontal) =
			(atoms._NET_WM_STATE_MAXIMIZED_VERT, atoms._NET_WM_STATE_MAXIMIZED_HORZ);
		if on && !self.mapped.get() {
			let _ = self.x.xcb.change_property32(
				PropMode::APPEND,
				self.window,
				atoms._NET_WM_STATE,
				AtomEnum::ATOM,
				&[vertical, horizontal],
			);
			return;
		}
		self.wm_state(on, vertical, horizontal);
	}

	/// Maps a hidden window; `activate` also asks to raise and focus it.
	pub fn show(&self, win: &Win, activate: bool) {
		if !self.mapped.get() {
			let _ = self.x.xcb.map_window(self.window);
		}
		if activate {
			self.activate(win);
		}
	}

	/// Withdraws the window (ICCCM: unmap, then a synthetic `UnmapNotify`
	/// to the root window); it counts as hidden at once.
	pub fn hide(&self, win: &Win) {
		self.mapped(win, false);
		let xcb = self.x.xcb;
		let _ = xcb.unmap_window(self.window);
		let event = UnmapNotifyEvent {
			response_type:  x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT,
			sequence:       0,
			event:          self.x.root,
			window:         self.window,
			from_configure: false,
		};
		let _ = xcb.send_event(
			false,
			self.x.root,
			EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
			event,
		);
	}

	/// Where the window's content is on the screen, in pixels.
	fn root_origin(&self) -> Option<(i32, i32)> {
		let reply = self
			.x
			.xcb
			.translate_coordinates(self.window, self.x.root, 0, 0)
			.ok()?
			.reply()
			.ok()?;
		Some((i32::from(reply.dst_x), i32::from(reply.dst_y)))
	}

	/// The content area in screen points: where it was moved to while the
	/// window manager has not answered the move yet.
	pub fn frame(&self, win: &Win) -> DRect {
		let size = win.size.get();
		let scale = self.x.scale.get();
		let (x, y) = match self.placed.get() {
			Some(placed) if self.moving.get() || !self.mapped.get() => placed,
			_ => self.root_origin().unwrap_or_default(),
		};
		DRect { x: f64::from(x) / scale, y: f64::from(y) / scale, w: size.w, h: size.h }
	}

	/// Asks the window manager to raise and focus the window
	/// (`_NET_ACTIVE_WINDOW` from an application, stamped with the latest
	/// input); managers that refuse mark it as demanding attention.
	pub fn activate(&self, _win: &Win) {
		self
			.x
			.send_to_root(self.window, self.x.atoms._NET_ACTIVE_WINDOW, [
				1,
				self.x.time.get(),
				0,
				0,
				0,
			]);
	}

	/// Gives the window the keyboard: a `non_activating` window (which the
	/// window manager never focuses) maps and sets the input focus on itself,
	/// remembering where it was; others are activated through the window
	/// manager.
	pub fn make_key(&self, win: &Win) {
		if !self.passive {
			self.show(win, true);
			return;
		}
		self.show(win, false);
		let xcb = self.x.xcb;
		if self.took_from.get().is_none() {
			let focus = xcb
				.get_input_focus()
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.map(|reply| reply.focus)
				.filter(|&focus| focus != self.window);
			self.took_from.set(focus);
		}
		if self.mapped.get() {
			let _ = xcb.set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME);
		} else {
			self.focus_on_map.set(true);
		}
	}

	/// Gives the keyboard back after [`make_key`](Self::make_key): the
	/// focus returns to where it was, unless it moved on since. Windows the
	/// window manager focuses leave it to the window manager.
	pub fn resign_key(&self, _win: &Win) {
		self.focus_on_map.set(false);
		let Some(previous) = self.took_from.take() else {
			return;
		};
		let xcb = self.x.xcb;
		let focus = xcb
			.get_input_focus()
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.map(|reply| reply.focus);
		if focus == Some(self.window) {
			let _ = xcb.set_input_focus(InputFocus::PARENT, previous, x11rb::CURRENT_TIME);
		}
	}

	/// Sets where the window takes the pointer: the union of `rects` (view
	/// points, rounded outward to pixels at the current scale; empty: the
	/// pointer passes through everywhere) as the input shape, or the whole
	/// window again (`None`: the default shape). A repeat of the current
	/// shape sends nothing. Without the SHAPE extension the whole window
	/// keeps the pointer.
	pub fn set_input_region(&self, rects: Option<&[DRect]>) {
		let scale = self.x.scale.get();
		let pixels = |rect: &DRect| outward(rect, scale);
		let mut input = self.input.borrow_mut();
		let same = match (input.as_deref(), rects) {
			(None, None) => true,
			(Some(current), Some(rects)) => {
				current.iter().copied().eq(rects.iter().filter_map(pixels))
			},
			_ => false,
		};
		if same {
			return;
		}
		*input = rects.map(|rects| rects.iter().filter_map(pixels).collect());
		if !self.x.shape {
			return;
		}
		let xcb = self.x.xcb;
		let _ = match input.as_deref() {
			Some(boxes) => {
				let rectangles: Vec<Rectangle> = boxes
					.iter()
					.map(|&[x, y, width, height]| Rectangle {
						x:      x.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
						y:      y.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
						width:  width.min(u16::MAX.into()) as u16,
						height: height.min(u16::MAX.into()) as u16,
					})
					.collect();
				xcb.shape_rectangles(
					shape::SO::SET,
					shape::SK::INPUT,
					ClipOrdering::UNSORTED,
					self.window,
					0,
					0,
					&rectangles,
				)
			},
			None => xcb.shape_mask(shape::SO::SET, shape::SK::INPUT, self.window, 0, 0, x11rb::NONE),
		};
	}

	/// Opens the window manager's window menu at `at` for the press being
	/// handled (`_GTK_SHOW_WINDOW_MENU`, which needs the pointer released).
	pub fn show_window_menu(&self, _win: &Win, at: DVec2) {
		let Some((x, y)) = self.root_origin() else {
			return;
		};
		let scale = self.x.scale.get();
		let (root_x, root_y) = (x + (at.x * scale).round() as i32, y + (at.y * scale).round() as i32);
		self.release_pointer();
		let device = u32::from(self.x.input.pointer());
		self
			.x
			.send_to_root(self.window, self.x.atoms._GTK_SHOW_WINDOW_MENU, [
				device,
				root_x as u32,
				root_y as u32,
				0,
				0,
			]);
	}

	/// Starts a `_NET_WM_MOVERESIZE` of `direction` from the pointer's
	/// position, button 1 held; the window manager takes the pointer once the
	/// client lets it go.
	fn move_resize(&self, direction: u32) -> bool {
		let xcb = self.x.xcb;
		let Some(pointer) = xcb
			.query_pointer(self.x.root)
			.ok()
			.and_then(|c| c.reply().ok())
		else {
			return false;
		};
		self.release_pointer();
		self
			.x
			.send_to_root(self.window, self.x.atoms._NET_WM_MOVERESIZE, [
				pointer.root_x as u32,
				pointer.root_y as u32,
				direction,
				1,
				1,
			]);
		true
	}

	/// Ends the grab the press being handled holds on the pointer (the core
	/// grab and `XInput`'s), so the window manager can take it.
	fn release_pointer(&self) {
		let xcb = self.x.xcb;
		let _ = xcb.ungrab_pointer(x11rb::CURRENT_TIME);
		let _ = xcb.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, self.x.input.pointer());
	}

	/// Moves the window with the pointer; whether the request went out.
	pub fn begin_move(&self, _win: &Win) -> bool {
		self.move_resize(MOVE)
	}

	/// Resizes the window from `edge` with the pointer.
	pub fn begin_resize(&self, _win: &Win, edge: Edge) {
		self.move_resize(direction(edge));
	}

	/// The resize edge at `pos`: a band inside the edges (the window manager
	/// draws no frame to resize from), while the window manager resizes the
	/// window ([`Self::state_changed`]). Tiling window managers (i3, dwm,
	/// bspwm) ignore a tiled window's resize request: there the band would
	/// only take the edges from the app (a scrollbar at the screen's edge),
	/// as maximized windows' allowed actions leave it out.
	pub fn edge_at(&self, win: &Win, pos: DVec2, _on_frame: bool) -> Option<Edge> {
		if !self.wm_resizes.get() {
			return None;
		}
		Edge::within(pos, win.size.get())
	}

	/// Keeps the screen saver (and DPMS blanking) off while `keep`.
	pub fn prevent_sleep(&self, keep: Option<KeepAwake>) {
		let on = keep.is_some() && self.x.screensaver;
		if self.awake.replace(on) != on {
			let _ = self.x.xcb.screensaver_suspend(u32::from(on));
		}
	}

	/// Rings the bell.
	pub fn beep(&self) {
		let _ = self.x.xcb.bell(0);
	}

	/// Locks the pointer (`on`): a grab confines it to the window and the
	/// pointer goes to the window's middle, where [`Self::locked_motion`]
	/// puts it back after each move; or ends the grab. Whether the server
	/// granted the grab.
	pub fn set_pointer_lock(&self, win: &Win, on: bool) -> bool {
		let xcb = self.x.xcb;
		if !on {
			let _ = xcb.ungrab_pointer(x11rb::CURRENT_TIME);
			return true;
		}
		let hidden = self.x.cursors.blank(&self.x);
		let granted = xcb
			.grab_pointer(
				true,
				self.window,
				EventMask::NO_EVENT,
				GrabMode::ASYNC,
				GrabMode::ASYNC,
				self.window,
				hidden,
				x11rb::CURRENT_TIME,
			)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.is_some_and(|reply| reply.status == GrabStatus::SUCCESS);
		if granted {
			self.warp_middle(win);
		}
		granted
	}

	/// The locked pointer moved to `pos`: how far from the window's middle
	/// goes to the app, and the pointer back there (that warp's own motion
	/// reports nothing).
	pub fn locked_motion(&self, win: &Win, pos: DVec2) {
		let size = win.size.get();
		let middle = DVec2::new((size.w / 2.0).floor(), (size.h / 2.0).floor());
		let scale = self.x.scale.get();
		// The warp lands on a whole server pixel.
		let off = (pos - middle) * scale;
		if off.x.abs() < 1.0 && off.y.abs() < 1.0 {
			return;
		}
		self.warp_middle(win);
		win.pointer_delta(pos.x - middle.x, pos.y - middle.y);
	}

	/// Puts the pointer in the window's middle.
	fn warp_middle(&self, win: &Win) {
		let size = win.size.get();
		let scale = self.x.scale.get();
		#[expect(clippy::cast_possible_truncation, reason = "a window's px fit in i16")]
		let at = |points: f64| ((points / 2.0).floor() * scale).round() as i16;
		let _ = self
			.x
			.xcb
			.warp_pointer(x11rb::NONE, self.window, 0, 0, 0, 0, at(size.w), at(size.h));
		let _ = self.x.xcb.flush();
	}

	/// Shows `cursor` over the window.
	pub fn apply_cursor(&self, win: &Win, cursor: Cursor) {
		let cursor = self.x.cursors.get(&self.x, &win.shared.waker, cursor);
		let _ = self
			.x
			.xcb
			.change_window_attributes(self.window, &ChangeWindowAttributesAux::new().cursor(cursor));
	}

	/// Tells the input method whether a field is focused here, and where.
	pub fn sync_text_input(&self, win: &Win) {
		self.x.ime.sync_text_input(&self.x, win, self.window);
	}

	/// Web views move as soon as they are placed, not with a presented frame.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		false
	}

	/// Child windows are opaque.
	#[cfg(feature = "webview")]
	pub const fn webview_alpha(&self) -> bool {
		false
	}
}

/// The `_NET_WM_STATE` atoms a window opens with: above others for the
/// floating and status levels, sticky on every desktop for `all_spaces`,
/// out of the taskbar and pager for `non_activating`.
fn net_states(atoms: &super::Atoms, options: &WindowOptions) -> Vec<u32> {
	let mut states = Vec::new();
	if matches!(options.level, Level::Floating | Level::Status) {
		states.push(atoms._NET_WM_STATE_ABOVE);
	}
	if options.all_spaces {
		states.push(atoms._NET_WM_STATE_STICKY);
	}
	if options.non_activating {
		states.extend([atoms._NET_WM_STATE_SKIP_TASKBAR, atoms._NET_WM_STATE_SKIP_PAGER]);
	}
	states
}

/// The root-window pixel of screen point `at` (the same scale on every
/// monitor), within X's 16-bit coordinates.
fn screen_pixels(at: DVec2, scale: f64) -> (i32, i32) {
	let px = |v: f64| {
		(v * scale)
			.round()
			.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32
	};
	(px(at.x), px(at.y))
}

/// Whether a compositing manager runs on the screen (it owns
/// `_NET_WM_CM_S<screen>`), so 32-bit windows show translucent.
fn compositing(x: &Conn) -> bool {
	let selection = x.atom(&format!("_NET_WM_CM_S{}", x.screen));
	x.xcb
		.get_selection_owner(selection)
		.ok()
		.and_then(|cookie| cookie.reply().ok())
		.is_some_and(|reply| reply.owner != x11rb::NONE)
}

/// The 24-bit `0xRRGGBB` pixel of `color` (default true-color visuals).
fn pixel(color: stencil_color::Rgba) -> u32 {
	let [r, g, b, _] = color.to_rgba8().0;
	u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
}

impl Toplevel {
	/// X11 windows always accept `_NET_WM_ICON` updates.
	pub const fn supports_icon(&self) -> bool {
		true
	}

	/// Replaces `_NET_WM_ICON` with `png` (`None` restores the app's bundled
	/// icon).
	pub fn set_icon(&self, png: Option<&'static [u8]>) {
		let data = match png {
			Some(bytes) => icon_from_png(bytes),
			None => icon(),
		};
		if let Some(data) = data {
			let _ = self.x.xcb.change_property32(
				PropMode::REPLACE,
				self.window,
				self.x.atoms._NET_WM_ICON,
				AtomEnum::CARDINAL,
				&data,
			);
		}
	}
}

/// Encodes one square PNG into `_NET_WM_ICON` ARGB words.
fn icon_from_png(png: &[u8]) -> Option<Vec<u32>> {
	let image =
		stencil_image::decode(stencil_image::Format::Png, png, stencil_image::Limits::NONE).ok()?;
	if image.width != image.height || image.width == 0 {
		return None;
	}
	let mut data = Vec::with_capacity(2 + image.pixels.len());
	data.extend([image.width, image.height]);
	data.extend(image.pixels.iter().map(|pixel| {
		let [r, g, b, a] = pixel.0;
		u32::from(a) << 24 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
	}));
	Some(data)
}

/// The app's icon as `_NET_WM_ICON` data: each square PNG render up to
/// [`ICON_MAX`] as its width, height and non-premultiplied ARGB pixels.
fn icon() -> Option<Vec<u32>> {
	let art = app_identity().icon?;
	let mut data = Vec::new();
	for &(px, png) in art.png.iter().filter(|&&(px, _)| px <= ICON_MAX) {
		if let Some(words) = icon_from_png(png)
			&& words.first().copied() == Some(px)
		{
			data.extend(words);
		}
	}
	(!data.is_empty()).then_some(data)
}

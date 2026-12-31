//! Web views drawn by WPE WebKit ([`crate::webengine`]) instead of
//! `WebView2`: the engine installed for the user (`~/.o2/lib/abkit`), the
//! same on every desktop host. An app uses it for its web views when it is
//! installed, or when started with `STENCIL_WEBKIT=agent` or `=wpe`
//! ([`enabled`]; any other value keeps `WebView2`); the calls are
//! [`super::webview::WebViews`]' own.
//!
//! By default, and with `STENCIL_WEBKIT=agent`, the engine runs in an
//! `ABHost.exe` child process ([`agent`]) and each web view is one of its
//! blocks, whose web process draws straight into the page window. A page
//! whose host ended opens again in a new host. Once ABKit is given up
//! ([`agent::verdict`]) the app's pages are another engine's: this
//! process's when ABKit is merely outdated (its host predates drawing into
//! windows) and its library loads, else `WebView2`'s. A failed page opens
//! again there, or its view moves to `WebView2` ([`Views::recover`]); new
//! ones start there ([`current`]). With `STENCIL_WEBKIT=wpe` the engine
//! runs in this process. A page that plays video or audio is `WebView2`'s
//! while that is installed, unless the engine lists `media` among its
//! features (builds with Media Foundation's player; [`draws`]).
//!
//! A page renders in its web process, which draws into its page window
//! where it can and else hands each frame over as shared memory. The page
//! window (`StencilWebPage`) paints those frames and takes the page's
//! input: the mouse and the wheel while the pointer is over it, the
//! keyboard while it has the focus. It is the child of a
//! container of the kind a `WebView2` controller gets ([`frame_window`]),
//! which carries the look the same way ([`arrange`]): stacking, the clip,
//! rounded corners and holes as a region; a transformed or translucent page
//! hides.
//!
//! Keys: a key goes to the page as a WPE key event (the US position of the
//! key and the keysym of what it types). Chords with Ctrl or Alt and the
//! function keys go through the window's own key handling first, as for
//! `WebView2`, and so does a plain Escape for a page that leaves it to the
//! app ([`WebViewLook::escapes`]). The engine's clipboard is not the system's,
//! so its clipboard chords ([`keys::clipboard_chord`]) carry the system
//! clipboard to and from it. Pages get no input method composition (committed
//! text only, as typed keys).
//!
//! The engine's GLib main context runs on the windows' thread without a
//! loop of its own ([`Pump`]): a helper thread waits on its handles and
//! timer and posts to a message-only window, whose procedure dispatches
//! what became ready. The host process's threads post there too
//! ([`agent::drain`]), and a timer of its own starts the host shortly after
//! the launch ([`start_ahead`]).

use std::{
	cell::{Cell, OnceCell, RefCell},
	rc::{Rc, Weak},
	sync::{LazyLock, OnceLock},
	thread::{self, Thread},
	time::Duration,
};

use stencil_input::Held;
use stencil_thread::{Builder, Qos, Wake};
use windows::core::{PCWSTR, w};
use windows_sys::Win32::{
	Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
	Graphics::{
		Dwm::DwmFlush,
		Gdi::{
			BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLORONCOLOR, DIB_RGB_COLORS, EndPaint,
			InvalidateRect, PAINTSTRUCT, SRCCOPY, ScreenToClient, SetStretchBltMode, StretchDIBits,
		},
	},
	System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64},
	UI::{
		Controls::WM_MOUSELEAVE,
		HiDpi::GetDpiForSystem,
		Input::KeyboardAndMouse::{
			EnableWindow, GetCapture, GetDoubleClickTime, ReleaseCapture, SetCapture, SetFocus,
			TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_F1, VK_F24,
		},
		WindowsAndMessaging::{
			CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GWLP_USERDATA, GetClientRect,
			GetCursorPos, GetMessageTime, GetSystemMetrics, GetWindow, GetWindowLongPtrW, HTCLIENT,
			HWND_MESSAGE, HWND_TOP, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
			RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE,
			SWP_NOSIZE, SWP_NOZORDER, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_APP,
			WM_CANCELMODE, WM_CAPTURECHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
			WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
			WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
			WM_SETFOCUS, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP,
			WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_VISIBLE,
		},
	},
};

use super::{
	clipboard, clock, cursor,
	input::{self, KeyMessage},
	webview::{Placement, frame_window, holds_focus, report},
	window::Shared,
};
#[cfg(feature = "webview-drive")]
use crate::webengine::drive;
use crate::{
	ClipboardData, Cursor, DRect, DVec2, EditCommand, PointerButton, WebInspector, WebNav, WebNeeds,
	WebProxy, WebStore, WebViewEvent, WebViewId, WebViewLook, WebViewSnapshot,
	webengine::{
		self, Clipboard, Effects, Eraser, KeptProxy, KeptStore, Web,
		agent::{self, Verdict},
		engine::{
			self, Buttons, Caps, Clock, Engine, Format, Frame, Input, Shm, Sink, Tick, WheelStep,
		},
		glib::Glib,
		keys,
		pump::Pump,
		webkit::{Report, View},
	},
};
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebCall};

/// How long (ms) a still waits for a frame from an engine that presents
/// into the page window itself.
const STILL_PATIENCE: u32 = 1000;

/// The page windows' class.
const PAGE_CLASS: PCWSTR = w!("StencilWebPage");
/// The message window's class.
const PUMP_CLASS: PCWSTR = w!("StencilWebPump");
/// Posted to the message window when the engine's main context may have
/// work.
const WM_PUMP: u32 = WM_APP;
/// Posted to the message window when the host process's threads heard
/// something ([`agent::drain`]).
const WM_DRAIN: u32 = WM_APP + 1;
/// How far apart (pixels) two presses still count as one multi-click.
const CLICK_SLOP: i32 = 4;
/// The message window's timer that starts the host process ahead of the
/// first page ([`start_ahead`]).
const START_TIMER: usize = 1;
/// How long after the launch turned interactive the host process starts
/// ahead of the first page: the launch's own work goes first.
const START_AHEAD: Duration = Duration::from_secs(1);

/// What draws this process's web views.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawn {
	/// `WebView2`.
	System,
	/// WPE WebKit, loaded into this process (`STENCIL_WEBKIT=wpe`, and the
	/// default where the installed engine has no `ABHost.exe`).
	Wpe,
	/// WPE WebKit in an `ABHost.exe` child process (`STENCIL_WEBKIT=agent`,
	/// and the default where the installed engine has one).
	Agent,
}

/// What draws this process's web views: what `STENCIL_WEBKIT` said when it
/// started (`agent`, `wpe`; any other value `WebView2`), else the installed
/// engine's host process ([`webengine::wpe::host`]), else the installed
/// engine, else `WebView2`.
fn drawn() -> Drawn {
	static DRAWN: LazyLock<Drawn> = LazyLock::new(|| match std::env::var_os("STENCIL_WEBKIT") {
		Some(engine) if engine == "wpe" => Drawn::Wpe,
		Some(engine) if engine == "agent" => Drawn::Agent,
		Some(_) => Drawn::System,
		None if webengine::wpe::host().is_some() => Drawn::Agent,
		None if webengine::wpe::is_installed() => Drawn::Wpe,
		None => Drawn::System,
	});
	*DRAWN
}

/// What draws new pages now: [`drawn`], except that a host process ABKit
/// was given up on gives way, to the engine in this process when ABKit is
/// merely outdated ([`Verdict::Outdated`]) and its library is installed,
/// else to `WebView2`.
fn current() -> Drawn {
	match (drawn(), agent::verdict()) {
		(Drawn::Agent, Some(Verdict::Outdated)) if webengine::wpe::is_installed() => Drawn::Wpe,
		(Drawn::Agent, Some(_)) => Drawn::System,
		(drawn, _) => drawn,
	}
}

/// Whether this process draws its new web views with WPE WebKit rather
/// than `WebView2` ([`current`]).
pub fn enabled() -> bool {
	current() != Drawn::System
}

/// Whether this process draws a new web view whose page needs `needs` with
/// WPE WebKit ([`enabled`]): not one playing video or audio while the
/// engine cannot (as the app started, [`webengine::wpe::plays_media`]) and
/// `WebView2` is installed to play it ([`super::webview::installed`]).
pub fn draws(needs: WebNeeds) -> bool {
	/// The installed engine plays video and audio.
	static PLAYS_MEDIA: LazyLock<bool> = LazyLock::new(webengine::wpe::plays_media);
	enabled() && (needs != WebNeeds::Media || *PLAYS_MEDIA || !super::webview::installed())
}

/// Whether the engine [`enabled`] loads pages through a [`WebProxy`]: the
/// one in this process does, a host process has no proxy to set.
pub fn proxies() -> bool {
	current() == Drawn::Wpe
}

/// Seconds on the clock of window messages' times (since the system
/// started).
pub fn now() -> f64 {
	// SAFETY: a plain query.
	unsafe { GetTickCount64() as f64 / 1000.0 }
}

// ---------------------------------------------------------------- GLib

/// This thread's message-only window (an `HWND` as an address), made on
/// first use: where the engine's helper threads and the host process's post
/// ([`WM_PUMP`], [`WM_DRAIN`]). `None` when it cannot be made (then their
/// pages stall).
fn messages() -> Option<usize> {
	thread_local! {
		/// The window, once made (or not).
		static WINDOW: OnceCell<Option<usize>> = const { OnceCell::new() };
	}
	WINDOW.with(|made| {
		*made.get_or_init(|| {
			// SAFETY: registering a plain class once, then creating a
			// message-only window of this thread.
			let window = unsafe {
				let instance = GetModuleHandleW(std::ptr::null());
				let class = WNDCLASSW {
					lpfnWndProc: Some(pump_proc),
					hInstance: instance,
					lpszClassName: PUMP_CLASS.0,
					..std::mem::zeroed()
				};
				RegisterClassW(&raw const class);
				CreateWindowExW(
					0,
					PUMP_CLASS.0,
					std::ptr::null(),
					0,
					0,
					0,
					0,
					0,
					HWND_MESSAGE,
					std::ptr::null_mut(),
					instance,
					std::ptr::null(),
				)
			};
			if window.is_null() {
				tracing::error!(
					error = %std::io::Error::last_os_error(),
					"cannot create the web engine's message window: its pages stall"
				);
				return None;
			}
			Some(window.expose_provenance())
		})
	})
}

/// Posts `msg` to message window `window` ([`messages`]), from any thread;
/// once it is gone the call fails harmlessly.
fn post(window: usize, msg: u32) {
	// SAFETY: posting to a window of the main thread, or to none.
	unsafe { PostMessageW(std::ptr::with_exposed_provenance_mut(window), msg, 0, 0) };
}

/// Runs `glib`'s main context from this thread's message loop, from the
/// first call on.
fn pump(glib: &'static Glib) {
	thread_local! {
		/// The pump runs.
		static STARTED: Cell<bool> = const { Cell::new(false) };
	}
	if STARTED.replace(true) {
		return;
	}
	if let Some(window) = messages() {
		Pump::start(glib, move || post(window, WM_PUMP));
	}
}

/// What the host process's threads call when they heard something: this
/// thread runs [`agent::drain`] next.
fn drain_wake() -> Wake {
	let window = messages();
	Wake::new(move || {
		if let Some(window) = window {
			post(window, WM_DRAIN);
		}
	})
}

/// The message window's procedure: [`WM_PUMP`] dispatches the main
/// context, [`WM_DRAIN`] what the host process's threads heard.
unsafe extern "system" fn pump_proc(
	hwnd: HWND,
	msg: u32,
	wparam: WPARAM,
	lparam: LPARAM,
) -> LRESULT {
	if msg == WM_PUMP {
		Pump::ready();
		return 0;
	}
	if msg == WM_DRAIN {
		agent::drain();
		return 0;
	}
	if msg == WM_TIMER && wparam == START_TIMER {
		// SAFETY: this window's own one-shot timer.
		unsafe { KillTimer(hwnd, START_TIMER) };
		if current() == Drawn::Agent {
			agent::start_ahead(Caps { clock: Some(display_clock()) }, drain_wake());
		}
		return 0;
	}
	// SAFETY: the default handling of this window's own message.
	unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

// --------------------------------------------------------------- clock

/// The tick the pages' clock thread fires after each composition; `None`
/// while the engine observes no refreshes (the thread parks).
static TICK: parking_lot::Mutex<Option<Tick>> = parking_lot::Mutex::new(None);

/// The pages' clock thread, once the engine first observed the display.
static VSYNC: OnceLock<Thread> = OnceLock::new();

/// The primary display and its compositions as the pages' clock, so pages
/// animate and composite at the display's rate and phase.
fn display_clock() -> Clock {
	// SAFETY: plain getters of the primary display's size and the system DPI.
	let (width, height, dpi) =
		unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN), GetDpiForSystem()) };
	let scale = f64::from(dpi.max(96)) / 96.0;
	Clock {
		size: ((f64::from(width) / scale) as i32, (f64::from(height) / scale) as i32),
		scale,
		hz: 1.0 / clock::refresh_period(),
		run,
	}
}

/// Starts ([`Tick`]) or stops the clock thread's ticks; the engine calls
/// from any thread.
fn run(tick: Option<Tick>) {
	let mut current = TICK.lock();
	*current = tick;
	if tick.is_none() {
		return;
	}
	// Started under the lock, so two callers never start two threads.
	if VSYNC.get().is_none() {
		match Builder::new("stencil-web-vsync", Qos::Interactive).spawn(vsync) {
			Ok(handle) => {
				let _ = VSYNC.set(handle.thread().clone());
			},
			Err(error) => {
				// The pages hold still until the next start asks again.
				tracing::warn!(%error, "cannot start the pages' clock thread");
				return;
			},
		}
	}
	drop(current);
	if let Some(thread) = VSYNC.get() {
		thread.unpark();
	}
}

/// The clock thread: while there is a tick, waits for the next composition
/// (`DwmFlush`) and fires it; parks otherwise. A wait that returns early
/// (composition idle, or no DWM) is padded to a full refresh, so pages never
/// run faster than the display.
fn vsync() {
	let mut period = clock::refresh_period();
	loop {
		let Some(tick) = *TICK.lock() else {
			thread::park();
			// The display mode may have changed meanwhile.
			period = clock::refresh_period();
			continue;
		};
		let start = clock::now();
		// SAFETY: no arguments; blocks until the next composition.
		let flushed = unsafe { DwmFlush() } >= 0;
		let elapsed = clock::now() - start;
		if !flushed || elapsed < period / 4.0 {
			thread::sleep(Duration::from_secs_f64((period - elapsed).max(0.0)));
		}
		tick.fire();
	}
}

// ----------------------------------------------------------- presenter

/// A frame as its page window paints it: rows of 32-bit pixels, blue first.
struct Bitmap {
	/// Width in pixels.
	width:  u32,
	/// Height in pixels.
	height: u32,
	/// Whether the fourth byte is alpha.
	format: Format,
	/// `width * height * 4` bytes, top row first.
	pixels: Vec<u8>,
}

/// Where a page shows: its frames painted by its page window.
pub struct Presenter {
	/// The page window.
	window: HWND,
	/// What the window paints.
	state:  Rc<PageState>,
	/// The page's rectangle (view points).
	page:   DRect,
	/// Frames are read instead of shown until one of this aspect (width
	/// over height) comes ([`grab`](Self::grab)).
	grab:   Option<f64>,
	/// Has the engine present into the window itself (`true`) or hand its
	/// frames over (`false`); `None` before the page exists, and with an
	/// engine that only hands frames over.
	direct: Option<Box<dyn Fn(bool)>>,
}

impl Presenter {
	/// The page's rectangle (view points).
	pub const fn page(&self) -> DRect {
		self.page
	}

	/// Reads the page's next frames instead of showing them (the one shown
	/// stays) until one of `aspect` (width over height, within 2 px) comes,
	/// which goes out as [`Effects::grabbed`]; `None` shows frames again.
	/// An engine that presents into the window itself hands its frames over
	/// meanwhile.
	pub fn grab(&mut self, aspect: Option<f64>) {
		self.grab = aspect;
		if let Some(direct) = &self.direct {
			direct(aspect.is_none());
		}
	}

	/// Whether the engine presents the page into the window itself, so the
	/// presenter sees a frame only while it grabs.
	pub const fn direct(&self) -> bool {
		self.direct.is_some()
	}

	/// Shows a new frame of the page (or reads it, [`grab`](Self::grab)).
	/// The page may draw its next at once: the engine paces itself.
	pub fn frame(&mut self, frame: Frame<'_>) -> Effects {
		let _span = tracing::trace_span!("web_present").entered();
		let done = Effects { frame_done: true, ..Effects::default() };
		match frame {
			Frame::Shm(shm) => {
				if let Some(aspect) = self.grab {
					let fits = (f64::from(shm.width) - aspect * f64::from(shm.height)).abs() <= 2.0;
					return Effects { grabbed: fits.then(|| shm.still()), ..done };
				}
				let row = shm.width as usize * 4;
				let mut shown = self.state.frame.borrow_mut();
				let mut pixels = shown.take().map_or_default(|bitmap| bitmap.pixels);
				pixels.clear();
				if shm.format == Format::Rgba8888 {
					for line in shm
						.data
						.chunks(shm.stride as usize)
						.take(shm.height as usize)
					{
						let Some(line) = line.get(..row) else {
							return done;
						};
						for px in line.as_chunks::<4>().0 {
							pixels.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
						}
					}
					*shown = Some(Bitmap {
						width: shm.width,
						height: shm.height,
						format: Format::Argb8888,
						pixels,
					});
				} else {
					for line in shm
						.data
						.chunks(shm.stride as usize)
						.take(shm.height as usize)
					{
						let Some(line) = line.get(..row) else {
							return done;
						};
						pixels.extend_from_slice(line);
					}
					*shown =
						Some(Bitmap { width: shm.width, height: shm.height, format: shm.format, pixels });
				}
				drop(shown);
				// SAFETY: this thread's own child window; it repaints from the
				// frame just kept.
				unsafe { InvalidateRect(self.window, std::ptr::null(), 0) };
				done
			},
			Frame::Patch(patch) => {
				let mut shown = self.state.frame.borrow_mut();
				let Some(bitmap) = shown.as_mut() else {
					return done;
				};
				if bitmap.width != patch.width || bitmap.height != patch.height {
					return done;
				}
				let stride = bitmap.width as usize * 4;
				for (rect, bytes) in &patch.regions {
					let row_bytes = rect.width as usize * 4;
					for r in 0..rect.height as usize {
						let dst_off = (rect.y as usize + r) * stride + rect.x as usize * 4;
						let src_off = r * row_bytes;
						if let (Some(dst), Some(src)) = (
							bitmap.pixels.get_mut(dst_off..dst_off + row_bytes),
							bytes.get(src_off..src_off + row_bytes),
						) {
							for (d, s) in dst
								.as_chunks_mut::<4>()
								.0
								.iter_mut()
								.zip(src.as_chunks::<4>().0)
							{
								*d = [s[2], s[1], s[0], s[3]];
							}
						}
					}
				}
				if let Some(aspect) = self.grab {
					let fits =
						(f64::from(bitmap.width) - aspect * f64::from(bitmap.height)).abs() <= 2.0;
					let grabbed = fits.then(|| {
						Shm {
							width:  bitmap.width,
							height: bitmap.height,
							stride: bitmap.width * 4,
							format: bitmap.format,
							data:   &bitmap.pixels,
						}
						.still()
					});
					return Effects { grabbed, ..done };
				}
				drop(shown);
				for (rect, _) in &patch.regions {
					let dirty = RECT {
						left:   rect.x as i32,
						top:    rect.y as i32,
						right:  (rect.x + rect.width) as i32,
						bottom: (rect.y + rect.height) as i32,
					};
					// SAFETY: this thread's own child window; invalidate only the
					// changed sub-rect.
					unsafe { InvalidateRect(self.window, &raw const dirty, 0) };
				}
				done
			},
			// No GPU buffers were offered, so the engine sends none.
			Frame::Dmabuf(_) => done,
		}
	}

	/// A still of the frame shown; `None` before the first.
	pub fn snapshot(&self) -> Option<WebViewSnapshot> {
		let shown = self.state.frame.borrow();
		let bitmap = shown.as_ref()?;
		let shm = Shm {
			width:  bitmap.width,
			height: bitmap.height,
			stride: bitmap.width * 4,
			format: bitmap.format,
			data:   &bitmap.pixels,
		};
		Some(shm.still())
	}
}

// ---------------------------------------------------------------- page

/// The last press over a page, for click counts.
#[derive(Clone, Copy, Default)]
struct Press {
	/// The button, as its bit.
	bit:   Buttons,
	/// The press's message time (ms).
	time:  i32,
	/// Where, in the page window's pixels.
	x:     i32,
	/// See `x`.
	y:     i32,
	/// Which click of a row it was.
	count: u32,
}

/// What a page window works with: kept alive by the window (its user data)
/// and by its page's [`Presenter`].
struct PageState {
	/// The app's window.
	shared:  Weak<Shared>,
	/// The id the app knows the web view by.
	id:      WebViewId,
	/// The web view it shows (set once it exists).
	web:     RefCell<Weak<Web>>,
	/// Mouse buttons held over the page.
	buttons: Cell<Buttons>,
	/// The pointer is over the page, and its leaving is tracked.
	hovered: Cell<bool>,
	/// The last press.
	press:   Cell<Press>,
	/// The frame shown.
	frame:   RefCell<Option<Bitmap>>,
	/// The cursor over the page (a host process's page reports it).
	cursor:  Cell<Cursor>,
	/// The page leaves a plain Escape to the app ([`WebViewLook::escapes`]).
	escapes: Cell<bool>,
}

/// A hidden-until-placed page window in container `frame`, painting and
/// feeding `state`'s page.
fn page_window(frame: HWND, state: &Rc<PageState>) -> HWND {
	thread_local! {
		/// The page class is registered on this thread.
		static REGISTERED: Cell<bool> = const { Cell::new(false) };
	}
	// SAFETY: registering a class once per thread, then creating a child of
	// this thread's container and giving it a reference to its state, which
	// `WM_NCDESTROY` drops.
	unsafe {
		let instance = GetModuleHandleW(std::ptr::null());
		if !REGISTERED.replace(true) {
			let class = WNDCLASSW {
				lpfnWndProc: Some(page_proc),
				hInstance: instance,
				hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
				lpszClassName: PAGE_CLASS.0,
				..std::mem::zeroed()
			};
			RegisterClassW(&raw const class);
		}
		let window = CreateWindowExW(
			0,
			PAGE_CLASS.0,
			std::ptr::null(),
			// The engine's web process presents into a child of its own in
			// here, which the window's own painting leaves alone.
			WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
			0,
			0,
			0,
			0,
			frame,
			std::ptr::null_mut(),
			instance,
			std::ptr::null(),
		);
		if window.is_null() {
			tracing::warn!(
				error = %std::io::Error::last_os_error(),
				"cannot create the web view's page window"
			);
		} else {
			SetWindowLongPtrW(window, GWLP_USERDATA, Rc::into_raw(Rc::clone(state)) as isize);
		}
		window
	}
}

/// The page windows' procedure.
unsafe extern "system" fn page_proc(
	hwnd: HWND,
	msg: u32,
	wparam: WPARAM,
	lparam: LPARAM,
) -> LRESULT {
	// SAFETY: the user data is null or the state reference `page_window`
	// stored, which lives until `WM_NCDESTROY` takes it back here.
	unsafe {
		let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PageState;
		if state.is_null() {
			return DefWindowProcW(hwnd, msg, wparam, lparam);
		}
		if msg == WM_NCDESTROY {
			SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
			drop(Rc::from_raw(state));
			return DefWindowProcW(hwnd, msg, wparam, lparam);
		}
		// A reference of its own: a handler may destroy the window.
		Rc::increment_strong_count(state);
		let state = Rc::from_raw(state);
		state
			.message(hwnd, msg, wparam, lparam)
			.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
	}
}

/// The bit of `button` in [`Buttons`].
const fn bit(button: PointerButton) -> Buttons {
	match button {
		PointerButton::Primary => 1,
		PointerButton::Secondary => 2,
		PointerButton::Auxiliary => 4,
		PointerButton::Back => 8,
		PointerButton::Forward => 16,
	}
}

/// Pointer buttons in release order when mouse capture is lost.
const POINTER_BUTTONS: [PointerButton; 5] = [
	PointerButton::Primary,
	PointerButton::Secondary,
	PointerButton::Auxiliary,
	PointerButton::Back,
	PointerButton::Forward,
];

/// Yields `(button, remaining_buttons)` for each button currently set in
/// `held`, clearing them one by one so the page observes a consistent
/// button-up sequence.
fn release_sequence(mut held: Buttons) -> impl Iterator<Item = (PointerButton, Buttons)> {
	POINTER_BUTTONS.into_iter().filter_map(move |button| {
		let mask = bit(button);
		if held & mask == 0 {
			return None;
		}
		held &= !mask;
		Some((button, held))
	})
}

impl PageState {
	/// The web view it shows, while it exists.
	fn web(&self) -> Option<Rc<Web>> {
		self.web.borrow().upgrade()
	}

	/// Handles a message of page window `hwnd`; `None` leaves it to the
	/// default procedure.
	fn message(&self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
		match msg {
			// Every pixel is a frame's.
			WM_ERASEBKGND => Some(1),
			WM_SETCURSOR if (lparam & 0xffff) as u32 == HTCLIENT => {
				cursor::set_system(self.cursor.get());
				Some(1)
			},
			WM_PAINT => {
				self.paint(hwnd);
				Some(0)
			},
			WM_MOUSEMOVE => {
				self.motion(hwnd, lparam);
				Some(0)
			},
			WM_MOUSELEAVE => {
				self.mouse_leave_with(|input| {
					if let Some(web) = self.web() {
						web.with_page(|page| page.input(input));
					}
				});
				Some(0)
			},
			WM_LBUTTONDOWN | WM_LBUTTONUP => {
				self.button(hwnd, PointerButton::Primary, msg == WM_LBUTTONDOWN, lparam);
				Some(0)
			},
			WM_RBUTTONDOWN | WM_RBUTTONUP => {
				self.button(hwnd, PointerButton::Secondary, msg == WM_RBUTTONDOWN, lparam);
				Some(0)
			},
			WM_MBUTTONDOWN | WM_MBUTTONUP => {
				self.button(hwnd, PointerButton::Auxiliary, msg == WM_MBUTTONDOWN, lparam);
				Some(0)
			},
			WM_XBUTTONDOWN | WM_XBUTTONUP => {
				// The high word names the side button: 1 back, 2 forward.
				let button = if (wparam >> 16) & 0xffff == 1 {
					PointerButton::Back
				} else {
					PointerButton::Forward
				};
				self.button(hwnd, button, msg == WM_XBUTTONDOWN, lparam);
				Some(1)
			},
			WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
				self.wheel(hwnd, msg == WM_MOUSEHWHEEL, wparam, lparam);
				Some(0)
			},
			WM_CAPTURECHANGED => {
				if lparam as HWND != hwnd {
					self.release_held_buttons();
				}
				Some(0)
			},
			WM_CANCELMODE => {
				if self.buttons.get() != 0 {
					// SAFETY: releases capture only when this page window still
					// holds it.
					unsafe {
						if GetCapture() == hwnd {
							ReleaseCapture();
						}
					}
					// Idempotent fallback if capture was not held by `hwnd`.
					self.release_held_buttons();
				}
				Some(0)
			},
			WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => self.key(msg, wparam, lparam),
			WM_SETFOCUS | WM_KILLFOCUS => {
				let focused = msg == WM_SETFOCUS;
				if let Some(web) = self.web() {
					web.set_focused(focused);
				}
				let event = if focused && self.buttons.get() != 0 {
					WebViewEvent::PointerFocus
				} else {
					WebViewEvent::Focus(focused)
				};
				report(&self.shared, self.id, event);
				Some(0)
			},
			_ => None,
		}
	}

	/// Paints the frame shown over the whole window (stretched while the
	/// page catches up with a new size).
	fn paint(&self, hwnd: HWND) {
		// SAFETY: painting this thread's own window between `BeginPaint` and
		// `EndPaint`, from a bitmap of the dimensions its header states.
		unsafe {
			let mut paint: PAINTSTRUCT = std::mem::zeroed();
			let dc = BeginPaint(hwnd, &mut paint);
			if let Some(bitmap) = self.frame.borrow().as_ref() {
				let mut client: RECT = std::mem::zeroed();
				GetClientRect(hwnd, &mut client);
				let mut info: BITMAPINFO = std::mem::zeroed();
				info.bmiHeader = BITMAPINFOHEADER {
					biSize: size_of::<BITMAPINFOHEADER>() as u32,
					biWidth: bitmap.width as i32,
					// Negative: the top row comes first.
					biHeight: -(bitmap.height as i32),
					biPlanes: 1,
					biBitCount: 32,
					biCompression: BI_RGB,
					..std::mem::zeroed()
				};
				SetStretchBltMode(dc, COLORONCOLOR);
				StretchDIBits(
					dc,
					0,
					0,
					client.right,
					client.bottom,
					0,
					0,
					bitmap.width as i32,
					bitmap.height as i32,
					bitmap.pixels.as_ptr().cast(),
					&raw const info,
					DIB_RGB_COLORS,
					SRCCOPY,
				);
			}
			EndPaint(hwnd, &raw const paint);
		}
	}

	/// Pixel `(x, y)` of page window `hwnd` in device px for `layout`
	/// (`(width, height, scale)`).
	fn at_layout(
		hwnd: HWND,
		(width, height, scale): (u32, u32, f64),
		(x, y): (i32, i32),
	) -> crate::DVec2 {
		// SAFETY: plain data, filled by the query of this thread's window.
		let client = unsafe {
			let mut client: RECT = std::mem::zeroed();
			GetClientRect(hwnd, &mut client);
			client
		};
		crate::DVec2::new(
			f64::from(x) * f64::from(width) * scale / f64::from(client.right.max(1)),
			f64::from(y) * f64::from(height) * scale / f64::from(client.bottom.max(1)),
		)
	}

	/// Pixel `(x, y)` of page window `hwnd` in device px of `web`'s frames.
	fn at(hwnd: HWND, web: &Web, point: (i32, i32)) -> crate::DVec2 {
		Self::at_layout(hwnd, web.layout.get(), point)
	}

	/// The pointer moved (a drag included); its leaving is tracked from the
	/// first move on.
	fn motion(&self, hwnd: HWND, lparam: LPARAM) {
		if !self.hovered.replace(true) {
			let mut track = TRACKMOUSEEVENT {
				cbSize:      size_of::<TRACKMOUSEEVENT>() as u32,
				dwFlags:     TME_LEAVE,
				hwndTrack:   hwnd,
				dwHoverTime: 0,
			};
			// SAFETY: a request of the declared size for this thread's window.
			unsafe { TrackMouseEvent(&mut track) };
		}
		let Some(web) = self.web() else {
			return;
		};
		let at = Self::at(hwnd, &web, input::lparam_point(lparam));
		let (buttons, held) = (self.buttons.get(), input::held());
		web.with_page(|page| {
			page.input(&Input::Motion { x: at.x, y: at.y, buttons, held });
		});
	}

	/// Which click of a row a press of the button `bit` at `(x, y)` is.
	fn clicks(&self, bit: Buttons, (x, y): (i32, i32)) -> u32 {
		// SAFETY: plain queries of the message being handled and a setting.
		let (time, interval) = unsafe { (GetMessageTime(), GetDoubleClickTime()) };
		let last = self.press.get();
		let again = last.bit == bit
			&& time.wrapping_sub(last.time).cast_unsigned() <= interval
			&& (x - last.x).abs() <= CLICK_SLOP
			&& (y - last.y).abs() <= CLICK_SLOP;
		let count = if again { last.count + 1 } else { 1 };
		self.press.set(Press { bit, time, x, y, count });
		count
	}

	/// Marks the pointer as having left the page, deferring [`Input::Leave`]
	/// while a mouse button is still held.
	fn mouse_leave_with(&self, mut emit: impl FnMut(&Input)) {
		self.hovered.set(false);
		if self.buttons.get() == 0 {
			emit(&Input::Leave);
		}
	}

	/// Handles a press or release of `button` at client pixel `point` and
	/// forwards the resulting input through `emit`. A release whose bit was
	/// already cleared (for example after capture loss) is ignored so the page
	/// does not see a duplicate `mouseup`.
	#[allow(
		clippy::too_many_arguments,
		reason = "keeps Win32 dispatch decoupled from the page emitter for unit tests"
	)]
	fn button_with(
		&self,
		hwnd: HWND,
		button: PointerButton,
		pressed: bool,
		point: (i32, i32),
		layout: (u32, u32, f64),
		held_mods: Held,
		mut emit: impl FnMut(&Input),
	) {
		let bit = bit(button);
		let clicks = if pressed {
			self.buttons.update(|held| held | bit);
			// SAFETY: this thread's own window takes the pointer and the
			// keyboard.
			unsafe {
				SetCapture(hwnd);
				SetFocus(hwnd);
			}
			self.clicks(bit, point)
		} else {
			let before = self.buttons.get();
			if before & bit == 0 {
				return;
			}
			let after = before & !bit;
			self.buttons.set(after);
			if after == 0 {
				// SAFETY: releases the capture taken at the press if still held
				// here.
				unsafe {
					if GetCapture() == hwnd {
						ReleaseCapture();
					}
				}
			}
			1
		};
		let at = Self::at_layout(hwnd, layout, point);
		let input = Input::Button {
			x: at.x,
			y: at.y,
			button,
			pressed,
			buttons: self.buttons.get(),
			clicks,
			held: held_mods,
		};
		emit(&input);
	}

	/// `button` went down or up: a press focuses the page, and the pointer
	/// stays the page's while a button is held.
	fn button(&self, hwnd: HWND, button: PointerButton, pressed: bool, lparam: LPARAM) {
		let Some(web) = self.web() else {
			return;
		};
		let point = input::lparam_point(lparam);
		self.button_with(hwnd, button, pressed, point, web.layout.get(), input::held(), |input| {
			web.with_page(|page| page.input(input));
		});
	}

	/// Clears any held mouse buttons after Windows takes capture away, emitting
	/// off-viewport releases (`(-scale, -scale)`, `clicks: 0`) so the engine
	/// drops its pressed state without activating the control under the live
	/// cursor, and emits [`Input::Leave`] if the pointer already left while a
	/// button was held.
	fn release_held_buttons_with(&self, scale: f64, modifiers: Held, mut emit: impl FnMut(&Input)) {
		let held = self.buttons.replace(0);
		if held == 0 {
			return;
		}
		// Match `Input::Leave`'s CSS px (-1, -1) after division by `scale` so
		// WebKit's viewport-clipped hit test targets no element when canceling.
		let off = -scale.max(1.0);
		for (button, remaining) in release_sequence(held) {
			emit(&Input::Button {
				x: off,
				y: off,
				button,
				pressed: false,
				buttons: remaining,
				clicks: 0,
				held: modifiers,
			});
		}
		if !self.hovered.get() {
			emit(&Input::Leave);
		}
	}

	/// Clears any held mouse buttons after Windows takes capture away and
	/// notifies the page when one is attached.
	fn release_held_buttons(&self) {
		let Some(web) = self.web() else {
			self.buttons.set(0);
			return;
		};
		self.release_held_buttons_with(web.layout.get().2, input::held(), |input| {
			web.with_page(|page| page.input(input));
		});
	}

	/// The wheel turned over the page: scrolling in DOM sign (Shift turns a
	/// vertical wheel horizontal).
	fn wheel(&self, hwnd: HWND, horizontal: bool, wparam: WPARAM, lparam: LPARAM) {
		let Some(web) = self.web() else {
			return;
		};
		let (x, y) = input::lparam_point(lparam);
		let mut client = POINT { x, y };
		// SAFETY: converts a screen point for this thread's window.
		unsafe { ScreenToClient(hwnd, &mut client) };
		let at = Self::at(hwnd, &web, (client.x, client.y));
		let page = web.present.borrow().page();
		let notches = input::wheel_notches(wparam);
		let (mut dx, mut dy) = if horizontal {
			(notches * input::wheel_step(true, page.w), 0.0)
		} else {
			(0.0, -notches * input::wheel_step(false, page.h))
		};
		let held = input::held();
		if held.shift && dx == 0.0 {
			(dx, dy) = (dy, 0.0);
		}
		let d = web.density();
		web.with_page(|page| {
			page.input(&Input::Scroll {
				x: at.x,
				y: at.y,
				dx: dx * d.x,
				dy: dy * d.y,
				held,
				step: WheelStep::Gesture,
			});
		});
	}

	/// A key went down or up: the app's shortcuts first for chords,
	/// function keys and the Escape a page leaves to the app
	/// ([`PageState::escapes`]), then the page, as the key at its US position
	/// with the keysym of what it types (a named key's own). System keys go on
	/// to the default procedure too (Alt+F4, the window menu).
	fn key(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
		let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
		let used = (!matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP)).then_some(0);
		let message = KeyMessage::new(wparam, lparam);
		let mut held = input::held();
		let typed = message
			.characters(message.key(held), held)
			.chars()
			.next()
			.filter(|ch| !ch.is_control() && !('\u{f700}'..='\u{f8ff}').contains(ch));
		// AltGr (Ctrl+Alt to Windows) typing a character (`@` on AZERTY):
		// text for the page, no chord, which the engine would type nothing for.
		let alt_gr = held.ctrl && held.alt && typed.is_some();
		if alt_gr {
			held.ctrl = false;
			held.alt = false;
		}
		let escape = message.vk == VK_ESCAPE && !held.shift && self.escapes.get();
		if pressed
			&& !alt_gr
			&& (held.ctrl || held.alt || (VK_F1..=VK_F24).contains(&message.vk) || escape)
			&& let Some(shared) = self.shared.upgrade()
		{
			let msg = MSG {
				hwnd:    shared.hwnd(),
				message: msg,
				wParam:  wparam,
				lParam:  lparam,
				time:    0,
				pt:      POINT { x: 0, y: 0 },
			};
			if shared.key_down(&msg) {
				return Some(0);
			}
		}
		// The physical key: `code` names Ctrl and the Windows key by role.
		let code = crate::keycodes::pc_roles(message.code());
		let Some(stroke) = keys::host_stroke(code, typed) else {
			tracing::debug!(?code, "a key the web engine has no keysym for");
			return used;
		};
		let Some(web) = self.web() else {
			return used;
		};
		if pressed
			&& let Some(command) = keys::clipboard_chord(stroke.code, stroke.sym, held)
			&& self.clipboard(&web, command, held.ctrl && held.shift)
		{
			return used;
		}
		let input =
			Input::Key { code: stroke.code, sym: stroke.sym, pressed, text: stroke.text, held };
		web.with_page(|page| page.input(&input));
		used
	}

	/// Carries the system clipboard to or from the engine's own for
	/// clipboard command `command` of `web`'s page; `true` when the key
	/// that asked is used up. A paste stages the system clipboard's text
	/// and HTML for the key's own paste (`plain`: its text alone, pasted by
	/// WebKit's `PasteAsPlainText` instead of the key). What a copy or cut
	/// puts on the engine's clipboard goes on the system's too.
	fn clipboard(&self, web: &Web, command: EditCommand, plain: bool) -> bool {
		let Some(shared) = self.shared.upgrade() else {
			return false;
		};
		let owner = shared.hwnd();
		// A host process's page runs the command itself, with the system
		// clipboard: the key is used up.
		let hosted = Cell::new(false);
		web.with_page(|page| {
			let engine::Page::Agent(page) = page else {
				return;
			};
			let edit = match command {
				EditCommand::Copy => agent::Edit::Copy,
				EditCommand::Cut => agent::Edit::Cut,
				EditCommand::Paste => agent::Edit::Paste,
				_ => return,
			};
			page.edit(edit, Pasteboard(owner));
			hosted.set(true);
		});
		if hosted.get() {
			return true;
		}
		let Some(engine) = Engine::loaded() else {
			return false;
		};
		let mut used = false;
		web.with_page(|page| {
			let Some(view) = page.view() else {
				return;
			};
			carry(engine, view, owner, command, plain);
			if plain && command == EditCommand::Paste {
				view.edit(c"PasteAsPlainText");
				used = true;
			}
		});
		used
	}
}

/// Carries the system clipboard (`owner`'s) to or from the engine's own
/// for clipboard command `command` about to run in `view`'s page: a paste
/// stages its text and HTML (only its text when `plain`); what a copy or
/// a cut puts on the engine's clipboard goes on the system's too.
fn carry(engine: &Engine, view: &View, owner: HWND, command: EditCommand, plain: bool) {
	match command {
		EditCommand::Paste => {
			let clip = clipboard::read(false);
			let html = if plain { None } else { clip.html.as_deref() };
			engine.stage_paste(&clip.text.unwrap_or_default(), html);
		},
		EditCommand::Copy | EditCommand::Cut => view.watch_copy(move |text| {
			// `None`: nothing was selected, so the clipboard stays.
			if let Some(text) = text.filter(|text| !text.is_empty()) {
				let data = ClipboardData { text: Some(text), ..ClipboardData::default() };
				clipboard::write(owner, &data);
			}
		}),
		_ => {},
	}
}

// --------------------------------------------------------------- views

/// The system clipboard, for a driven page's Edit commands and a host
/// process's.
struct Pasteboard(HWND);

impl Clipboard for Pasteboard {
	fn read(&self) -> ClipboardData {
		clipboard::read(true)
	}

	fn write(&self, data: &ClipboardData) {
		clipboard::write(self.0, data);
	}
}

/// One embedded web view.
struct Entry {
	/// Its page and where it shows.
	web:     Rc<Web>,
	/// The container: shows the part of the page its clip leaves, shaped to
	/// its corners minus its holes.
	frame:   HWND,
	/// The page window, at the page's box in `frame`.
	page:    HWND,
	/// How it shows.
	look:    Rc<WebViewLook>,
	/// `frame` has a region.
	shaped:  bool,
	/// Focus was asked for and has not landed: the page is not shown (a
	/// hidden window takes no focus).
	focus:   bool,
	/// The address the page shows, else the one it was last asked to
	/// load: where a page opened again loads ([`Entry::reopen`]).
	address: Rc<RefCell<String>>,
	/// The store its page keeps its data in (a proxied one's own).
	store:   KeptStore,
	/// The proxy its page loads through.
	proxy:   Option<KeptProxy>,
	/// Its page may open popups, once `WebView2` draws it
	/// ([`Views::set_popups`]).
	popups:  bool,
}

/// What became of a web view whose engine failed its page
/// ([`Views::recover`]).
pub enum Recovery {
	/// Its page opened again, in a new host or in this process, loading
	/// its address.
	Reopened,
	/// It left for `WebView2`, to be made again there.
	Moved(Box<Moved>),
}

/// A web view leaving for `WebView2` ([`Views::recover`]): what it is made
/// again with, and how it showed.
pub struct Moved {
	/// The address it loads.
	pub url:     String,
	/// Its rectangle (points).
	pub rect:    DRect,
	/// How it showed.
	pub look:    Rc<WebViewLook>,
	/// Shown by the app.
	pub visible: bool,
	/// It had the keyboard.
	pub focused: bool,
	/// Its page may open popups.
	pub popups:  bool,
	/// The sibling window right above its container (null: it was on top),
	/// to stack the new one where it stood.
	pub above:   HWND,
}

impl Entry {
	/// Whether it shows: the app shows it and its look is one a window can
	/// take (untransformed, opaque).
	fn shown(&self) -> bool {
		self.web.visible.get() && self.look.transform.is_none() && self.look.alpha >= 1.0
	}

	/// Whether its page failed for its engine's sake, not the page's: none
	/// opened (no engine loaded, no host started), or its host ended. Not
	/// while something holds the page.
	fn engine_failed(&self) -> bool {
		self
			.web
			.page
			.try_borrow_mut()
			.is_ok_and(|page| match page.as_ref() {
				None => true,
				Some(engine::Page::Agent(page)) => page.ended(),
				Some(_) => false,
			})
	}

	/// Opens a page in place of the one that failed, with the engine that
	/// draws new pages now ([`current`]): a new host, or the engine in this
	/// process. Laid out, shown and focused as the view is, it loads its
	/// address.
	///
	/// # Errors
	/// No host starts, or the engine does not load.
	fn reopen(&self) -> Result<(), String> {
		let proxy = self.proxy.as_ref().map(KeptProxy::get);
		let page = open(&self.web, &self.address, self.store.get(), proxy)?;
		tracing::debug!(id = self.web.id.0, hosted = !page.is_wpe(), "web page reopened");
		let (width, height, scale) = self.web.layout.get();
		if width > 0 {
			page.resize(width, height, scale);
		}
		page.set_visible(self.shown());
		page.set_focused(self.web.focused.get());
		let resumed = resumed(&page);
		drop(self.web.page.replace(Some(page)));
		present_directly(&self.web);
		let url = self.address.borrow().clone();
		if !url.is_empty() && !resumed {
			self.web.with_page(|page| page.load(&url));
		}
		Ok(())
	}

	/// Places the container and the page window in it for the page's
	/// rectangle and look at `scale` pixels per point.
	fn placement(&mut self, scale: f64) -> Placement {
		Placement::new(
			self.frame,
			self.web.present.borrow().page(),
			&self.look,
			&mut self.shaped,
			scale,
		)
	}

	fn arrange(bounds: &Placement, window: HWND) {
		let page = bounds.apply();
		// SAFETY: this thread's own child window.
		unsafe {
			SetWindowPos(
				window,
				std::ptr::null_mut(),
				page.left,
				page.top,
				page.right - page.left,
				page.bottom - page.top,
				SWP_NOZORDER | SWP_NOACTIVATE,
			);
		}
	}

	/// Shows the container while [`shown`](Self::shown); returns whether
	/// the page should draw (a driven page draws on while hidden: its
	/// scripts wait for its frames).
	fn visibility(&self) -> (bool, bool) {
		let shown = self.shown();
		#[cfg(feature = "webview-drive")]
		let driven = self.web.driver.borrow().is_some();
		#[cfg(not(feature = "webview-drive"))]
		let driven = false;
		(shown, shown || driven)
	}
}

fn show(frame: HWND, shown: bool) {
	// SAFETY: this thread's own child window.
	unsafe { ShowWindow(frame, if shown { SW_SHOWNA } else { SW_HIDE }) };
}

/// A window's web views drawn by WPE WebKit.
pub struct Views(RefCell<Vec<Entry>>);

impl Views {
	/// None yet.
	pub const fn new() -> Self {
		Self(RefCell::new(Vec::new()))
	}

	/// Web view `id`'s page, while it exists.
	fn web(&self, id: WebViewId) -> Option<Rc<Web>> {
		self
			.0
			.borrow()
			.iter()
			.find(|entry| entry.web.id == id)
			.map(|entry| Rc::clone(&entry.web))
	}

	/// Whether web view `id` is one of these.
	pub fn has(&self, id: WebViewId) -> bool {
		self.0.borrow().iter().any(|entry| entry.web.id == id)
	}

	/// Keeps whether web view `id`'s page may open popups for `WebView2`, if
	/// the view moves there ([`Self::recover`]): WPE WebKit reports them all.
	pub fn set_popups(&self, id: WebViewId, on: bool) {
		if let Some(entry) = self.0.borrow_mut().iter_mut().find(|e| e.web.id == id) {
			entry.popups = on;
		}
	}

	/// Embeds web view `id` loading `url` at `rect` in `shared`'s window,
	/// in front of the others, its data kept in `store` (through `proxy`:
	/// in the store of the proxy's realm beside it); a page that cannot
	/// exist reports why ([`WebViewEvent::Failed`]).
	pub fn create(
		&self,
		id: WebViewId,
		shared: &Rc<Shared>,
		url: &str,
		rect: DRect,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
	) {
		let proxied = proxy.and_then(|proxy| engine::proxied_name(store, proxy));
		let (store, family) = match &proxied {
			Some(name) => (WebStore::Named(name), engine::store_dir(store)),
			None => (store, None),
		};
		let window = Rc::downgrade(shared);
		let frame = frame_window(shared.hwnd());
		let state = Rc::new(PageState {
			shared: window.clone(),
			id,
			web: RefCell::new(Weak::new()),
			buttons: Cell::new(0),
			hovered: Cell::new(false),
			press: Cell::default(),
			frame: RefCell::new(None),
			cursor: Cell::new(Cursor::Default),
			escapes: Cell::new(false),
		});
		let page = page_window(frame, &state);
		let web = Rc::new(Web {
			id,
			store: engine::store_dir(store),
			family,
			page: RefCell::new(None),
			present: RefCell::new(Presenter {
				window: page,
				state:  Rc::clone(&state),
				page:   rect,
				grab:   None,
				direct: None,
			}),
			visible: Cell::new(true),
			layout: Cell::new((0, 0, 0.0)),
			focused: Cell::new(false),
			#[cfg(feature = "webview-drive")]
			driver: RefCell::new(None),
			grabbing: RefCell::new(None),
		});
		state.web.replace(Rc::downgrade(&web));
		let scale = shared.scale.get();
		let address = Rc::new(RefCell::new(url.to_owned()));
		let mut entry = Entry {
			web: Rc::clone(&web),
			frame,
			page,
			look: Rc::default(),
			shaped: false,
			focus: false,
			address: Rc::clone(&address),
			store: KeptStore::of(store),
			proxy: proxy.map(KeptProxy::of),
			popups: false,
		};
		Entry::arrange(&entry.placement(scale), entry.page);
		show(entry.frame, entry.shown());
		self.0.borrow_mut().push(entry);
		let page = match open(&web, &address, store, proxy) {
			Ok(page) => page,
			Err(why) => {
				tracing::warn!(error = %why, "cannot create a web page");
				report(&window, id, WebViewEvent::Failed(why));
				return;
			},
		};
		let resumed = resumed(&page);
		tracing::debug!(id = id.0, store = store.kind(), resumed, "web view created");
		web.page.replace(Some(page));
		present_directly(&web);
		web.relayout(&WebViewLook::default(), scale);
		if !url.is_empty() && !resumed {
			web.with_page(|page| page.load(url));
		}
	}

	/// Recovers web view `id` after its page reported a failure, when the
	/// failure was its engine's ([`Entry::engine_failed`]): the page opens
	/// again with the engine that draws new pages now ([`current`]: a new
	/// host, or, ABKit being outdated, the engine in this process), else
	/// the view leaves for `WebView2` (its window giving `shared` back the
	/// focus it held). `None` for any other failure (a page that did not
	/// load), which is the app's to hear.
	pub fn recover(&self, shared: &Shared, id: WebViewId) -> Option<Recovery> {
		let mut views = self.0.try_borrow_mut().ok()?;
		let at = views.iter().position(|entry| entry.web.id == id)?;
		if !views[at].engine_failed() {
			return None;
		}
		if current() != Drawn::System {
			match views[at].reopen() {
				Ok(()) => return Some(Recovery::Reopened),
				Err(why) => tracing::warn!(error = %why, "cannot reopen a web page"),
			}
		}
		let entry = views.remove(at);
		drop(views);
		let focused = entry.web.focused.get();
		if holds_focus(entry.frame) {
			shared.take_focus_back();
		}
		// SAFETY: a plain query of this thread's own child window.
		let above = unsafe { GetWindow(entry.frame, GW_HWNDPREV) };
		close(&entry);
		tracing::info!(id = id.0, "a web view moves to WebView2");
		let rect = entry.web.present.borrow().page();
		Some(Recovery::Moved(Box::new(Moved {
			url: entry.address.take(),
			rect,
			look: entry.look,
			visible: entry.web.visible.get(),
			focused,
			popups: entry.popups,
			above,
		})))
	}

	/// Places every web view again for a new DPI.
	pub fn rescale(&self, scale: f64) {
		let placed: Vec<_> = self
			.0
			.borrow_mut()
			.iter_mut()
			.map(|entry| (Rc::clone(&entry.web), entry.placement(scale), entry.page))
			.collect();
		for (web, bounds, page) in placed {
			Entry::arrange(&bounds, page);
			web.relayout(&bounds.look, scale);
		}
	}

	/// Moves web view `id` to `rect` (points) and, with `look`, gives it its
	/// container's region (corners, clip, holes) and input, placing it once
	/// for both; a transformed or translucent page hides. A page the new
	/// look hides or stops taking input gives the window the focus it held.
	pub fn update(
		&self,
		shared: &Shared,
		id: WebViewId,
		rect: DRect,
		look: Option<Rc<WebViewLook>>,
	) {
		let changed = look.is_some();
		let scale = shared.scale.get();
		let (web, bounds, page, visibility, released) = {
			let mut views = self.0.borrow_mut();
			let Some(entry) = views.iter_mut().find(|entry| entry.web.id == id) else {
				return;
			};
			let held = holds_focus(entry.frame);
			entry.web.present.borrow_mut().page = rect;
			if let Some(look) = look {
				entry.web.present.borrow().state.escapes.set(look.escapes);
				entry.look = look;
			}
			let visibility = changed.then(|| entry.visibility());
			let released = held && !(entry.shown() && entry.look.interactive);
			(Rc::clone(&entry.web), entry.placement(scale), entry.page, visibility, released)
		};
		Entry::arrange(&bounds, page);
		if let Some((shown, _)) = visibility {
			// SAFETY: this thread's own container window.
			unsafe { EnableWindow(bounds.frame, i32::from(bounds.look.interactive)) };
			show(bounds.frame, shown);
		}
		if released {
			shared.take_focus_back();
		}
		if let Some((_, running)) = visibility {
			web.with_page(|page| page.set_visible(running));
		}
		web.relayout(&bounds.look, scale);
		self.settle_focus(id);
	}

	/// Stacks the containers in `order`, back to front, above the ones it
	/// leaves out.
	pub fn order(&self, order: &[WebViewId]) {
		for id in order {
			let frame = self
				.0
				.borrow()
				.iter()
				.find(|entry| entry.web.id == *id)
				.map(|entry| entry.frame);
			if let Some(frame) = frame {
				// SAFETY: this thread's own child window; only its z-order
				// changes.
				unsafe {
					SetWindowPos(frame, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
				}
			}
		}
	}

	/// Shows or hides web view `id`; hiding it gives the window the focus
	/// the page held (a window that loses it by being hidden leaves the
	/// thread without a focus window).
	pub fn set_visible(&self, shared: &Shared, id: WebViewId, visible: bool) {
		let (web, frame, (shown, running), held) = {
			let views = self.0.borrow();
			let Some(entry) = views.iter().find(|entry| entry.web.id == id) else {
				return;
			};
			if entry.web.visible.replace(visible) == visible {
				return;
			}
			(
				Rc::clone(&entry.web),
				entry.frame,
				entry.visibility(),
				!visible && holds_focus(entry.frame),
			)
		};
		if held {
			shared.take_focus_back();
		}
		show(frame, shown);
		web.with_page(|page| page.set_visible(running));
		self.settle_focus(id);
	}

	/// Loads `url` in web view `id`.
	pub fn navigate(&self, id: WebViewId, url: &str) {
		if let Some(web) = self.web(id) {
			web.with_page(|page| page.load(url));
		}
	}

	/// Moves web view `id` through its history, reloads or stops it.
	pub fn go(&self, id: WebViewId, nav: WebNav) {
		if let Some(web) = self.web(id) {
			web.with_page(|page| page.go(nav));
		}
	}

	/// Carries Edit command `command` (Undo, Redo, Cut, Copy, Paste, Select
	/// All) out in web view `id`'s page as its key would, through the
	/// system clipboard (`shared`'s window's): a row of the context menu
	/// the page asked for. Other commands do nothing.
	pub fn edit(&self, shared: &Shared, id: WebViewId, command: EditCommand) {
		let Some(web) = self.web(id) else {
			return;
		};
		let owner = shared.hwnd();
		let (edit, name) = match command {
			EditCommand::Copy => (agent::Edit::Copy, c"Copy"),
			EditCommand::Cut => (agent::Edit::Cut, c"Cut"),
			EditCommand::Paste => (agent::Edit::Paste, c"Paste"),
			EditCommand::SelectAll => (agent::Edit::SelectAll, c"SelectAll"),
			EditCommand::Undo => (agent::Edit::Undo, c"Undo"),
			EditCommand::Redo => (agent::Edit::Redo, c"Redo"),
			_ => return,
		};
		web.with_page(|page| {
			if let engine::Page::Agent(page) = page {
				page.edit(edit, Pasteboard(owner));
				return;
			}
			if let (Some(engine), Some(view)) = (Engine::loaded(), page.view()) {
				carry(engine, view, owner, command, false);
				view.edit(name);
			}
		});
	}

	/// Gives web view `id` keyboard focus, or hands it back to the window.
	/// A request the page cannot take yet (not shown) waits
	/// ([`Self::settle_focus`]).
	pub fn focus(&self, shared: &Shared, id: WebViewId, on: bool) {
		let held = {
			let mut views = self.0.borrow_mut();
			let Some(entry) = views.iter_mut().find(|entry| entry.web.id == id) else {
				return;
			};
			entry.focus = on;
			!on && holds_focus(entry.frame)
		};
		if held {
			shared.take_focus_back();
		}
		if on {
			self.settle_focus(id);
		}
	}

	/// Moves keyboard focus into web view `id` when the app asked for it
	/// and its page can take it (shown and taking input).
	fn settle_focus(&self, id: WebViewId) {
		let page = {
			let mut views = self.0.borrow_mut();
			let Some(entry) = views.iter_mut().find(|entry| entry.web.id == id) else {
				return;
			};
			if !entry.focus || !entry.shown() || !entry.look.interactive {
				return;
			}
			entry.focus = false;
			entry.page
		};
		// SAFETY: this thread's own window, focused with no borrow held: its
		// focus event reaches the app from here.
		unsafe { SetFocus(page) };
	}

	/// Reports a still of web view `id`'s frame ([`WebViewEvent::Snapshot`]):
	/// the frame its window paints, or, where the engine presents into the
	/// window itself, its next frame, handed over for this, or a host
	/// process's capture of its page (its web process draws into the window
	/// and hands nothing back). Nothing before the first frame, nor from a
	/// page that draws none in time.
	pub fn snapshot(&self, shared: &Rc<Shared>, id: WebViewId) {
		let Some(web) = self.web(id) else {
			return;
		};
		let window = Rc::downgrade(shared);
		let still = web.present.borrow().snapshot();
		if let Some(still) = still {
			report(&window, id, WebViewEvent::Snapshot(still));
			return;
		}
		if let Ok(page) = web.page.try_borrow()
			&& let Some(engine::Page::Agent(page)) = page.as_ref()
		{
			page.still(move |png| {
				if let (Some(png), Some(shared)) = (png, window.upgrade()) {
					shared.webviews.deliver_png(&shared, id, png);
				}
			});
			return;
		}
		let (width, height, _) = web.layout.get();
		let grabs = web.present.borrow().direct()
			&& width > 0
			&& height > 0
			&& web.grabbing.borrow().is_none();
		let Some(engine) = Engine::loaded().filter(|_| grabs) else {
			return;
		};
		let glib = engine.glib();
		let resume = {
			let web = Rc::downgrade(&web);
			move || {
				if let Some(web) = web.upgrade() {
					web.grabbing.take();
					web.present.borrow_mut().grab(None);
				}
			}
		};
		let timeout = glib.after(STILL_PATIENCE, resume.clone());
		web.grabbing.replace(Some(Box::new(move |still| {
			glib.cancel(timeout);
			// Out of the engine's frame callback before it presents again.
			glib.after(0, resume);
			report(&window, id, WebViewEvent::Snapshot(still));
		})));
		web.present
			.borrow_mut()
			.grab(Some(f64::from(width) / f64::from(height)));
	}

	/// Says where web view `id`'s Web Inspector is (`None` without such a
	/// view or a page): WPE WebKit inspects pages through its server.
	pub fn inspect(&self, id: WebViewId) -> Option<WebInspector> {
		let web = self.web(id)?;
		let page = web.page.try_borrow().ok()?;
		page.as_ref()?.inspect()
	}

	/// Readies `store` for a page about to load `url` (a private store,
	/// whose pages each have their own, is not): the host process connects
	/// to its server ([`agent::Host::warm`], starting the host when none
	/// runs), the engine in this process connects or looks the host up once
	/// it is loaded ([`Engine::warm`]). `WebView2` offers apps no connecting
	/// ahead of a page: nothing for the system's.
	pub fn warm(store: WebStore<'_>, url: &str) {
		let Some(dir) = engine::store_dir(store) else {
			return;
		};
		match current() {
			Drawn::System => {},
			Drawn::Wpe => {
				if let Some(engine) = Engine::loaded() {
					engine.warm(&dir, url);
				}
			},
			Drawn::Agent => {
				match agent::Host::get(Caps { clock: Some(display_clock()) }, drain_wake()) {
					Ok(host) => host.warm(&dir, url),
					Err(why) => tracing::debug!(reason = why, "no web host to warm"),
				}
			},
		}
	}

	/// Erases every cookie, storage and cache entry of `store` and of the
	/// proxied stores beside it this window's pages keep theirs in (nothing
	/// for a private one), then reloads this window's pages keeping their
	/// data there. Before any page loaded the engine, the store's
	/// directories are removed.
	pub fn clear(&self, store: WebStore<'_>) {
		if drawn() == Drawn::System {
			return;
		}
		let Some(dir) = engine::store_dir(store) else {
			return;
		};
		let hosted = current() == Drawn::Agent;
		let Some(eraser) = Eraser::running(hosted) else {
			Eraser::remove(hosted, &dir);
			return;
		};
		let webs: Vec<Rc<Web>> = self
			.0
			.borrow()
			.iter()
			.map(|entry| Rc::clone(&entry.web))
			.collect();
		let mut dirs = vec![dir.clone()];
		for own in webs
			.iter()
			.filter(|web| web.family.as_ref() == Some(&dir))
			.filter_map(|web| web.store.clone())
		{
			if !dirs.contains(&own) {
				dirs.push(own);
			}
		}
		for dir in dirs {
			let pages: Vec<Weak<Web>> = webs
				.iter()
				.filter(|web| web.store.as_ref() == Some(&dir))
				.map(Rc::downgrade)
				.collect();
			tracing::debug!(pages = pages.len(), "erasing website data");
			eraser.clear(&dir, move || {
				for web in pages.iter().filter_map(Weak::upgrade) {
					web.with_page(|page| page.go(WebNav::Reload));
				}
			});
		}
	}

	/// Runs `op` on web view `id`'s page (driven from its first call on);
	/// `None` when the answer follows as [`WebViewEvent::Answer`].
	#[cfg(feature = "webview-drive")]
	pub fn call(
		&self,
		shared: &Rc<Shared>,
		id: WebViewId,
		call: u64,
		op: WebCall,
	) -> Option<Result<WebAnswer, String>> {
		let Some(web) = self.web(id) else {
			return Some(Err(format!("no web view {}", id.0)));
		};
		// A host process's page is the host's to drive.
		if let Ok(page) = web.page.try_borrow()
			&& let Some(engine::Page::Agent(page)) = page.as_ref()
		{
			return page.call(call, op, Pasteboard(shared.hwnd()));
		}
		let Some(engine) = Engine::loaded() else {
			return Some(Err(stencil_i18n::tr!("web_error.no_engine").into_owned()));
		};
		if web.driver.borrow().is_none() {
			let window = Rc::downgrade(shared);
			let events = move |event| report(&window, id, event);
			let clipboard = Pasteboard(shared.hwnd());
			let Some(driver) = drive::Driver::new(engine, &web, clipboard, events) else {
				tracing::warn!(id = id.0, "cannot start driving a web view");
				return Some(Err(stencil_i18n::tr!("web_error.not_loaded").into_owned()));
			};
			web.driver.replace(Some(driver));
			web.with_page(|page| page.set_visible(true));
		}
		let driver = web.driver.borrow();
		driver.as_ref().and_then(|driver| driver.call(call, op))
	}

	/// Removes web view `id`, giving the window the focus its page held
	/// (destroying a window that has it leaves the thread without a focus
	/// window).
	pub fn destroy(&self, shared: &Shared, id: WebViewId) {
		let entry = {
			let mut views = self.0.borrow_mut();
			let Some(at) = views.iter().position(|entry| entry.web.id == id) else {
				return;
			};
			views.swap_remove(at)
		};
		tracing::debug!(id = id.0, "web view destroyed");
		if holds_focus(entry.frame) {
			shared.take_focus_back();
		}
		close(&entry);
	}

	/// Removes every web view (the window is going).
	pub fn close_all(&self) {
		let views = std::mem::take(&mut *self.0.borrow_mut());
		for entry in &views {
			close(entry);
		}
	}
}

/// A page for `web` keeping its data in `store` and loading through
/// `proxy` when given, reporting to its window and the address it shows to
/// `address`: the engine's in this process (loaded, and its main context
/// pumped, with the first), or a block of the host process
/// ([`open_hosted`]).
fn open(
	web: &Rc<Web>,
	address: &Rc<RefCell<String>>,
	store: WebStore<'_>,
	proxy: Option<WebProxy<'_>>,
) -> Result<engine::Page, String> {
	if current() == Drawn::Agent {
		if proxy.is_some() {
			tracing::warn!("ABHost cannot proxy a page; it loads directly");
		}
		return open_hosted(web, address);
	}
	let engine = Engine::get(Caps { clock: Some(display_clock()) })?;
	pump(engine.glib());
	let window = web.present.borrow().state.shared.clone();
	engine.page(store, proxy, reporter(&window, web.id, address), sink(web))
}

/// A block of the host process for `web`, keeping its data in `web`'s
/// store, reporting to its window and the address it shows to `address`,
/// its web process drawing into the page window, its cursor shown over it:
/// the host starts with the first page, and again with the first after it
/// ended.
fn open_hosted(web: &Rc<Web>, address: &Rc<RefCell<String>>) -> Result<engine::Page, String> {
	let host = agent::Host::get(Caps { clock: Some(display_clock()) }, drain_wake())?;
	let (state, window) = {
		let present = web.present.borrow();
		(Rc::downgrade(&present.state), present.window.addr())
	};
	let cursor = move |shown: Cursor| {
		let Some(state) = state.upgrade() else {
			return;
		};
		state.cursor.set(shown);
		// Windows asks again only when the pointer moves.
		if state.hovered.get() {
			cursor::set_system(shown);
		}
	};
	let reports = web.present.borrow().state.shared.clone();
	let url = address.borrow().clone();
	let page = host.page(web.store.as_deref(), &url, reporter(&reports, web.id, address), cursor)?;
	page.present_into(Some(window));
	Ok(engine::Page::Agent(page))
}

/// Whether `page` is a host process's parked page taken up showing the
/// address its web view was made for ([`agent::Page::resumed`]): loading
/// that would reload it.
fn resumed(page: &engine::Page) -> bool {
	matches!(page, engine::Page::Agent(page) if page.resumed())
}

/// The launch turned interactive: once, a moment later ([`START_AHEAD`],
/// the message window's timer), the host process starts ahead of the first
/// page with blocks ready for the pages to come ([`agent::start_ahead`]),
/// when the app shows web views (it set their policy,
/// [`crate::set_webview_policy`]) and they are a host process's
/// ([`current`]; the start is skipped once ABKit was given up). The first
/// page then needs no process started, and no block opened.
pub fn start_ahead() {
	thread_local! {
		/// The start was asked for.
		static ASKED: Cell<bool> = const { Cell::new(false) };
	}
	if !crate::webview::policy_set() || drawn() != Drawn::Agent || ASKED.replace(true) {
		return;
	}
	let Some(window) = messages() else {
		return;
	};
	let ms = u32::try_from(START_AHEAD.as_millis()).unwrap_or(u32::MAX);
	// SAFETY: a one-shot timer of this thread's own message window, which
	// [`pump_proc`] kills as it fires.
	unsafe { SetTimer(std::ptr::with_exposed_provenance_mut(window), START_TIMER, ms, None) };
}

/// Has the engine in this process present `web`'s page into its page
/// window itself where it can, handing frames over only while they are
/// grabbed. A host's pages present into it from the start
/// ([`open_hosted`]).
fn present_directly(web: &Rc<Web>) {
	let window = web.present.borrow().window.addr();
	let presents = Cell::new(false);
	web.with_page(|page| {
		if page.is_wpe() {
			presents.set(page.present_into(Some(window)));
		}
	});
	if !presents.get() {
		web.present.borrow_mut().direct = None;
		return;
	}
	let page = Rc::downgrade(web);
	web.present.borrow_mut().direct = Some(Box::new(move |on| {
		if let Some(web) = page.upgrade() {
			web.with_page(|page| {
				page.present_into(on.then_some(window));
			});
		}
	}));
}

/// Where page `id` reports: `window`, the address it shows kept in
/// `address` on the way, and the context menu it asks for placed at the
/// pointer.
fn reporter(window: &Weak<Shared>, id: WebViewId, address: &Rc<RefCell<String>>) -> Report {
	let (window, address) = (window.clone(), Rc::clone(address));
	Box::new(move |mut event| {
		match &mut event {
			WebViewEvent::Url(url) if !url.is_empty() => url.clone_into(&mut address.borrow_mut()),
			WebViewEvent::ContextMenu(menu) => {
				if let Some(shared) = window.upgrade() {
					menu.at = menu_at(&shared, id).as_vec2();
				}
			},
			_ => {},
		}
		report(&window, id, event);
	})
}

/// Where the context menu page `id` asked for opens (the window's
/// points): at the pointer over the page, else in its middle (the Menu
/// key).
fn menu_at(shared: &Shared, id: WebViewId) -> DVec2 {
	let page = shared
		.wpe
		.web(id)
		.map_or_default(|web| web.present.borrow().page());
	let mut at = POINT { x: 0, y: 0 };
	// SAFETY: a plain cursor query, converted for this thread's window.
	unsafe {
		GetCursorPos(&mut at);
		ScreenToClient(shared.hwnd(), &mut at);
	}
	let scale = shared.scale.get();
	let at = DVec2 { x: f64::from(at.x) / scale, y: f64::from(at.y) / scale };
	if page.contains(at) { at } else { page.center() }
}

/// Stops `entry`'s page and destroys its windows.
fn close(entry: &Entry) {
	entry.web.close(Vec::new());
	// SAFETY: this thread's own child window, destroyed once (its page
	// window goes with it).
	unsafe { DestroyWindow(entry.frame) };
}

/// Where `web`'s frames go: its presenter, then its page for what the
/// presenter asks back.
fn sink(web: &Rc<Web>) -> Sink {
	let web = Rc::downgrade(web);
	Sink {
		frame: Box::new(move |frame| {
			let Some(web) = web.upgrade() else {
				return;
			};
			let effects = web.present.borrow_mut().frame(frame);
			web.apply(effects);
		}),
		gone:  Box::new(|_| {}),
	}
}

#[cfg(test)]
mod tests {
	use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

	use super::*;

	fn test_state() -> Rc<PageState> {
		Rc::new(PageState {
			shared:  Weak::new(),
			id:      WebViewId(1),
			web:     RefCell::new(Weak::new()),
			buttons: Cell::new(0),
			hovered: Cell::new(false),
			press:   Cell::default(),
			frame:   RefCell::new(None),
			cursor:  Cell::new(Cursor::Default),
			escapes: Cell::new(false),
		})
	}

	#[test]
	fn release_sequence_clears_each_held_button_monotonically() {
		assert!(release_sequence(0).next().is_none());

		for button in POINTER_BUTTONS {
			let mask = bit(button);
			let releases: Vec<_> = release_sequence(mask).collect();
			assert_eq!(releases, vec![(button, 0)]);
		}

		let held =
			bit(PointerButton::Primary) | bit(PointerButton::Secondary) | bit(PointerButton::Forward);
		let releases: Vec<_> = release_sequence(held).collect();
		assert_eq!(releases, vec![
			(PointerButton::Primary, bit(PointerButton::Secondary) | bit(PointerButton::Forward)),
			(PointerButton::Secondary, bit(PointerButton::Forward)),
			(PointerButton::Forward, 0),
		]);
	}

	#[test]
	fn page_window_clears_held_buttons_on_capture_loss_and_cancel_mode() {
		let state = test_state();
		// SAFETY: creates a temporary message-only host and child page window
		// on this thread, sends capture-loss messages, and destroys both.
		unsafe {
			let parent = CreateWindowExW(
				0,
				w!("STATIC").0,
				std::ptr::null(),
				0,
				0,
				0,
				0,
				0,
				HWND_MESSAGE,
				std::ptr::null_mut(),
				GetModuleHandleW(std::ptr::null()),
				std::ptr::null(),
			);
			assert!(!parent.is_null(), "failed to create message parent window");
			let page = page_window(parent, &state);
			assert!(!page.is_null(), "failed to create page window");

			let held = bit(PointerButton::Primary) | bit(PointerButton::Secondary);
			state.buttons.set(held);

			// Keeping capture on `page` itself must preserve held buttons.
			SendMessageW(page, WM_CAPTURECHANGED, 0, page as LPARAM);
			assert_eq!(state.buttons.get(), held);

			// Losing capture to another window (or none) must clear all bits.
			SendMessageW(page, WM_CAPTURECHANGED, 0, 0);
			assert_eq!(state.buttons.get(), 0);

			// WM_CANCELMODE must clear held buttons even without holding capture.
			state.buttons.set(bit(PointerButton::Auxiliary));
			SendMessageW(page, WM_CANCELMODE, 0, 0);
			assert_eq!(state.buttons.get(), 0);

			DestroyWindow(page);
			DestroyWindow(parent);
		}
	}

	#[test]
	fn capture_loss_cancels_off_viewport_defers_leave_and_dedups_physical_up() {
		let state = test_state();
		let layout = (100, 50, 2.0);
		let mods = Held::default();
		// SAFETY: creates a temporary message-only parent and child page window
		// sized to 200x100 on this thread, exercises press/leave/cancel/release,
		// releases capture if still held, and destroys both windows.
		unsafe {
			let parent = CreateWindowExW(
				0,
				w!("STATIC").0,
				std::ptr::null(),
				0,
				0,
				0,
				0,
				0,
				HWND_MESSAGE,
				std::ptr::null_mut(),
				GetModuleHandleW(std::ptr::null()),
				std::ptr::null(),
			);
			assert!(!parent.is_null(), "failed to create message parent window");
			let page = page_window(parent, &state);
			assert!(!page.is_null(), "failed to create page window");
			SetWindowPos(
				page,
				std::ptr::null_mut(),
				0,
				0,
				200,
				100,
				SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
			);

			// 1. Capture loss inside the window cancels off-viewport without
			//    sending Leave, and a subsequent physical button-up is ignored.
			let mut events = Vec::new();
			state.hovered.set(true);
			state.button_with(page, PointerButton::Primary, true, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			assert!(matches!(
				events.as_slice(),
				[Input::Button {
					x,
					y,
					button: PointerButton::Primary,
					pressed: true,
					buttons: 1,
					clicks: 1,
					..
				}] if (*x - 50.0).abs() < f64::EPSILON && (*y - 25.0).abs() < f64::EPSILON
			));

			state.release_held_buttons_with(layout.2, mods, |e| events.push(e.clone()));
			assert!(matches!(
				events.as_slice(),
				[
					Input::Button { pressed: true, .. },
					Input::Button {
						x,
						y,
						button: PointerButton::Primary,
						pressed: false,
						buttons: 0,
						clicks: 0,
						..
					}
				] if (*x + 2.0).abs() < f64::EPSILON && (*y + 2.0).abs() < f64::EPSILON
			));

			let count_after_cancel = events.len();
			state.button_with(page, PointerButton::Primary, false, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			assert_eq!(events.len(), count_after_cancel, "physical up after cancel must not resend");

			// 2. Capture loss after leaving during a drag appends Input::Leave.
			events.clear();
			state.press.set(Press::default());
			state.hovered.set(true);
			state.button_with(page, PointerButton::Primary, true, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			state.mouse_leave_with(|e| events.push(e.clone()));
			assert!(!state.hovered.get());
			assert_eq!(events.len(), 1, "leave must stay deferred while a button is held");

			state.release_held_buttons_with(layout.2, mods, |e| events.push(e.clone()));
			assert!(matches!(
				events.as_slice(),
				[
					Input::Button { pressed: true, .. },
					Input::Button {
						x,
						y,
						button: PointerButton::Primary,
						pressed: false,
						buttons: 0,
						clicks: 0,
						..
					},
					Input::Leave,
				] if (*x + 2.0).abs() < f64::EPSILON && (*y + 2.0).abs() < f64::EPSILON
			));

			let count_after_leave = events.len();
			state.button_with(page, PointerButton::Primary, false, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			assert_eq!(events.len(), count_after_leave);

			// 3. Multi-button cancel releases in order off-viewport and dedups
			//    both physical ups.
			events.clear();
			state.press.set(Press::default());
			state.hovered.set(true);
			state.button_with(page, PointerButton::Primary, true, (50, 25), layout, mods, |_| {});
			state.button_with(page, PointerButton::Secondary, true, (50, 25), layout, mods, |_| {});
			state.release_held_buttons_with(layout.2, mods, |e| events.push(e.clone()));
			assert!(matches!(
				events.as_slice(),
				[
					Input::Button {
						x: x1,
						y: y1,
						button: PointerButton::Primary,
						pressed: false,
						buttons: 2,
						clicks: 0,
						..
					},
					Input::Button {
						x: x2,
						y: y2,
						button: PointerButton::Secondary,
						pressed: false,
						buttons: 0,
						clicks: 0,
						..
					},
				] if (*x1 + 2.0).abs() < f64::EPSILON
					&& (*y1 + 2.0).abs() < f64::EPSILON
					&& (*x2 + 2.0).abs() < f64::EPSILON
					&& (*y2 + 2.0).abs() < f64::EPSILON
			));
			let count_after_multi = events.len();
			state.button_with(page, PointerButton::Primary, false, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			state.button_with(page, PointerButton::Secondary, false, (50, 25), layout, mods, |e| {
				events.push(e.clone());
			});
			assert_eq!(events.len(), count_after_multi);

			// 4. Normal release dispatches at the live point once, and follow-up
			//    cancel is a no-op.
			events.clear();
			state.press.set(Press::default());
			state.hovered.set(true);
			state.button_with(page, PointerButton::Primary, true, (50, 25), layout, mods, |_| {});
			state.button_with(page, PointerButton::Primary, false, (60, 30), layout, mods, |e| {
				events.push(e.clone());
			});
			assert!(matches!(
				events.as_slice(),
				[Input::Button {
					x,
					y,
					button: PointerButton::Primary,
					pressed: false,
					buttons: 0,
					clicks: 1,
					..
				}] if (*x - 60.0).abs() < f64::EPSILON && (*y - 30.0).abs() < f64::EPSILON
			));
			state.release_held_buttons_with(layout.2, mods, |e| events.push(e.clone()));
			assert_eq!(events.len(), 1);

			if GetCapture() == page {
				ReleaseCapture();
			}
			DestroyWindow(page);
			DestroyWindow(parent);
		}
	}
}

//! The on-screen (touch) keyboard: asking for it through the window's
//! `InputPane`, and finding where it is through the shell's
//! `IFrameworkInputPane` (see `touch_keyboard` for the rules). Whether it
//! shows is up to Windows, which keeps it away while a hardware keyboard is at
//! hand. Before Windows 10 1607 desktop windows have no input pane, and
//! nothing comes up.
//!
//! Windows moves a window clear of the keyboard only while that doesn't listen
//! for it, by either interface. So one does only in full screen, where Windows
//! leaves it under the keyboard anyway.

use std::cell::{Cell, OnceCell, RefCell};

use windows::{
	UI::ViewManagement::InputPane,
	Win32::{
		Foundation::{HWND as WinHwnd, RECT as WinRect},
		System::{
			Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
			WinRT::IInputPaneInterop,
		},
		UI::Shell::{
			FrameworkInputPane, IFrameworkInputPane, IFrameworkInputPaneHandler,
			IFrameworkInputPaneHandler_Impl,
		},
	},
};
use windows_core::{BOOL, factory, implement};
use windows_sys::Win32::{
	Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
	Graphics::Gdi::ClientToScreen,
	UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, PostMessageW},
};

use super::{
	touch_keyboard::{self, Home, Sides},
	window::WM_TOUCH_KEYBOARD,
};

/// The on-screen keyboard as one window sees it.
#[derive(Default)]
pub struct TouchKeyboard {
	/// The window's input pane, from when the keyboard was first asked for.
	pane:  OnceCell<InputPane>,
	/// Tells where the keyboard is; `None` where Windows has none.
	shell: OnceCell<Option<IFrameworkInputPane>>,
	/// Hears of the keyboard, while the window is in full screen.
	watch: RefCell<Option<Watch>>,
	/// Where the keyboard is, as that heard.
	up:    Cell<Option<Sides>>,
	/// Where the window is without it.
	home:  Cell<Home>,
}

impl TouchKeyboard {
	/// Asks Windows to show the keyboard for `hwnd`, this thread's window.
	pub fn ask(&self, hwnd: HWND) {
		if self.watch.borrow().is_none() {
			// Notes where the window is before Windows moves it.
			self.home(hwnd);
		}
		match self.pane(hwnd).and_then(InputPane::TryShow) {
			Ok(accepted) => tracing::debug!(accepted, "on-screen keyboard asked for"),
			Err(error) => tracing::debug!(%error, "no on-screen keyboard"),
		}
	}

	/// Whether the keyboard was asked for, so that it may be up.
	pub fn asked(&self) -> bool {
		self.pane.get().is_some()
	}

	/// Has [`WM_TOUCH_KEYBOARD`] tell `hwnd`, this thread's window and in full
	/// screen, as the keyboard comes and goes.
	pub fn watch(&self, hwnd: HWND) {
		if self.watch.borrow().is_some() {
			return;
		}
		let Some(shell) = self.shell() else {
			return;
		};
		match Watch::new(shell, hwnd) {
			Ok(watch) => {
				// Nothing tells of one that is up already.
				self.up.set(location(shell));
				self.watch.replace(Some(watch));
			},
			Err(error) => tracing::debug!(%error, "on-screen keyboard not watched"),
		}
	}

	/// The window leaves full screen: ends [`Self::watch`]. Whether the
	/// keyboard is up.
	pub fn unwatch(&self) -> bool {
		self.watch.take();
		self.up.take().is_some()
	}

	/// [`WM_TOUCH_KEYBOARD`] with `wparam` and `lparam`: the keyboard came,
	/// changed or went.
	pub fn told(&self, wparam: WPARAM, lparam: LPARAM) {
		// Not one posted before the window left full screen.
		if self.watch.borrow().is_some() {
			self.up.set(touch_keyboard::unpacked(wparam, lparam));
		}
	}

	/// How much the keyboard leaves of the height of `hwnd`, in full screen, in
	/// px.
	pub fn room(&self, hwnd: HWND) -> i32 {
		touch_keyboard::room(frame(hwnd), self.up.get())
	}

	/// Where `hwnd`, this thread's window, goes back to as the keyboard goes,
	/// if Windows has it clear of that.
	pub fn home(&self, hwnd: HWND) -> Option<Sides> {
		let mut home = self.home.get();
		let back = home.of(frame(hwnd), || {
			self
				.shell()
				.and_then(location)
				.is_some_and(|keyboard| touch_keyboard::ends_on(frame(hwnd), foot(hwnd), keyboard))
		});
		self.home.set(home);
		back
	}

	/// `normal`, the position Windows keeps for `hwnd`, as it is once the
	/// keyboard goes, if Windows has the window clear of that.
	pub fn normal_home(&self, hwnd: HWND, normal: RECT) -> Option<RECT> {
		let RECT { left, top, right, bottom } = normal;
		let home = self.home(hwnd)?;
		touch_keyboard::undone([left, top, right, bottom], frame(hwnd), home)
			.map(|[left, top, right, bottom]| RECT { left, top, right, bottom })
	}

	/// The input pane of `hwnd`, this thread's window.
	fn pane(&self, hwnd: HWND) -> windows_core::Result<&InputPane> {
		if let Some(pane) = self.pane.get() {
			return Ok(pane);
		}
		let interop = factory::<InputPane, IInputPaneInterop>()?;
		// SAFETY: `hwnd` is this thread's top-level window.
		let pane = unsafe { interop.GetForWindow(WinHwnd(hwnd)) }?;
		Ok(self.pane.get_or_init(|| pane))
	}

	/// What tells where the keyboard is.
	fn shell(&self) -> Option<&IFrameworkInputPane> {
		self
			.shell
			.get_or_init(|| {
				// SAFETY: OLE is initialized on this thread, for drag and drop.
				unsafe { CoCreateInstance(&FrameworkInputPane, None, CLSCTX_INPROC_SERVER) }
					.inspect_err(|error| tracing::debug!(%error, "on-screen keyboard not found"))
					.ok()
			})
			.as_ref()
	}
}

/// Hears of the keyboard for one window until dropped.
struct Watch {
	shell:  IFrameworkInputPane,
	/// Names the [`Handler`] to `shell`.
	cookie: u32,
}

impl Watch {
	/// Has `shell` tell `hwnd`, this thread's window.
	fn new(shell: &IFrameworkInputPane, hwnd: HWND) -> windows_core::Result<Self> {
		let handler: IFrameworkInputPaneHandler = Handler { hwnd: hwnd as isize }.into();
		// SAFETY: `hwnd` is this thread's top-level window.
		let cookie = unsafe { shell.AdviseWithHWND(WinHwnd(hwnd), &handler) }?;
		Ok(Self { shell: shell.clone(), cookie })
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		// SAFETY: the registration `new` made. It fails once the window is
		// gone, which ended it.
		let _ = unsafe { self.shell.Unadvise(self.cookie) };
	}
}

/// Passes the keyboard's coming and going on to the window as a message, from
/// whichever thread the shell calls on.
#[implement(IFrameworkInputPaneHandler)]
struct Handler {
	/// The window's `HWND`.
	hwnd: isize,
}

impl Handler {
	fn tell(&self, keyboard: Option<Sides>) {
		let (wparam, lparam) = touch_keyboard::packed(keyboard);
		// SAFETY: posting to a window that is gone fails without harm.
		unsafe { PostMessageW(self.hwnd as HWND, WM_TOUCH_KEYBOARD, wparam, lparam) };
	}
}

impl IFrameworkInputPaneHandler_Impl for Handler_Impl {
	fn Showing(&self, place: *const WinRect, _keep_in_view: BOOL) -> windows_core::Result<()> {
		// SAFETY: the shell passes a valid rect, or none.
		self.tell(unsafe { place.as_ref() }.and_then(sides));
		Ok(())
	}

	fn Hiding(&self, _keep_in_view: BOOL) -> windows_core::Result<()> {
		self.tell(None);
		Ok(())
	}
}

/// Where the keyboard is, while it is up.
fn location(shell: &IFrameworkInputPane) -> Option<Sides> {
	// SAFETY: a plain query.
	unsafe { shell.Location() }.ok().as_ref().and_then(sides)
}

/// The sides of `rect`, unless it is empty.
const fn sides(rect: &WinRect) -> Option<Sides> {
	let WinRect { left, top, right, bottom } = *rect;
	if left < right && top < bottom {
		Some([left, top, right, bottom])
	} else {
		None
	}
}

/// The frame of `hwnd`.
fn frame(hwnd: HWND) -> Sides {
	let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
	// SAFETY: `rect` is writable.
	unsafe { GetWindowRect(hwnd, &mut rect) };
	[rect.left, rect.top, rect.right, rect.bottom]
}

/// The foot of the client area of `hwnd` in screen px: its frame has an unseen
/// border below that.
fn foot(hwnd: HWND) -> i32 {
	let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
	let mut at = POINT { x: 0, y: 0 };
	// SAFETY: plain queries of a window; the rect and the point are writable.
	unsafe {
		GetClientRect(hwnd, &mut client);
		at.y = client.bottom;
		ClientToScreen(hwnd, &mut at);
	}
	at.y
}

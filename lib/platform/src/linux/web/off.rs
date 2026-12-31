//! Web views without the `webview` feature: a window has none, so what
//! would reach a page goes to the app, and every question about the views
//! has the answer of a window without one.

use engine::{TouchPhase, WheelStep};
use stencil_input::Held;

use super::{shared::Shared, window::Win};
use crate::DVec2;

/// Stands in for the crate's `WebViewId`: no web view exists without the
/// `webview` feature.
#[derive(Clone, Copy, Debug)]
pub enum WebViewId {}

/// The engine vocabulary the input paths name.
pub mod engine {
	/// Where a touch on a page is in its sequence.
	#[derive(Clone, Copy, Debug)]
	pub enum TouchPhase {
		/// The finger moved.
		Motion,
		/// The finger lifted, or the touch was canceled.
		Up,
	}

	/// The kind of a scroll step.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub enum WheelStep {
		/// A precise step of a gesture.
		Gesture,
		/// A mouse wheel notch.
		Notch,
	}
}

/// A window's web views: none.
#[derive(Default)]
pub struct WebViews;

impl WebViews {
	/// Nothing to close.
	#[inline]
	pub const fn close_all(&self) {}

	/// No geometry waits for the window's commit.
	#[inline]
	pub const fn flush(&self) {}

	/// Nothing to lay out anew.
	#[inline]
	pub const fn rescale(&self, _win: &Win) {}

	/// Nothing is due.
	#[inline]
	pub const fn due(&self) -> Option<f64> {
		None
	}

	/// Nothing to run or deliver.
	#[inline]
	pub const fn service(&self, _win: &Win, _now: f64) {}

	/// No page follows the window's focus.
	#[inline]
	pub const fn window_focus(&self, _focused: bool) {}

	/// No page has the keyboard.
	#[inline]
	pub const fn keyed(&self) -> bool {
		false
	}

	/// No page has the keyboard, so none hands a key over first.
	#[inline]
	pub const fn escapes(&self) -> bool {
		false
	}

	/// No page takes the key.
	#[inline]
	pub fn key(
		&self,
		_win: &Win,
		_code: u32,
		_sym: u32,
		_pressed: bool,
		_text: Option<String>,
		_held: Held,
	) -> bool {
		false
	}

	/// No page has the keyboard to take.
	#[inline]
	pub const fn blur(&self) {}

	/// No page's input to hold.
	#[inline]
	pub const fn set_menu_shown(&self, _shown: bool) {}

	/// The pointer is never over a page.
	#[inline]
	pub const fn pointing(&self) -> bool {
		false
	}

	/// No button is held over a page.
	#[inline]
	pub const fn pressed(&self) -> bool {
		false
	}

	/// No page takes the scroll.
	#[inline]
	pub const fn scroll(&self, _win: &Win, _dx: f64, _dy: f64, _step: WheelStep) -> bool {
		false
	}

	/// The pointer leaves no page.
	#[inline]
	pub const fn pointer_leave(&self, _win: &Win) {}

	/// The pointer moves over no page.
	#[inline]
	pub const fn pointer_motion(&self, _win: &Win, _local: DVec2) {}

	/// No page takes the button.
	#[inline]
	pub const fn pointer_button(&self, _win: &Win, _code: u32, _pressed: bool) {}

	/// A touch on a page, which never exists (Wayland).
	#[inline]
	pub const fn touch(
		&self,
		_win: &Win,
		view: WebViewId,
		_strip: usize,
		_id: i32,
		_phase: TouchPhase,
		_local: DVec2,
	) {
		match view {}
	}

	/// The pointer came into `win` (`entered`) or moved within it to `pos`
	/// (X11): the app's, with no page there.
	#[inline]
	pub fn pointer_at(&self, win: &Win, pos: DVec2, entered: bool) {
		if entered {
			win.pointer_enter(pos, false);
		} else {
			win.pointer_motion(pos);
		}
	}

	/// A mouse button (evdev `code`) went down or up (X11): the app's, with
	/// no page there.
	#[inline]
	pub fn button_at(&self, win: &Win, _pos: DVec2, code: u32, pressed: bool) {
		win.pointer_button(code, pressed);
	}

	/// A finger touched down (X11): the app's, with no page there.
	#[inline]
	pub const fn touch_down_at(&self, _win: &Win, _id: i32, _pos: DVec2) -> bool {
		false
	}

	/// A touch on a page, which never exists (X11).
	#[inline]
	pub const fn touch_at(
		&self,
		_win: &Win,
		view: WebViewId,
		_id: i32,
		_phase: TouchPhase,
		_pos: DVec2,
	) {
		match view {}
	}
}

/// X11: an exposed child window, never a page's.
#[inline]
pub const fn exposed(_shared: &Shared, _window: u32) {}

/// X11: a finished shared-memory put, never into a page's window.
#[inline]
pub const fn put_done(_shared: &Shared, _window: u32, _seg: u32) {}

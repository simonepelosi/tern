//! The page's API (wasm32): [`mount`] and [`TernPlayer`].
//!
//! `stencil_window::web::mount` runs an [`App`] on the canvas and hands the
//! page back only a `Mounted` (its `unmount`), never the document: it boots
//! the app from string arguments. So [`mount`] builds the [`Player`] first,
//! parks it under a fresh id for [`App::web_boot`] to take, and keeps the
//! player's [`Handle`] (shared state the document drains each app frame)
//! for the page, beside the `Mounted`.

use std::{cell::RefCell, hint::black_box};

use js_sys::{Date, Promise};
use stencil_color::Rgba;
use stencil_window::{App, WindowOptions, web::Mounted};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::HtmlCanvasElement;

use crate::{Handle, Player};

thread_local! {
	/// Players built by [`mount`], until their `web_boot` takes them.
	static BOOTING: RefCell<(u32, Vec<(u32, Player)>)> = RefCell::default();
}

/// Memory a mounted player comes to use, in bytes (measured: about 20 MB).
const ROOM: usize = 24 << 20;

/// How long a player is built for before the page has a turn, in ms.
const TURN_MS: f64 = 5.0;

/// A stretch of work on the page's thread, broken off for the page to draw
/// and take input.
pub struct Turn {
	/// When it began (`Date.now()`, ms).
	since: f64,
}

#[expect(clippy::future_not_send, reason = "promises belong to the page's thread")]
impl Turn {
	/// Begins now.
	pub fn start() -> Self {
		Self { since: Date::now() }
	}

	/// [`Self::pass`], once [`TURN_MS`] have gone by.
	pub async fn pass_if_spent(&mut self) {
		if Date::now() - self.since >= TURN_MS {
			self.pass().await;
		}
	}

	/// Goes on in a later task of the page.
	pub async fn pass(&mut self) {
		let next = Promise::new(&mut |resolve, _reject| {
			if let Some(window) = web_sys::window() {
				let _ = window.set_timeout_with_callback(&resolve);
			}
		});
		let _ = JsFuture::from(next).await;
		*self = Self::start();
	}
}

/// Grows the module's memory by [`ROOM`] at once if that much is not free.
/// The allocator grows it 64 KB at a time, each a call into the browser that
/// takes a tenth of a millisecond, and a player needs hundreds.
fn make_room() {
	drop(black_box(Vec::<u8>::with_capacity(ROOM)));
}

/// Mounts a player on `canvas`: a blank `cols`×`rows` Tern pane.
///
/// The page goes on drawing meanwhile, but for the pane's own first frame.
///
/// # Errors
/// The browser offers no WebGPU (`navigator.gpu`), adapter or device.
#[wasm_bindgen]
#[allow(clippy::future_not_send, reason = "WebGPU handles are JS objects of the page's thread")]
pub async fn mount(
	canvas: HtmlCanvasElement,
	cols: u16,
	rows: u16,
	dark: bool,
) -> Result<TernPlayer, JsError> {
	let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio()) as f32;
	make_room();
	let (player, handle) = Box::pin(Player::new_in_turns(cols, rows, dark, scale)).await;
	let id = BOOTING.with_borrow_mut(|(next, players)| {
		*next += 1;
		players.push((*next, player));
		*next
	});
	let mounted = stencil_window::web::mount::<Player>(canvas, vec![id.to_string()]).await;
	// Still parked when the GPU did not open.
	drop(take(id));
	Ok(TernPlayer { handle, _mounted: mounted? })
}

impl App for Player {
	const DISPLAY_NAME: &'static str = "Tern Player";
	const ID: &'static str = "so.stencil.tern.player";
	const NAME: &'static str = "tern-player";

	fn window() -> WindowOptions {
		// The page's background until the first frame.
		WindowOptions { background: Rgba::TRANSPARENT, ..WindowOptions::default() }
	}

	#[expect(clippy::future_not_send, reason = "the player's document lives on the page's thread")]
	fn web_boot(args: Vec<String>) -> impl Future<Output = Result<Self, String>> {
		let id = args.first().and_then(|id| id.parse::<u32>().ok());
		let player = id
			.and_then(take)
			.ok_or_else(|| stencil_i18n::tr!("web.no_player").into_owned());
		std::future::ready(player)
	}
}

/// Takes the player parked under `id`.
fn take(id: u32) -> Option<Player> {
	BOOTING.with_borrow_mut(|(_, players)| {
		let at = players.iter().position(|(parked, _)| *parked == id)?;
		Some(players.swap_remove(at).1)
	})
}

/// A player mounted on a canvas. Its generated `free()` stops it and
/// releases the canvas and GPU resources (dropping the mount unmounts it).
#[wasm_bindgen]
pub struct TernPlayer {
	/// The page's hold on the document.
	handle:   Handle,
	/// The running app; dropped, it unmounts.
	_mounted: Mounted,
}

#[wasm_bindgen]
impl TernPlayer {
	/// Replace the screen with a `k` snapshot (base64-decoded bytes).
	///
	/// # Errors
	/// A corrupt snapshot.
	pub fn keyframe(&self, snapshot: &[u8]) -> Result<(), JsError> {
		self
			.handle
			.keyframe(snapshot)
			.map_err(|err| JsError::new(&crate::i18n::corrupt_keyframe(err)))
	}

	/// Replace the screen with a blank `cols`×`rows` screen.
	pub fn clear(&self, cols: u16, rows: u16) {
		self.handle.clear(cols, rows);
	}

	/// Feed output bytes; `at` is the event's ms (TSP surface clock).
	pub fn feed(&self, bytes: &[u8], at: f64) {
		self.handle.feed(bytes, at);
	}

	/// The pane resized (`r`).
	pub fn resize(&self, cols: u16, rows: u16) {
		self.handle.resize(cols, rows);
	}

	/// Natural pane width in CSS px at scale 1 (grid + padding).
	pub fn width(&self) -> f64 {
		f64::from(self.handle.natural().w)
	}

	/// Natural pane height in CSS px at scale 1 (grid + padding).
	pub fn height(&self) -> f64 {
		f64::from(self.handle.natural().h)
	}

	/// Light/dark palette.
	pub fn set_dark(&self, dark: bool) {
		self.handle.set_dark(dark);
	}
}

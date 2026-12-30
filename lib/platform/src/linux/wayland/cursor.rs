//! Pointer cursors: named shapes through `wp_cursor_shape_v1`, else the
//! user's cursor theme (`$XCURSOR_THEME`, `$XCURSOR_SIZE`), loaded on a
//! worker (its arrow stands in meanwhile) and drawn on a cursor surface at
//! the window's scale. A custom cursor, which neither has, is
//! drawn on that surface from its registered image (its fallback stands in
//! without `wl_shm`).

use std::{
	cell::RefCell,
	collections::{HashMap, hash_map::Entry},
	sync::Arc,
};

use parking_lot::Mutex;
use wayland_client::{
	Connection,
	protocol::{wl_buffer::WlBuffer, wl_pointer::WlPointer, wl_shm::WlShm, wl_surface::WlSurface},
};
use wayland_cursor::{CursorImageBuffer, CursorTheme};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

use super::{
	super::{shared::Waker, theme_cursors::ThemeCursors},
	Conn,
};
use crate::{Cursor, CursorId, custom_cursor};

/// Theme cursors' size in points when `$XCURSOR_SIZE` is unset.
const DEFAULT_SIZE: u32 = 24;

/// The cursor theme fallback's state.
pub struct Cursors {
	/// Theme cursors by pixel size and shape (`None` inside: the theme has
	/// none); no fallback without shared memory for their buffers.
	theme:   Option<ThemeCursors<(u32, Cursor), Option<CursorImageBuffer>>>,
	/// The surface theme cursors are drawn on.
	surface: RefCell<Option<WlSurface>>,
	/// Custom cursor buffers by id, angle and buffer scale, drawn once each.
	custom:  RefCell<HashMap<(CursorId, u16, u32), WlBuffer>>,
}

impl Cursors {
	/// Nothing loaded yet.
	pub fn new(conn: &Connection, shm: Option<WlShm>) -> Self {
		Self {
			theme:   shm.map(|shm| ThemeCursors::new(loader(conn.clone(), shm))),
			surface: RefCell::new(None),
			custom:  RefCell::new(HashMap::new()),
		}
	}

	/// Shows `cursor` over the window under the pointer, drawn for its
	/// `scale` when it comes from the theme (the theme's arrow, or what is
	/// shown, while that loads; `waker` hears when it has).
	pub fn apply(&self, wl: &Conn, waker: &Arc<Waker>, scale: f64, cursor: Cursor) {
		let seat = &wl.seat;
		let pointer = seat.pointer.borrow();
		let Some(pointer) = pointer.as_ref() else {
			return;
		};
		let serial = seat.enter_serial.get();
		if cursor == Cursor::None {
			pointer.set_cursor(serial, None, 0, 0);
			return;
		}
		let cursor = match cursor {
			Cursor::Custom { id, angle } => {
				if self.custom(wl, pointer, serial, scale, id, angle) {
					return;
				}
				cursor.keyword()
			},
			cursor => cursor,
		};
		if let Some(device) = seat.shape.borrow().as_ref() {
			device.set_shape(serial, shape(cursor));
			return;
		}
		let scale = (scale.ceil() as u32).max(1);
		let size = std::env::var("XCURSOR_SIZE")
			.ok()
			.and_then(|size| size.parse().ok())
			.unwrap_or(DEFAULT_SIZE)
			* scale;
		let Some(theme) = &self.theme else {
			return;
		};
		let Some(image) = theme
			.get((size, cursor), waker)
			.or_else(|| theme.get((size, Cursor::Default), waker))
			.flatten()
		else {
			return;
		};
		let (width, height) = image.dimensions();
		let (x, y) = image.hotspot();
		let mut surface = self.surface.borrow_mut();
		let surface = surface.get_or_insert_with(|| wl.globals.compositor.create_surface(&wl.qh, 0));
		surface.set_buffer_scale(scale as i32);
		surface.attach(Some(&*image), 0, 0);
		surface.damage_buffer(0, 0, width as i32, height as i32);
		surface.commit();
		pointer.set_cursor(serial, Some(&*surface), (x / scale) as i32, (y / scale) as i32);
	}

	/// Shows custom cursor `id` turned `angle` on the cursor surface at the
	/// window's `scale` (rounded up); `false` when it cannot be drawn.
	fn custom(
		&self,
		wl: &Conn,
		pointer: &WlPointer,
		serial: u32,
		scale: f64,
		id: CursorId,
		angle: u16,
	) -> bool {
		let scale = (scale.ceil() as u32).max(1);
		let look = id.image();
		let mut buffers = self.custom.borrow_mut();
		let buffer = match buffers.entry((id, angle, scale)) {
			Entry::Occupied(entry) => entry.into_mut(),
			Entry::Vacant(entry) => {
				let Some(image) = custom_cursor::image(&look, angle, f64::from(scale)) else {
					return false;
				};
				let Some(buffer) = wl.shm_buffer(image.width, image.height, &image.pixels) else {
					return false;
				};
				entry.insert(buffer)
			},
		};
		let side = (look.size * scale) as i32;
		let mut surface = self.surface.borrow_mut();
		let surface = surface.get_or_insert_with(|| wl.globals.compositor.create_surface(&wl.qh, 0));
		surface.set_buffer_scale(scale as i32);
		surface.attach(Some(&*buffer), 0, 0);
		surface.damage_buffer(0, 0, side, side);
		surface.commit();
		let (x, y) = (look.hotspot.x, look.hotspot.y);
		pointer.set_cursor(serial, Some(&*surface), x.round() as i32, y.round() as i32);
		true
	}
}

/// Loads cursors from the user's theme at a pixel size, by CSS name, else
/// the arrow; reads the disk.
fn loader(
	conn: Connection,
	shm: WlShm,
) -> impl Fn((u32, Cursor)) -> Option<CursorImageBuffer> + Send + Sync + 'static {
	// Loaded themes by pixel size. Only workers lock them.
	let themes = Mutex::new(Vec::<(u32, CursorTheme)>::new());
	move |(size, cursor)| {
		let mut themes = themes.lock();
		let at = if let Some(at) = themes.iter().position(|&(s, _)| s == size) {
			at
		} else {
			themes.push((size, CursorTheme::load(&conn, shm.clone(), size).ok()?));
			themes.len() - 1
		};
		let theme = &mut themes[at].1;
		[cursor.name(), "default", "left_ptr"]
			.into_iter()
			.find_map(|name| theme.get_cursor(name).map(|cursor| cursor[0].clone()))
	}
}

/// The cursor-shape protocol's shape for `cursor`.
const fn shape(cursor: Cursor) -> Shape {
	match cursor {
		// `apply` shows a custom cursor's fallback when it cannot draw it.
		Cursor::Default | Cursor::None | Cursor::Custom { .. } => Shape::Default,
		Cursor::ContextMenu => Shape::ContextMenu,
		Cursor::Help => Shape::Help,
		Cursor::Pointer => Shape::Pointer,
		Cursor::Progress => Shape::Progress,
		Cursor::Wait => Shape::Wait,
		Cursor::Cell => Shape::Cell,
		Cursor::Crosshair => Shape::Crosshair,
		Cursor::Text => Shape::Text,
		Cursor::VerticalText => Shape::VerticalText,
		Cursor::Alias => Shape::Alias,
		Cursor::Copy => Shape::Copy,
		Cursor::Move => Shape::Move,
		Cursor::NoDrop => Shape::NoDrop,
		Cursor::NotAllowed => Shape::NotAllowed,
		Cursor::Grab => Shape::Grab,
		Cursor::Grabbing => Shape::Grabbing,
		Cursor::AllScroll => Shape::AllScroll,
		Cursor::ColResize => Shape::ColResize,
		Cursor::RowResize => Shape::RowResize,
		Cursor::NResize => Shape::NResize,
		Cursor::EResize => Shape::EResize,
		Cursor::SResize => Shape::SResize,
		Cursor::WResize => Shape::WResize,
		Cursor::NeResize => Shape::NeResize,
		Cursor::NwResize => Shape::NwResize,
		Cursor::SeResize => Shape::SeResize,
		Cursor::SwResize => Shape::SwResize,
		Cursor::EwResize => Shape::EwResize,
		Cursor::NsResize => Shape::NsResize,
		Cursor::NeswResize => Shape::NeswResize,
		Cursor::NwseResize => Shape::NwseResize,
		Cursor::ZoomIn => Shape::ZoomIn,
		Cursor::ZoomOut => Shape::ZoomOut,
	}
}

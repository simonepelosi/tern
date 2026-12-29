//! A filter can re-enter the painter through `feImage`. Keep the same limits
//! across that boundary, including the layers still alive in the caller.

use std::cell::Cell;

use tiny_skia::{IntSize, Mask, Pixmap};

use crate::RenderError::{self, Limit};

const MAX_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_NODES: usize = 1_000_000;

thread_local! {
	static DEPTH: Cell<usize> = const { Cell::new(0) };
	static VISITS: Cell<usize> = const { Cell::new(0) };
	static LIVE_BYTES: Cell<usize> = const { Cell::new(0) };
}

pub(super) struct Scope;

impl Scope {
	pub(super) fn enter(children: usize) -> Result<Self, RenderError> {
		let depth = DEPTH.get();
		// The resolved tree can share resources. Bound the expanded work too,
		// not just the number of nodes present at parse time.
		let visits = VISITS.get().saturating_add(children.max(1));
		if depth >= stencil_svg::eval::MAX_DEPTH || visits > MAX_NODES {
			return Err(Limit);
		}
		DEPTH.set(depth + 1);
		VISITS.set(visits);
		Ok(Self)
	}
}

impl Drop for Scope {
	fn drop(&mut self) {
		let depth = DEPTH.get() - 1;
		DEPTH.set(depth);
		if depth == 0 {
			VISITS.set(0);
		}
	}
}

pub(super) fn pixels(width: u32, height: u32) -> Result<usize, RenderError> {
	let count = u64::from(width) * u64::from(height);
	if count > MAX_PIXELS {
		return Err(Limit);
	}
	Ok(count as usize)
}

pub(super) struct Scratch<T> {
	pub image: T,
	bytes:     usize,
}

impl<T> Scratch<T> {
	fn new(
		width: u32,
		height: u32,
		channels: usize,
		make: fn(Vec<u8>, IntSize) -> Option<T>,
	) -> Result<Self, RenderError> {
		let size = IntSize::from_wh(width, height).ok_or(Limit)?;
		let bytes = pixels(width, height)? * channels;
		let total = LIVE_BYTES.get() + bytes;
		if total > MAX_PIXELS as usize * 4 {
			return Err(Limit);
		}
		let mut data = Vec::new();
		data.try_reserve_exact(bytes).map_err(|_| Limit)?;
		data.resize(bytes, 0);
		let image = make(data, size).ok_or(Limit)?;
		LIVE_BYTES.set(total);
		Ok(Self { image, bytes })
	}
}

impl<T> Drop for Scratch<T> {
	fn drop(&mut self) {
		LIVE_BYTES.set(LIVE_BYTES.get() - self.bytes);
	}
}

pub(super) fn layer(width: u32, height: u32) -> Result<Scratch<Pixmap>, RenderError> {
	Scratch::new(width, height, 4, Pixmap::from_vec)
}

pub(super) fn mask(target: &Pixmap) -> Result<Scratch<Mask>, RenderError> {
	Scratch::new(target.width(), target.height(), 1, Mask::from_vec)
}

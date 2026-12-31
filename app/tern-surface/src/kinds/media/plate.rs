//! Plates: the ground a transparent picture was drawn for, under it where the
//! theme's would hide it (a chart drawn for a light page, in a dark chat).
//! A raster's is measured as it decodes ([`super::decode`]); an SVG's here.
//!
//! What an SVG blob reads on is measured once per view as the image viewer
//! measures it ([`Backdrop::of_svg`]): parsed on a worker, drawn at the next
//! paint, read back. Its pictures show as drawn meanwhile; then each is
//! `.sf-plate-light` (dark content) or `.sf-plate-dark` (light content), which
//! `content.css` paints only in the other appearance, or neither when it reads
//! on both. An SVG whose colors follow the theme ([`follows_theme`]) reads on
//! its ground as drawn and is never measured.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use parking_lot::Mutex;
use stencil_hash::HashMap;
use stencil_media::{Backdrop, Svg, SvgFonts};
#[cfg(native)]
use stencil_thread::Qos;
use stencil_thread::Wake;
use stencil_ui::{Document, NodeId, picture::Picture};

/// What each SVG blob reads on, by blob id, shared with the callbacks that
/// land their measures.
#[derive(Clone, Default)]
pub(super) struct Plates(Rc<RefCell<HashMap<String, Measured>>>);

enum Measured {
	/// Being measured, for these pictures.
	Waiting(Vec<NodeId>),
	Done(Backdrop),
}

impl Plates {
	/// Marks `picture` (the root [`super::mount_svg`] mounted for SVG blob
	/// `blob`, `bytes`) with the plate it reads on, measuring the blob first
	/// when no picture of it was. The measure belongs to `view` (the view's
	/// region), so pictures coming and going meanwhile do not cancel it.
	pub(super) fn show(
		&self,
		ui: &mut Document,
		view: NodeId,
		picture: NodeId,
		blob: &str,
		bytes: Arc<[u8]>,
	) {
		let mut map = self.0.borrow_mut();
		match map.get_mut(blob) {
			Some(Measured::Done(backdrop)) => mark(ui, picture, *backdrop),
			Some(Measured::Waiting(pictures)) => pictures.push(picture),
			None if follows_theme(&bytes) => {
				map.insert(blob.to_owned(), Measured::Done(Backdrop::Checker));
			},
			None => {
				map.insert(blob.to_owned(), Measured::Waiting(vec![picture]));
				drop(map);
				self.measure(ui, view, blob.to_owned(), bytes);
			},
		}
	}

	/// Whether a measure has yet to land.
	pub(super) fn pending(&self) -> bool {
		self
			.0
			.borrow()
			.values()
			.any(|m| matches!(m, Measured::Waiting(_)))
	}

	/// Parses `bytes` on a worker, then draws the measuring picture and lands
	/// what it reads on: the theme's own ground when it does not parse or draw.
	fn measure(&self, ui: &mut Document, view: NodeId, blob: String, bytes: Arc<[u8]>) {
		let parse = Parse { out: Arc::default(), wake: ui.work_wake() };
		let parsed = Arc::clone(&parse.out);
		let fonts = SvgFonts::of(&mut ui.fonts);
		// The user waits for the picture to show.
		#[cfg(native)]
		stencil_thread::pool(Qos::User).spawn(move || parse.run(&bytes, &fonts));
		#[cfg(wasm)]
		parse.run(&bytes, &fonts);
		let plates = self.clone();
		ui.after_work_for(view, move |doc| {
			let Some(svg) = parsed.lock().take() else {
				return false;
			};
			let ask = svg.and_then(|svg| {
				let scale = Backdrop::measure_scale(&svg);
				Picture::at_scale(svg.clone(), scale).map(|picture| (svg, scale, picture))
			});
			let (plates, blob) = (plates.clone(), blob.clone());
			match ask {
				Some((svg, scale, picture)) => doc.picture_for(view, picture, move |doc, pixels| {
					let backdrop =
						pixels.map_or(Backdrop::Checker, |pixels| Backdrop::of_svg(&svg, &pixels, scale));
					plates.land(doc, &blob, backdrop);
				}),
				None => plates.land(doc, &blob, Backdrop::Checker),
			}
			true
		});
	}

	/// Records what blob `blob` reads on and marks the pictures that waited
	/// for it and still live.
	fn land(&self, ui: &mut Document, blob: &str, backdrop: Backdrop) {
		let waited = match self.0.borrow_mut().get_mut(blob) {
			Some(measured) => match std::mem::replace(measured, Measured::Done(backdrop)) {
				Measured::Waiting(pictures) => pictures,
				Measured::Done(_) => Vec::new(),
			},
			None => Vec::new(),
		};
		for picture in waited {
			if ui.contains(picture) {
				mark(ui, picture, backdrop);
			}
		}
	}
}

/// Classes `picture` by the solid ground it reads on, if any.
pub(super) fn mark(ui: &mut Document, picture: NodeId, backdrop: Backdrop) {
	match backdrop {
		Backdrop::Light => ui.add_class(picture, "sf-plate-light"),
		Backdrop::Dark => ui.add_class(picture, "sf-plate-dark"),
		Backdrop::None | Backdrop::Checker => {},
	}
}

/// Whether an SVG's colors follow the theme it shows in: figure tokens
/// (`var(--fg)` …), `currentColor` or a `prefers-color-scheme` query.
fn follows_theme(source: &[u8]) -> bool {
	[&b"var("[..], b"currentcolor", b"prefers-color-scheme"]
		.into_iter()
		.any(|word| {
			source
				.windows(word.len())
				.any(|w| w.eq_ignore_ascii_case(word))
		})
}

/// One worker parse: its result, published with a wake even when the parser
/// panics, so no measure waits forever.
struct Parse {
	#[expect(clippy::option_option, reason = "outer: finished; inner: parsed")]
	out:  Arc<Mutex<Option<Option<Svg>>>>,
	wake: Wake,
}

impl Parse {
	fn run(self, bytes: &[u8], fonts: &SvgFonts) {
		let _span = tracing::trace_span!("surface_plate_parse", bytes = bytes.len()).entered();
		let svg = Svg::parse(bytes, Some(fonts)).ok();
		if let Some(svg) = &svg {
			svg.drawing();
		}
		*self.out.lock() = Some(svg);
	}
}

impl Drop for Parse {
	fn drop(&mut self) {
		self.out.lock().get_or_insert(None);
		self.wake.wake();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn colors_that_follow_the_theme_need_no_plate() {
		assert!(follows_theme(b"<text fill='var(--fg)'>"));
		assert!(follows_theme(b"<text fill='currentColor'>"));
		assert!(follows_theme(b"@media (prefers-color-scheme: dark) { text { fill: #fff } }"));
		assert!(!follows_theme(b"<text fill='#17191c'><rect fill='#e0e3e7'/>"));
	}
}

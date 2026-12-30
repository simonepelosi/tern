//! [`Measure`] over the document's font system: the editor sizes text with
//! the layout the renderer draws ([`crate::text::layout`]), so autosized
//! boxes fit their text exactly.

use stencil_math::DVec2;
use stencil_text::FontSystem;

use crate::{
	editor::Measure,
	model::{Look, Styled},
	text,
};

/// Measures canvas text with a font system (a document's `ui.fonts`).
pub struct Measurer<'a>(pub &'a mut FontSystem);

impl Measure for Measurer<'_> {
	fn measure(&mut self, text: Styled<'_>, look: Look, width: Option<f64>) -> DVec2 {
		let layout = text::layout(self.0, text, look, width);
		DVec2::new(layout.width, layout.height)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::TextStyle;

	#[test]
	fn measures_what_the_renderer_lays_out() {
		let mut fonts = FontSystem::new();
		let style = TextStyle::default();
		let text = Styled::plain("Two words and a few more that wrap", &style);
		let wrapped = Measurer(&mut fonts).measure(text, Look::Clean, Some(80.0));
		let layout = text::layout(&mut fonts, text, Look::Clean, Some(80.0));
		assert_eq!(wrapped, DVec2::new(layout.width, layout.height));
		let line = Measurer(&mut fonts).measure(text, Look::Clean, None);
		assert!(wrapped.y > line.y, "a narrow width wraps onto more lines");
		assert!(wrapped.x <= 80.0 + 1e-6 || layout.lines.len() > 1);
	}
}

//! Follow the fingers at the sidebar edge without resizing the panes mid-swipe.

use stencil_ui::{
	Document,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

const ID: &str = "tn-sidebar-swipe";
const SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/sidebar-swipe.css");

pub(super) fn show(doc: &mut Document, hide: bool, progress: f32) {
	let cue = doc.get_element_by_id(ID).unwrap_or_else(|| {
		let body = doc.body();
		let cue = ui!(retain doc, body =>
			<div id={ID} class="sidebar-swipe" aria-hidden="true"><i:chev-r/></div>
		);
		doc.attach_component_sheets(cue, "sidebar-swipe", &[SHEET]);
		cue
	});
	let p = progress.clamp(0.0, 1.0);
	doc.toggle_class(cue, "hide-column", hide);
	doc.remove_class(cue, "returning");
	let mut offset = if hide { 18.0 } else { -18.0 };
	if doc.reduced_motion {
		offset = 0.0;
	}
	doc.style(cue)
		.set(P::Opacity, p)
		.set(P::Transform, Transform::translate_x(offset * (1.0 - p)));
}

pub(super) fn clear(doc: &mut Document) {
	if let Some(cue) = doc.get_element_by_id(ID) {
		doc.toggle_class(cue, "returning", !doc.reduced_motion);
		doc.style(cue).clear(P::Opacity).clear(P::Transform);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reversing_then_canceling_retracts_the_cue() {
		let mut doc = Document::new();
		show(&mut doc, true, 0.75);
		let cue = doc.get_element_by_id(ID).unwrap();
		let opacity = |doc: &Document| doc.node(cue).style().computed.number(P::Opacity);
		doc.update(0.0);
		assert_eq!(opacity(&doc), Some(0.75));
		show(&mut doc, true, 0.25);
		doc.update(16.0);
		assert_eq!(opacity(&doc), Some(0.25));
		clear(&mut doc);
		doc.update(32.0);
		doc.update(80.0);
		let fading = opacity(&doc).unwrap();
		assert!(fading > 0.0 && fading < 0.25);
		doc.update(500.0);
		assert_eq!(opacity(&doc), Some(0.0));

		doc.reduced_motion = true;
		show(&mut doc, false, 0.5);
		doc.update(516.0);
		assert_eq!(opacity(&doc), Some(0.5));
		clear(&mut doc);
		doc.update(532.0);
		assert_eq!(opacity(&doc), Some(0.0));
	}
}

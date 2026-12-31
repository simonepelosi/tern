//! Platform → document conversions: input events and system events; and
//! document → platform text input and drag images.

use stencil_platform::{self as platform, Event};
// iOS and Android drag nothing out of the window.
#[cfg(hosts)]
use stencil_ui::input::DragImage;
use stencil_ui::{
	Document, InputEvent, NodeId, Physical,
	a11y::{self, accesskit},
	gfx,
	input::Pencil,
};

/// Smallest pinch step factor handed to the document: a magnification at or
/// below -1 would flip or zero the scale, so it clamps to a tiny positive one.
const MIN_SCALE: f64 = 1e-3;

/// The document's text input as the host takes it (`None`: off): the
/// focused input's caret, accessibility id, whether it takes prose (its
/// `spellcheck` state, [`Document::spellchecks`]) and whether a secret
/// ([`Document::password_focused`]) and, for a host that reads
/// fields (`fields`), the text the app keeps for the focused input
/// ([`Document::host_text`]: its caret then stands for the input's, as wide
/// as a beam), else the focused text field when it takes handwriting
/// ([`Document::takes_handwriting`]).
pub fn text_input(doc: &Document, fields: bool) -> Option<platform::TextInput> {
	let published = doc.input().caret()?;
	let (x, y, w, h) = (published.x, published.y, published.w, published.h);
	let focused = doc.focused();
	let read = focused.filter(|_| fields);
	let host = read.and_then(|node| doc.host_text(node).map(|host| (node, host)));
	let (caret, field) = match host {
		Some((node, host)) => (gfx::Rect { w, ..host.caret }, Some(host_field(node, host))),
		None => (
			gfx::Rect::new(x, y, w, h),
			read
				.filter(|&node| doc.takes_handwriting(node))
				.map(|node| text_field(doc, node)),
		),
	};
	Some(platform::TextInput {
		caret,
		element: focused.map_or_default(|node| a11y::node_id(node).0),
		autocorrect: focused.is_some_and(|node| doc.spellchecks(node)),
		secret: doc.password_focused(),
		field,
	})
}

/// Update the native snapshot in place. Caret and selection-only changes
/// reuse both its text and its glyphs instead of rebuilding and comparing
/// every character on every refresh.
pub fn sync_text_input(
	doc: &Document,
	fields: bool,
	old: &mut Option<platform::TextInput>,
	lines: &mut Option<stencil_ui::input::FieldLinesKey>,
) -> bool {
	let readable = doc
		.focused()
		.filter(|&node| fields && (doc.host_text(node).is_some() || doc.takes_handwriting(node)));
	let key = readable.map(|node| doc.field_lines_key(node));
	if key.is_some()
		&& key == *lines
		&& let (Some(node), Some(caret), Some(input)) = (readable, doc.input().caret(), old.as_mut())
		&& let Some(field) = input.field.as_mut()
	{
		let (caret, frame, selection, live) = if let Some(text) = doc.host_text(node) {
			(gfx::Rect { w: caret.w, ..text.caret }, text.frame, text.selection, text.live)
		} else {
			let state = doc.node(node).input();
			(caret, doc.rect_now(node).raw(), (state.anchor(), state.caret()), false)
		};
		let autocorrect = doc.spellchecks(node);
		let secret = doc.password_focused();
		let changed = caret != input.caret
			|| autocorrect != input.autocorrect
			|| secret != input.secret
			|| selection != field.selection
			|| live != field.live
			|| frame != field.frame;
		field.frame = frame;
		field.selection = selection;
		field.live = live;
		input.caret = caret;
		input.autocorrect = autocorrect;
		input.secret = secret;
		return changed;
	}
	*lines = key;
	let next = text_input(doc, fields);
	if *old == next {
		return false;
	}
	*old = next;
	true
}

/// Document → platform edit menu
/// ([`stencil_ui::HostRequest::EditMenu`]).
#[cfg(not(hosts))]
pub const fn host_edit_menu(menu: stencil_ui::input::EditMenu) -> platform::EditMenu {
	platform::EditMenu {
		rect:       menu.rect,
		copy:       menu.copy,
		cut:        menu.cut,
		paste:      menu.paste,
		select_all: menu.select_all,
	}
}

/// Text field `node` as the host's text system reads it, named by its
/// accessibility id ([`text_field_node`] reads it back).
fn text_field(doc: &Document, node: NodeId) -> platform::TextField {
	let input = doc.node(node).input();
	let lines = doc.field_lines(node).iter().map(text_line).collect();
	platform::TextField {
		id: a11y::node_id(node).0,
		live: false,
		frame: doc.rect_now(node).raw(),
		text: input.value().to_owned(),
		selection: (input.anchor(), input.caret()),
		lines,
	}
}

/// The text the app keeps for input `node` ([`stencil_ui::HostText`]) as
/// the host's text system reads it, named by the input's accessibility id.
fn host_field(node: NodeId, host: &stencil_ui::HostText) -> platform::TextField {
	platform::TextField {
		id:        a11y::node_id(node).0,
		live:      host.live,
		frame:     host.frame,
		text:      host.text.clone(),
		selection: host.selection,
		lines:     host.lines.iter().map(text_line).collect(),
	}
}

/// A field line as the host's text system measures it.
fn text_line(line: &stencil_ui::FieldLine) -> platform::TextLine {
	platform::TextLine {
		rect:     line.rect,
		vertical: line.vertical,
		stops:    line
			.stops
			.iter()
			.map(|&(at, x)| (at, f64::from(x)))
			.collect(),
	}
}

/// The text fields taking handwriting in `rect` as the host names them.
pub fn text_fields(doc: &Document, rect: platform::Rect) -> Vec<platform::TextFieldFrame> {
	doc.handwriting_fields(rect)
		.into_iter()
		.map(|(node, frame)| platform::TextFieldFrame { id: a11y::node_id(node).0, frame })
		.collect()
}

/// The live text field the host names `id`.
pub fn text_field_node(doc: &Document, id: u64) -> Option<NodeId> {
	a11y::element(doc, accesskit::NodeId(id))
}

/// Document → platform drag image and the point holding it (view points =
/// CSS px from its top-left; pixels shared).
#[cfg(hosts)]
pub fn host_drag_image(image: &DragImage) -> (platform::Image, platform::Vec2) {
	let (x, y) = (image.grab.x, image.grab.y);
	let bitmap = platform::Image {
		width:    image.width,
		height:   image.height,
		scale:    f64::from(image.scale),
		pixels:   image.pixels.clone(),
		template: false,
	};
	(bitmap, platform::Vec2::new(x, y))
}

/// Translates a platform event into a document input event; `None` for
/// window, menu, system and environment events the document has no input
/// for. Positions are view points, which are CSS px.
///
/// System events go to the extensions instead
/// ([`Extension::host_event`](crate::Extension::host_event)).
pub fn translate(event: Event) -> Option<InputEvent> {
	Some(match event {
		Event::PointerDown { pos, button, clicks, pointer, mods } => {
			InputEvent::PointerDown { x: pos.x, y: pos.y, button, clicks, pointer, mods }
		},
		Event::PointerUp { pos, button, pointer, mods } => {
			InputEvent::PointerUp { x: pos.x, y: pos.y, button, pointer, mods }
		},
		Event::PointerMove { pos, pointer, mods, .. } => {
			InputEvent::PointerMove { x: pos.x, y: pos.y, pointer, mods }
		},
		Event::PointerCancel { id } => InputEvent::PointerCancel { id },
		Event::PointerLeave => InputEvent::PointerLeave,
		Event::Scroll { pos, dx, dy, precise, phase, momentum, mods } => InputEvent::Wheel {
			x: pos.x,
			y: pos.y,
			dx: dx as f32,
			dy: dy as f32,
			precise,
			phase,
			momentum,
			mods,
		},
		Event::Magnify { pos, delta, phase } => InputEvent::Magnify {
			x: pos.x,
			y: pos.y,
			scale: (1.0 + delta).max(MIN_SCALE) as f32,
			phase,
		},
		Event::Rotate { pos, degrees, phase } => {
			InputEvent::Rotate { x: pos.x, y: pos.y, degrees: degrees as f32, phase }
		},
		Event::SmartMagnify { pos } => InputEvent::SmartMagnify { x: pos.x, y: pos.y },
		Event::Swipe { pos, direction } => InputEvent::Swipe { x: pos.x, y: pos.y, direction },
		Event::FingerSwipe { pos, dx, dy, phase } => {
			InputEvent::FingerSwipe { x: pos.x, y: pos.y, dx: dx as f32, dy: dy as f32, phase }
		},
		Event::Pressure { pos, stage, pressure } => {
			InputEvent::Pressure { x: pos.x, y: pos.y, stage, pressure }
		},
		Event::Pencil { gesture, phase, preferred, pos } => {
			let pencil = Pencil { gesture, preferred, hover: pos };
			InputEvent::Pencil { pencil, phase }
		},
		Event::Key { key, code, unshifted, mods, repeat, down: true, .. } => InputEvent::KeyDown {
			key: key.lowercase(),
			mods,
			repeat,
			physical: Physical { code, unshifted },
		},
		Event::Key { key, code, unshifted, mods, down: false, .. } => {
			InputEvent::KeyUp { key: key.lowercase(), mods, physical: Physical { code, unshifted } }
		},
		Event::KeyUnclaimed => InputEvent::KeyUnclaimed,
		Event::Text(text) => InputEvent::Text(text),
		Event::ReplaceText { suffix, text } => InputEvent::ReplaceText { suffix, text },
		Event::Preedit { cursor, text } => InputEvent::Preedit { text, cursor },
		Event::Command(command) => InputEvent::Command(command),
		Event::SelectText { anchor, focus } => InputEvent::Select { anchor, focus },
		Event::WindowFocus(focused) => InputEvent::WindowFocus(focused),
		Event::DragEnter { pos, kinds, allowed, mods } => {
			InputEvent::DragEnter { x: pos.x, y: pos.y, kinds, allowed, mods }
		},
		Event::DragOver { pos, allowed, mods } => {
			InputEvent::DragOver { x: pos.x, y: pos.y, allowed, mods }
		},
		Event::DragLeave => InputEvent::DragLeave,
		Event::Drop { pos, data, op } => InputEvent::Drop { x: pos.x, y: pos.y, data, op },
		Event::DragEnded(op) => InputEvent::DragEnd(op),
		#[cfg(feature = "reduce-transparency")]
		Event::ReduceTransparency(_) => return None,
		Event::Fullscreen(_)
		| Event::Back
		| Event::Appearance { .. }
		| Event::ReduceMotion(_)
		| Event::IncreaseContrast(_)
		| Event::DifferentiateWithoutColor(_)
		| Event::WindowMoved
		| Event::CloseRequested
		| Event::QuitRequested
		| Event::Menu(_)
		| Event::MenuClosed
		| Event::AccessibilityActive(_)
		| Event::AccessibilityRead { .. }
		| Event::AccessibilityAction(_)
		| Event::Dialog { .. }
		| Event::OpenFiles(_)
		| Event::OpenUrl(_)
		| Event::Received(_)
		| Event::SecondInstance { .. }
		| Event::GlobalShortcut(_)
		| Event::Power(_)
		| Event::AppPhase(_)
		| Event::AccentColor(_)
		| Event::DisplaysChanged
		| Event::FindTextFields { .. }
		| Event::TouchTextField { .. }
		| Event::FocusTextField { .. } => return None,
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use stencil_math::Vec2;
	use stencil_ui::{
		Pointer, PointerButton, PointerType, SwipeDirection,
		input::{PencilAction, PencilGesture, ScrollPhase},
	};

	use super::*;

	const AT: platform::Vec2 = platform::Vec2 { x: 12.5, y: 40.0 };

	#[test]
	fn host_field_selection_moves_without_rebuilding_its_glyphs() {
		let mut doc = Document::new();
		let field = doc.create(stencil_ui::Tag::Textarea);
		doc.append(doc.body(), field);
		doc.set_input_value(field, "abé");
		doc.focus(field);
		doc.update(0.0);
		let (mut old, mut lines) = (None, None);
		assert!(sync_text_input(&doc, true, &mut old, &mut lines));
		let first = old.as_ref().unwrap().field.as_ref().unwrap();
		assert!(!first.lines.is_empty());
		let stops = first.lines[0].stops.as_ptr();
		doc.select_input_range(field, 1, 3);
		doc.update(1.0);
		assert!(sync_text_input(&doc, true, &mut old, &mut lines));
		let moved = old.as_ref().unwrap().field.as_ref().unwrap();
		assert_eq!(moved.selection, (1, 4));
		assert_eq!(moved.lines[0].stops.as_ptr(), stops, "same glyph snapshot");
	}

	#[test]
	fn host_composition_policy_updates_without_new_glyphs() {
		let mut doc = Document::new();
		let field = doc.create(stencil_ui::Tag::Textarea);
		doc.append(doc.body(), field);
		doc.focus(field);
		doc.update(0.0);
		let (mut old, mut lines) = (None, None);
		for live in [false, true, false] {
			let text = stencil_ui::HostText {
				element: field,
				text: String::new(),
				live,
				selection: (0, 0),
				frame: gfx::Rect::default(),
				caret: gfx::Rect::default(),
				lines: Vec::new(),
			};
			doc.set_host_text(field, Some(text));
			assert!(sync_text_input(&doc, true, &mut old, &mut lines));
			assert_eq!(old.as_ref().unwrap().field.as_ref().unwrap().live, live);
		}
	}

	#[test]
	fn pointer_events_carry_the_pointer() {
		let pen = platform::Pointer {
			kind:       PointerType::Pen,
			id:         7,
			pressure:   0.25,
			tilt:       platform::Vec2::new(10.0, -20.0),
			primary:    false,
			eraser:     false,
			activating: false,
		};
		let down = translate(Event::PointerDown {
			pos:     AT,
			button:  PointerButton::Primary,
			clicks:  1,
			pointer: pen,
			mods:    platform::Modifiers::default(),
		});
		let want = Pointer {
			kind:       PointerType::Pen,
			id:         7,
			pressure:   0.25,
			tilt:       platform::Vec2::new(10.0, -20.0),
			primary:    false,
			eraser:     false,
			activating: false,
		};
		assert!(matches!(
			down,
			Some(InputEvent::PointerDown { x: 12.5, y: 40.0, button: PointerButton::Primary, pointer, .. })
				if pointer == want
		));
		let touch = platform::Pointer { kind: PointerType::Touch, id: 3, ..platform::Pointer::MOUSE };
		let moved = translate(Event::PointerMove {
			pos:     AT,
			pressed: true,
			pointer: touch,
			mods:    platform::Modifiers::default(),
		});
		assert!(matches!(
			moved,
			Some(InputEvent::PointerMove {
				pointer: Pointer { kind: PointerType::Touch, id: 3, primary: true, .. },
				..
			})
		));
		let up = translate(Event::PointerUp {
			pos:     AT,
			button:  PointerButton::Primary,
			pointer: platform::Pointer::MOUSE,
			mods:    platform::Modifiers::default(),
		});
		assert!(
			matches!(up, Some(InputEvent::PointerUp { pointer, .. }) if pointer == Pointer::MOUSE)
		);
		assert_eq!(
			translate(Event::PointerCancel { id: 3 }),
			Some(InputEvent::PointerCancel { id: 3 })
		);
	}

	#[test]
	fn magnify_is_a_scale_factor_with_its_phase() {
		let magnify = |delta, phase| translate(Event::Magnify { pos: AT, delta, phase });
		assert_eq!(
			magnify(0.25, platform::ScrollPhase::Changed),
			Some(InputEvent::Magnify {
				x:     12.5,
				y:     40.0,
				scale: 1.25,
				phase: ScrollPhase::Changed,
			})
		);
		// Ctrl+wheel pinches stay phaseless.
		assert!(matches!(
			magnify(-0.5, platform::ScrollPhase::None),
			Some(InputEvent::Magnify { scale: 0.5, phase: ScrollPhase::None, .. })
		));
		// A step at or past -100% never zeroes or flips the scale.
		assert!(matches!(
			magnify(-1.5, platform::ScrollPhase::Changed),
			Some(InputEvent::Magnify { scale, .. }) if scale > 0.0 && scale < 0.01
		));
	}

	#[test]
	fn rotate_keeps_its_clockwise_sign() {
		assert_eq!(
			translate(Event::Rotate {
				pos:     AT,
				degrees: -15.0,
				phase:   platform::ScrollPhase::Ended,
			}),
			Some(InputEvent::Rotate {
				x:       12.5,
				y:       40.0,
				degrees: -15.0,
				phase:   ScrollPhase::Ended,
			})
		);
		assert!(matches!(
			translate(Event::Rotate {
				pos:     AT,
				degrees: 4.5,
				phase:   platform::ScrollPhase::Began,
			}),
			Some(InputEvent::Rotate { degrees: 4.5, phase: ScrollPhase::Began, .. })
		));
	}

	#[test]
	fn discrete_gestures_translate() {
		assert_eq!(
			translate(Event::SmartMagnify { pos: AT }),
			Some(InputEvent::SmartMagnify { x: 12.5, y: 40.0 })
		);
		assert_eq!(
			translate(Event::Swipe { pos: AT, direction: SwipeDirection::Up }),
			Some(InputEvent::Swipe {
				x:         12.5,
				y:         40.0,
				direction: SwipeDirection::Up,
			})
		);
		assert_eq!(
			translate(Event::Pressure { pos: AT, stage: 2, pressure: 0.5 }),
			Some(InputEvent::Pressure { x: 12.5, y: 40.0, stage: 2, pressure: 0.5 })
		);
	}

	#[test]
	fn pencil_gestures_translate() {
		let tap = translate(Event::Pencil {
			gesture:   PencilGesture::DoubleTap,
			phase:     ScrollPhase::None,
			preferred: PencilAction::SwitchEraser,
			pos:       Some(AT),
		});
		assert_eq!(
			tap,
			Some(InputEvent::Pencil {
				pencil: Pencil {
					gesture:   PencilGesture::DoubleTap,
					preferred: PencilAction::SwitchEraser,
					hover:     Some(Vec2::new(12.5, 40.0)),
				},
				phase:  ScrollPhase::None,
			})
		);
	}
}

//! The view over a real editor and document, driven by `stencil-ui` input
//! the way a window drives it.

use std::{cell::RefCell, rc::Rc};

use stencil_ui::{
	Document, EditCommand, InputEvent, Key, Modifiers, Physical, Pointer as UiPointer,
	PointerButton, PointerType,
};

use super::*;
use crate::model::{BoldSpans, Color, Geo, Ids, Kind, Label, Shape, Swatch, ZIndex};

/// A host with one canvas, logging its events.
struct App {
	ui:   Document,
	view: Option<CanvasView>,
	log:  Rc<RefCell<Vec<CanvasEvent>>>,
}

/// A 200×100 box labelled "Old" at page (100, 100).
fn boxed() -> Snapshot {
	let mut ids = Ids::new(9);
	let mut shape = Shape::new(
		ids.mint(),
		ZIndex::first(),
		Kind::Geo(Geo {
			form:       Form::Rect,
			w:          200.0,
			h:          100.0,
			stroke:     crate::model::Stroke::default(),
			fill:       None,
			label:      Label { text: "Old".to_owned(), ..Label::default() },
			fill_style: Default::default(),
			grown:      DVec2::ZERO,
		}),
	);
	shape.x = 100.0;
	shape.y = 100.0;
	Snapshot { shapes: vec![shape], ..Snapshot::default() }
}

impl App {
	/// A 1200×600 window (the wide layout) holding canvas 1 over `snapshot`.
	fn new(snapshot: Snapshot, options: Options) -> Self {
		let mut ui = Document::new();
		ui.add_compiled(&SHEET);
		ui.set_viewport(1200.0, 600.0, 1.0);
		let body = ui.body();
		ui.set_style(body, "margin:0;width:1200px;height:600px;position:relative");
		let editor = Editor::new(snapshot, 3);
		let view = CanvasView::mount(&mut ui, body, editor, options);
		let log = Rc::new(RefCell::new(Vec::new()));
		let sink = Rc::clone(&log);
		ui.on_action::<CanvasEvent>(view.root(), move |_, event| {
			sink.borrow_mut().push(event.clone());
			true
		});
		let mut app = Self { ui, view: Some(view), log };
		app.frame();
		app
	}

	/// Lays out and runs due timers.
	fn frame(&mut self) {
		let now = self.ui.now + 16.0;
		self.ui.update(now);
		self.ui.run_callbacks();
		let now = self.ui.now;
		self.ui.update(now);
	}

	fn input(&mut self, event: InputEvent) {
		self.ui.handle_input(event);
		self.ui.dispatch_pending();
		self.frame();
	}

	fn view(&self) -> &CanvasView {
		self.view.as_ref().expect("mounted")
	}

	/// Makes the canvas `width` px wide and runs the post-layout pass that
	/// tells the view its size.
	fn resize(&mut self, width: f32) {
		let body = self.ui.body();
		self
			.ui
			.set_style(body, format!("margin:0;width:{width}px;height:600px;position:relative"));
		self.frame();
		self.ui.begin_layout_batch();
		self.ui.finish_layout(|_| {});
		self.frame();
	}

	/// Clicks `node`'s center.
	fn click(&mut self, node: NodeId) {
		let r = self.ui.rect(node).raw().center();
		self.down(r.x, r.y, PointerButton::Primary, MOUSE);
		self.up(r.x, r.y, MOUSE);
	}

	fn down(&mut self, x: f32, y: f32, button: PointerButton, pointer: UiPointer) {
		let mods = Modifiers::default();
		self.input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	}

	fn moved(&mut self, x: f32, y: f32, pointer: UiPointer) {
		self.input(InputEvent::PointerMove { x, y, pointer, mods: Modifiers::default() });
	}

	fn up(&mut self, x: f32, y: f32, pointer: UiPointer) {
		let mods = Modifiers::default();
		let button = PointerButton::Primary;
		self.input(InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	fn key(&mut self, key: Key, mods: Modifiers) {
		let physical = Physical::default();
		self.input(InputEvent::KeyDown { key, mods, repeat: false, physical });
		self.input(InputEvent::KeyUp { key, mods, physical });
	}

	fn shapes(&self) -> usize {
		self.view().editor().doc().paint_order().len()
	}

	fn label(&self) -> String {
		let editor = self.view().editor();
		let id = editor.doc().paint_order()[0];
		match &editor.doc().shape(id).expect("shape").kind {
			Kind::Geo(g) => g.label.text.clone(),
			other => panic!("not a box: {other:?}"),
		}
	}

	fn changed(&self) -> bool {
		self
			.log
			.borrow()
			.iter()
			.any(|e| matches!(e, CanvasEvent::Changed(c) if !c.is_empty()))
	}

	/// Opens the selected box's label in place.
	fn edit_label(&mut self) {
		let id = self.view().editor().doc().paint_order()[0];
		let view = self.view().clone();
		view.edit(&mut self.ui, |e, _| e.select(&[id]));
		assert!(view.run(&mut self.ui, Command::EditText));
		self.frame();
	}

	fn text(&self) -> NodeId {
		self.view().inner.text
	}
}

/// A mouse pressing its button.
const MOUSE: UiPointer = UiPointer { pressure: 0.5, ..UiPointer::MOUSE };

#[test]
fn stylesheet_parses() {
	let (_, errors) = stencil_ui::css::parse_stylesheet(SHEET.css, SHEET.name);
	assert!(errors.is_empty(), "canvas.css: {errors:?}");
}

#[test]
fn a_scaled_ancestor_leaves_the_visible_page_area_unscaled() {
	let mut app = App::new(boxed(), Options::default());
	let body = app.ui.body();
	app.ui.set_style(
		body,
		"margin:0;width:1000px;height:600px;position:relative;transform:scale(0.25);\
		 transform-origin:0 0",
	);
	app.frame();
	let view = app.view().clone();
	view.sync_view(&mut app.ui);
	let surface = view.surface();
	let size = app.ui.box_size(surface);
	assert!(size.w > 500.0, "surface laid out unscaled");
	let visible = view.editor().view();
	assert_eq!(visible, DVec2::from(size.as_dsize()), "the view the painter draws");
}

#[test]
fn a_stroke_drawn_with_the_mouse_lands_and_is_reported() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let hint = app.view().inner.hint;
	assert!(app.ui.attr(hint, "hidden").is_none(), "an empty canvas shows its hint");
	let view = app.view().clone();
	assert!(view.run(&mut app.ui, Command::Tool(Tool::Draw)));
	app.down(100.0, 100.0, PointerButton::Primary, MOUSE);
	for i in 1..=12 {
		app.moved(100.0 + 10.0 * i as f32, 100.0 + 4.0 * i as f32, MOUSE);
	}
	app.up(220.0, 148.0, MOUSE);
	assert_eq!(app.shapes(), 1);
	assert!(app.changed(), "the host hears of the stroke");
	assert!(app.ui.attr(hint, "hidden").is_some(), "the hint goes with the first shape");
}

#[test]
fn the_pen_eraser_erases_from_the_draw_tool_through_its_release_hand_a9() {
	let mut app = App::new(boxed(), Options::default());
	let view = app.view().clone();
	view.run(&mut app.ui, Command::Tool(Tool::Draw));
	let camera = view.editor().camera();
	let edge = camera.to_view(stencil_math::DVec2::new(100.0, 150.0));
	let (x, y) = (edge.x as f32, edge.y as f32);
	let pen = UiPointer { kind: PointerType::Pen, id: 4, pressure: 0.6, eraser: true, ..MOUSE };
	app.down(x - 30.0, y, PointerButton::Primary, pen);
	app.moved(x, y, pen);
	app.moved(x + 30.0, y, pen);
	// The release no longer says "eraser": the press's button counts.
	app.up(x + 30.0, y, UiPointer { eraser: false, ..pen });
	assert_eq!(app.shapes(), 0, "the box under the eraser's path is gone");
	assert_eq!(app.view().editor().tool(), Tool::Draw, "the pen keeps drawing afterwards");
}

#[test]
fn typing_shows_live_and_escape_keeps_it_as_one_step() {
	let mut app = App::new(boxed(), Options::default());
	app.edit_label();
	let text = app.text();
	assert!(app.ui.attr(text, "hidden").is_none(), "the textarea opens");
	assert_eq!(app.ui.focused(), Some(text), "and takes the keys");
	app.input(InputEvent::Text("Typed".into()));
	assert!(app.label().contains("Typed"), "in the document as typed: {}", app.label());
	assert!(app.changed(), "other windows hear of it at once");
	app.key(Key::Escape, Modifiers::default());
	let typed = app.label();
	assert!(typed.contains("Typed"), "Esc keeps what was typed");
	assert!(app.view().editor().editing().is_none());
	assert!(app.ui.attr(text, "hidden").is_some());
	assert_eq!(app.ui.focused(), Some(app.view().surface()), "the canvas has the keys back");
	let view = app.view().clone();
	assert!(view.run(&mut app.ui, Command::Undo));
	assert_eq!(app.label(), "Old", "one undo takes the whole edit back");
}

/// "Submit the report by Friday" in a text box.
fn sentence() -> Snapshot {
	let text = crate::model::Text {
		text:     SENTENCE.to_owned(),
		w:        240.0,
		h:        24.0,
		style:    crate::model::TextStyle::default(),
		bold:     BoldSpans::NONE,
		autosize: true,
	};
	let mut shape = Shape::new(Ids::new(9).mint(), ZIndex::first(), Kind::Text(text));
	(shape.x, shape.y) = (100.0, 100.0);
	let meta = crate::model::Meta { look: crate::model::Look::Clean, ..Default::default() };
	Snapshot { meta, shapes: vec![shape], ..Snapshot::default() }
}

const SENTENCE: &str = "Submit the report by Friday";

impl App {
	/// The first shape's text box: whether all of it is bold, its text with
	/// the bold words between stars.
	fn written(&self) -> (bool, String) {
		let editor = self.view().editor();
		let id = editor.doc().paint_order()[0];
		let Kind::Text(t) = &editor.doc().shape(id).expect("shape").kind else {
			panic!("not a text box");
		};
		let mut out = t.text.clone();
		for r in t.bold.ranges().iter().rev() {
			out.insert(r.end, '*');
			out.insert(r.start, '*');
		}
		(t.style.bold, out)
	}

	/// Selects chars `start..end` of the open edit and clicks Bold in the
	/// style panel.
	fn bold(&mut self, start: usize, end: usize) {
		let text = self.text();
		self.ui.select_input_range(text, start, end);
		self.click_bold();
	}

	fn click_bold(&mut self) {
		let button = self.one(".cv-style [aria-label=\"Bold\"]");
		self.click(button);
	}

	/// Holds `key`, which the host makes `command` in a field.
	fn move_caret(&mut self, key: Key, command: EditCommand) {
		let (mods, physical) = (Modifiers::default(), Physical::default());
		self
			.ui
			.handle_input(InputEvent::KeyDown { key, mods, repeat: false, physical });
		self.ui.dispatch_pending();
		self.input(InputEvent::Command(command));
	}

	/// Whether the style panel's Bold is lit.
	fn bold_lit(&self) -> bool {
		self
			.ui
			.has_class(self.one(".cv-style [aria-label=\"Bold\"]"), "on")
	}
}

#[test]
fn bold_toggles_the_selected_words_of_a_text_box() {
	let mut app = App::new(sentence(), Options::default());
	app.edit_label();
	app.bold(21, 27);
	assert_eq!(app.written(), (false, "Submit the report by *Friday*".into()));
	assert!(app.bold_lit() && app.changed());
	assert_eq!(app.ui.focused(), Some(app.text()), "the edit goes on");
	assert!(!app.view().editor().style().text.bold, "new text is not bold for a bold word");
	app.click_bold();
	assert_eq!(app.written(), (false, SENTENCE.into()), "again takes it off that word");
	assert!(!app.bold_lit());

	// The button follows the selection.
	app.click_bold();
	app.move_caret(Key::Home, EditCommand::MoveLineStart { extend: false });
	app.move_caret(Key::Right, EditCommand::MoveRight { extend: true });
	assert!(!app.bold_lit(), "the S is plain");
	app.move_caret(Key::End, EditCommand::MoveLineEnd { extend: false });
	app.move_caret(Key::Left, EditCommand::MoveLeft { extend: true });
	assert!(app.bold_lit(), "the y is bold");
	// What is typed there joins the word.
	app.move_caret(Key::End, EditCommand::MoveLineEnd { extend: false });
	app.input(InputEvent::Text("!".into()));
	assert_eq!(app.written().1, "Submit the report by *Friday!*");
}

#[test]
fn mixed_bold_survives_undo_redo_and_reopening() {
	let mut app = App::new(sentence(), Options::default());
	let view = app.view().clone();
	app.edit_label();
	let text = app.text();
	app.bold(21, 27);
	app.input(InputEvent::Text("Monday".into()));
	let mixed = (false, "Submit the report by *Monday*".to_owned());
	assert_eq!(app.written(), mixed, "typed over, it stays bold");
	// The field's own undo goes back through the typing and the bold.
	app.input(InputEvent::Command(EditCommand::Undo));
	assert_eq!(app.written().1, "Submit the report by *Friday*");
	app.input(InputEvent::Command(EditCommand::Undo));
	assert_eq!(app.written().1, SENTENCE);
	app.input(InputEvent::Command(EditCommand::Redo));
	app.input(InputEvent::Command(EditCommand::Redo));
	assert_eq!(app.written(), mixed);
	assert_eq!(app.ui.input_value(text), "Submit the report by Monday");
	app.key(Key::Escape, Modifiers::default());
	assert_eq!(app.written(), mixed);

	// The canvas takes the whole edit back as one step.
	assert!(view.run(&mut app.ui, Command::Undo));
	assert_eq!(app.written(), (false, SENTENCE.into()));
	assert!(view.run(&mut app.ui, Command::Redo));
	assert_eq!(app.written(), mixed);

	let saved = view.editor().doc().snapshot().to_json();
	let mut app = App::new(Snapshot::from_json(&saved).expect("reads back"), Options::default());
	assert_eq!(app.written(), mixed);
	// Editing it again starts from the bold word.
	app.edit_label();
	app.move_caret(Key::End, EditCommand::MoveLineEnd { extend: false });
	app.input(InputEvent::Text("s".into()));
	app.key(Key::Escape, Modifiers::default());
	assert_eq!(app.written().1, "Submit the report by *Mondays*");
}

#[test]
fn bold_takes_the_whole_box_selected_as_an_object_or_without_a_selection() {
	let mut app = App::new(sentence(), Options::default());
	app.edit_label();
	app.bold(21, 27);
	app.key(Key::Escape, Modifiers::default());
	assert!(!app.bold_lit(), "not all of it is bold");
	app.click_bold();
	assert_eq!(app.written(), (true, SENTENCE.into()), "one click makes all of it bold");
	assert!(app.bold_lit());
	app.click_bold();
	assert_eq!(app.written(), (false, SENTENCE.into()));

	// A caret selects no words.
	app.edit_label();
	app.bold(3, 3);
	assert_eq!(app.written(), (true, SENTENCE.into()));
	assert!(app.view().editor().style().text.bold, "new text takes it");
	// A word of a bold box turns plain alone.
	app.bold(0, 6);
	assert_eq!(app.written(), (false, "Submit* the report by Friday*".into()));
	app.key(Key::Escape, Modifiers::default());
	app.click_bold();
	app.click_bold();
	assert_eq!(app.written(), (false, SENTENCE.into()));
}

#[test]
fn text_stays_over_its_label_when_placement_renders_the_pane() {
	struct Pane;
	impl stencil_ui::RetainedComponent for Pane {
		type Action = std::convert::Infallible;
		type Props<'a> = CanvasView;
		type State = CanvasView;

		fn mount(_: &mut Document, host: NodeId, view: CanvasView) -> (NodeId, CanvasView) {
			(host, view)
		}

		fn patch(_: &mut Document, _: NodeId, view: &mut CanvasView, next: CanvasView) {
			*view = next;
		}

		fn render(doc: &mut Document, host: NodeId, view: &mut CanvasView) {
			let phone = doc.use_context::<bool>(host).copied().expect("phone mode");
			view.set_phone(doc, phone);
		}
	}

	let mut app = App::new(boxed(), Options::default());
	let view = app.view().clone();
	let root = app.ui.root();
	app.ui.provide(root, false);
	app.ui.mount_component::<Pane>(app.ui.body(), view.clone());
	app.edit_label();
	let text = app.text();
	let before = app.ui.rect(text).raw();

	// Leave the pane dirty until the pump reads the canvas zoom to place the
	// field.
	app.ui.provide(root, true);
	app.ui.set_style(view.root(), "zoom:2");
	pump(&mut app.ui, &view.inner);
	assert!(app.ui.has_class(view.root(), "cv-phone"));
	assert_eq!(app.ui.focused(), Some(text));
	let after = app.ui.rect(text).raw();
	assert!(after.w > 0.0 && after.h > 0.0);
	assert!(after.center().distance(before.center()) < 1.0, "{before:?} -> {after:?}");
}

#[test]
fn a_press_outside_commits_the_text_editor() {
	let mut app = App::new(boxed(), Options::default());
	app.edit_label();
	let text = app.text();
	app.ui.set_input_value(text, "New");
	app.down(700.0, 500.0, PointerButton::Primary, MOUSE);
	app.up(700.0, 500.0, MOUSE);
	assert_eq!(app.label(), "New");
	assert!(app.changed());
	assert!(app.view().editor().editing().is_none());
}

#[test]
fn command_enter_commits_and_blur_after_an_escape_commits_nothing() {
	let mut app = App::new(boxed(), Options::default());
	app.edit_label();
	let text = app.text();
	app.ui.set_input_value(text, "Saved");
	// ⌘, or a PC's Ctrl: hosts report both as `primary`.
	let accel = Modifiers { primary: true, ..Modifiers::default() };
	app.key(Key::Enter, accel);
	assert_eq!(app.label(), "Saved");
	app.edit_label();
	let text = app.text();
	let view = app.view().clone();
	view.edit(&mut app.ui, |e, _| e.key_down(&Key::Escape, Modifiers::default()));
	app.ui.set_input_value(text, "Discarded");
	app.ui.blur();
	app.frame();
	assert_eq!(app.label(), "Saved", "a closed editor's blur commits nothing");
}

#[test]
fn losing_focus_mid_drag_abandons_the_gesture_hand_a8() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let view = app.view().clone();
	view.run(&mut app.ui, Command::Tool(Tool::Geo(Form::Rect)));
	app.down(100.0, 100.0, PointerButton::Primary, MOUSE);
	app.moved(200.0, 180.0, MOUSE);
	app.ui.blur();
	app.frame();
	app.frame();
	assert!(app.log.borrow().contains(&CanvasEvent::Focus(false)));
	assert!(app.view().inner.state.borrow().pressed.is_empty());
	app.up(260.0, 220.0, MOUSE);
	assert_eq!(app.shapes(), 0, "the abandoned rectangle never lands");
}

#[test]
fn a_secondary_press_asks_for_the_object_menu_at_the_pointer() {
	let mut app = App::new(boxed(), Options::default());
	let at = app
		.view()
		.editor()
		.camera()
		.to_view(stencil_math::DVec2::new(200.0, 150.0));
	app.down(at.x as f32, at.y as f32, PointerButton::Secondary, MOUSE);
	app.up(at.x as f32, at.y as f32, MOUSE);
	let menu = app.log.borrow().iter().find_map(|e| match e {
		CanvasEvent::Menu { x, y, facts } => Some((*x, *y, *facts)),
		_ => None,
	});
	let (x, y, facts) = menu.expect("the host is asked for the menu");
	assert!((x - at.x as f32).abs() < 1.0 && (y - at.y as f32).abs() < 1.0);
	assert!(facts.selected, "the shape under the press is selected first");
	assert!(
		menu_items(&facts)
			.iter()
			.any(|e| e.label == "Delete" && e.enabled)
	);
}

#[test]
fn the_view_maps_its_keys_only_when_asked() {
	let none = Modifiers::default();
	let rect = Key::Char('r');
	let mut own = App::new(Snapshot::default(), Options::default());
	let surface = own.view().surface();
	own.ui.focus(surface);
	own.key(rect, none);
	assert_eq!(own.view().editor().tool(), Tool::Geo(Form::Rect));
	let mut hosted = App::new(Snapshot::default(), Options { keys: false, chrome: false });
	let surface = hosted.view().surface();
	hosted.ui.focus(surface);
	hosted.key(rect, none);
	assert_eq!(hosted.view().editor().tool(), Tool::Select, "the host's keymap decides");
}

#[test]
fn copy_and_cut_keys_hand_the_clip_to_the_host() {
	let mut app = App::new(boxed(), Options::default());
	let surface = app.view().surface();
	app.ui.focus(surface);
	// ⌘, or a PC's Ctrl: hosts report both as `primary`.
	let accel = Modifiers { primary: true, ..Modifiers::default() };
	app.key(Key::Char('a'), accel);
	app.key(Key::Char('x'), accel);
	let clip = app.log.borrow().iter().find_map(|e| match e {
		CanvasEvent::Copied(clip) => Some(clip.clone()),
		_ => None,
	});
	let clip = clip.expect("the clip reaches the host");
	assert_eq!(clip.ids.len(), 1);
	assert_eq!(app.shapes(), 0, "a cut removes the selection");
	let view = app.view().clone();
	assert!(view.paste(&mut app.ui, Paste::Clip(clip.data), None));
	assert_eq!(app.shapes(), 1);
}

#[test]
fn tldraw_paste_inserts_editable_text_and_undo_restores_the_canvas() {
	let markup = r#"<div><div data-tldraw="">
		{"type":"application/tldraw","version":2,"data":{"shapes":[
			{"id":"shape:t","type":"text","x":4000,"y":100,"props":{"text":"A </div> label","w":200,"autoSize":false}}
		]}}
	</div></div>"#;
	let boards = [
		stencil_ui::ClipboardData {
			html: Some(markup.into()),
			text: Some("plain fallback".into()),
			..Default::default()
		},
		stencil_ui::ClipboardData { text: Some(markup.into()), ..Default::default() },
	];
	let mut app = App::new(Snapshot::default(), Options::default());
	let view = app.view().clone();
	for board in boards {
		assert!(view.paste_board(&mut app.ui, &board, None, false));
		let editor = view.editor();
		let [id] = editor.doc().paint_order() else {
			panic!("one imported text box");
		};
		let shape = editor.doc().shape(*id).expect("imported shape");
		let Kind::Text(text) = &shape.kind else {
			panic!("not a native text box");
		};
		assert_eq!(text.text, "A </div> label");
		assert_eq!(text.w, 200.0);
		assert!(text.h > 0.0);
		drop(editor);
		assert!(view.run(&mut app.ui, Command::Undo));
		assert_eq!(app.shapes(), 0);
	}
}

#[test]
fn copy_and_export_as_hand_the_host_the_selection_or_the_whole_canvas() {
	let mut empty = App::new(Snapshot::default(), Options::default());
	let empty_view = empty.view().clone();
	assert!(!empty_view.menu_command(&mut empty.ui, MenuCommand::CopyAs(ImageFormat::Png)));
	assert!(!empty_view.menu_command(&mut empty.ui, MenuCommand::ExportAs(ImageFormat::Svg)));
	empty.frame();
	assert!(
		!empty
			.log
			.borrow()
			.iter()
			.any(|e| matches!(e, CanvasEvent::CopyAs(_) | CanvasEvent::Export(_))),
		"an empty canvas has nothing to hand over"
	);
	let mut snapshot = boxed();
	let first = snapshot.shapes[0].id;
	let index = ZIndex::between(Some(&snapshot.shapes[0].index), None);
	let mut other = Shape::new(Ids::new(11).mint(), index, snapshot.shapes[0].kind.clone());
	other.x = 500.0;
	other.y = 100.0;
	snapshot.shapes.push(other);
	let mut app = App::new(snapshot, Options::default());
	let view = app.view().clone();
	assert!(view.menu_command(&mut app.ui, MenuCommand::ExportAs(ImageFormat::Svg)));
	assert!(view.menu_command(&mut app.ui, MenuCommand::CopyAs(ImageFormat::Svg)));
	app.frame();
	let log = app.log.borrow();
	assert_eq!(log[log.len() - 2..], [
		CanvasEvent::Export(Export::Svg),
		CanvasEvent::CopyAs(ImageFormat::Svg)
	]);
	drop(log);
	let App { ui, view, .. } = &mut app;
	let view = view.as_ref().expect("mounted");
	let paths = |doc: &mut stencil_ui::Document| {
		view
			.svg(false, &mut doc.fonts)
			.expect("draws")
			.matches("<path ")
			.count()
	};
	let whole = paths(&mut *ui);
	view.inner.state.borrow_mut().editor.select(&[first]);
	let one = paths(&mut *ui);
	assert!(one > 0, "the selected box draws");
	assert_eq!(whole, 2 * one, "a selection exports alone, nothing selected exports both");
}

#[test]
fn shift_command_c_copies_as_png() {
	let mut app = App::new(boxed(), Options::default());
	let surface = app.view().surface();
	app.ui.focus(surface);
	// ⌘, or a PC's Ctrl: hosts report both as `primary`.
	let accel = Modifiers { primary: true, ..Modifiers::default() };
	app.key(Key::Char('a'), accel);
	app.key(Key::Char('C'), Modifiers { shift: true, ..accel });
	assert!(
		app.log
			.borrow()
			.contains(&CanvasEvent::CopyAs(ImageFormat::Png))
	);
	assert!(
		!app
			.log
			.borrow()
			.iter()
			.any(|e| matches!(e, CanvasEvent::Copied(_))),
		"not a plain copy"
	);
}

#[test]
fn shift_command_v_lands_the_paste_it_brings_in_place() {
	let mut app = App::new(boxed(), Options::default());
	let surface = app.view().surface();
	app.ui.focus(surface);
	let id = app.view().editor().doc().paint_order()[0];
	let view = app.view().clone();
	view.edit(&mut app.ui, |e, _| e.select(&[id]));
	let clip = view.copy().expect("clip");
	let x = |app: &App| {
		let editor = app.view().editor();
		editor.doc().shape(editor.selection()[0]).expect("pasted").x
	};
	let original = x(&app);
	// ⇧⌘, or a PC's Ctrl+Shift: hosts report both as `primary`.
	let accel = Modifiers { primary: true, shift: true, ..Modifiers::default() };
	app.key(Key::Char('V'), accel);
	// A clipboard holding only the canvas's own clip.
	let board = stencil_ui::ClipboardData {
		custom: vec![(crate::editor::CLIP_TYPE.to_owned(), clip.data)],
		..stencil_ui::ClipboardData::default()
	};
	assert!(view.paste_board(&mut app.ui, &board, None, false));
	assert_eq!(x(&app), original, "in place, over the original");
	assert!(view.paste_board(&mut app.ui, &board, None, false));
	assert_ne!(x(&app), original, "a plain paste after it steps aside");
}

#[test]
fn the_chrome_follows_the_tool_and_runs_commands() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let chrome = app.view().inner.chrome.as_ref().expect("chrome");
	let (draw, style) = (
		chrome
			.tools
			.iter()
			.find(|(t, _)| *t == Tool::Draw)
			.expect("draw button")
			.1,
		chrome.style.root,
	);
	assert!(app.ui.attr(style, "hidden").is_some(), "no style panel for the idle select tool");
	app.click(draw);
	assert_eq!(app.view().editor().tool(), Tool::Draw);
	assert!(app.ui.has_class(draw, "on"));
	assert!(app.ui.attr(style, "hidden").is_none(), "the pen shows its colors and sizes");
}

#[test]
fn a_narrow_view_condenses_the_chrome_and_pops_the_style_panel_over_the_tools() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let view = app.view().clone();
	let root = view.root();
	let chrome = view.inner.chrome.as_ref().expect("chrome");
	let (styler, style, pen, undo) =
		(chrome.styler, chrome.style.root, chrome.tools[0].1, chrome.undo);
	let bar = app.ui.parent(pen).expect("the tool bar");
	view.run(&mut app.ui, Command::Tool(Tool::Draw));
	assert!(!app.ui.has_class(root, "cv-narrow"), "1200 px is wide");
	assert!(app.ui.attr(style, "hidden").is_none(), "the side panel shows for the pen");

	app.resize(600.0);
	assert!(app.ui.has_class(root, "cv-narrow") && !app.ui.has_class(root, "cv-tiny"));
	assert!(app.ui.attr(style, "hidden").is_some(), "narrow: the popover waits for Style");
	let (tools, nav) = (app.ui.rect(pen).raw(), app.ui.rect(undo).raw());
	assert!(nav.y + nav.h < tools.y, "the pill leaves the tool bar's row");
	app.click(styler);
	assert!(app.ui.attr(style, "hidden").is_none(), "Style opens the popover");
	assert!(app.ui.has_class(styler, "on"));
	let (panel, bar) = (app.ui.rect(style).raw(), app.ui.rect(bar).raw());
	assert!(panel.y + panel.h <= bar.y, "the popover sits over the tool bar");
	let surface = app.view().surface();
	app.ui.focus(surface);
	app.key(Key::Escape, Modifiers::default());
	assert!(app.ui.attr(style, "hidden").is_some(), "Esc closes it");
	assert_eq!(app.view().editor().tool(), Tool::Draw, "and leaves the tool alone");
	app.click(styler);
	app.click(styler);
	assert!(app.ui.attr(style, "hidden").is_some(), "Style toggles it closed");
	app.click(styler);
	app.down(300.0, 200.0, PointerButton::Primary, MOUSE);
	assert!(app.ui.attr(style, "hidden").is_some(), "a press on the canvas closes it");
	app.up(300.0, 200.0, MOUSE);

	app.resize(400.0);
	assert!(app.ui.has_class(root, "cv-narrow") && app.ui.has_class(root, "cv-tiny"));
	app.resize(1200.0);
	assert!(!app.ui.has_class(root, "cv-narrow") && !app.ui.has_class(root, "cv-tiny"));
	assert!(app.ui.attr(style, "hidden").is_none(), "wide again: the side panel is back");
}

#[test]
fn the_empty_hint_stays_away_from_the_lasso_and_the_laser() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let view = app.view().clone();
	let hint = view.inner.hint;
	for (tool, shown) in [(Tool::Lasso, false), (Tool::Laser, false), (Tool::Draw, true)] {
		assert!(view.run(&mut app.ui, Command::Tool(tool)));
		app.frame();
		assert_eq!(app.ui.attr(hint, "hidden").is_none(), shown, "{tool:?}");
	}
}

#[test]
fn the_more_button_shows_a_tool_that_left_the_bar_is_active() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let view = app.view().clone();
	let more = view.inner.chrome.as_ref().expect("chrome").more;
	view.run(&mut app.ui, Command::Tool(Tool::Laser));
	app.frame();
	assert!(!app.ui.has_class(more, "on"), "wide: the laser has its own button");
	app.resize(600.0);
	assert!(app.ui.has_class(more, "on"), "narrow: the laser is in the menu");
	view.run(&mut app.ui, Command::Tool(Tool::Highlight));
	app.frame();
	assert!(!app.ui.has_class(more, "on"));
	app.resize(400.0);
	assert!(app.ui.has_class(more, "on"), "tiny: so is the highlighter");
}

/// The open chrome menu's rows.
fn menu_rows(app: &App) -> Vec<NodeId> {
	app.ui.query_all(".cv-menu .mi").expect("parses")
}

/// Chooses menu row `row` (the harness has no kit sheets to place menus).
fn choose(app: &mut App, row: NodeId) {
	app.ui.click(row);
	app.frame();
}

#[test]
fn the_zoom_readout_opens_the_zoom_menu_and_a_double_click_resets() {
	let mut app = App::new(boxed(), Options::default());
	let view = app.view().clone();
	let zoom = app.one(".cv-zoom");
	app.click(zoom);
	let rows = menu_rows(&app);
	assert_eq!(rows.len(), 6, "in, out, 100%, fit, selection, minimap");
	assert!(app.ui.has_class(rows[4], "dis"), "nothing selected to zoom to");
	let before = app.ui.text_content(zoom);
	choose(&mut app, rows[0]);
	app.settle();
	assert_eq!(menu_rows(&app), rows, "Zoom in leaves the menu open, as tldraw's does");
	assert!(app.view().editor().camera().zoom > 1.0, "zoomed in");
	let zoomed = app.ui.text_content(zoom);
	assert_ne!(zoomed, before, "the readout follows while the menu stays open");
	choose(&mut app, rows[0]);
	app.settle();
	assert_ne!(app.ui.text_content(zoom), zoomed, "and a second Zoom in counts on");
	app.click(zoom);
	assert!(menu_rows(&app).is_empty(), "the readout closes its menu");
	app.click(zoom);
	app.click(zoom);
	assert!(menu_rows(&app).is_empty(), "the readout toggles its menu");
	let p = app.ui.rect(zoom).raw().center();
	for clicks in [1, 2] {
		let mods = Modifiers::default();
		let button = PointerButton::Primary;
		app.input(InputEvent::PointerDown { x: p.x, y: p.y, button, clicks, pointer: MOUSE, mods });
		app.up(p.x, p.y, MOUSE);
	}
	app.settle();
	assert!((app.view().editor().camera().zoom - 1.0).abs() < 1e-6, "a double click is 100%");
	assert!(menu_rows(&app).is_empty(), "and leaves no menu behind");
	view.run(&mut app.ui, Command::SelectAll);
	app.click(zoom);
	assert!(!app.ui.has_class(menu_rows(&app)[4], "dis"), "a selection to zoom to");
}

#[test]
fn the_minimap_toggles_and_a_drag_in_it_pans_the_view() {
	let mut app = App::new(boxed(), Options::default());
	let panel = app
		.view()
		.inner
		.chrome
		.as_ref()
		.expect("chrome")
		.minimap
		.root;
	let toggle = app
		.view()
		.inner
		.chrome
		.as_ref()
		.expect("chrome")
		.minimap
		.toggle;
	assert!(app.ui.attr(panel, "hidden").is_some(), "off at first, as tldraw's");
	app.click(toggle);
	assert!(app.view().minimap() && app.ui.attr(panel, "hidden").is_none());
	assert!(app.log.borrow().contains(&CanvasEvent::Minimap(true)), "the host hears of it");
	// The whole page is in view, so the view's rectangle fills the fit: a
	// press grabs it and a drag moves the view by the travel in page units.
	let before = app.view().editor().camera();
	let c = app.ui.rect(panel).raw().center();
	app.down(c.x, c.y, PointerButton::Primary, MOUSE);
	assert_eq!(app.view().editor().camera(), before, "a press in the view's rectangle stays");
	// The fit the press froze, with the view as the press measured it.
	let map = {
		let editor = app.view().editor();
		let size = DVec2::from(app.ui.box_size(panel).as_dsize());
		minimap::Map::fit(editor.doc().content(), before.visible(editor.view()), size).expect("fits")
	};
	app.moved(c.x + 10.0, c.y, MOUSE);
	app.moved(c.x + 20.0, c.y, MOUSE);
	app.up(c.x + 20.0, c.y, MOUSE);
	let after = app.view().editor().camera();
	let moved = map.to_page(DVec2::new(20.0, 0.0)) - map.to_page(DVec2::ZERO);
	assert!((after.origin - before.origin - moved).length() < 1e-6, "{after:?}");
	// The zoom menu's last row hides it again.
	let zoom = app.one(".cv-zoom");
	app.click(zoom);
	let rows = menu_rows(&app);
	choose(&mut app, rows[5]);
	assert!(!app.view().minimap() && app.ui.attr(panel, "hidden").is_some());
	assert!(app.log.borrow().contains(&CanvasEvent::Minimap(false)));
}

#[test]
fn a_finger_sizes_the_chrome_for_touch_and_a_mouse_sizes_it_back() {
	let mut app = App::new(Snapshot::default(), Options::default());
	let root = app.view().root();
	let finger = UiPointer { kind: PointerType::Touch, id: 9, ..MOUSE };
	app.down(300.0, 200.0, PointerButton::Primary, finger);
	app.up(300.0, 200.0, finger);
	assert!(app.ui.has_class(root, "cv-touch"), "a tap sizes the chrome for fingers");
	assert!(app.ui.has_class(root, "cv-narrow"), "1200 px is too narrow for touch-sized bars");
	let undo = app.view().inner.chrome.as_ref().expect("chrome").undo;
	app.click(undo);
	assert!(!app.ui.has_class(root, "cv-touch"), "a mouse press on the chrome sizes it back");
	assert!(!app.ui.has_class(root, "cv-narrow"), "and the wide layout returns");
}

#[test]
fn back_to_content_shows_only_while_every_shape_is_out_of_view() {
	let mut app = App::new(boxed(), Options::default());
	let back = app.one(".cv-back");
	assert!(app.ui.attr(back, "hidden").is_some(), "the box is in view");
	let away = crate::camera::Camera { origin: DVec2::new(9000.0, 9000.0), zoom: 1.0 };
	let view = app.view().clone();
	view.edit(&mut app.ui, |ed, _| ed.set_camera(away));
	assert!(app.ui.attr(back, "hidden").is_none(), "nothing in view: the way back shows");
	app.click(back);
	app.settle();
	assert!(app.ui.attr(back, "hidden").is_some(), "the box is back in view");
	let mut empty = App::new(Snapshot::default(), Options::default());
	let empty_view = empty.view().clone();
	empty_view.edit(&mut empty.ui, |ed, _| ed.set_camera(away));
	let back = empty.one(".cv-back");
	assert!(empty.ui.attr(back, "hidden").is_some(), "an empty canvas has nothing to go back to");
}

#[test]
fn a_selected_box_swaps_its_form_and_places_its_label_from_the_style_panel() {
	let mut app = App::new(boxed(), Options::default());
	let view = app.view().clone();
	view.run(&mut app.ui, Command::SelectAll);
	app.frame();
	let pick = app.one(".cv-pick");
	assert_eq!(app.attr(pick, "title").as_deref(), Some("Shape · Rectangle"));
	app.click(pick);
	let ellipse = menu_rows(&app)[1];
	choose(&mut app, ellipse);
	let geo = |app: &App| {
		let editor = app.view().editor();
		let id = editor.doc().paint_order()[0];
		match &editor.doc().shape(id).expect("shape").kind {
			Kind::Geo(g) => (g.form, g.label.style.valign),
			other => panic!("not a box: {other:?}"),
		}
	};
	assert_eq!(geo(&app).0, Form::Ellipse);
	assert_eq!(app.attr(pick, "title").as_deref(), Some("Shape · Ellipse"));
	let top = app.one("[aria-label=\"Label at the top\"]");
	app.click(top);
	assert_eq!(geo(&app).1, crate::model::VAlign::Top);
	assert!(app.ui.has_class(top, "on"));
	view.run(&mut app.ui, Command::Undo);
	view.run(&mut app.ui, Command::Undo);
	assert_eq!(geo(&app).0, Form::Rect, "each change is one undo step");
}

#[test]
fn input_on_the_canvas_closes_the_object_menu() {
	let mut app = App::new(boxed(), Options::default());
	let view = app.view().clone();
	let facts = view.editor().menu();
	let open = |app: &App| !app.ui.query_all(".pop").expect("parses").is_empty();
	for wheel in [false, true] {
		view.open_menu(&mut app.ui, 600.0, 300.0, &facts);
		app.frame();
		assert!(open(&app), "the menu opens");
		if wheel {
			app.input(InputEvent::Wheel {
				x:        500.0,
				y:        250.0,
				dx:       0.0,
				dy:       40.0,
				precise:  true,
				phase:    stencil_ui::ScrollPhase::Began,
				momentum: stencil_ui::ScrollPhase::None,
				mods:     Modifiers::default(),
			});
		} else {
			app.down(500.0, 250.0, PointerButton::Primary, MOUSE);
			app.up(500.0, 250.0, MOUSE);
		}
		assert!(!open(&app), "scrolling or pressing the canvas closes it (wheel: {wheel})");
	}
}

/// The Apple Pencil hovering, not touching.
const PEN: UiPointer = UiPointer { kind: PointerType::Pen, id: 7, pressure: 0.0, ..MOUSE };

impl App {
	/// Hovers the Pencil over (`x`, `y`), squeezes it and lets the palette
	/// settle.
	fn squeeze(&mut self, x: f32, y: f32) {
		let surface = self.view().surface();
		self.ui.focus(surface);
		self.moved(x, y, PEN);
		let pencil = stencil_ui::Pencil {
			gesture:   stencil_ui::PencilGesture::Squeeze,
			preferred: stencil_ui::PencilAction::ShowContextualPalette,
			hover:     Some(Vec2::new(x, y)),
		};
		self.input(InputEvent::Pencil { pencil, phase: stencil_ui::ScrollPhase::Ended });
		self.settle();
	}

	/// Runs frames until motion lands.
	fn settle(&mut self) {
		for _ in 0..50 {
			self.frame();
		}
	}

	/// The only node matching `selector`.
	fn one(&self, selector: &str) -> NodeId {
		let found = self.ui.query_all(selector).expect("selector parses");
		assert_eq!(found.len(), 1, "one {selector}");
		found[0]
	}

	fn palette_open(&self) -> bool {
		palette::is_open(&self.view().inner)
	}

	/// `node`'s attribute `name` as text.
	fn attr(&self, node: NodeId, name: &str) -> Option<String> {
		self
			.ui
			.attr(node, name)
			.and_then(|v| v.text().map(std::borrow::Cow::into_owned))
	}

	/// A node's center, viewport px.
	fn center(&mut self, node: NodeId) -> DVec2 {
		let r = self.ui.rect(node).raw();
		r.center().as_dvec2()
	}
}

#[test]
fn a_pencil_squeeze_opens_the_palette_around_the_pen() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Draw));
	app.squeeze(500.0, 420.0);
	assert!(app.palette_open());
	let pen = DVec2::new(500.0, 420.0);
	let undo = app.one(".cv-pal-btn[aria-label=\"Undo\"]");
	let more = app.one(".cv-pal-btn[aria-label=\"Options\"]");
	for node in [undo, more] {
		let r = app.center(node).distance(pen);
		assert!((r - 176.0).abs() < 2.0, "buttons ride the band around the pen ({r})");
	}
	let (u, m) = (app.center(undo), app.center(more));
	assert!(u.x < pen.x && m.x > pen.x && u.y < pen.y, "an arc over the pen, Undo at its left");
	let draw = app.one(".cv-pal-tool[aria-label=\"Pen\"]");
	assert!(app.ui.has_class(draw, "on"), "the active instrument is raised");
	assert_eq!(app.attr(draw, "aria-pressed").as_deref(), Some("true"));

	// Near the top edge it turns to hang below the pen, still inside.
	app.key(Key::Escape, Modifiers::default());
	app.settle();
	app.squeeze(500.0, 30.0);
	let undo = app.one(".cv-pal-btn[aria-label=\"Undo\"]");
	let at = app.center(undo);
	assert!(at.y > 30.0 && at.y < 600.0, "below the pen, in view ({at})");
}

#[test]
fn choosing_an_instrument_switches_the_tool_and_the_pen_on_the_canvas_puts_it_away() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Draw));
	app.squeeze(500.0, 420.0);
	let marker = app.one(".cv-pal-tool[aria-label=\"Highlighter\"]");
	app.click(marker);
	assert_eq!(app.view().editor().tool(), Tool::Highlight);
	assert!(app.ui.has_class(marker, "on"));
	assert!(app.palette_open(), "it stays open after choosing, as on iPadOS");

	// A press on the band between two instruments belongs to the palette.
	let a = (-2.0_f64).to_radians();
	let band = DVec2::new(500.0, 420.0) + DVec2::new(a.sin(), -a.cos()) * 176.0;
	let (bx, by) = (band.x as f32, band.y as f32);
	app.down(bx, by, PointerButton::Primary, MOUSE);
	app.up(bx, by, MOUSE);
	assert!(app.palette_open() && app.shapes() == 0, "the band takes its presses");

	let pen = UiPointer { pressure: 0.5, ..PEN };
	app.down(150.0, 480.0, PointerButton::Primary, pen);
	for i in 1..=10 {
		app.moved(150.0 + 10.0 * i as f32, 480.0 + 3.0 * i as f32, pen);
	}
	app.up(250.0, 510.0, pen);
	assert!(!app.palette_open(), "the pen touching the canvas closes it");
	assert_eq!(app.shapes(), 1, "and draws with the chosen highlighter");
}

#[test]
fn picking_a_color_sets_the_active_instruments_style() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Draw));
	app.squeeze(500.0, 420.0);
	let ring = app.one(".cv-pal-color");
	app.click(ring);
	assert_eq!(app.attr(ring, "aria-expanded").as_deref(), Some("true"));
	let red = app.one(".cv-pal-fly .cv-sw[aria-label=\"Red\"]");
	app.click(red);
	assert_eq!(app.view().editor().style().color, Color::Swatch(Swatch::RED));
	assert_eq!(app.attr(red, "aria-checked").as_deref(), Some("true"));

	// The highlighter's color is its own marker.
	let marker = app.one(".cv-pal-tool[aria-label=\"Highlighter\"]");
	app.click(marker);
	let sky = app.one(".cv-pal-fly .cv-sw[aria-label=\"Sky\"]");
	app.click(sky);
	let style = *app.view().editor().style();
	assert_eq!(style.marker, Color::Swatch(Swatch::SKY));
	assert_eq!(style.color, Color::Swatch(Swatch::RED), "the pen keeps its ink");

	// A spectrum pick is a custom color, remembered among the recent ones.
	let field = app.one(".cv-pal-field");
	let fly = app.one(".cv-pal-colors");
	// Past the flyout's entrance (bounding rects include its scale).
	for _ in 0..40 {
		app.frame();
	}
	let before = app.ui.rect(fly).raw();
	app.click(field);
	let picked = app.view().editor().style().marker;
	assert!(matches!(picked, Color::Rgba(_)), "a fixed color ({picked:?})");
	let recent = app.one(".cv-pal-recent");
	assert!(!app.ui.has_class(recent, "empty"), "the recent row shows");
	let after = app.ui.rect(fly).raw();
	assert!((after.h - before.h).abs() < 0.5, "the flyout keeps its size");
	let chips = app
		.ui
		.query_all(".cv-pal-chips .cv-sw")
		.expect("selector parses");
	assert_eq!(chips.len(), 1);
	assert_eq!(app.attr(chips[0], "aria-checked").as_deref(), Some("true"));
}

#[test]
fn tapping_the_active_instrument_toggles_its_options() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Eraser));
	app.squeeze(500.0, 420.0);
	let eraser = app.one(".cv-pal-tool[aria-label=\"Eraser\"]");
	app.click(eraser);
	app.one(".cv-pal-opts");
	assert_eq!(
		app.ui
			.query_all(".cv-pal-opts .cv-tab")
			.expect("parses")
			.len(),
		2,
		"erase modes"
	);
	assert_eq!(app.attr(eraser, "aria-expanded").as_deref(), Some("true"));
	assert_eq!(app.view().editor().tool(), Tool::Eraser);
	// "…" is the same flyout: it closes it.
	let more = app.one(".cv-pal-btn[aria-label=\"Options\"]");
	app.click(more);
	assert!(app.ui.query_all(".cv-pal-opts").expect("parses").is_empty());
	// Tapping again opens it again; another instrument just switches.
	app.click(eraser);
	assert_eq!(app.ui.query_all(".cv-pal-opts").expect("parses").len(), 1);
	let pen = app.one(".cv-pal-tool[aria-label=\"Pen\"]");
	app.click(pen);
	assert_eq!(app.view().editor().tool(), Tool::Draw);
	assert!(app.ui.query_all(".cv-pal-opts").expect("parses").is_empty(), "the eraser's options go");
}

#[test]
fn the_pens_options_choose_its_type() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Draw));
	app.squeeze(500.0, 420.0);
	let pen = app.one(".cv-pal-tool[aria-label=\"Pen\"]");
	app.click(pen);
	let chips = app
		.ui
		.query_all(".cv-pal-opts .cv-pal-brush")
		.expect("parses");
	assert_eq!(chips.len(), 3, "pen, monoline, fountain pen");
	assert_eq!(app.attr(chips[0], "aria-checked").as_deref(), Some("true"), "the pen to start");
	let fountain = app.one(".cv-pal-brush[aria-label=\"Fountain pen\"]");
	app.click(fountain);
	assert_eq!(app.view().editor().style().brush, crate::ink::Brush::Fountain);
	assert_eq!(app.attr(fountain, "aria-checked").as_deref(), Some("true"));
	assert_eq!(app.attr(chips[0], "aria-checked").as_deref(), Some("false"));
	// The highlighter's options have sizes only.
	let marker = app.one(".cv-pal-tool[aria-label=\"Highlighter\"]");
	app.click(marker);
	app.click(marker);
	app.one(".cv-pal-opts");
	assert!(
		app.ui
			.query_all(".cv-pal-brush")
			.expect("parses")
			.is_empty()
	);
}

#[test]
fn a_narrow_views_flyouts_keep_off_the_pen_and_the_chrome() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.resize(390.0);
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Draw));
	let nav = {
		let chrome = app.view().inner.chrome.as_ref().expect("chrome");
		app.ui.parent(chrome.undo).expect("the view pill")
	};
	for (x, y) in [(200.0, 450.0), (200.0, 120.0)] {
		app.squeeze(x, y);
		let more = app.one(".cv-pal-btn[aria-label=\"Options\"]");
		app.click(more);
		let fly = app.one(".cv-pal-opts");
		let (f, n) = (app.ui.rect(fly).raw(), app.ui.rect(nav).raw());
		let near = |px: f32, lo: f32, len: f32| px > lo - 16.0 && px < lo + len + 16.0;
		assert!(!(near(x, f.x, f.w) && near(y, f.y, f.h)), "off the pen at ({x}, {y}): {f:?}");
		let apart = f.x >= n.x + n.w || n.x >= f.x + f.w || f.y >= n.y + n.h || n.y >= f.y + f.h;
		assert!(apart, "off the view pill: {f:?} {n:?}");
		app.key(Key::Escape, Modifiers::default());
		app.key(Key::Escape, Modifiers::default());
		app.settle();
	}
}

#[test]
fn escape_closes_the_flyout_then_the_palette() {
	let mut app = App::new(Snapshot::default(), Options::default());
	app.view()
		.clone()
		.run(&mut app.ui, Command::Tool(Tool::Eraser));
	app.squeeze(500.0, 420.0);
	let more = app.one(".cv-pal-btn[aria-label=\"Options\"]");
	app.click(more);
	let partial = app.one(".cv-pal-fly .cv-tab[aria-label=\"Partial eraser\"]");
	app.click(partial);
	assert_eq!(app.view().editor().style().erase, crate::editor::EraseMode::Partial);
	let none = Modifiers::default();
	app.key(Key::Escape, none);
	assert!(app.ui.query_all(".cv-pal-fly").expect("parses").is_empty(), "one layer: the flyout");
	assert!(app.palette_open());
	app.key(Key::Escape, none);
	assert!(!app.palette_open(), "then the palette");
	assert_eq!(app.view().editor().tool(), Tool::Eraser, "the tool stays");
}

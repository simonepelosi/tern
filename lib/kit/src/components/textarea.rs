//! Multiline native text fields with submit, history, decoration and slots.

use std::{marker::PhantomData, rc::Rc};

use stencil_ui::{
	Document, EventKind, Handle, NodeId, RetainedComponent, Sheet, Tag, TextHighlight, gfx::Rect,
};

use super::field::{Atoms, DraftKey, FIELD_SHEET};

/// What a retained [`TextArea`] bubbles ([`Document::emit`]) after a user
/// edit: the field's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextAreaAction {
	/// The text after an edit.
	Input(String),
}

/// Which Enter chord submits a multiline field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubmitPolicy {
	/// Enter submits; Shift+Enter inserts a newline.
	#[default]
	Enter,
	/// Command or Control+Enter submits; Enter inserts a newline.
	PrimaryEnter,
	/// Enter always edits the text.
	Never,
}

/// Direction in which a history provider should recall a draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDirection {
	/// Recall an older entry.
	Older,
	/// Recall a newer entry or the saved draft.
	Newer,
}

/// Whether a pre-key handler consumed an editor key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyHandled {
	/// Continue with submit, history and native editing.
	Continue,
	/// Stop the field from handling this key.
	Handled,
}

/// Callback invoked for token highlights.
type HighlightCallback = Rc<dyn Fn(&str) -> Vec<TextHighlight>>;

struct AreaState {
	highlight: Option<HighlightCallback>,
}

/// A multiline field with native editing and optional submit and history hooks.
pub struct TextArea<A: 'static = ()> {
	value:       String,
	placeholder: String,
	label:       String,
	min_rows:    usize,
	max_rows:    usize,
	spellcheck:  bool,
	policy:      SubmitPolicy,
	/// The controlled draft's model key (see [`TextArea::key`]).
	key:         DraftKey,
	highlight:   Option<HighlightCallback>,
	_marker:     PhantomData<fn() -> A>,
}

impl<A: 'static> Default for TextArea<A> {
	fn default() -> Self {
		Self {
			value:       String::new(),
			placeholder: String::new(),
			label:       String::new(),
			min_rows:    1,
			max_rows:    8,
			spellcheck:  true,
			policy:      SubmitPolicy::Enter,
			key:         DraftKey::Stable,
			highlight:   None,
			_marker:     PhantomData,
		}
	}
}

impl<A: 'static> TextArea<A> {
	/// Sets the initial text.
	#[must_use]
	pub fn value(mut self, value: impl Into<String>) -> Self {
		self.value = value.into();
		self
	}

	/// Sets the placeholder.
	#[must_use]
	pub fn placeholder(mut self, value: impl Into<String>) -> Self {
		self.placeholder = value.into();
		self
	}

	/// Names the text field for assistive technologies.
	#[must_use]
	pub fn label(mut self, value: impl Into<String>) -> Self {
		self.label = value.into();
		self
	}

	/// Sets the minimum number of visible rows.
	#[must_use]
	pub fn min_rows(mut self, rows: usize) -> Self {
		self.min_rows = rows.max(1);
		self
	}

	/// Fixes the field at `rows` visible rows (`--fld-rows`): it neither
	/// grows nor shrinks with its text, and scrolls past them.
	#[must_use]
	pub fn rows(mut self, rows: usize) -> Self {
		self.min_rows = rows.max(1);
		self.max_rows = self.min_rows;
		self
	}

	/// Sets the maximum number of visible rows before scrolling.
	#[must_use]
	pub fn max_rows(mut self, rows: usize) -> Self {
		self.max_rows = rows.max(1);
		self
	}

	/// Enables or disables spell checking.
	#[must_use]
	pub const fn spellcheck(mut self, enabled: bool) -> Self {
		self.spellcheck = enabled;
		self
	}

	/// Selects the Enter chord that submits.
	#[must_use]
	pub const fn submit_policy(mut self, policy: SubmitPolicy) -> Self {
		self.policy = policy;
		self
	}

	/// Supplies named highlight ranges without making them atomic.
	#[must_use]
	pub fn highlight(mut self, f: impl Fn(&str) -> Vec<TextHighlight> + 'static) -> Self {
		self.highlight = Some(Rc::new(f));
		self
	}

	/// Names the controlled draft (`FieldIdentity`): a changed key starts a
	/// fresh draft, an equal key only replaces the value (focus and undo kept).
	#[must_use]
	pub fn key(mut self, key: impl Into<DraftKey>) -> Self {
		self.key = key.into();
		self
	}
}

/// Mounted textarea and its in-frame adornment slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextAreaHandle {
	/// Field frame.
	pub root:    NodeId,
	/// Native textarea.
	pub input:   NodeId,
	/// Row above the editor, for attachment chips.
	pub leading: NodeId,
	/// Leading adornments beside the editor.
	pub prefix:  NodeId,
	/// Trailing adornments beside the editor.
	pub suffix:  NodeId,
	/// Bottom bar for controls.
	pub bottom:  NodeId,
}
impl Handle for TextAreaHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}
impl TextAreaHandle {
	/// Returns the current value.
	pub fn value(self, doc: &Document) -> String {
		doc.input_value(self.input).to_owned()
	}

	/// Replaces the value without invoking callbacks.
	pub fn set_value(self, doc: &mut Document, value: &str) {
		doc.set_input_value(self.input, value);
		let Some(state) = doc.state::<AreaState>(self.root) else {
			return;
		};
		if let Some(f) = state.highlight.clone() {
			Atoms::decorate(doc, self.input, f(value));
		}
	}

	/// Gives the field keyboard focus.
	pub fn focus(self, doc: &mut Document) {
		doc.focus(self.input);
	}

	/// Returns the laid-out caret rectangle in viewport coordinates, if
	/// available.
	pub fn caret_rect(self, doc: &Document) -> Option<Rect> {
		let caret = doc.node(self.input).input().caret();
		doc.field_lines(self.input).into_iter().find_map(|line| {
			line
				.stops
				.iter()
				.find(|(at, _)| *at == caret)
				.map(|(_, x)| Rect::new(*x, line.rect.y, 1.0, line.rect.h))
		})
	}
}

impl<A: 'static> TextArea<A> {
	/// The textarea's canonical Document mount: the frame, its native
	/// textarea and adornment slots, valued, sized and decorated, emitting
	/// [`TextAreaAction::Input`] on every edit. One renderer
	/// serves the mount-only and retained paths.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> TextAreaHandle {
		let root = ui.create(Tag::Div);
		ui.add_class(root, "fld");
		ui.add_class(root, "fld-area");
		let leading = ui.create(Tag::Div);
		ui.add_class(leading, "fld-area-leading");
		ui.set_attr(leading, "part", "leading");
		ui.append(root, leading);
		let row = ui.create(Tag::Div);
		ui.add_class(row, "fld-area-row");
		ui.append(root, row);
		let prefix = ui.create(Tag::Div);
		ui.add_class(prefix, "fld-area-prefix");
		ui.set_attr(prefix, "part", "prefix");
		ui.append(row, prefix);
		let input = ui.create(Tag::Textarea);
		ui.add_class(input, "fld-in");
		ui.add_class(input, "fld-area-input");
		ui.set_attr(input, "part", "input");
		self.sync_metadata(ui, input);
		ui.set_attr(input, "autocomplete", "off");
		ui.append(row, input);
		let suffix = ui.create(Tag::Div);
		ui.add_class(suffix, "fld-area-suffix");
		ui.set_attr(suffix, "part", "suffix");
		ui.append(row, suffix);
		let bottom = ui.create(Tag::Div);
		ui.add_class(bottom, "fld-area-bottom");
		ui.set_attr(bottom, "part", "bottom");
		ui.append(root, bottom);
		ui.append(parent, root);
		ui.sync_input_value(input, self.key.identity(), &self.value);
		let handle = TextAreaHandle { root, input, leading, prefix, suffix, bottom };
		if let Some(f) = &self.highlight {
			Atoms::decorate(ui, input, f(&self.value));
		}
		ui.set_state(root, AreaState { highlight: self.highlight });
		handle
	}

	fn sync_metadata(&self, ui: &mut Document, input: NodeId) {
		ui.patch_attr(input, "placeholder", &self.placeholder);
		ui.patch_attr(input, "aria-label", (!self.label.is_empty()).then_some(&self.label));
		ui.patch_attr(input, "spellcheck", if self.spellcheck { "true" } else { "false" });
		let min = self.min_rows;
		let max = self.max_rows.max(min);
		// The field sizes to its text between the two (`field-sizing: content`,
		// controls.css); equal ones fix it (`--fld-rows`, a caller's CSS knob).
		if min == max {
			ui.style(input)
				.clear_var("--fld-min-rows")
				.clear_var("--fld-max-rows")
				.var("--fld-rows", min);
		} else {
			ui.style(input)
				.clear_var("--fld-rows")
				.var("--fld-min-rows", min)
				.var("--fld-max-rows", max);
		}
	}
}

/// Persistent state of a retained [`TextArea`].
pub struct TextAreaState {
	handle:  TextAreaHandle,
	value:   String,
	key:     DraftKey,
	applied: Option<(DraftKey, String)>,
}
impl TextAreaState {
	/// The mounted field's handle: its nodes and in-frame slots.
	pub fn area(&self) -> TextAreaHandle {
		self.handle
	}
}

impl<A: 'static> RetainedComponent for TextArea<A> {
	type Action = TextAreaAction;
	type Props<'a> = Self;
	type State = TextAreaState;

	// The field family's shared `:host`/`::part()` sheet (registered once).
	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("field", &FIELD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, TextAreaState) {
		let value = props.value.clone();
		let key = props.key.clone();
		let handle = props.render(doc, parent);
		let (input, root) = (handle.input, handle.root);
		doc.on_event(input, EventKind::Input, move |doc, _| {
			let highlight = doc
				.state::<AreaState>(root)
				.and_then(|state| state.highlight.clone());
			let value = doc.input_value(input).to_owned();
			if let Some(f) = highlight {
				Atoms::decorate(doc, input, f(&value));
			}
			doc.emit(root, TextAreaAction::Input(value));
		});
		let applied = Some((key.clone(), value.clone()));
		(handle.root, TextAreaState { handle, value, key, applied })
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut TextAreaState, props: Self) {
		let input = state.handle.input;
		props.sync_metadata(doc, input);
		let area = doc.state_mut::<AreaState>(root).expect("mounted textarea");
		let previous = std::mem::replace(&mut area.highlight, props.highlight);
		match (&previous, &area.highlight) {
			(Some(_), None) => Atoms::decorate(doc, input, Vec::new()),
			(Some(old), Some(new)) if Rc::ptr_eq(old, new) => {},
			(_, Some(f)) if state.value == props.value && state.key == props.key => {
				let f = Rc::clone(f);
				let ranges = f(doc.input_value(input));
				Atoms::decorate(doc, input, ranges);
			},
			_ => {},
		}
		state.value = props.value;
		state.key = props.key;
	}

	fn render(doc: &mut Document, _root: NodeId, state: &mut TextAreaState) {
		let model = (state.key.clone(), state.value.clone());
		if state.applied.as_ref() == Some(&model) {
			return;
		}
		let input = state.handle.input;
		doc.sync_input_value(input, state.key.identity(), &state.value);
		state.applied = Some(model);
		let highlight = doc
			.state::<AreaState>(state.handle.root)
			.and_then(|state| state.highlight.clone());
		if let Some(f) = highlight {
			let value = doc.input_value(input).to_owned();
			Atoms::decorate(doc, input, f(&value));
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::Document;

	use super::TextArea;

	#[test]
	fn retained_textarea_syncs_a_controlled_draft() {
		let mut doc = Document::new();
		let body = doc.body();
		let root = doc.mount_component::<TextArea>(body, TextArea::default().value("first"));
		let input = doc
			.update_component::<TextArea, _>(root, |_, state| state.handle.input)
			.expect("a just-mounted textarea has state");
		assert_eq!(doc.input_value(input), "first");

		// A live edit the model has not seen survives a same-value re-render.
		doc.set_input_value(input, "typed");
		doc.patch_component::<TextArea>(root, TextArea::default().value("first"));
		assert_eq!(doc.input_value(input), "typed", "an echoed model does not disturb the edit");

		// An external model write replaces the value; a new key starts a draft.
		doc.patch_component::<TextArea>(root, TextArea::default().value("second"));
		assert_eq!(doc.input_value(input), "second");
		doc.patch_component::<TextArea>(root, TextArea::default().value("third").key("draft"));
		assert_eq!(doc.input_value(input), "third");
	}
}

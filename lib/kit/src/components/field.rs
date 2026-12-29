//! Text inputs in one style (`.fld`).
//!
//! [`TextField`] (plain or mono, invalid
//! state, optional clear button), [`NumberField`] (integers with a stepper
//! and ↑↓) and [`SearchField`] (a filter: search icon, clear button, Esc
//! clears).
//!
//! DOM: `<div class="fld [mono] [sm] [bad] [dis]">[icon]<input
//! class="fld-in">[extras]</div>`; the wrapper draws the well, its hairline
//! and the focus ring (`:focus-within`), so icons and buttons sit inside the
//! field.
//!
//! [`Atoms`] makes runs of any text field's value edit as one unit (a chat
//! field's attachment tokens).

use std::{any::Any, borrow::Cow, marker::PhantomData, ops::Range};

use stencil_icons::{AnyIcon, IconSet};
use stencil_ui::{
	Document, EventKind, FieldBehavior, Handle, Key, NodeId, RetainedComponent, Sheet, Tag,
	TextHighlight, css::HighlightName, input::FieldIdentity, sheet, ui,
};

use crate::{Glyphs, Kbd};

/// What every field shares: the wrapper and its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldHandle {
	/// The `.fld` wrapper.
	pub root:  NodeId,
	/// The `<input>`.
	pub input: NodeId,
	/// The clear button (`.fld-x`), when the field has one.
	pub clear: Option<NodeId>,
}

impl Handle for FieldHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl FieldHandle {
	/// The text in the field.
	pub fn value(self, ui: &Document) -> String {
		ui.input_value(self.input).to_owned()
	}

	/// Replaces the text (no input callback runs).
	pub fn set_value(self, ui: &mut Document, value: &str) {
		ui.set_input_value(self.input, value);
		self.sync_chrome(ui);
	}

	/// Reflects a model into a retained field without interrupting an unchanged
	/// edit.
	pub fn sync_value<'a>(self, ui: &mut Document, key: impl Into<FieldIdentity<'a>>, value: &str) {
		ui.sync_input_value(self.input, key, value);
		self.sync_chrome(ui);
	}

	fn sync_chrome(self, ui: &mut Document) {
		self.sync_clear(ui);
		if ui.has_class(self.root, "search") {
			let has_text = !ui.input_value(self.input).is_empty();
			ui.toggle_class(self.root, "has-text", has_text);
		}
	}

	/// Updates a search field's shortcut hint without replacing its input.
	/// An empty label removes the hint when the action is unbound.
	pub fn set_keys(self, ui: &mut Document, keys: impl Into<String>) {
		let Some(&SearchSlots { icon, .. }) = ui.state(self.root) else {
			return;
		};
		let keys = keys.into();
		let mut hint = None;
		// The patch borrows the leading nodes and owns only the optional
		// keycap. The live status and clear button stay after these slots.
		ui!(patch ui, self.root =>
			<div>
				{icon}
				{self.input}
				if !keys.is_empty() {
					<Kbd ref={&mut hint} class="fld-kbd" key={keys} aria-hidden="true"/>
				}
			</div>
		);
		if let Some(hint) = hint {
			ui.patch_attr(hint, "part", "kbd");
		}
	}

	/// Updates the optional live search status, if the field has one.
	pub fn set_status(self, ui: &mut Document, status: &str) {
		if let Some(node) = ui
			.state::<SearchSlots>(self.root)
			.and_then(|slots| slots.status)
		{
			ui.set_text(node, status);
		}
	}

	/// Marks the value invalid (`.bad`: a `--bad` ring, `aria-invalid`).
	pub fn set_invalid(self, ui: &mut Document, invalid: bool) {
		ui.toggle_class(self.root, "bad", invalid);
		if invalid {
			ui.set_attr(self.input, "aria-invalid", "true");
		} else {
			ui.remove_attr(self.input, "aria-invalid");
		}
	}

	/// Enables or disables the field (dimmed, not focusable).
	pub fn set_disabled(self, ui: &mut Document, disabled: bool) {
		ui.toggle_class(self.root, "dis", disabled);
		for node in [Some(self.input), self.clear].into_iter().flatten() {
			if disabled {
				ui.set_attr(node, "disabled", true);
			} else {
				ui.remove_attr(node, "disabled");
			}
		}
		for b in ui.children(self.root).to_vec() {
			if ui.has_class(b, "fld-step") {
				for s in ui.children(b).to_vec() {
					if disabled {
						ui.set_attr(s, "disabled", true);
					} else {
						ui.remove_attr(s, "disabled");
					}
				}
			}
		}
	}

	/// Focuses the input and selects its text.
	pub fn focus(self, ui: &mut Document) {
		ui.focus(self.input);
		let len = ui.input_value(self.input).len();
		ui.select_input_range(self.input, 0, len);
	}

	/// Shows the clear button only while there is text to clear.
	fn sync_clear(self, ui: &mut Document) {
		if let Some(clear) = self.clear {
			if ui.input_value(self.input).is_empty() {
				ui.set_attr(clear, "hidden", true);
			} else {
				ui.remove_attr(clear, "hidden");
			}
		}
	}
}

/// The field family's component sheet (`:host`/`::part`): the leading icon
/// and the typed comment/keycap/unit/stepper sub-parts, registered once per
/// document by the retained [`TextField`], [`SearchField`], [`NumberField`]
/// and [`TextArea`](crate::TextArea) hosts that share `.fld`. The shared well,
/// hairline and placeholder visuals stay in `controls.css`, used by every
/// caller of the class.
pub const FIELD_SHEET: Sheet = sheet!("kit-field.css", "../../styles/field.css");

/// An owned model key for a controlled field's draft
/// ([`Document::sync_input_value`]'s [`FieldIdentity`] without the borrow).
/// A changed key starts a fresh draft; an equal key only replaces the value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DraftKey {
	/// The node itself identifies the field.
	#[default]
	Stable,
	/// One of a model's numbered drafts.
	Number(u64),
	/// A named draft.
	Text(String),
}

impl DraftKey {
	/// The borrowed identity [`Document::sync_input_value`] takes.
	pub(crate) fn identity(&self) -> FieldIdentity<'_> {
		match self {
			Self::Stable => FieldIdentity::Stable,
			Self::Number(id) => FieldIdentity::Number(*id),
			Self::Text(id) => FieldIdentity::Text(Cow::Borrowed(id.as_str())),
		}
	}
}

impl From<u64> for DraftKey {
	fn from(id: u64) -> Self {
		Self::Number(id)
	}
}

impl From<&str> for DraftKey {
	fn from(id: &str) -> Self {
		Self::Text(id.to_owned())
	}
}

impl From<String> for DraftKey {
	fn from(id: String) -> Self {
		Self::Text(id)
	}
}

/// What a retained text field bubbles ([`Document::emit`]) when it changes:
/// an edit, a ⏎ submit, or Esc on an already-empty field. An app receives
/// them through [`Document::on_action`] (or a mutable handler) at the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldAction {
	/// The text after every edit (and a clear).
	Input(String),
	/// The text on ⏎.
	Submit(String),
	/// Esc on an already-empty field (a find bar closes).
	Escape,
}

/// What a retained [`NumberField`] bubbles for each new valid value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumberAction {
	/// A stepped or typed integer value.
	Int(i64),
	/// A stepped or typed floating-point value.
	Float(f64),
}

/// The options every field takes.
#[derive(Clone, Debug, Default)]
struct Look {
	/// Key ownership must be known before any deferred action receiver runs.
	keys:        FieldKeys,
	/// Initial text.
	value:       String,
	/// Placeholder.
	placeholder: String,
	/// Accessible name (fields in form rows are named by their label).
	label:       Option<String>,
	/// Mono text, for code (SQL, expressions).
	mono:        bool,
	/// Compact (26px) for toolbars and grid filter rows.
	sm:          bool,
	/// Starts invalid.
	invalid:     bool,
	/// Starts disabled.
	disabled:    bool,
	/// Spell checking (off unless the text is prose).
	spellcheck:  bool,
	/// The controlled draft's model key: a changed key starts a fresh draft,
	/// an equal key only replaces the value (focus, IME and undo kept).
	key:         DraftKey,
}

#[derive(Clone, Copy, Debug, Default)]
struct FieldKeys {
	submit:      bool,
	clear:       bool,
	claim_empty: bool,
}

impl Look {
	fn sync(&self, doc: &mut Document, root: NodeId, input: NodeId) {
		doc.toggle_class(root, "mono", self.mono);
		doc.toggle_class(root, "sm", self.sm);
		doc.patch_attr(input, "spellcheck", if self.spellcheck { "true" } else { "false" });
		doc.patch_attr(
			input,
			"placeholder",
			(!self.placeholder.is_empty()).then_some(&self.placeholder),
		);
		doc.patch_attr(input, "aria-label", self.label.as_deref());
	}
}

/// Mounts the `.fld` wrapper (with `icon` first) and its input.
fn mount_field(
	ui: &mut Document,
	parent: NodeId,
	look: &Look,
	icon: Option<AnyIcon>,
	class: &str,
) -> (NodeId, NodeId, Option<NodeId>) {
	let root = ui.create(Tag::Div);
	ui.add_class(root, "fld");
	for c in class.split_whitespace() {
		ui.add_class(root, c);
	}
	let icon = icon.map(|icon| {
		let svg = super::decorative_icon(ui, icon, root);
		ui.set_attr(svg, "part", "icon");
		svg
	});
	let input = ui.create(Tag::Input);
	ui.add_class(input, "fld-in");
	ui.set_attr(input, "part", "input");
	ui.set_attr(input, "autocomplete", "off");
	look.sync(ui, root, input);
	ui.append(root, input);
	ui.append(parent, root);
	ui.sync_input_value(input, look.key.identity(), &look.value);
	ui.set_attr(root, "data-field", true);
	(root, input, icon)
}

/// Adds the `.fld-x` clear button to `root`.
fn mount_clear(ui: &mut Document, root: NodeId) -> NodeId {
	let clear = ui.create(Tag::Button);
	ui.add_class(clear, "fld-x");
	ui.set_attr(clear, "part", "clear");
	ui.set_attr(clear, "data-preserve-focus", true);
	let label = stencil_i18n::tr!("field.clear");
	ui.set_attr(clear, "title", label.clone());
	ui.set_attr(clear, "aria-label", label);
	ui.set_attr(clear, "tabindex", "-1");
	super::decorative_glyph(ui, |g| g.close, clear);
	ui.append(root, clear);
	clear
}

/// Defines the shared builder setters of a field type.
macro_rules! look_setters {
	() => {
		/// Prevent Enter's default action when this field handles submission.
		/// An edit-only listener leaves Enter available to the surrounding form.
		#[must_use]
		pub const fn claim_submit(mut self, enabled: bool) -> Self {
			self.look.keys.submit = enabled;
			self
		}

		/// Sets the initial text.
		#[must_use]
		pub fn value(mut self, value: impl Into<String>) -> Self {
			self.look.value = value.into();
			self
		}

		/// Sets the placeholder.
		#[must_use]
		pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
			self.look.placeholder = placeholder.into();
			self
		}

		/// Names the input (`aria-label`) when no form label does.
		#[must_use]
		pub fn label(mut self, label: impl Into<String>) -> Self {
			self.look.label = Some(label.into());
			self
		}

		/// Mono text, for code (SQL, expressions).
		#[must_use]
		pub const fn mono(mut self, mono: bool) -> Self {
			self.look.mono = mono;
			self
		}

		/// Compact (26px) variant for toolbars and filter rows.
		#[must_use]
		pub const fn sm(mut self, sm: bool) -> Self {
			self.look.sm = sm;
			self
		}

		/// Starts marked invalid.
		#[must_use]
		pub const fn invalid(mut self, invalid: bool) -> Self {
			self.look.invalid = invalid;
			self
		}

		/// Starts disabled.
		#[must_use]
		pub const fn disabled(mut self, disabled: bool) -> Self {
			self.look.disabled = disabled;
			self
		}

		/// Names the controlled draft (`FieldIdentity`): a changed key starts
		/// a fresh draft, an equal key only replaces the value.
		#[must_use]
		pub fn key(mut self, key: impl Into<DraftKey>) -> Self {
			self.look.key = key.into();
			self
		}
	};
}

/// A single-line text field.
pub struct TextField<A: 'static = ()> {
	/// Shared options.
	look:      Look,
	/// Leading icon.
	icon:      Option<AnyIcon>,
	/// Whether a clear button shows while there is text.
	clearable: bool,
	_marker:   PhantomData<fn() -> A>,
}

impl<A: 'static> Default for TextField<A> {
	fn default() -> Self {
		Self { look: Look::default(), icon: None, clearable: false, _marker: PhantomData }
	}
}

impl<A: 'static> TextField<A> {
	look_setters!();

	/// Spell-checks the text (prose fields; off by default).
	#[must_use]
	pub const fn spellcheck(mut self, on: bool) -> Self {
		self.look.spellcheck = on;
		self
	}

	/// Shows `icon` (of any set) before the text.
	#[must_use]
	pub fn icon(mut self, icon: impl IconSet) -> Self {
		self.icon = Some(icon.any());
		self
	}

	/// Shows a clear button while there is text.
	#[must_use]
	pub const fn clearable(mut self, clearable: bool) -> Self {
		self.clearable = clearable;
		self
	}
}

impl<A: 'static> TextField<A> {
	/// The field's canonical Document mount: its well, input and clear
	/// button, valued and styled, bubbling the typed [`FieldAction`]s an
	/// edit, a clear, ⏎ or Esc produces (Esc off). A markup host registers
	/// [`Document::on_action`], and a bare document host simply drops them.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> FieldHandle {
		let (root, input, _) = mount_field(ui, parent, &self.look, self.icon, "");
		let clear = self.clearable.then(|| mount_clear(ui, root));
		let handle = FieldHandle { root, input, clear };
		let keys = self.look.keys;
		wire_field(ui, handle, move |doc| {
			doc.component_state::<Self>(root)
				.map_or(keys, |state| state.look.keys)
		});
		handle.sync_clear(ui);
		handle.set_invalid(ui, self.look.invalid);
		handle.set_disabled(ui, self.look.disabled);
		handle
	}
}

/// Persistent state of a retained [`TextField`]: its inputs and the model
/// last pushed into the input, so a re-render replaces the value only when
/// the model (or its key) changes and never disturbs a live edit.
pub struct TextFieldState {
	look:    Look,
	handle:  FieldHandle,
	applied: Option<(DraftKey, String)>,
}

impl TextFieldState {
	/// The mounted field's handle (wrapper, input and clear button), read from
	/// a live component root ([`Document::component_state`]).
	pub fn field(&self) -> FieldHandle {
		self.handle
	}
}

impl<A: 'static> RetainedComponent for TextField<A> {
	type Action = FieldAction;
	type Props<'a> = Self;
	type State = TextFieldState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("field", &FIELD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, TextFieldState) {
		let look = props.look.clone();
		let handle = props.render(doc, parent);
		let state =
			TextFieldState { applied: Some((look.key.clone(), look.value.clone())), look, handle };
		(handle.root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut TextFieldState, props: Self) {
		props.look.sync(doc, root, state.handle.input);
		state.look = props.look;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut TextFieldState) {
		let handle = state.handle;
		let model = (state.look.key.clone(), state.look.value.clone());
		if state.applied.as_ref() != Some(&model) {
			handle.sync_value(doc, state.look.key.identity(), &state.look.value);
			state.applied = Some(model);
		}
		handle.set_invalid(doc, state.look.invalid);
		handle.set_disabled(doc, state.look.disabled);
		let has_text = !doc.input_value(handle.input).is_empty();
		if doc.has_class(root, "search") {
			doc.toggle_class(root, "has-text", has_text);
		}
	}
}

/// Wires a mounted field's own Document behavior: the clear button and
/// has-text chrome, and the typed [`FieldAction`]s an edit, a clear, ⏎ or Esc
/// bubbles. Application effects stay with the caller ([`Document::on_action`]).
/// `clear_on_escape` reads the current policy when Esc arrives.
fn wire_field(
	ui: &mut Document,
	handle: FieldHandle,
	key_policy: impl Fn(&Document) -> FieldKeys + 'static,
) {
	let FieldHandle { root, input, .. } = handle;
	ui.on_event(input, EventKind::Input, move |doc, _| {
		handle.sync_chrome(doc);
		let value = doc.input_value(input).to_owned();
		doc.emit(root, FieldAction::Input(value));
	});
	ui.on_event(input, EventKind::KeyDown, move |doc, ev| {
		if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
			return;
		}
		match ev.key {
			Some(Key::Enter) => {
				let submit = key_policy(doc).submit;
				let value = doc.input_value(input).to_owned();
				if doc.emit(root, FieldAction::Submit(value)) && submit {
					ev.prevent();
				}
			},
			Some(Key::Escape) => {
				let keys = key_policy(doc);
				if !keys.clear {
					return;
				}
				if doc.input_value(input).is_empty() {
					if !keys.claim_empty || !doc.emit(root, FieldAction::Escape) {
						return;
					}
				} else {
					handle.set_value(doc, "");
					doc.emit(root, FieldAction::Input(String::new()));
				}
				ev.prevent();
				ev.stop();
			},
			_ => {},
		}
	});
	if let Some(clear) = handle.clear {
		ui.on_event(clear, EventKind::Click, move |doc, ev| {
			ev.stop();
			handle.set_value(doc, "");
			doc.focus(input);
			doc.emit(root, FieldAction::Input(String::new()));
		});
	}
}

/// Search-only slots shared by direct mounts and retained components.
struct SearchSlots {
	icon:   Option<NodeId>,
	status: Option<NodeId>,
}

/// A filter field: search icon, placeholder, clear button while there is
/// text; Esc clears it. An empty field leaves Esc to its host by default.
pub struct SearchField<A: 'static = ()> {
	/// Shared options.
	look:    Look,
	/// Keycap hint shown at the end while empty (`⌘F`).
	keys:    Option<String>,
	/// Optional live count or status.
	status:  Option<String>,
	_marker: PhantomData<fn() -> A>,
}

impl<A: 'static> Default for SearchField<A> {
	fn default() -> Self {
		Self {
			look:    Look {
				placeholder: stencil_i18n::tr!("field.filter").into(),
				keys: FieldKeys { clear: true, ..FieldKeys::default() },
				..Look::default()
			},
			keys:    None,
			status:  None,
			_marker: PhantomData,
		}
	}
}

impl<A: 'static> SearchField<A> {
	look_setters!();

	/// Adds a live status slot, such as “3 of 12”; update with `set_status`.
	#[must_use]
	pub fn status(mut self, status: impl Into<String>) -> Self {
		self.status = Some(status.into());
		self
	}

	/// Shows `keys` as a keycap while the field is empty and unfocused.
	#[must_use]
	pub fn keys(mut self, keys: impl Into<String>) -> Self {
		self.keys = Some(keys.into());
		self
	}

	/// Claim Escape even when empty, sending [`FieldAction::Escape`] to
	/// the host. An input-only listener must not block a surrounding dialog.
	#[must_use]
	pub const fn claim_empty_escape(mut self, enabled: bool) -> Self {
		self.look.keys.claim_empty = enabled;
		self
	}

	/// When enabled, leaves Escape to the surrounding control instead of
	/// clearing the field.
	#[must_use]
	pub const fn host_escape(mut self, enabled: bool) -> Self {
		self.look.keys.clear = !enabled;
		self
	}
}

impl<A: 'static> SearchField<A> {
	/// The field's canonical Document mount: search icon, optional keycap and
	/// status slot, a clear button and Esc handling, wired to the typed
	/// [`FieldAction`]s with no application effects.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> FieldHandle {
		let search = Glyphs::of(ui).search;
		let (root, input, icon) = mount_field(ui, parent, &self.look, Some(search), "search");
		ui.set_attr(input, "type", "search");
		let status = self.status.as_deref().map(|status| {
			let slot = ui.create(Tag::Span);
			ui.add_class(slot, "fld-status");
			ui.set_attr(slot, "part", "status");
			ui.set_attr(slot, "aria-live", "polite");
			ui.append_text(slot, status);
			ui.append(root, slot);
			slot
		});
		ui.set_state(root, SearchSlots { icon, status });
		let clear = Some(mount_clear(ui, root));
		let handle = FieldHandle { root, input, clear };
		if let Some(keys) = self.keys {
			handle.set_keys(ui, keys);
		}
		let keys = self.look.keys;
		wire_field(ui, handle, move |doc| {
			doc.component_state::<Self>(root)
				.map_or(keys, |state| state.look.keys)
		});
		handle.sync_clear(ui);
		ui.toggle_class(root, "has-text", !self.look.value.is_empty());
		handle.set_invalid(ui, self.look.invalid);
		handle.set_disabled(ui, self.look.disabled);
		handle
	}
}

/// Persistent state of a retained [`SearchField`].
pub struct SearchFieldState {
	look:    Look,
	handle:  FieldHandle,
	applied: Option<(DraftKey, String)>,
}

impl SearchFieldState {
	/// The mounted field's handle (wrapper, input and clear button), read from
	/// a live component root ([`Document::component_state`]).
	pub fn field(&self) -> FieldHandle {
		self.handle
	}
}

impl<A: 'static> RetainedComponent for SearchField<A> {
	type Action = FieldAction;
	type Props<'a> = Self;
	type State = SearchFieldState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("field", &FIELD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, SearchFieldState) {
		let look = props.look.clone();
		let handle = props.render(doc, parent);
		let state =
			SearchFieldState { applied: Some((look.key.clone(), look.value.clone())), look, handle };
		(handle.root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut SearchFieldState, props: Self) {
		props.look.sync(doc, root, state.handle.input);
		state.handle.set_keys(doc, props.keys.unwrap_or_default());
		state.look = props.look;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut SearchFieldState) {
		let handle = state.handle;
		let model = (state.look.key.clone(), state.look.value.clone());
		if state.applied.as_ref() != Some(&model) {
			handle.sync_value(doc, state.look.key.identity(), &state.look.value);
			state.applied = Some(model);
		}
		handle.set_invalid(doc, state.look.invalid);
		handle.set_disabled(doc, state.look.disabled);
		doc.toggle_class(root, "has-text", !doc.input_value(handle.input).is_empty());
	}
}

/// Integer bounds and step of a [`NumberField`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumberRange {
	/// Smallest value.
	pub min:  i64,
	/// Largest value.
	pub max:  i64,
	/// What ↑↓ and the stepper add (⇧ multiplies it by ten).
	pub step: i64,
}

impl Default for NumberRange {
	fn default() -> Self {
		Self { min: i64::MIN, max: i64::MAX, step: 1 }
	}
}

impl NumberRange {
	/// The value `text` holds, if it is an integer within the bounds
	/// (surrounding spaces and `_`/`,` digit separators allowed).
	pub fn parse(self, text: &str) -> Option<i64> {
		let clean: String = text
			.trim()
			.chars()
			.filter(|c| !matches!(c, '_' | ','))
			.collect();
		clean
			.parse::<i64>()
			.ok()
			.filter(|v| (self.min..=self.max).contains(v))
	}

	/// `value` moved `times` steps (negative: down), saturating at the
	/// bounds.
	pub fn nudge(self, value: i64, times: i64) -> i64 {
		value
			.saturating_add(self.step.saturating_mul(times))
			.clamp(self.min, self.max)
	}
}

/// Floating-point bounds, step and display precision for a number field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatRange {
	/// Smallest accepted value.
	pub min:       f64,
	/// Largest accepted value.
	pub max:       f64,
	/// Increment for one step.
	pub step:      f64,
	/// Digits displayed after the decimal point.
	pub precision: usize,
}

impl FloatRange {
	/// Parses a finite value within the configured bounds.
	pub fn parse(self, text: &str) -> Option<f64> {
		text
			.trim()
			.parse::<f64>()
			.ok()
			.filter(|value| value.is_finite() && *value >= self.min && *value <= self.max)
	}
}

/// Integer mode for a number field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntegerNumber;

/// Floating-point mode for a number field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatNumber;

/// A numeric field with a stepper; integer mode is the default, and
/// [`NumberField::float`] constructs the separate floating-point mode.
/// ↑↓ step (⇧ ten steps); invalid or out-of-range text reports nothing.
pub struct NumberField<A: 'static = (), M = IntegerNumber> {
	/// Shared options (value is the formatted initial number).
	look:    Look,
	/// Bounds and step.
	range:   NumberRange,
	/// Unit shown after the number (`ms`, `KiB`).
	unit:    Option<String>,
	/// Optional floating-point mode.
	float:   Option<FloatRange>,
	/// Whether edits report immediately rather than only steps.
	live:    bool,
	/// Whether the stepper buttons are visible.
	stepper: bool,
	mode:    PhantomData<(fn() -> A, M)>,
}

impl<A: 'static> Default for NumberField<A> {
	fn default() -> Self {
		Self {
			look:    Look { value: "0".into(), ..Look::default() },
			range:   NumberRange::default(),
			unit:    None,
			float:   None,
			live:    true,
			stepper: true,
			mode:    PhantomData,
		}
	}
}

impl<A: 'static> NumberField<A> {
	/// Creates a floating-point field with bounds, step and precision.
	#[must_use]
	pub fn float(value: f64, range: FloatRange) -> NumberField<A, FloatNumber> {
		NumberField {
			look:    Look {
				value: format!("{value:.precision$}", precision = range.precision),
				..Look::default()
			},
			range:   NumberRange::default(),
			unit:    None,
			float:   Some(range),
			live:    true,
			stepper: true,
			mode:    PhantomData,
		}
	}

	/// Sets the initial value.
	#[must_use]
	pub fn number(mut self, value: i64) -> Self {
		self.look.value = value.to_string();
		self
	}

	/// Sets the bounds and step for an integer field.
	#[must_use]
	pub const fn range(mut self, range: NumberRange) -> Self {
		self.range = range;
		self
	}
}

impl<A: 'static, M: 'static> NumberField<A, M> {
	/// Enables callbacks for typed edits; stepping always reports its new value.
	#[must_use]
	pub const fn live(mut self, live: bool) -> Self {
		self.live = live;
		self
	}

	/// Shows or hides the stepper buttons; arrow keys remain available.
	#[must_use]
	pub const fn stepper(mut self, stepper: bool) -> Self {
		self.stepper = stepper;
		self
	}

	/// Starts empty (a value not set yet), showing the placeholder.
	#[must_use]
	pub fn empty(mut self) -> Self {
		self.look.value.clear();
		self
	}

	/// Sets the placeholder.
	#[must_use]
	pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
		self.look.placeholder = placeholder.into();
		self
	}

	/// Names the input (`aria-label`) when no form label does.
	#[must_use]
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.look.label = Some(label.into());
		self
	}

	/// Compact (26px) variant.
	#[must_use]
	pub const fn sm(mut self, sm: bool) -> Self {
		self.look.sm = sm;
		self
	}

	/// Starts disabled.
	#[must_use]
	pub const fn disabled(mut self, disabled: bool) -> Self {
		self.look.disabled = disabled;
		self
	}

	/// Sets the unit shown after the number.
	#[must_use]
	pub fn unit(mut self, unit: impl Into<String>) -> Self {
		self.unit = Some(unit.into());
		self
	}

	/// Names the controlled draft (`FieldIdentity`): a changed key starts a
	/// fresh draft, an equal key only replaces the value.
	#[must_use]
	pub fn key(mut self, key: impl Into<DraftKey>) -> Self {
		self.look.key = key.into();
		self
	}

	/// The field's canonical Document mount: input, unit, stepper and ↑↓
	/// behavior, wired to the typed [`NumberAction`]s with no application
	/// effects.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> NumberHandle<M> {
		let (root, input, _) = mount_field(ui, parent, &self.look, None, "num");
		ui.set_attr(
			input,
			"inputmode",
			if self.float.is_some() {
				"decimal"
			} else {
				"numeric"
			},
		);
		ui.set_state(root, NumberConfig { range: self.range, float: self.float, live: self.live });
		if let Some(unit) = &self.unit {
			let u = ui.create(Tag::Span);
			ui.add_class(u, "fld-unit");
			ui.set_attr(u, "part", "unit");
			ui.append_text(u, unit);
			ui.append(root, u);
		}
		let field = FieldHandle { root, input, clear: None };
		let handle = NumberHandle { field, range: self.range, mode: PhantomData };
		let steps = ui.create(Tag::Span);
		ui.add_class(steps, "fld-step");
		ui.set_attr(steps, "part", "stepper");
		ui.set_attr(steps, "data-preserve-focus", true);
		ui.append(root, steps);
		if !self.stepper {
			ui.set_attr(steps, "hidden", true);
		}
		let glyphs = Glyphs::of(ui);
		for (icon, label, dir) in [
			(glyphs.chev_up, stencil_i18n::tr!("field.increase"), 1),
			(glyphs.chev, stencil_i18n::tr!("field.decrease"), -1),
		] {
			let b = ui.create(Tag::Button);
			ui.set_attr(b, "aria-label", label);
			ui.set_attr(b, "tabindex", "-1");
			super::decorative_icon(ui, icon, b);
			ui.append(steps, b);
			ui.on_event(b, EventKind::Click, move |doc, ev| {
				let times = if ev.mods.shift { dir * 10 } else { dir };
				step_number(doc, field, times);
			});
		}
		ui.on_event(input, EventKind::Input, move |doc, _| {
			let config = *doc
				.state::<NumberConfig>(root)
				.expect("mounted number field");
			let value = config.validate(doc, field);
			if config.live
				&& let Some(action) = value
			{
				doc.emit(root, action);
			}
		});
		ui.on_event(input, EventKind::KeyDown, move |doc, ev| {
			let dir = match ev.key {
				Some(Key::Up) => 1,
				Some(Key::Down) => -1,
				_ => return,
			};
			if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
				return;
			}
			ev.prevent();
			let times = if ev.mods.shift { dir * 10 } else { dir };
			step_number(doc, field, times);
		});
		field.set_disabled(ui, self.look.disabled);
		handle
	}
}

#[derive(Clone, Copy)]
struct NumberConfig {
	range: NumberRange,
	float: Option<FloatRange>,
	live:  bool,
}

impl NumberConfig {
	fn validate(self, doc: &mut Document, field: FieldHandle) -> Option<NumberAction> {
		let text = doc.input_value(field.input);
		let value = match self.float {
			Some(range) => range.parse(text).map(NumberAction::Float),
			None => self.range.parse(text).map(NumberAction::Int),
		};
		let invalid = value.is_none() && !text.trim().is_empty();
		field.set_invalid(doc, invalid);
		value
	}
}

fn step_number(doc: &mut Document, field: FieldHandle, times: i64) {
	let config = *doc
		.state::<NumberConfig>(field.root)
		.expect("mounted number field");
	let action = match config.float {
		Some(range) => step_float(doc, field, range, times).map(NumberAction::Float),
		None => step_int(doc, field, config.range, times).map(NumberAction::Int),
	};
	if let Some(action) = action {
		doc.emit(field.root, action);
	}
}

/// A mounted [`NumberField`].
#[derive(Debug, PartialEq, Eq)]
pub struct NumberHandle<M = IntegerNumber> {
	/// The field.
	pub field: FieldHandle,
	/// Integer bounds and step; float mode uses the configured `FloatRange`.
	pub range: NumberRange,
	mode:      PhantomData<M>,
}

impl<M> Copy for NumberHandle<M> {}

impl<M> Clone for NumberHandle<M> {
	fn clone(&self) -> Self {
		*self
	}
}

impl<M: 'static> Handle for NumberHandle<M> {
	fn root(&self) -> NodeId {
		self.field.root
	}
}

impl NumberHandle {
	/// The value, when the text is an integer within the bounds.
	pub fn number(self, doc: &Document) -> Option<i64> {
		doc.state::<NumberConfig>(self.field.root)?
			.range
			.parse(doc.input_value(self.field.input))
	}

	/// Shows `value` (no callback runs), clearing the invalid mark.
	pub fn set_number(self, doc: &mut Document, value: i64) {
		self.field.set_value(doc, &value.to_string());
		self.field.set_invalid(doc, false);
	}
}

impl NumberHandle<FloatNumber> {
	/// Returns the floating-point value in float mode.
	pub fn float(self, doc: &Document) -> Option<f64> {
		doc.state::<NumberConfig>(self.field.root)?
			.float?
			.parse(doc.input_value(self.field.input))
	}

	/// Shows a floating-point value using the configured precision.
	pub fn set_float(self, doc: &mut Document, value: f64) {
		if let Some(range) = doc
			.state::<NumberConfig>(self.field.root)
			.and_then(|c| c.float)
		{
			self
				.field
				.set_value(doc, &format!("{value:.precision$}", precision = range.precision));
			self.field.set_invalid(doc, false);
		}
	}
}

/// Persistent state of a retained [`NumberField`].
pub struct NumberFieldState<M = IntegerNumber> {
	look:    Look,
	handle:  NumberHandle<M>,
	applied: Option<(DraftKey, String)>,
}

impl<M> NumberFieldState<M> {
	/// The mounted field's handle (wrapper and input), read from a live
	/// component root ([`Document::component_state`]).
	pub fn field(&self) -> FieldHandle {
		self.handle.field
	}

	/// The mounted number field's handle.
	pub fn handle(&self) -> NumberHandle<M> {
		self.handle
	}
}

impl<A: 'static, M: 'static> RetainedComponent for NumberField<A, M> {
	type Action = NumberAction;
	type Props<'a> = Self;
	type State = NumberFieldState<M>;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("field", &FIELD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, NumberFieldState<M>) {
		let look = props.look.clone();
		let handle = props.render(doc, parent);
		let state =
			NumberFieldState { applied: Some((look.key.clone(), look.value.clone())), look, handle };
		(handle.field.root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut NumberFieldState<M>, props: Self) {
		props.look.sync(doc, root, state.handle.field.input);
		state.look = props.look;
		state.handle.range = props.range;
		doc.set_state(root, NumberConfig {
			range: props.range,
			float: props.float,
			live:  props.live,
		});
	}

	fn render(doc: &mut Document, _root: NodeId, state: &mut NumberFieldState<M>) {
		let field = state.handle.field;
		let model = (state.look.key.clone(), state.look.value.clone());
		if state.applied.as_ref() != Some(&model) {
			field.sync_value(doc, state.look.key.identity(), &state.look.value);
			state.applied = Some(model);
		}
		if let Some(config) = doc.state::<NumberConfig>(field.root).copied() {
			config.validate(doc, field);
		}
		field.set_disabled(doc, state.look.disabled);
	}
}

/// Steps an integer field `times` steps and returns the new value (its text
/// is updated and the invalid mark cleared; no action fires).
fn step_int(doc: &mut Document, field: FieldHandle, range: NumberRange, times: i64) -> Option<i64> {
	if doc.has_class(field.root, "dis") {
		return None;
	}
	let from = range
		.parse(doc.input_value(field.input))
		.unwrap_or_else(|| 0.clamp(range.min, range.max));
	let to = range.nudge(from, times);
	field.set_value(doc, &to.to_string());
	field.set_invalid(doc, false);
	Some(to)
}

/// Steps a floating-point field `times` steps and returns its rounded
/// displayed value (or `None` at the configured bounds).
fn step_float(
	doc: &mut Document,
	field: FieldHandle,
	range: FloatRange,
	times: i64,
) -> Option<f64> {
	if doc.has_class(field.root, "dis") || range.min > range.max {
		return None;
	}
	let from = range
		.parse(doc.input_value(field.input))
		.unwrap_or_else(|| 0.0_f64.clamp(range.min, range.max));
	let times = if times < 0 { -1.0 } else { 1.0 } * if times.abs() == 10 { 10.0 } else { 1.0 };
	let value = (from + range.step * times).clamp(range.min, range.max);
	field.set_value(doc, &format!("{value:.precision$}", precision = range.precision));
	field.set_invalid(doc, false);
	range.parse(doc.input_value(field.input))
}

/// Atoms of a text field's value (its [`FieldBehavior`]).
///
/// Runs edited as one unit, such as a chat field's attachment tokens. The caret
/// steps over an atom, a selection takes it in whole, a deletion that reaches
/// into one removes all of it, and an edit splitting one turns it into plain
/// text. Each paints in its custom highlight: the `color` and
/// `background-color` of the field's `::highlight(<name>)` (the field's own
/// text color without one). Undo and redo bring atoms back with their text;
/// setting the value drops them.
#[derive(Debug, Default)]
pub struct Atoms {
	/// The atoms, sorted and disjoint.
	runs:        Vec<TextHighlight>,
	/// Decorations supplied independently of atomic editing.
	decorations: Vec<TextHighlight>,
	/// Combined paint ranges.
	highlights:  Vec<TextHighlight>,
}

impl Atoms {
	/// Sets non-atomic highlights without changing the field's attachment atoms.
	pub fn decorate(ui: &mut Document, node: NodeId, ranges: Vec<TextHighlight>) {
		if ui.field_behavior::<Self>(node).is_none() {
			ui.set_field_behavior(node, Some(Box::new(Self::default())));
		}
		if let Some(atoms) = ui.field_behavior_mut::<Self>(node) {
			atoms.decorations = ranges;
			atoms.rebuild();
		}
		ui.mark_paint(node);
	}

	fn rebuild(&mut self) {
		self.highlights.clone_from(&self.runs);
		self.highlights.extend(self.decorations.iter().cloned());
		self.highlights.sort_by_key(|item| item.range.start);
	}

	/// Puts `atom` over the selection of text field `node` (ending any
	/// composition) as one unit in custom highlight `highlight`, giving the
	/// field [`Atoms`] unless it has them. A space keeps it apart from the
	/// text on either side; the caret lands after it. One undo step.
	pub fn insert(ui: &mut Document, node: NodeId, atom: &str, highlight: &str) {
		// An input drops line breaks (a textarea keeps them).
		let textarea = ui.node(node).tag() == Some(Tag::Textarea);
		if atom.is_empty() || !textarea && atom.chars().all(|c| matches!(c, '\r' | '\n')) {
			return;
		}
		if ui.field_behavior::<Self>(node).is_none() {
			ui.set_field_behavior(node, Some(Box::new(Self::default())));
		}
		let input = ui.node(node).input();
		let (caret, anchor) = (input.caret(), input.anchor());
		let (from, to) = (caret.min(anchor), caret.max(anchor));
		let value = input.value();
		let lead = value[..from]
			.chars()
			.next_back()
			.is_some_and(|c| !c.is_whitespace());
		let trail = !value[to..].starts_with(char::is_whitespace);
		// The edit takes in the atoms the selection reaches into.
		let start = match ui.field_behavior::<Self>(node) {
			Some(atoms) if from < to => atoms.widen(value, from..to).start,
			_ => from,
		};
		let mut text = String::with_capacity(atom.len() + 2);
		if lead {
			text.push(' ');
		}
		text.push_str(atom);
		if trail {
			text.push(' ');
		}
		ui.insert_input_text(node, &text);
		let end = ui.node(node).input().caret() - usize::from(trail);
		let start = start + usize::from(lead);
		let Some(atoms) = ui.field_behavior_mut::<Self>(node) else {
			return;
		};
		let at = atoms.runs.partition_point(|a| a.range.end <= start);
		let highlight = HighlightName::new(highlight);
		atoms
			.runs
			.insert(at, TextHighlight { range: start..end, highlight });
		atoms.rebuild();
	}

	/// The atoms of text field `node`, in order of their place in its
	/// value (none without [`Atoms`]).
	pub fn of(ui: &Document, node: NodeId) -> &[TextHighlight] {
		ui.field_behavior::<Self>(node)
			.map_or(&[][..], |atoms| &atoms.runs)
	}
}

impl FieldBehavior for Atoms {
	fn snap(&self, _value: &str, at: usize, forward: bool) -> usize {
		self
			.runs
			.iter()
			.map(|a| &a.range)
			.find(|a| a.start < at && at < a.end)
			.map_or(at, |a| if forward { a.end } else { a.start })
	}

	fn widen(&self, _value: &str, range: Range<usize>) -> Range<usize> {
		let Range { start: mut from, end: mut to } = range;
		// Sorted and disjoint: one pass reaches every atom the range touches.
		for TextHighlight { range: atom, .. } in &self.runs {
			if atom.start < to && atom.end > from {
				from = from.min(atom.start);
				to = to.max(atom.end);
			}
		}
		from..to
	}

	fn edited(&mut self, from: usize, to: usize, inserted: usize) {
		self.runs.retain_mut(|TextHighlight { range: atom, .. }| {
			if atom.end <= from {
				true
			} else if atom.start >= to {
				atom.start = atom.start - to + from + inserted;
				atom.end = atom.end - to + from + inserted;
				true
			} else {
				false
			}
		});
		self.decorations.clear();
		self.rebuild();
	}

	fn highlights(&self) -> &[TextHighlight] {
		&self.highlights
	}

	fn save(&self) -> Option<Box<dyn Any + Send + Sync>> {
		if self.runs.is_empty() {
			return None;
		}
		Some(Box::new(self.runs.clone()))
	}

	fn restore(&mut self, saved: Option<Box<dyn Any + Send + Sync>>) {
		self.runs = saved
			.and_then(|saved| saved.downcast::<Vec<TextHighlight>>().ok())
			.map_or_default(|atoms| *atoms);
		self.decorations.clear();
		self.rebuild();
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, EditCommand, InputEvent, Key, NodeId, Tag, css::HighlightName, ui};

	use super::{
		Atoms, FIELD_SHEET, FieldAction, FieldHandle, FloatRange, NumberField, NumberRange,
		SearchField, TextField,
	};

	#[test]
	fn field_component_sheet_parses() {
		let (_, errors) = stencil_ui::css::parse_stylesheet(FIELD_SHEET.css, FIELD_SHEET.name);
		assert!(errors.is_empty(), "{}: {errors:?}", FIELD_SHEET.name);
	}

	/// Mounts a retained text field and returns its root and input.
	fn mount_text(doc: &mut Document, value: &str) -> (NodeId, NodeId) {
		let body = doc.body();
		let root = doc.mount_component::<TextField>(body, TextField::default().value(value));
		(root, doc.children(root)[0])
	}

	#[test]
	fn retained_text_field_rekeys_the_draft_and_keeps_a_live_edit() {
		let mut doc = Document::new();
		let (root, input) = mount_text(&mut doc, "first");
		assert_eq!(doc.input_value(input), "first");

		// An external write with the same key replaces the value in place.
		doc.patch_component::<TextField>(root, TextField::default().value("second"));
		assert_eq!(doc.input_value(input), "second");

		// A live edit the model has not seen survives a same-value re-render.
		doc.set_input_value(input, "typed");
		doc.patch_component::<TextField>(root, TextField::default().value("second"));
		assert_eq!(doc.input_value(input), "typed", "an echoed model does not disturb the edit");

		// A new key starts a fresh draft.
		doc.patch_component::<TextField>(root, TextField::default().value("third").key("draft"));
		assert_eq!(doc.input_value(input), "third");
	}

	#[test]
	fn retained_search_field_tracks_has_text_and_clear() {
		let mut doc = Document::new();
		let body = doc.body();
		let root = doc.mount_component::<SearchField>(body, SearchField::default().value("q"));
		let clear = doc
			.children(root)
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "fld-x"))
			.expect("a search field has a clear button");
		assert!(doc.has_class(root, "has-text"), "a valued search field has text");
		assert!(doc.attr(clear, "hidden").is_none(), "the clear button shows while there is text");
		doc.patch_component::<SearchField>(root, SearchField::default());
		assert!(!doc.has_class(root, "has-text"), "clearing the model drops has-text");
		assert!(doc.attr(clear, "hidden").is_some(), "the clear button hides while empty");
	}

	#[test]
	fn rebinding_a_search_hint_keeps_the_draft_and_removes_unbound_caps() {
		let mut doc = Document::new();
		let body = doc.body();
		let field = |keys| SearchField::<()>::default().keys(keys).status("3 matches");
		let root = doc.mount_component::<SearchField>(body, field("Ctrl+F"));
		let handle = doc.component_state::<SearchField>(root).unwrap().field();
		let input = handle.input;
		doc.focus(input);
		doc.handle_input(InputEvent::Text("draft".into()));
		doc.select_input_range(input, 1, 4);
		for (keys, expected) in [("", ""), ("Alt+B", "AltB"), ("Ctrl+Shift+G", "Ctrl⇧G")] {
			doc.patch_component::<SearchField>(root, field(keys));
			assert_eq!(doc.text_content(root), format!("{expected}3 matches"));
			assert_eq!(doc.focused(), Some(input));
			assert_eq!(doc.input_value(input), "draft");
			assert_eq!(caret(&doc, input), (1, 4));
			assert!(doc.attr(handle.clear.unwrap(), "hidden").is_none());
		}
		doc.handle_input(InputEvent::Text("o".into()));
		assert_eq!(doc.input_value(input), "dot");
	}

	#[test]
	fn search_handle_can_bind_an_initially_absent_hint_without_resetting_status() {
		let mut doc = Document::new();
		let body = doc.body();
		let field = SearchField::<()>::default()
			.status("")
			.render(&mut doc, body);
		field.set_status(&mut doc, "1 of 2");
		field.set_keys(&mut doc, String::from("Ctrl+F"));
		assert_eq!(doc.text_content(field.root), "CtrlF1 of 2");
		field.set_keys(&mut doc, "⌘G");
		assert_eq!(doc.text_content(field.root), "⌘G1 of 2");
		field.set_keys(&mut doc, "");
		assert_eq!(doc.text_content(field.root), "1 of 2");
		assert!(
			!doc
				.children(field.root)
				.iter()
				.any(|&node| doc.has_class(node, "kbd"))
		);
		assert!(doc.attr(field.clear.unwrap(), "hidden").is_some());
	}

	#[test]
	fn patched_escape_policy_and_forwarder_follow_the_current_host() {
		fn field(doc: &mut Document, parent: NodeId, host: bool, key: u8) -> NodeId {
			ui!(retain doc, parent =>
				<SearchField value="needle" host-escape={host}
					on:action={move |doc, root, action| {
						if let FieldAction::Input(text) = action {
							doc.emit(root, (key, text.clone()));
						}
						false
					}}/>
			)
		}
		fn escape(doc: &mut Document) {
			doc.handle_input(InputEvent::KeyDown {
				key:      Key::Escape,
				mods:     Default::default(),
				repeat:   false,
				physical: Default::default(),
			});
		}

		let mut doc = Document::new();
		let body = doc.body();
		doc.set_state(body, Vec::<(u8, String)>::new());
		doc.receive_action::<(u8, String)>(body, |doc, node, change| {
			doc.state_mut::<Vec<(u8, String)>>(node)
				.unwrap()
				.push(change.clone());
			true
		});
		let root = field(&mut doc, body, true, 1);
		let input = doc
			.component_state::<SearchField>(root)
			.unwrap()
			.field()
			.input;
		doc.focus(input);
		escape(&mut doc);
		assert_eq!(doc.input_value(input), "needle");
		field(&mut doc, body, false, 2);
		escape(&mut doc);
		assert_eq!(doc.input_value(input), "");
		assert_eq!(doc.state::<Vec<(u8, String)>>(body).unwrap(), &[(2, String::new())]);
	}

	#[test]
	fn retained_number_field_steps_within_bounds() {
		let range = NumberRange { min: 0, max: 10, step: 2 };
		let mut doc = Document::new();
		let body = doc.body();
		let root =
			doc.mount_component::<NumberField>(body, NumberField::default().number(5).range(range));
		let input = doc.children(root)[0];
		let field = FieldHandle { root, input, clear: None };
		assert_eq!(super::step_int(&mut doc, field, range, 3), Some(10), "saturates at the bound");
		assert_eq!(doc.input_value(input), "10");
		assert_eq!(super::step_int(&mut doc, field, range, -4), Some(2));
		assert_eq!(doc.input_value(input), "2");
	}

	/// A focused `<input>`.
	fn field_doc() -> (Document, NodeId) {
		let mut doc = Document::new();
		let body = doc.body();
		let input = doc.create(Tag::Input);
		doc.append(body, input);
		doc.focus(input);
		(doc, input)
	}

	fn command(doc: &mut Document, command: EditCommand) {
		doc.handle_input(InputEvent::Command(command));
	}

	fn caret(doc: &Document, input: NodeId) -> (usize, usize) {
		let state = doc.node(input).input();
		(state.anchor(), state.caret())
	}

	#[test]
	fn atoms_are_spaced_stepped_over_and_deleted_whole() {
		let (mut doc, input) = field_doc();
		let atoms = |doc: &Document| -> Vec<(usize, usize)> {
			Atoms::of(doc, input)
				.iter()
				.map(|a| (a.range.start, a.range.end))
				.collect()
		};
		doc.handle_input(InputEvent::Text("see".into()));
		Atoms::insert(&mut doc, input, "@#1", "ref");
		assert_eq!(doc.input_value(input), "see @#1 ", "a space keeps it apart on both sides");
		assert_eq!(atoms(&doc), [(4, 7)]);
		doc.handle_input(InputEvent::Text("ok".into()));

		command(&mut doc, EditCommand::MoveWordLeft { extend: false });
		command(&mut doc, EditCommand::MoveLeft { extend: false });
		command(&mut doc, EditCommand::MoveLeft { extend: false });
		assert_eq!(caret(&doc, input), (4, 4), "the caret steps over the atom");
		command(&mut doc, EditCommand::MoveRight { extend: true });
		assert_eq!(caret(&doc, input), (4, 7), "a selection takes it in whole");
		command(&mut doc, EditCommand::MoveRight { extend: false });

		command(&mut doc, EditCommand::DeleteBackward);
		assert_eq!(doc.input_value(input), "see  ok", "one backspace removes all of it");
		assert!(Atoms::of(&doc, input).is_empty());
		command(&mut doc, EditCommand::Undo);
		assert_eq!(doc.input_value(input), "see @#1 ok");
		assert_eq!(atoms(&doc), [(4, 7)], "undo brings the atom back");

		// Text typed before it moves it along; an atom set at a space keeps it.
		command(&mut doc, EditCommand::MoveDocStart { extend: false });
		doc.handle_input(InputEvent::Text("we ".into()));
		assert_eq!(atoms(&doc), [(7, 10)]);
		command(&mut doc, EditCommand::MoveDocEnd { extend: false });
		Atoms::insert(&mut doc, input, "@#2", "file");
		assert_eq!(doc.input_value(input), "we see @#1 ok @#2 ");
		assert_eq!(atoms(&doc), [(7, 10), (14, 17)]);
		let highlights: Vec<_> = Atoms::of(&doc, input).iter().map(|a| a.highlight).collect();
		let named = HighlightName::new;
		assert_eq!(highlights, [named("ref"), named("file")], "each atom keeps its highlight");
		doc.set_input_value(input, "plain");
		assert!(Atoms::of(&doc, input).is_empty(), "a new value has none");
	}

	#[test]
	fn float_range_rejects_non_finite_and_out_of_bounds() {
		let range = FloatRange { min: -1.0, max: 2.0, step: 0.1, precision: 2 };
		assert_eq!(range.parse(" 1.25 "), Some(1.25));
		assert_eq!(range.parse("NaN"), None);
		assert_eq!(range.parse("inf"), None);
		assert_eq!(range.parse("2.1"), None);
	}

	#[test]
	fn range_parses_integers_within_bounds() {
		let r = NumberRange { min: -10, max: 1_000_000, step: 5 };
		assert_eq!(r.parse(" 42 "), Some(42));
		assert_eq!(r.parse("1,000"), Some(1000));
		assert_eq!(r.parse("-11"), None);
		assert_eq!(r.parse("4.5"), None);
		assert_eq!(r.parse(""), None);
		assert_eq!(r.nudge(998_000, 1000), 1_000_000);
		assert_eq!(r.nudge(-5, -2), -10);
		assert_eq!(NumberRange::default().nudge(i64::MAX, 1), i64::MAX);
	}
}

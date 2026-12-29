//! A multiline composer over the shared [`TextArea`], with trigger,
//! decoration and submission hooks.
//!
//! [`Composer`] is a retained component: mount it with the builder, put model
//! and send controls in its `area.bottom` slot, and read its typed
//! [`ComposerAction`]s (`Trigger`, `TriggerEnd`, `Submit`, `Input`) to drive
//! completions and the app model. Completion detection runs on the field's own
//! node, so it survives re-renders and never doubles: type a trigger, mount
//! `Completion` at `handle.caret_rect(ui)`, and on acceptance call
//! `handle.accept(ui, &trigger, replacement)`.
//!
//! ```ignore
//! let composer = Composer::<App>::default()
//!     .placeholder("Message omp…")
//!     .trigger("/", TriggerPosition::LineStart)
//!     .trigger("@", TriggerPosition::WordStart)
//!     .on_trigger(|app, trigger| app.show_completion(trigger))
//!     .on_key(|app, event| app.route_completion_key(event))
//!     .on_submit(|app, text| app.send(text))
//!     .mount(ui, dock);
//! model_selector.mount(ui, composer.area.bottom);
//! send_button.mount(ui, composer.area.bottom);
//! // Completion::mount(ui, "mentions", "Mentions", &rows,
//! //     composer.caret_rect(ui).unwrap()); picks arrive as ListboxActions.
//! ```
//!
//! The legacy `on_*` callbacks are an app-edge adapter over the same actions:
//! `on_key` runs as a capture-phase pre-hook (a consumed key never reaches
//! submit or history), submit stays ahead of history, and native IME, caret
//! and selection behavior belong to [`TextArea`].

use std::{marker::PhantomData, ops::Range, rc::Rc};

use stencil_textbuf::trigger::{self, Start};
use stencil_ui::{
	Document, Event, EventKind, Handle, Key, NodeId, Props, RetainedComponent, Sheet, TextHighlight,
	css::HighlightName, gfx::Rect, input::FieldSpan, sheet,
};

use super::{
	field::DraftKey,
	textarea::{SubmitPolicy, TextArea, TextAreaHandle},
};

/// The [`Composer`] component sheet (`:host`/`::part`).
pub const COMPOSER_SHEET: Sheet = sheet!("kit-composer.css", "../../styles/composer.css");

/// Where a trigger is allowed to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerPosition {
	/// At the beginning of a logical line.
	LineStart,
	/// At the beginning of a whitespace-delimited word.
	WordStart,
}

/// A trigger and the byte range to replace when a completion is accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
	/// Trigger text.
	pub text:  String,
	/// Trigger and typed query, in bytes.
	pub range: FieldSpan,
	/// Text after the trigger up to the caret.
	pub query: String,
}

/// What a retained [`Composer`] bubbles ([`Document::emit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
	/// The draft after an edit (typing, paste or a history recall).
	Input(String),
	/// A completion trigger became active, or its query changed.
	Trigger(Trigger),
	/// The active trigger ended (dismissed, deleted or the field blurred).
	TriggerEnd,
	/// The submit chord was pressed: the draft to send.
	Submit(String),
}

type DecorateCallback = Rc<dyn Fn(&str) -> Vec<(Range<usize>, HighlightName)>>;

/// Trigger bookkeeping, kept on the field node so its handlers outlive a
/// re-render.
struct TriggerState {
	active:    Option<Trigger>,
	dismissed: bool,
	rules:     Vec<(String, TriggerPosition)>,
	policy:    SubmitPolicy,
}

/// A native multiline composer with host-owned completion and toolbar slots.
#[derive(Props)]
pub struct Composer<A: 'static = ()> {
	/// Initial draft.
	#[prop(into)]
	value:         String,
	/// Placeholder shown while empty.
	#[prop(into)]
	placeholder:   String,
	/// Accessible name.
	#[prop(into)]
	label:         String,
	/// Minimum visible rows.
	#[prop(default = 1)]
	min_rows:      usize,
	/// Maximum visible rows.
	#[prop(default = 8)]
	max_rows:      usize,
	/// Whether the field spell-checks.
	#[prop(default = true)]
	spellcheck:    bool,
	/// The Enter chord that submits.
	submit_policy: SubmitPolicy,
	/// The controlled draft's model key ([`TextArea::key`]).
	#[prop(into)]
	key:           DraftKey,
	/// The completion triggers and their boundaries.
	#[prop(skip)]
	triggers:      Vec<(String, TriggerPosition)>,
	#[prop(skip)]
	decorate:      Option<DecorateCallback>,
	#[prop(skip)]
	_marker:       PhantomData<fn() -> A>,
}

impl<A: 'static> Composer<A> {
	/// Adds a completion trigger at the specified boundary.
	#[must_use]
	pub fn trigger(mut self, text: impl Into<String>, position: TriggerPosition) -> Self {
		let text = text.into();
		if !text.is_empty() {
			self.triggers.push((text, position));
		}
		self
	}

	/// Supplies highlight ranges for mentions and magic words.
	#[must_use]
	pub fn decorate(
		mut self,
		f: impl Fn(&str) -> Vec<(Range<usize>, HighlightName)> + 'static,
	) -> Self {
		self.decorate = Some(Rc::new(f));
		self
	}

	/// The shared area these props describe.
	fn into_area(self) -> TextArea<A> {
		let mut area = TextArea::default()
			.value(self.value)
			.placeholder(self.placeholder)
			.label(self.label)
			.min_rows(self.min_rows)
			.max_rows(self.max_rows)
			.spellcheck(self.spellcheck)
			.submit_policy(self.submit_policy)
			.key(self.key);
		if let Some(f) = self.decorate {
			area = area.highlight(move |text| {
				f(text)
					.into_iter()
					.map(|(range, highlight)| TextHighlight { range, highlight })
					.collect()
			});
		}
		area
	}
}

/// Mounted composer and its field slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComposerHandle {
	/// The underlying native field and slots.
	pub area: TextAreaHandle,
}
impl Handle for ComposerHandle {
	fn root(&self) -> NodeId {
		self.area.root
	}
}
impl ComposerHandle {
	/// Returns the current draft.
	pub fn value(self, doc: &Document) -> String {
		self.area.value(doc)
	}

	/// Replaces the draft without running callbacks.
	pub fn set_value(self, doc: &mut Document, value: &str) {
		self.area.set_value(doc, value);
	}

	/// Focuses the editor.
	pub fn focus(self, doc: &mut Document) {
		self.area.focus(doc);
	}

	/// Returns the caret rectangle for a completion popup.
	pub fn caret_rect(self, doc: &Document) -> Option<Rect> {
		self.area.caret_rect(doc)
	}

	/// Replaces a still-valid trigger range with an accepted completion.
	pub fn accept(self, doc: &mut Document, trigger: &Trigger, replacement: &str) {
		doc.replace_field_span(self.area.input, trigger.range, replacement);
	}
}

/// Persistent state of a retained [`Composer`].
pub struct ComposerState {
	area: TextAreaHandle,
}
impl ComposerState {
	/// The mounted shared area's handle: its nodes and slots.
	pub fn area(&self) -> TextAreaHandle {
		self.area
	}
}

impl<A: 'static> RetainedComponent for Composer<A> {
	type Action = ComposerAction;
	type Props<'a> = Self;
	type State = ComposerState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("composer", &COMPOSER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, ComposerState) {
		let rules = props.triggers.clone();
		let policy = props.submit_policy;
		let root = doc.mount_component::<TextArea<A>>(parent, props.into_area());
		let area = doc
			.component_state::<TextArea<A>>(root)
			.expect("a just-mounted textarea has state")
			.area();
		let input = area.input;
		doc.set_state(input, TriggerState { active: None, dismissed: false, rules, policy });
		// Detection and dismissal live on the field node; the app receives
		// typed results and never double-registers an event path.
		doc.on_event(input, EventKind::Input, move |doc, _| {
			let value = doc.input_value(input).to_owned();
			doc.emit(root, ComposerAction::Input(value));
			scan(doc, input, root, EventKind::Input);
		});
		for kind in [EventKind::KeyUp, EventKind::PointerUp] {
			doc.on_event(input, kind, move |doc, _| scan(doc, input, root, kind));
		}
		doc.on_event(input, EventKind::Blur, move |doc, _| end_trigger(doc, input, root));
		doc.on_event(input, EventKind::KeyDown, move |doc, ev| {
			if ev.key == Some(Key::Escape) {
				end_trigger(doc, input, root);
			}
			let policy = doc
				.state::<TriggerState>(input)
				.map_or(SubmitPolicy::Enter, |state| state.policy);
			if submit_chord(ev, policy) {
				let value = doc.input_value(input).to_owned();
				ev.prevent();
				ev.stop();
				doc.emit(root, ComposerAction::Submit(value));
			}
		});
		(root, ComposerState { area })
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut ComposerState, props: Self) {
		if let Some(trigger) = doc.state_mut::<TriggerState>(state.area.input) {
			trigger.rules = props.triggers.clone();
			trigger.policy = props.submit_policy;
		}
		doc.patch_component::<TextArea<A>>(root, props.into_area());
	}
}

/// The submit chord of `policy` that `ev` presses.
fn submit_chord(ev: &Event, policy: SubmitPolicy) -> bool {
	ev.key == Some(Key::Enter)
		&& !ev.mods.alt
		&& match policy {
			SubmitPolicy::Enter => !ev.mods.shift && !ev.mods.primary && !ev.mods.secondary,
			SubmitPolicy::PrimaryEnter => (ev.mods.primary || ev.mods.secondary) && !ev.mods.shift,
			SubmitPolicy::Never => false,
		}
}

/// Recomputes the active trigger at the field's caret and emits the change.
fn scan(doc: &mut Document, input: NodeId, root: NodeId, kind: EventKind) {
	let (caret, anchor) = {
		let state = doc.node(input).input();
		(state.caret(), state.anchor())
	};
	let rules = doc
		.state::<TriggerState>(input)
		.map_or_else(Vec::new, |state| state.rules.clone());
	let next = if caret == anchor {
		active(doc, input, caret, &rules)
	} else {
		None
	};
	let (was, now) = {
		let Some(state) = doc.state_mut::<TriggerState>(input) else {
			return;
		};
		if kind == EventKind::Input {
			state.dismissed = false;
		}
		let next = if state.dismissed { None } else { next };
		if state.active == next {
			return;
		}
		let was = state.active.clone();
		state.active.clone_from(&next);
		(was, next)
	};
	match now {
		Some(trigger) => {
			doc.emit(root, ComposerAction::Trigger(trigger));
		},
		None if was.is_some() => {
			doc.emit(root, ComposerAction::TriggerEnd);
		},
		None => {},
	}
}

/// Dismisses the active trigger (Escape, blur) and emits its end.
fn end_trigger(doc: &mut Document, input: NodeId, root: NodeId) {
	let had = {
		let Some(state) = doc.state_mut::<TriggerState>(input) else {
			return;
		};
		state.dismissed = true;
		state.active.take().is_some()
	};
	if had {
		doc.emit(root, ComposerAction::TriggerEnd);
	}
}

fn active(
	doc: &Document,
	node: NodeId,
	caret: usize,
	rules: &[(String, TriggerPosition)],
) -> Option<Trigger> {
	let text = doc.input_value(node);
	rules
		.iter()
		.filter_map(|(prefix, position)| {
			let start = match position {
				TriggerPosition::LineStart => Start::Line,
				TriggerPosition::WordStart => Start::Token,
			};
			trigger::find(text, caret, prefix, start, None).map(|found| (prefix, found))
		})
		.max_by_key(|(prefix, found)| (found.range.start, prefix.len()))
		.and_then(|(prefix, found)| {
			Some(Trigger {
				text:  prefix.clone(),
				range: doc.field_span(node, found.range)?,
				query: found.query.to_owned(),
			})
		})
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_ui::{Document, EventKind, InputEvent, Key, Modifiers};

	use super::{
		Composer, ComposerAction, ComposerHandle, SubmitPolicy, TriggerPosition, TriggerState,
		active, end_trigger,
	};

	fn text(doc: &mut Document, value: &str) {
		doc.handle_input(InputEvent::Text(value.to_owned()));
	}

	fn press(doc: &mut Document, key: Key) {
		press_mod(doc, key, Modifiers::default());
	}

	fn press_mod(doc: &mut Document, key: Key, mods: Modifiers) {
		doc.handle_input(InputEvent::KeyDown {
			key,
			mods,
			repeat: false,
			physical: Default::default(),
		});
	}

	fn key_up(doc: &mut Document, key: Key) {
		doc.handle_input(InputEvent::KeyUp {
			key,
			mods: Modifiers::default(),
			physical: Default::default(),
		});
	}

	fn mount(composer: Composer<()>) -> (Document, ComposerHandle, Rc<RefCell<Vec<String>>>) {
		let mut doc = Document::new();
		let log: Rc<RefCell<Vec<String>>> = Rc::default();
		let body = doc.body();
		let root = doc.mount_component::<Composer<()>>(body, composer);
		let area = doc
			.update_component::<Composer<()>, _>(root, |_, state| state.area)
			.expect("a just-mounted composer has state");
		let actions = Rc::clone(&log);
		doc.on_action(root, move |_, action: &ComposerAction| {
			let mut log = actions.borrow_mut();
			match action {
				ComposerAction::Trigger(trigger) => log.push(format!("t:{}", trigger.query)),
				ComposerAction::TriggerEnd => log.push("end".into()),
				ComposerAction::Submit(value) => log.push(format!("submit:{value}")),
				ComposerAction::Input(_) => {},
			}
			false
		});
		let handle = ComposerHandle { area };
		handle.focus(&mut doc);
		doc.update(0.0);
		(doc, handle, log)
	}

	#[test]
	fn trigger_fires_once_per_edit_and_ends_when_dismissed() {
		let (mut doc, handle, log) =
			mount(Composer::default().trigger("/", TriggerPosition::LineStart));
		text(&mut doc, "/");
		text(&mut doc, "a");
		assert_eq!(&*log.borrow(), &["t:", "t:a"], "one trigger per edit");
		press(&mut doc, Key::Escape);
		assert_eq!(&*log.borrow(), &["t:", "t:a", "end"]);
		// A key that changes nothing re-scans without re-firing the end.
		key_up(&mut doc, Key::Left);
		assert_eq!(&*log.borrow(), &["t:", "t:a", "end"]);
		assert_eq!(handle.value(&doc), "/a");
	}

	#[test]
	fn a_consumed_escape_still_dismisses_the_trigger() {
		let (mut doc, handle, log) =
			mount(Composer::default().trigger("/", TriggerPosition::LineStart));
		let root = handle.area.root;
		let input = handle.area.input;
		doc.on_capture_event(input, EventKind::KeyDown, move |doc, ev| {
			if ev.key == Some(Key::Escape) {
				end_trigger(doc, input, root);
				ev.prevent();
				ev.stop();
			}
		});
		text(&mut doc, "/");
		press(&mut doc, Key::Escape);
		assert_eq!(&*log.borrow(), &["t:", "end"], "Escape ends it even when consumed");
		let state = doc
			.state::<TriggerState>(handle.area.input)
			.expect("the field keeps its trigger state");
		assert!(state.active.is_none(), "no trigger is left active");
		key_up(&mut doc, Key::Left);
		assert_eq!(&*log.borrow(), &["t:", "end"], "and stays ended");
	}

	#[test]
	fn a_consumed_key_never_submits() {
		let (mut doc, handle, log) = mount(Composer::default());
		let keys = Rc::clone(&log);
		doc.on_capture_event(handle.area.input, EventKind::KeyDown, move |_, ev| {
			keys.borrow_mut().push(format!("key:{:?}", ev.key));
			if ev.key == Some(Key::Enter) {
				ev.prevent();
				ev.stop();
			}
		});
		text(&mut doc, "hi");
		press(&mut doc, Key::Enter);
		assert_eq!(&*log.borrow(), &["key:Some(Enter)"], "a consumed Enter never commits");
		assert!(doc.focused().is_some());
	}

	#[test]
	fn on_key_runs_before_submit_and_history() {
		let (mut doc, handle, log) = mount(Composer::default());
		let keys = Rc::clone(&log);
		doc.on_capture_event(handle.area.input, EventKind::KeyDown, move |_, ev| {
			keys.borrow_mut().push(format!("key:{:?}", ev.key));
		});
		let history = Rc::clone(&log);
		doc.on_event(handle.area.input, EventKind::KeyDown, move |_, ev| {
			if ev.key == Some(Key::Up) {
				history.borrow_mut().push("history".into());
				ev.prevent();
				ev.stop();
			}
		});
		text(&mut doc, "hi");
		press(&mut doc, Key::Enter);
		press(&mut doc, Key::Up);
		assert_eq!(&*log.borrow(), &["key:Some(Enter)", "submit:hi", "key:Some(Up)", "history"]);
	}

	#[test]
	fn submit_policy_reaches_the_node() {
		let (mut doc, handle, log) =
			mount(Composer::default().submit_policy(SubmitPolicy::PrimaryEnter));
		text(&mut doc, "hi");
		press(&mut doc, Key::Enter);
		assert!(log.borrow().is_empty(), "plain Enter edits under PrimaryEnter");
		let draft = handle.value(&doc);
		assert!(draft.ends_with('\n'), "plain Enter inserted a newline");
		press_mod(&mut doc, Key::Enter, Modifiers { primary: true, ..Modifiers::default() });
		assert_eq!(&*log.borrow(), &[format!("submit:{draft}")]);
	}

	#[test]
	fn trigger_respects_line_and_unicode_word_boundaries() {
		let rules = [
			("/".into(), TriggerPosition::LineStart),
			("@".into(), TriggerPosition::WordStart),
			("[".into(), TriggerPosition::WordStart),
			("[[".into(), TriggerPosition::WordStart),
		];
		let mut doc = stencil_ui::Document::new();
		let field = doc.create(stencil_ui::Tag::Textarea);
		let mut capture = |text: &str| {
			doc.set_input_value(field, text);
			active(&doc, field, text.len(), &rules)
		};
		let trigger = capture("éclair @日本").unwrap();
		assert_eq!(trigger.query, "日本");
		assert!(capture("word /new").is_none());
		assert!(capture("word\n/new").is_some());
		assert_eq!(capture("[[abc").unwrap().text, "[[");
		capture("éclair @日本").unwrap();
		assert!(!doc.replace_field_span(field, trigger.range, "wrong"), "ABA replacement");
	}
}

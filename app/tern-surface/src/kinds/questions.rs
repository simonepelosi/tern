//! Questionnaires (`docs/src/elements/work.md`): `questions`, a set of
//! questions with choices the user answers one step at a time, all at once,
//! or inline in the flow.
//!
//! Props: `items` (`[{id, prompt, description?, choices: [{value, label,
//! detail?}], multi?, other?: {placeholder?}, required?}]`), `step` (the
//! current question's index), `answers` (`{id: value | [values] | text}`)
//! and `variant`: `steps` (default: one card per step with progress, choice
//! cards and Back / Skip / Next), `inline` (the prompt, keyed chips and a
//! hint line, in the flow) or `list` (every question; answered ones not
//! current fold to one line).
//!
//! DOM: `div.sf.sf-questions[data-variant] > div.q-body` rebuilt whenever
//! what it shows changes: `.q-top > (.q-progress > i.q-seg[.on], .q-count)`,
//! `.q-q[data-qi] > (.q-head > (.q-num | .q-mark-ok), .q-prompt, .q-sum)`,
//! `.q-desc`, `.q-choices[role=radiogroup|group] > .q-choice[role=radio|
//! checkbox][.on] > (.q-mark, .q-text > (.q-label, .q-detail), .q-key)`,
//! `.q-other` (the `input` child keyed `<id>.other`), `.q-hint`, `.q-foot >
//! button.sf-button…`. Parts carry `data-qk` (what a click on them does) and
//! `data-qv` (its value).
//!
//! The kind owns its children: the only ones drawn are the `input`s keyed
//! `<question id>.other` of the questions showing their choices, placed in
//! their `.q-other` slot. The program owns their text (and mirrors it into
//! `answers`, which draws a text answer no choice matches as that text).
//!
//! Pointer acts locally (like `el` controls): a choice click picks (or, for
//! `multi`, flips) it at once and sends `change {item, value}`; Back / Next /
//! Skip move the step at once and send `action {act, item}`; Submit sends
//! `action {act: "submit", value: answers}`; a click on another question of a
//! `list` opens it and sends `select {item}`. Next and Submit wait for a
//! `required` question's answer (Submit for every required one); Skip shows
//! only for questions that are not `required`. A program `step` or answer
//! that changes from what was last drawn wins over the local one. Inert
//! surfaces draw and send nothing.

use serde_json::{Map, Value, json};
use stencil_i18n::tr;
use stencil_term::{Node, surface::Derived};
use stencil_ui::{Document, Event, EventKind, NodeId, PointerButton, Tag};

use crate::{
	icons,
	kinds::{button, chips},
	props::Props,
	view::{Cx, Mounted, Pass, State},
};

/// One choice of a question.
#[derive(Clone, Debug, PartialEq)]
struct Choice {
	value:  String,
	label:  String,
	detail: Option<String>,
}

/// One question.
#[derive(Clone, Debug, PartialEq)]
struct Item {
	id:          String,
	prompt:      String,
	description: Option<String>,
	choices:     Vec<Choice>,
	multi:       bool,
	/// `other`'s placeholder, `Some` while the question takes a free text.
	other:       Option<String>,
	required:    bool,
}

/// The look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Variant {
	#[default]
	Steps,
	Inline,
	List,
}

impl Variant {
	const fn name(self) -> &'static str {
		match self {
			Self::Steps => "steps",
			Self::Inline => "inline",
			Self::List => "list",
		}
	}
}

/// A questionnaire's state between renders.
#[derive(Default)]
struct Q {
	items:   Vec<Item>,
	variant: Variant,
	hint:    Option<String>,
	submit:  Option<String>,
	/// The program's `step` and `answers` when last drawn.
	step:    usize,
	answers: Map<String, Value>,
	/// The user's step and answers, until the program changes them.
	my_step: Option<usize>,
	mine:    Map<String, Value>,
	/// What is drawn needs a rebuild.
	stale:   bool,
	/// The drawn body.
	body:    Option<NodeId>,
	/// The `.q-other` slots drawn, by question id.
	slots:   Vec<(String, NodeId)>,
	/// Every `.q-other` slot made, by question id: a rebuild moves the slot
	/// (and the input in it) into the new body instead of the input itself.
	kept:    Vec<(String, NodeId)>,
	/// Props epoch last parsed.
	props:   Derived<()>,
}

impl Q {
	/// The current step, within the items.
	fn step(&self) -> usize {
		self
			.my_step
			.unwrap_or(self.step)
			.min(self.items.len().saturating_sub(1))
	}

	/// Question `id`'s answer (local first).
	fn answer(&self, id: &str) -> Option<&Value> {
		self.mine.get(id).or_else(|| self.answers.get(id))
	}

	fn answered(&self, id: &str) -> bool {
		self.answer(id).is_some_and(given)
	}

	/// Every answer, local ones over the program's.
	fn all(&self) -> Value {
		let mut out = self.answers.clone();
		for (k, v) in &self.mine {
			out.insert(k.clone(), v.clone());
		}
		Value::Object(out)
	}

	/// Whether Submit may send: every required question answered.
	fn complete(&self) -> bool {
		self
			.items
			.iter()
			.all(|it| !it.required || self.answered(&it.id))
	}
}

/// Whether `v` is an answer (not empty text, not an empty pick).
fn given(v: &Value) -> bool {
	match v {
		Value::String(s) => !s.trim().is_empty(),
		Value::Array(a) => !a.is_empty(),
		Value::Null => false,
		_ => true,
	}
}

/// A value as text (numbers and bools as written).
fn text_of(v: &Value) -> Option<String> {
	match v {
		Value::String(s) => Some(s.clone()),
		Value::Number(n) => Some(n.to_string()),
		Value::Bool(b) => Some(b.to_string()),
		_ => None,
	}
}

fn parse_items(p: Props<'_>) -> Vec<Item> {
	p.arr("items")
		.iter()
		.filter_map(|v| {
			let o = Props(v.as_object()?);
			let id = text_of(o.get("id")?)?;
			let choices = o
				.arr("choices")
				.iter()
				.filter_map(|c| match c {
					Value::Object(c) => {
						let c = Props(c);
						let value = text_of(c.get("value")?)?;
						Some(Choice {
							label: c.str("label").map_or_else(|| value.clone(), str::to_owned),
							detail: c.str("detail").filter(|d| !d.is_empty()).map(str::to_owned),
							value,
						})
					},
					other => {
						let value = text_of(other)?;
						Some(Choice { label: value.clone(), value, detail: None })
					},
				})
				.collect();
			let other = match o.get("other") {
				Some(Value::Bool(true)) => Some(String::new()),
				Some(Value::Object(m)) => {
					Some(Props(m).str("placeholder").unwrap_or_default().to_owned())
				},
				Some(Value::String(s)) => Some(s.clone()),
				_ => None,
			};
			Some(Item {
				prompt: o.str("prompt").unwrap_or_default().to_owned(),
				description: o
					.str("description")
					.filter(|d| !d.is_empty())
					.map(str::to_owned),
				choices,
				multi: o.flag("multi"),
				other,
				required: o.flag("required"),
				id,
			})
		})
		.collect()
}

/// Builds or patches a questionnaire and places its `other` inputs.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let el = m.el;
	if pass.first {
		let id = node.id().to_owned();
		// Pointer-only: a press never takes the keys from the program.
		cx.on(el, EventKind::PointerDown, |_: &mut State, _ui, ev| {
			if ev.button == PointerButton::Primary {
				ev.keep_focus();
			}
		});
		cx.on(el, EventKind::Click, move |st: &mut State, ui, ev| click(st, ui, ev, &id, el));
	}
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let q = m.state::<Q>();
		if force {
			q.props.clear();
		}
		if q.props.get(epoch).is_none() {
			q.props.set(epoch, ());
			true
		} else {
			false
		}
	};
	if props_due {
		let p = Props(node.props());
		let q = m.state::<Q>();
		q.items = parse_items(p);
		q.variant = match p.str("variant") {
			Some("inline") => Variant::Inline,
			Some("list") => Variant::List,
			_ => Variant::Steps,
		};
		q.hint = p.str("hint").map(str::to_owned);
		q.submit = p.str("submit").filter(|s| !s.is_empty()).map(str::to_owned);
		let step = p.count("step").unwrap_or(0);
		if pass.first || step != q.step {
			q.my_step = None;
		}
		q.step = step;
		let answers = p.obj("answers").map_or_default(|a| a.0.clone());
		// A program answer that changed wins over the user's.
		for (k, v) in &answers {
			if q.answers.get(k) != Some(v) {
				q.mine.remove(k);
			}
		}
		for k in q.answers.keys() {
			if !answers.contains_key(k) {
				q.mine.remove(k);
			}
		}
		q.answers = answers;
		q.stale = true;
		cx.ui.set_attr(el, "data-variant", q.variant.name());
		cx.ui.set_attr(el, "role", "form");
	}
	let q = m.state::<Q>();
	if q.stale || q.body.is_none() {
		q.stale = false;
		// Keep the slots holding the inputs: the new body takes them.
		for (_, slot) in &q.kept {
			cx.ui.detach(*slot);
		}
		if let Some(old) = q.body.take() {
			cx.ui.remove(old);
		}
		let body = cx.ui.create(Tag::Div);
		cx.ui.add_class(body, "q-body");
		cx.ui.append(el, body);
		q.slots.clear();
		draw(cx.ui, body, q);
		q.body = Some(body);
	}
	// The `other` inputs of the questions showing their choices.
	let slots = q.slots.clone();
	let mut kids = Vec::new();
	for (qid, slot) in slots {
		let key = format!("{qid}.other");
		let Some(child) = cx
			.doc()
			.children(node)
			.find(|c| Props(c.props()).str("key") == Some(key.as_str()))
		else {
			continue;
		};
		let cid = child.id().to_owned();
		if let Some(kel) = cx.child(&cid) {
			if cx.ui.parent(kel) != Some(slot) {
				cx.ui.append(slot, kel);
			}
			kids.push(cid);
		}
	}
	m.kids = kids;
}

/// Appends a `<tag class>` to `parent`.
fn part(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let el = ui.create(tag);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// Appends a `span.class` holding `text`.
fn text(ui: &mut Document, parent: NodeId, class: &str, text: &str) -> NodeId {
	let el = part(ui, parent, Tag::Span, class);
	ui.append_text(el, text);
	el
}

/// Appends question `id`'s `.q-other` slot to `parent`: the one made
/// before, else a new one.
fn other_slot(ui: &mut Document, parent: NodeId, q: &mut Q, id: &str) {
	let slot = if let Some(&(_, slot)) = q.kept.iter().find(|(k, _)| k == id) {
		ui.append(parent, slot);
		slot
	} else {
		let slot = part(ui, parent, Tag::Div, "q-other");
		q.kept.push((id.to_owned(), slot));
		slot
	};
	q.slots.push((id.to_owned(), slot));
}

/// Tags `el` as a click target doing `kind` with `value`.
fn hit(ui: &mut Document, el: NodeId, kind: &str, value: &str) {
	ui.set_attr(el, "data-qk", kind.to_owned());
	ui.set_attr(el, "data-qv", value.to_owned());
}

/// Draws the body for `q`'s variant.
fn draw(ui: &mut Document, body: NodeId, q: &mut Q) {
	if q.items.is_empty() {
		return;
	}
	let step = q.step();
	match q.variant {
		Variant::Steps => draw_steps(ui, body, q, step),
		Variant::Inline => draw_inline(ui, body, q, step),
		Variant::List => draw_list(ui, body, q, step),
	}
}

/// "2 of 4".
fn count_text(step: usize, n: usize) -> String {
	format!("{} of {n}", step + 1)
}

fn draw_steps(ui: &mut Document, body: NodeId, q: &mut Q, step: usize) {
	let n = q.items.len();
	let it = q.items[step].clone();
	let top = part(ui, body, Tag::Div, "q-top");
	let bar = part(ui, top, Tag::Div, "q-progress");
	ui.set_attr(bar, "role", "progressbar");
	ui.set_attr(bar, "aria-valuemin", "1");
	ui.set_attr(bar, "aria-valuemax", n.to_string());
	ui.set_attr(bar, "aria-valuenow", (step + 1).to_string());
	ui.set_attr(bar, "aria-valuetext", count_text(step, n));
	for i in 0..n {
		let seg = part(ui, bar, Tag::I, "q-seg");
		ui.toggle_class(seg, "on", i <= step);
		ui.toggle_class(seg, "done", i < step && q.answered(&q.items[i].id));
	}
	text(ui, top, "q-count", &count_text(step, n));
	let head = part(ui, body, Tag::Div, "q-head");
	let prompt = text(ui, head, "q-prompt", &it.prompt);
	if it.required {
		let star = text(ui, prompt, "q-req", "*");
		ui.set_attr(star, "aria-hidden", "true");
	}
	if let Some(d) = &it.description {
		text(ui, head, "q-desc", d);
	}
	cards(ui, body, q, &it);
	if it.other.is_some() {
		other_slot(ui, body, q, &it.id);
	}
	let foot = part(ui, body, Tag::Div, "q-foot");
	let answered = q.answered(&it.id);
	let back = btn(ui, foot, &tr!("questions.back"), "quiet", step == 0);
	hit(ui, back, "act", "back");
	part(ui, foot, Tag::Span, "q-fill");
	if !it.required {
		let skip = btn(ui, foot, &tr!("questions.skip"), "quiet", false);
		hit(ui, skip, "act", "skip");
	}
	if step + 1 < n {
		let next = btn(ui, foot, &tr!("questions.next"), "primary", it.required && !answered);
		hit(ui, next, "act", "next");
	} else {
		let label = q
			.submit
			.clone()
			.unwrap_or_else(|| tr!("questions.submit").into_owned());
		let done = btn(ui, foot, &label, "primary", !q.complete());
		hit(ui, done, "act", "submit");
	}
}

/// A `.sf-button` in `parent`.
fn btn(ui: &mut Document, parent: NodeId, label: &str, variant: &str, off: bool) -> NodeId {
	let el = part(ui, parent, Tag::Button, "sf-button");
	let look = button::Look {
		text: label,
		variant: if variant == "primary" {
			"primary"
		} else {
			"quiet"
		},
		size: "sm",
		disabled: off,
		..Default::default()
	};
	button::draw(ui, el, &look);
	ui.toggle_class(el, "off", off);
	el
}

/// Whether `value` is picked in `answer`.
fn picked(answer: Option<&Value>, value: &str) -> bool {
	match answer {
		Some(Value::Array(a)) => a.iter().any(|v| text_of(v).as_deref() == Some(value)),
		Some(v) => text_of(v).as_deref() == Some(value),
		None => false,
	}
}

/// The `1`…`9` keycap of choice `i`.
fn key(ui: &mut Document, parent: NodeId, i: usize, before: Option<NodeId>) {
	if i < 9 {
		let k = ui.create(Tag::Span);
		ui.add_class(k, "q-key");
		ui.insert_before(parent, k, before);
		stencil_kit::Kbd::default()
			.key((i + 1).to_string())
			.mount_into(ui, k);
		ui.set_attr(k, "aria-hidden", "true");
	}
}

/// The choices group of `it`.
fn group(ui: &mut Document, parent: NodeId, it: &Item) -> NodeId {
	let list = part(ui, parent, Tag::Div, "q-choices");
	ui.set_attr(list, "role", if it.multi { "group" } else { "radiogroup" });
	ui.set_attr(list, "aria-label", it.prompt.clone());
	list
}

/// Tags a card or chip with its choice and selection state.
fn choice(ui: &mut Document, row: NodeId, it: &Item, c: &Choice, on: bool) {
	ui.set_attr(row, "role", if it.multi { "checkbox" } else { "radio" });
	ui.set_attr(row, "aria-checked", if on { "true" } else { "false" });
	ui.toggle_class(row, "on", on);
	ui.set_attr(row, "data-qi", it.id.clone());
	hit(ui, row, "choice", &c.value);
}

/// Choice cards: mark, label and detail, keycap.
fn cards(ui: &mut Document, body: NodeId, q: &Q, it: &Item) {
	let list = group(ui, body, it);
	let answer = q.answer(&it.id);
	for (i, c) in it.choices.iter().enumerate() {
		let row = part(ui, list, Tag::Div, "q-choice");
		choice(ui, row, it, c, picked(answer, &c.value));
		let mark = part(ui, row, Tag::Span, "q-mark");
		ui.add_class(mark, if it.multi { "q-box" } else { "q-dot" });
		ui.set_attr(mark, "aria-hidden", "true");
		if it.multi {
			if let Some(icon) = icons::named("check") {
				chips::append_icon(ui, mark, icon);
			}
		} else {
			part(ui, mark, Tag::I, "q-pip");
		}
		let t = part(ui, row, Tag::Span, "q-text");
		text(ui, t, "q-label", &c.label);
		if let Some(d) = &c.detail {
			text(ui, t, "q-detail", d);
		}
		key(ui, row, i, None);
	}
}

/// Keyed chips.
fn chip_row(ui: &mut Document, parent: NodeId, q: &Q, it: &Item) {
	let list = group(ui, parent, it);
	ui.add_class(list, "q-chips");
	let answer = q.answer(&it.id);
	for (i, c) in it.choices.iter().enumerate() {
		let row = ui.mount_component::<stencil_kit::Chip<()>>(
			list,
			stencil_kit::Chip::default()
				.class("q-choice q-chip")
				.label(&c.label)
				.label_slot(true),
		);
		choice(ui, row, it, c, picked(answer, &c.value));
		let label = ui.children(row)[0];
		ui.add_class(label, "q-label");
		key(ui, row, i, Some(label));
		if it.multi {
			let mark = part(ui, row, Tag::Span, "q-tick");
			ui.set_attr(mark, "aria-hidden", "true");
			if let Some(icon) = icons::named("check") {
				chips::append_icon(ui, mark, icon);
			}
		}
	}
}

fn draw_inline(ui: &mut Document, body: NodeId, q: &mut Q, step: usize) {
	let n = q.items.len();
	let it = q.items[step].clone();
	let head = part(ui, body, Tag::Div, "q-head");
	let spark = part(ui, head, Tag::Span, "q-spark");
	ui.set_attr(spark, "aria-hidden", "true");
	if let Some(icon) = icons::named("sparkle") {
		chips::append_icon(ui, spark, icon);
	}
	let prompt = text(ui, head, "q-prompt", &it.prompt);
	if it.required {
		let star = text(ui, prompt, "q-req", "*");
		ui.set_attr(star, "aria-hidden", "true");
	}
	if n > 1 {
		text(ui, head, "q-count", &format!("{}/{n}", step + 1));
	}
	if let Some(d) = &it.description {
		text(ui, body, "q-desc", d);
	}
	chip_row(ui, body, q, &it);
	if it.other.is_some() {
		other_slot(ui, body, q, &it.id);
	}
	let hint = q.hint.clone().unwrap_or_else(|| {
		let k = it.choices.len().min(9);
		let mut parts = Vec::new();
		match k {
			0 => {},
			1 => parts.push(tr!("questions.hint_pick_one").into_owned()),
			_ if it.multi => parts.push(tr!("questions.hint_toggle", count = k)),
			_ => parts.push(tr!("questions.hint_picks", count = k)),
		}
		if it.other.is_some() {
			parts.push(tr!("questions.hint_type_answer").into_owned());
		}
		if !it.required {
			parts.push(tr!("questions.hint_skip").into_owned());
		}
		parts.join(" · ")
	});
	if !hint.is_empty() {
		text(ui, body, "q-hint", &hint);
	}
}

/// The one-line summary of answer `v` to `it`.
fn summary(it: &Item, v: &Value) -> String {
	let label = |s: &str| {
		it.choices
			.iter()
			.find(|c| c.value == s)
			.map_or_else(|| s.to_owned(), |c| c.label.clone())
	};
	match v {
		Value::Array(a) => a
			.iter()
			.filter_map(text_of)
			.map(|s| label(&s))
			.collect::<Vec<_>>()
			.join(", "),
		v => text_of(v).map_or_default(|s| label(&s)),
	}
}

fn draw_list(ui: &mut Document, body: NodeId, q: &mut Q, step: usize) {
	let items = q.items.clone();
	for (i, it) in items.iter().enumerate() {
		let row = part(ui, body, Tag::Div, "q-q");
		let answer = q.answer(&it.id).filter(|v| given(v)).cloned();
		let open = i == step;
		ui.toggle_class(row, "open", open);
		ui.toggle_class(row, "done", answer.is_some());
		ui.set_attr(row, "role", "group");
		ui.set_attr(row, "aria-label", it.prompt.clone());
		let head = part(ui, row, Tag::Div, "q-head");
		if !open {
			hit(ui, head, "open", &i.to_string());
		}
		if answer.is_some() && !open {
			let ok = part(ui, head, Tag::Span, "q-ok");
			ui.set_attr(ok, "aria-label", tr!("questions.answered"));
			if let Some(icon) = icons::named("check") {
				chips::append_icon(ui, ok, icon);
			}
		} else {
			text(ui, head, "q-num", &(i + 1).to_string());
		}
		let prompt = text(ui, head, "q-prompt", &it.prompt);
		if it.required {
			let star = text(ui, prompt, "q-req", "*");
			ui.set_attr(star, "aria-hidden", "true");
		}
		if let (Some(v), false) = (&answer, open) {
			text(ui, head, "q-sum", &summary(it, v));
		}
		if !open {
			continue;
		}
		if let Some(d) = &it.description {
			text(ui, row, "q-desc", d);
		}
		chip_row(ui, row, q, it);
		if it.other.is_some() {
			other_slot(ui, row, q, &it.id);
		}
	}
	let foot = part(ui, body, Tag::Div, "q-foot");
	let done = items.iter().filter(|it| q.answered(&it.id)).count();
	text(ui, foot, "q-count", &tr!("questions.answered_count", done = done, total = items.len()));
	part(ui, foot, Tag::Span, "q-fill");
	let label = q
		.submit
		.clone()
		.unwrap_or_else(|| tr!("questions.submit").into_owned());
	let submit = btn(ui, foot, &label, "primary", !q.complete());
	hit(ui, submit, "act", "submit");
}

fn q_state<'a>(st: &'a mut State, id: &str) -> Option<&'a mut Q> {
	st.nodes.get_mut(id)?.state.as_mut()?.downcast_mut::<Q>()
}

/// A click anywhere in questionnaire `id` (element `root`).
fn click(st: &mut State, ui: &Document, ev: &mut Event, id: &str, root: NodeId) {
	let Some(at) = ui
		.inclusive_ancestors(ev.target)
		.take_while(|&n| n != root)
		.find(|&n| ui.attr(n, "data-qk").is_some())
	else {
		return;
	};
	ev.stop();
	let get = |name: &str| {
		ui.attr(at, name)
			.and_then(|v| v.text())
			.map_or_default(|v| v.into_owned())
	};
	let (kind, value, item) = (get("data-qk"), get("data-qv"), get("data-qi"));
	if !st.host.listens || ui.has_class(at, "off") {
		return;
	}
	let Some(q) = q_state(st, id) else { return };
	let step = q.step();
	let Some(cur) = q.items.get(step).map(|it| it.id.clone()) else {
		return;
	};
	let out = match kind.as_str() {
		"choice" => {
			let Some(it) = q.items.iter().find(|it| it.id == item) else {
				return;
			};
			let next = if it.multi {
				let mut have: Vec<Value> = match q.answer(&item) {
					Some(Value::Array(a)) => a.clone(),
					_ => Vec::new(),
				};
				if let Some(i) = have
					.iter()
					.position(|v| text_of(v).as_deref() == Some(&value))
				{
					have.remove(i);
				} else {
					have.push(Value::String(value));
				}
				Value::Array(have)
			} else {
				Value::String(value)
			};
			if q.answer(&item) == Some(&next) {
				return;
			}
			q.mine.insert(item.clone(), next.clone());
			json!({ "ev": "change", "id": id, "item": item, "value": next })
		},
		"open" => {
			let Ok(i) = value.parse::<usize>() else {
				return;
			};
			let Some(it) = q.items.get(i) else { return };
			let item = it.id.clone();
			q.my_step = Some(i);
			json!({ "ev": "select", "id": id, "item": item })
		},
		"act" => {
			let required = q.items[step].required;
			match value.as_str() {
				"back" if step > 0 => q.my_step = Some(step - 1),
				"next" if required && !q.answered(&cur) => return,
				"skip" if required => return,
				"next" | "skip" if step + 1 < q.items.len() => q.my_step = Some(step + 1),
				"next" | "skip" => {},
				"submit" if !q.complete() => return,
				"submit" => {
					let all = q.all();
					st.event(json!({ "ev": "action", "id": id, "act": "submit", "value": all }));
					return;
				},
				_ => return,
			}
			json!({ "ev": "action", "id": id, "act": value, "item": cur })
		},
		_ => return,
	};
	q.stale = true;
	st.event(out);
	st.redraw(id);
}

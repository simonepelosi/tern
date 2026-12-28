//! What stands over the chat: the question the agent waits on, docked over
//! the composer, and the sheets the user opens (models, thinking, agents, the
//! command list) or the agent does (a plan to approve).
//!
//! Roles and keys are those Tern's needs-you reading looks for
//! (`omp.overlay.permission`, `omp.overlay.ask`, `omp.overlay.planReview`,
//! `omp.actions` with a `deny`, `submit`, `cancel` or `approve` button), so
//! its banner, notification and Live Activity can answer too.

use serde_json::{Value, json};
use tern_sdk::{
	Key, Node,
	ui::{self, Actions},
};

use super::{
	Msg,
	draft::Draft,
	view::{COMMANDS, EFFORTS, INPUT, MODELS},
};

/// What the user answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Answer {
	/// Yes, this once.
	Allow,
	/// Yes, and to the next ones.
	Always,
	/// No, or closed without an answer.
	Deny,
	/// Option `0` of a question.
	Pick(usize),
	/// Not like this: change the plan.
	Refine,
	/// Keep the plan for later.
	Save,
}

/// What a node of a dialog or a sheet reported.
#[derive(Clone, Debug)]
pub(super) enum Act {
	/// A row was selected, by its id.
	Select(String),
	/// A row was picked, by its id.
	Activate(String),
	/// A button was pressed, by its name.
	Press(String),
}

// ---------------------------------------------------------------- questions

/// A question the agent waits on.
pub(super) struct Dialog {
	/// Its key, unique: a press still on its way must not land on the next.
	pub(super) key:      String,
	/// The question, Markdown.
	pub(super) question: String,
	/// What it asks for.
	pub(super) kind:     Asks,
}

/// What a question asks for.
pub(super) enum Asks {
	/// Leave to run this command.
	Run(String),
	/// One of these (label, detail).
	Choice {
		/// The options.
		options: &'static [(&'static str, &'static str)],
		/// The row the keys are on.
		at:      usize,
		/// The option chosen so far.
		picked:  Option<usize>,
	},
}

/// A button of a dialog.
struct Button {
	/// Its key and what it reports.
	act:     &'static str,
	/// Its label.
	label:   &'static str,
	/// The key that presses it.
	key:     &'static str,
	/// Whether it is the one Enter presses.
	primary: bool,
}

/// The row of `buttons` under dialog `key`.
fn actions(key: &str, buttons: &[Button]) -> Node<Msg> {
	ui::row()
		.key("actions")
		.role("omp.actions")
		.align("center")
		.gap("sm")
		.child(ui::spacer().key("fill").grow(1.0))
		.children(buttons.iter().map(|button| {
			let row = ui::row()
				.key(button.act)
				.role("omp.btn")
				.align("center")
				.gap("xs")
				.title(button.label)
				.on_click(Msg::Dialog(key.to_owned(), Act::Press(button.act.to_owned())))
				.child(ui::text(button.label).key("label"))
				.child(ui::kbd([button.key]).key("key"));
			if button.primary {
				row.tone("accent")
			} else {
				row
			}
		}))
		.into()
}

impl Dialog {
	/// What the terminal's status report says it waits for.
	pub(super) const fn waits_for(&self) -> &'static str {
		match self.kind {
			Asks::Run(_) => "permission",
			Asks::Choice { .. } => "question",
		}
	}

	/// Its node.
	pub(super) fn node(&self) -> Node<Msg> {
		let question = ui::md(self.question.as_str())
			.key("question")
			.role("omp.ask.question");
		match &self.kind {
			Asks::Run(command) => ui::col()
				.key(self.key.as_str())
				.role("omp.overlay.permission")
				.child(
					ui::col()
						.key("body")
						.gap("md")
						.child(question)
						.child(ui::code(command.as_str()).key("detail").lang("bash")),
				)
				.child(actions(&self.key, &[
					Button { act: "deny", label: "Deny", key: "escape", primary: false },
					Button { act: "always", label: "Always allow", key: "2", primary: false },
					Button { act: "allow", label: "Allow", key: "enter", primary: true },
				]))
				.into(),
			Asks::Choice { options, picked, .. } => {
				let (select, activate) = (self.key.clone(), self.key.clone());
				let list = ui::list()
					.key("options")
					.role("omp.ask.options")
					.on_select(move |row| Msg::Dialog(select.clone(), Act::Select(row.to_owned())))
					.on_activate(move |row| Msg::Dialog(activate.clone(), Act::Activate(row.to_owned())))
					.children(options.iter().enumerate().map(|(i, (label, detail))| {
						let item = ui::item(vec![ui::span(*label)])
							.key(i)
							.role("omp.ask.option")
							.detail(ui::span(*detail));
						if *picked == Some(i) {
							item.tone("success")
						} else {
							item
						}
					}));
				ui::col()
					.key(self.key.as_str())
					.role("omp.overlay.ask")
					.child(
						ui::col()
							.key("body")
							.role("omp.ask.form")
							.child(question)
							.child(list),
					)
					.child(actions(&self.key, &[
						Button { act: "cancel", label: "Skip", key: "escape", primary: false },
						Button { act: "submit", label: "Submit", key: "enter", primary: true },
					]))
					.into()
			},
		}
	}

	/// The row the keys are on, for the focus, under dialog node `id`.
	pub(super) fn focus(&self, id: &str) -> Option<String> {
		match self.kind {
			Asks::Run(_) => None,
			Asks::Choice { at, .. } => Some(format!("{id}.{}.body.options.{at}", self.key)),
		}
	}

	/// A key: the answer it gives, if any.
	pub(super) fn key(&mut self, key: &Key) -> Option<Answer> {
		let digit = key.name.parse::<usize>().ok().filter(|_| !key.ctrl);
		if key.is("escape") {
			return Some(Answer::Deny);
		}
		match &mut self.kind {
			Asks::Run(_) => match (key.name.as_str(), digit) {
				("enter" | "y", _) | (_, Some(1)) => Some(Answer::Allow),
				("n", _) => Some(Answer::Deny),
				("a", _) | (_, Some(2)) => Some(Answer::Always),
				_ => None,
			},
			Asks::Choice { options, at, picked } => {
				if key.is("enter") {
					return Some(Answer::Pick(picked.unwrap_or(*at)));
				}
				*at = moved(key, *at, options.len()).unwrap_or(*at);
				if key.is("space") {
					*picked = Some(*at);
				} else if let Some(i) = digit.filter(|i| (1..=options.len()).contains(i)) {
					(*at, *picked) = (i - 1, Some(i - 1));
				}
				None
			},
		}
	}

	/// What a node reported: the answer it gives, if any.
	pub(super) fn act(&mut self, act: &Act) -> Option<Answer> {
		match (act, &mut self.kind) {
			(Act::Press(name), Asks::Run(_)) => match name.as_str() {
				"allow" => Some(Answer::Allow),
				"always" => Some(Answer::Always),
				"deny" => Some(Answer::Deny),
				_ => None,
			},
			(Act::Press(name), Asks::Choice { at, picked, .. }) => match name.as_str() {
				"submit" => Some(Answer::Pick(picked.unwrap_or(*at))),
				"cancel" => Some(Answer::Deny),
				_ => None,
			},
			(Act::Select(row) | Act::Activate(row), Asks::Choice { options, at, picked }) => {
				if let Some(i) = leaf(row).parse().ok().filter(|i| *i < options.len()) {
					(*at, *picked) = (i, Some(i));
				}
				None
			},
			_ => None,
		}
	}
}

/// The last part of a node id: its key.
fn leaf(id: &str) -> &str {
	id.rsplit('.').next().unwrap_or(id)
}

/// Where ↑ or ↓ goes from row `at` of `count`.
fn moved(key: &Key, at: usize, count: usize) -> Option<usize> {
	match key.name.as_str() {
		"up" => Some((at + count - 1) % count),
		"down" => Some((at + 1) % count),
		_ => None,
	}
}

// ---------------------------------------------------------------- sheets

/// A sheet over the pane.
pub(super) enum Sheet {
	/// The models, the thinking levels or the subagents to pick from.
	Picker(Picker),
	/// A plan to approve.
	Plan(PlanReview),
}

/// What a sheet asks of the chat.
pub(super) enum Step {
	/// Nothing more.
	Stay,
	/// Close it.
	Close,
	/// Close it: this row was picked.
	Picked(Picks, String),
	/// Close it: the plan was answered so.
	Answered(Answer),
	/// Put the plan on the clipboard.
	Copy(String),
}

/// What a picker picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Picks {
	/// The model.
	Model,
	/// How long it thinks.
	Effort,
	/// The subagent to look at.
	Agent,
}

/// A list to pick from.
pub(super) struct Picker {
	/// What it picks.
	picks:   Picks,
	/// The rows: id, label, detail.
	rows:    Vec<(String, String, String)>,
	/// The row in use now.
	current: Option<String>,
	/// The row the keys are on.
	at:      usize,
	/// What was typed to find one.
	query:   String,
}

impl Picker {
	/// The models, `current` in use.
	pub(super) fn models(current: &str) -> Self {
		let rows = MODELS
			.iter()
			.map(|model| (model.id, model.name, model.detail));
		Self::new(Picks::Model, rows, Some(current))
	}

	/// The thinking levels, `current` in use.
	pub(super) fn efforts(current: &str) -> Self {
		let rows = EFFORTS.iter().map(|level| {
			let detail = match *level {
				"off" => "Answers at once",
				"low" => "A glance first",
				"medium" => "Thinks before it answers",
				"high" => "Thinks it through",
				_ => "Takes all the time the script has",
			};
			(*level, *level, detail)
		});
		Self::new(Picks::Effort, rows, Some(current))
	}

	/// The subagents: name and task.
	pub(super) fn agents<'a>(agents: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
		Self::new(Picks::Agent, agents.map(|(name, task)| (name, name, task)), None)
	}

	fn new<'a>(
		picks: Picks,
		rows: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
		current: Option<&str>,
	) -> Self {
		let rows: Vec<_> = rows
			.map(|(id, label, detail)| (id.to_owned(), label.to_owned(), detail.to_owned()))
			.collect();
		let at = rows
			.iter()
			.position(|row| Some(row.0.as_str()) == current)
			.unwrap_or(0);
		Self { picks, rows, current: current.map(str::to_owned), at, query: String::new() }
	}

	/// The rows the query leaves.
	fn shown(&self) -> Vec<&(String, String, String)> {
		let query = self.query.to_lowercase();
		self
			.rows
			.iter()
			.filter(|row| row.1.to_lowercase().contains(&query))
			.collect()
	}

	/// Its node.
	fn node(&self) -> Node<Msg> {
		let (title, noun, icon) = match self.picks {
			Picks::Model => ("Models", "models", "cpu"),
			Picks::Effort => ("Thinking", "levels", "brain"),
			Picks::Agent => ("Agents", "subagents", "users"),
		};
		let shown = self.shown();
		let items: Vec<Value> = self
			.rows
			.iter()
			.map(|(id, label, detail)| json!({ "id": id, "label": label, "detail": detail }))
			.collect();
		let order: Vec<&str> = shown.iter().map(|row| row.0.as_str()).collect();
		let sheet = |act: Act| Msg::Sheet(act);
		let mut picker = ui::picker()
			.key("picker")
			.prop("title", title)
			.prop("icon", icon)
			.prop("noun", noun)
			.prop("placeholder", format!("Search {noun}…"))
			.prop("size", "md")
			.prop("layout", "rows")
			.prop("state", "ready")
			.prop("query", &self.query)
			.prop("items", items)
			.prop("total", self.rows.len())
			.prop("selected", shown.get(self.at).map(|row| &row.0))
			.prop("current", self.current.iter().collect::<Vec<_>>())
			.prop("empty", format!("No {noun} match"))
			.prop("order", order)
			.prop(
				"actions",
				json!([
					{ "id": "use", "label": "Select", "keys": ["enter"], "primary": true },
					{ "id": "close", "label": "Close", "keys": ["esc"], "end": true },
				]),
			)
			.on_select(move |row| sheet(Act::Select(row.to_owned())))
			.on_activate(move |row| sheet(Act::Activate(row.to_owned())));
		for act in ["use", "close", "clear"] {
			picker = picker.on_action(act, sheet(Act::Press(act.to_owned())));
		}
		picker.into()
	}

	/// Picks the row the keys are on.
	fn pick(&self) -> Step {
		self
			.shown()
			.get(self.at)
			.map_or(Step::Stay, |row| Step::Picked(self.picks, row.0.clone()))
	}

	fn key(&mut self, key: &Key) -> Step {
		let count = self.shown().len();
		match key.name.as_str() {
			"escape" => return Step::Close,
			"enter" => return self.pick(),
			"up" | "down" if count > 0 => {
				self.at = moved(key, self.at, count).unwrap_or(self.at);
			},
			"backspace" => {
				self.query.pop();
				self.at = 0;
			},
			_ => {
				if let Some(typed) = key.typed() {
					self.query.push_str(typed);
					self.at = 0;
				}
			},
		}
		Step::Stay
	}

	fn act(&mut self, act: &Act) -> Step {
		match act {
			Act::Select(id) | Act::Activate(id) => {
				if let Some(at) = self.shown().iter().position(|row| row.0 == *id) {
					self.at = at;
					if matches!(act, Act::Activate(_)) {
						return self.pick();
					}
				}
			},
			Act::Press(name) => match name.as_str() {
				"use" => return self.pick(),
				"clear" => self.query.clear(),
				_ => return Step::Close,
			},
		}
		Step::Stay
	}
}

/// A plan the user reads and answers.
pub(super) struct PlanReview {
	/// Its title.
	pub(super) title:    String,
	/// Its sections: heading and Markdown under it.
	pub(super) sections: Vec<(&'static str, String)>,
	/// The answer the keys are on.
	pub(super) at:       usize,
	/// The section picked in the contents.
	pub(super) section:  usize,
}

/// The ways out of a plan, the first the default.
const EXITS: [(&str, Answer); 3] = [
	("Approve and execute", Answer::Allow),
	("Refine plan", Answer::Refine),
	("Save as PLAN.md", Answer::Save),
];

impl PlanReview {
	/// The whole plan as Markdown.
	pub(super) fn markdown(&self) -> String {
		let mut text = format!("# {}\n", self.title);
		for (heading, body) in &self.sections {
			text.push_str(&format!("\n## {heading}\n\n{body}\n"));
		}
		text
	}

	/// Its node.
	fn node(&self) -> Node<Msg> {
		let press = |act: &str| Msg::Sheet(Act::Press(act.to_owned()));
		let list = |key: &str, role: &str| {
			ui::list()
				.key(key)
				.role(role)
				.on_select(|row| Msg::Sheet(Act::Select(row.to_owned())))
				.on_activate(|row| Msg::Sheet(Act::Activate(row.to_owned())))
		};
		const BODY: &str = "layer.plan.body";
		let contents = list("toc", "omp.plan.toc")
			.selected(format!("{BODY}.split.sidebar.toc.h{}", self.section))
			.children(self.sections.iter().enumerate().map(|(i, (heading, _))| {
				ui::item(*heading)
					.key(format!("h{i}"))
					.role("omp.plan.toc.depth0")
			}));
		let exits = list("options", "omp.plan.options")
			.tone("accent")
			.selected(format!("{BODY}.options.o{}", self.at))
			.children(
				EXITS
					.iter()
					.enumerate()
					.map(|(i, (label, _))| ui::item(*label).key(format!("o{i}"))),
			);
		let button = |act: &str, label: &str| {
			ui::row()
				.key(act)
				.role("omp.btn")
				.gap("xs")
				.align("center")
				.title(label)
				.on_click(press(act))
				.child(ui::text(label).key("label"))
		};
		ui::overlay()
			.key("plan")
			.role("omp.overlay.planReview")
			.prop("anchor", "center")
			.prop("size", "lg")
			.prop("modal", true)
			.head(self.title.as_str())
			.actions(Actions::new().outside("close"))
			.on_action("close", press("close"))
			.child(
				ui::col()
					.key("body")
					.gap("md")
					.child(
						ui::row()
							.key("tools")
							.role("omp.plan.tools")
							.gap("sm")
							.align("center")
							.justify("end")
							// The phone finds it by this name.
							.child(button("copyPlan", "Copy").actions(Actions::new().click("copyPlan"))),
					)
					.child(
						ui::row()
							.key("split")
							.gap("lg")
							.align("start")
							.child(ui::col().key("sidebar").shrink(0.0).child(contents))
							.child(
								ui::col()
									.key("body")
									.role("omp.plan.body")
									.grow(1.0)
									.gap("md")
									.children(self.sections.iter().enumerate().map(
										|(i, (heading, body))| {
											ui::md(format!("## {heading}\n\n{body}")).key(format!("s{i}"))
										},
									)),
							),
					)
					.child(
						ui::text(ui::span("Plan mode — next step").style("muted"))
							.key("prompt")
							.role("omp.plan.prompt"),
					)
					.child(
						ui::md(format!("Approve the plan “{}”?", self.title))
							.key("question")
							.role("omp.ask.question")
							.hidden(true),
					)
					.child(exits)
					// Unseen: the buttons a notification or Lock Screen clicks.
					.child(
						ui::row()
							.key("actions")
							.role("omp.actions")
							.hidden(true)
							.child(button("deny", "Not now"))
							.child(button("approve", "Approve")),
					),
			)
			.into()
	}

	fn key(&mut self, key: &Key) -> Step {
		match key.name.as_str() {
			"escape" => Step::Answered(Answer::Deny),
			"enter" => Step::Answered(EXITS[self.at].1.clone()),
			"c" => Step::Copy(self.markdown()),
			_ => {
				self.at = moved(key, self.at, EXITS.len()).unwrap_or(self.at);
				Step::Stay
			},
		}
	}

	fn act(&mut self, act: &Act) -> Step {
		match act {
			Act::Press(name) => match name.as_str() {
				"approve" => Step::Answered(Answer::Allow),
				"copyPlan" => Step::Copy(self.markdown()),
				_ => Step::Answered(Answer::Deny),
			},
			Act::Select(row) | Act::Activate(row) => {
				let row = leaf(row);
				let at = |prefix, count| {
					let at: usize = row.strip_prefix(prefix)?.parse().ok()?;
					(at < count).then_some(at)
				};
				if let Some(at) = at('o', EXITS.len()) {
					self.at = at;
					if matches!(act, Act::Activate(_)) {
						return Step::Answered(EXITS[at].1.clone());
					}
				} else if let Some(section) = at('h', self.sections.len()) {
					self.section = section;
				}
				Step::Stay
			},
		}
	}
}

impl Sheet {
	/// Its node, for the `layer`.
	pub(super) fn node(&self) -> Node<Msg> {
		match self {
			Self::Picker(picker) => picker.node(),
			Self::Plan(plan) => plan.node(),
		}
	}

	/// A key.
	pub(super) fn key(&mut self, key: &Key) -> Step {
		match self {
			Self::Picker(picker) => picker.key(key),
			Self::Plan(plan) => plan.key(key),
		}
	}

	/// What one of its nodes reported.
	pub(super) fn act(&mut self, act: &Act) -> Step {
		match self {
			Self::Picker(picker) => picker.act(act),
			Self::Plan(plan) => plan.act(act),
		}
	}
}

// ---------------------------------------------------------------- completion

/// The commands or files that finish what is being typed.
#[derive(Default)]
pub(super) struct Completion {
	/// What each row puts in place of the word typed, and its detail.
	rows:  Vec<(String, &'static str)>,
	/// The bytes of the word typed.
	typed: usize,
	/// The row the keys are on.
	at:    usize,
	/// The text it was last looked up for.
	asked: String,
}

impl Completion {
	/// Looks again when the text before the caret changed; `files` lists the
	/// files `@` can name.
	pub(super) fn update(&mut self, draft: &Draft, files: impl FnOnce() -> Vec<String>) {
		/// Most rows shown.
		const ROWS: usize = 20;
		let before = draft.before();
		if self.asked == before {
			return;
		}
		before.clone_into(&mut self.asked);
		self.rows.clear();
		self.at = 0;
		if let Some(name) = before.strip_prefix('/')
			&& !name.contains(char::is_whitespace)
		{
			self.typed = before.len();
			self.rows = COMMANDS
				.iter()
				.filter(|(command, _)| command.starts_with(name))
				.map(|(command, what)| (format!("/{command}"), *what))
				.collect();
			return;
		}
		let word = before
			.rsplit(char::is_whitespace)
			.next()
			.unwrap_or_default();
		if let Some(name) = word.strip_prefix('@') {
			let name = name.to_lowercase();
			self.typed = word.len();
			self.rows = files()
				.into_iter()
				.filter(|file| file.to_lowercase().contains(&name))
				.take(ROWS)
				.map(|file| (format!("@{file}"), ""))
				.collect();
		}
	}

	/// Whether it shows.
	pub(super) const fn is_open(&self) -> bool {
		!self.rows.is_empty()
	}

	/// Hides it until the text changes.
	pub(super) fn dismiss(&mut self) {
		self.rows.clear();
	}

	/// Moves to the row whose id ends in `row`.
	pub(super) fn select(&mut self, row: &str) {
		if let Some(at) = leaf(row).parse().ok().filter(|at| *at < self.rows.len()) {
			self.at = at;
		}
	}

	/// ↑ or ↓; whether `key` was one.
	pub(super) fn moved(&mut self, key: &Key) -> bool {
		let to = moved(key, self.at, self.rows.len());
		self.at = to.unwrap_or(self.at);
		to.is_some()
	}

	/// Puts its row in `draft`; whether that makes it a whole command.
	pub(super) fn accept(&mut self, draft: &mut Draft) -> bool {
		let Some((text, _)) = self.rows.get(self.at) else {
			return false;
		};
		draft.complete(self.typed, &format!("{text} "));
		let command = text.starts_with('/');
		self.asked = draft.before().to_owned();
		self.rows.clear();
		command
	}

	/// Its node, for the `layer`.
	pub(super) fn node(&self) -> Option<Node<Msg>> {
		const LIST: &str = "layer.complete.select.list";
		self.is_open().then(|| {
			let list = ui::list()
				.key("list")
				.max_lines(8)
				.selected(format!("{LIST}.{}", self.at))
				.on_select(|row| Msg::Complete(Act::Select(row.to_owned())))
				.on_activate(|row| Msg::Complete(Act::Activate(row.to_owned())))
				.children(self.rows.iter().enumerate().map(|(i, (text, detail))| {
					let item = ui::item(&text[1..]).key(i);
					if detail.is_empty() {
						item.icon("file")
					} else {
						item.icon("slash").detail(ui::span(*detail).style("dim"))
					}
				}));
			ui::overlay()
				.key("complete")
				.role("omp.autocomplete")
				.anchor(ui::Anchor::Caret(INPUT.to_owned()))
				.child(ui::col().key("select").role("omp.select").child(list))
				.into()
		})
	}
}

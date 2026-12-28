//! What the chat looks like: omp's nodes and roles, so Tern draws and reads
//! the pane as an omp session (its composer, tool cards, tray, questions).

use serde_json::{Value, json};
use tern_sdk::{
	Node,
	ui::{self, Actions, ToolPreview, Transition},
	wire::Edit,
};

use super::{
	Msg,
	draft::{Attached, Draft, Prompt},
};

/// The levels of the thinking control, least first.
pub(super) const EFFORTS: [&str; 5] = ["off", "low", "medium", "high", "max"];

/// The composer field's node id.
pub(super) const INPUT: &str = "dock.composer.editor.line.input";

/// A model the picker offers.
pub(super) struct Model {
	/// Its id.
	pub(super) id:     &'static str,
	/// Its name.
	pub(super) name:   &'static str,
	/// What the picker says under it.
	pub(super) detail: &'static str,
}

/// The models: all of them the same script, under names nobody sells.
pub(super) const MODELS: [Model; 3] = [
	Model {
		id:     "demo/make-believe",
		name:   "Make-Believe 1",
		detail: "Scripted answers at an easy pace",
	},
	Model {
		id:     "demo/make-believe-swift",
		name:   "Make-Believe 1 Swift",
		detail: "The same script, twice as fast",
	},
	Model {
		id:     "demo/make-believe-grand",
		name:   "Make-Believe 1 Grand",
		detail: "The same script, taking its time",
	},
];

/// A slash command: its name and what it does.
pub(super) const COMMANDS: [(&str, &str); 6] = [
	("help", "What the demo agent can do"),
	("model", "Switch between the demo models"),
	("effort", "Set how long the agent thinks"),
	("clear", "Start a new conversation"),
	("compact", "Fold the conversation into a summary"),
	("exit", "Leave the demo agent"),
];

/// Milliseconds as a short duration.
pub(super) fn duration(ms: u64) -> String {
	match ms {
		..1_000 => format!("{ms}ms"),
		..60_000 => format!("{}.{}s", ms / 1_000, ms % 1_000 / 100),
		_ => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1_000),
	}
}

/// Bytes as a short size.
pub(super) fn size(bytes: u64) -> String {
	match bytes {
		..1_000 => format!("{bytes} B"),
		..1_000_000 => format!("{} KB", bytes / 1_000),
		_ => format!("{}.{} MB", bytes / 1_000_000, bytes % 1_000_000 / 100_000),
	}
}

/// The grammar of the file at `path`.
fn lang(path: &str) -> &'static str {
	match path.rsplit('.').next() {
		Some("py") => "python",
		Some("md") => "markdown",
		_ => "text",
	}
}

// ---------------------------------------------------------------- transcript

/// The card a session opens with.
pub(super) fn welcome() -> Node<Msg> {
	ui::card()
		.key("welcome")
		.role("omp.welcome")
		.child(
			ui::row()
				.key("lockup")
				.role("omp.welcome.lockup")
				.align("center")
				.gap("md")
				.child(
					ui::image()
						.key("logo")
						.role("omp.welcome.logo")
						.prop("builtin", "omp")
						.prop("alt", "omp")
						.prop("w", 128),
				)
				.child(
					ui::col()
						.key("mark")
						.role("omp.welcome.mark")
						.child(
							ui::text(ui::span("omp").style("strong"))
								.key("name")
								.role("omp.welcome.wordmark")
								.wrap("none"),
						)
						.child(
							ui::text(ui::span("demo agent · scripted, works offline").style("dim"))
								.key("version")
								.role("omp.welcome.version")
								.wrap("none"),
						),
				),
		)
		.child(
			ui::row()
				.key("tip")
				.role("omp.welcome.tip")
				.align("start")
				.gap("sm")
				.child(
					ui::icon("lightbulb")
						.key("icon")
						.role("omp.welcome.tip-icon"),
				)
				.child(
					ui::text(
						"I'm the demo agent. I follow a script, but the files I change here are real. \
						 Connect a computer to work with the real omp.",
					)
					.key("text")
					.role("omp.welcome.tip-text")
					.wrap("word"),
				),
		)
		.into()
}

/// Prompts to tap, sent as they read.
pub(super) fn suggestions(key: &str, prompts: &[(&str, &str)]) -> Node<Msg> {
	let items: Vec<Value> = prompts
		.iter()
		.map(|(text, icon)| json!({ "id": text, "text": text, "icon": icon }))
		.collect();
	ui::suggestions()
		.key(key)
		.prop("items", items)
		.on_activate(|text| Msg::Send(text.to_owned()))
		.into()
}

/// The user's message `id`, sent at `time`.
pub(super) fn user(id: u64, prompt: &Prompt, time: &str) -> Node<Msg> {
	let tool = |key: &str, title: &str, act: &str, msg: Msg| {
		ui::icon(key)
			.key(key)
			.role("omp.user.tool")
			.title(title)
			.aria(title)
			.actions(Actions::new().click(act))
			.on_click(msg)
	};
	let mut card = ui::card()
		.key(format!("u{id}"))
		.role("omp.user")
		.tone("user")
		.prop(
			"actions",
			json!({ "hold": [
				{ "id": "copy-message", "label": "Copy message", "icon": "copy" },
				{ "id": "edit-turn", "label": "Edit & resend", "icon": "edit", "detail": "To composer" },
				{ "id": "retry-turn", "label": "Retry turn", "icon": "refresh" },
			] }),
		)
		.on_action("copy-message", Msg::Copy(id))
		.on_action("edit-turn", Msg::Rewind { id, resend: false })
		.on_action("retry-turn", Msg::Rewind { id, resend: true })
		.child(
			ui::row()
				.key("tools")
				.role("omp.user.tools")
				.gap("xs")
				.align("center")
				.child(tool("copy", "Copy message", "copy-message", Msg::Copy(id)))
				.child(tool("edit", "Edit & resend", "edit-turn", Msg::Rewind { id, resend: false }))
				.child(ui::text("·").key("dot"))
				.child(
					ui::text(ui::span(time).style("dim mono"))
						.key("time")
						.role("omp.user.time"),
				),
		);
	let (pictures, others): (Vec<_>, Vec<_>) =
		prompt.files.iter().partition(|file| file.blob.is_some());
	if !pictures.is_empty() {
		card = card.child(
			ui::row()
				.key("images")
				.role("omp.user.images")
				.gap("sm")
				.wrap(true)
				.align("start")
				.children(pictures.into_iter().map(|file| {
					ui::image()
						.key(file.id)
						.role("omp.user.image")
						.blob(file.blob.as_deref().unwrap_or_default())
						.prop("alt", file.name())
						.prop("title", file.name())
				})),
		);
	}
	if !others.is_empty() {
		card = card.child(
			ui::row()
				.key("files")
				.role("omp.user.attachments")
				.gap("sm")
				.wrap(true)
				.children(others.into_iter().map(|file| pill(file))),
		);
	}
	if !prompt.text.trim().is_empty() {
		card = card.child(ui::md(prompt.text.as_str()).key("text"));
	}
	card.into()
}

/// A reply of the agent, `key` in its transcript.
pub(super) fn reply(key: &str, parts: &[Node<Msg>]) -> Node<Msg> {
	ui::col()
		.key(key)
		.role("omp.assistant")
		.children(parts.iter().cloned())
		.into()
}

/// Text of a reply; `live` while it is being written.
pub(super) fn prose(key: &str, text: &str, live: bool) -> Node<Msg> {
	let node = ui::md(text).key(key);
	if live { node.stream(true) } else { node }.into()
}

/// A thought while it is had.
pub(super) fn thinking(key: &str, text: &str) -> Node<Msg> {
	let head = ui::row()
		.gap("sm")
		.child(
			ui::spinner()
				.key("spin")
				.role("omp.thinking.spin")
				.style("starburst"),
		)
		.child(ui::text(ui::span("Thinking").style("muted")).key("label"))
		.child(ui::elapsed().key("age").format("short").age(0));
	ui::section()
		.key(key)
		.role("omp.thinking.live")
		.collapsible(true)
		.collapsed(false)
		.head(Node::from(head))
		.child(ui::md(text).key("body").stream(true))
		.into()
}

/// A thought that took `took` ms, folded.
pub(super) fn thought(key: &str, text: &str, took: u64) -> Node<Msg> {
	let head: ui::TextNode<Msg> =
		ui::text(ui::span(format!("Thought for {}", duration(took))).style("muted"));
	ui::section()
		.key(key)
		.role("omp.thinking")
		.collapsible(true)
		.collapsed(true)
		.head(Node::from(head))
		.prop("took", took.max(1))
		.child(ui::md(text).key("body"))
		.into()
}

/// The line that ends turn `id`.
pub(super) fn footer(id: u64, took: u64) -> Node<Msg> {
	ui::row()
		.key("usage")
		.role("omp.turn.usage")
		.gap("xs")
		.align("center")
		.title("How long this turn took")
		.child(
			ui::icon("copy")
				.key("copy")
				.role("omp.turn.copy")
				.title("Copy reply")
				.aria("Copy reply")
				.actions(Actions::new().click("copy-answer"))
				.on_click(Msg::Copy(id)),
		)
		.child(ui::text("·").key("dot"))
		.child(ui::text(duration(took)).key("text"))
		.into()
}

/// What an interrupted turn ends with.
pub(super) fn interrupted() -> Node<Msg> {
	ui::text(ui::span("Interrupted").style("error"))
		.key("abort")
		.role("omp.assistant.abort")
		.wrap("word")
		.into()
}

/// A line of the program itself.
pub(super) fn notice(key: &str, tone: &str, text: &str) -> Node<Msg> {
	ui::row()
		.key(key)
		.role(format!("omp.notice.{tone}"))
		.tone(tone)
		.gap("sm")
		.align("start")
		.child(ui::icon(tone).key("icon"))
		.child(
			ui::text(text)
				.key("text")
				.wrap("word")
				.grow(1.0)
				.shrink(1.0),
		)
		.into()
}

/// The conversation being folded into a summary, or folded (`summary`).
pub(super) fn compaction(key: &str, summary: Option<&str>) -> Node<Msg> {
	let section = ui::section().key(key).role("omp.compaction");
	let row = ui::row().gap("sm").align("center");
	let Some(summary) = summary else {
		return section
			.head(Node::from(
				row.child(ui::spinner().key("spin").style("starburst"))
					.child(ui::text(ui::span("Compacting context").style("muted")).key("label"))
					.child(ui::elapsed().key("age").format("short").age(0)),
			))
			.into();
	};
	section
		.head(Node::from(row.child(ui::text(ui::span("Compacted").style("muted")).key("label"))))
		.collapsible(true)
		.collapsed(true)
		.child(ui::md(summary).key("summary"))
		.into()
}

// ---------------------------------------------------------------- tool cards

/// Where a tool call stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
	/// Not started: the user is asked first.
	Pending,
	/// At work.
	Running,
	/// Finished.
	Done,
	/// Finished badly.
	Failed,
	/// Stopped, or never allowed.
	Cancelled,
}

impl Stage {
	/// Its name on the wire.
	const fn name(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Running => "running",
			Self::Done => "done",
			Self::Failed => "error",
			Self::Cancelled => "cancelled",
		}
	}
}

/// What a call does.
#[derive(Clone, Debug)]
pub(super) enum Call {
	/// Reads a file.
	Read { path: String, lines: usize },
	/// Lists the files that match.
	Glob { pattern: String, found: Vec<String> },
	/// Changes a file: its unified diff.
	Edit { path: String, diff: String, added: usize, removed: usize },
	/// Writes a new file.
	Write { path: String, text: String },
	/// Runs a command.
	Bash { command: String, intent: String, output: String, exit: Option<i32> },
	/// Keeps a list of what to do.
	Todo { phases: Value, progress: String },
	/// Hands work to subagents, drawn as these rows.
	Task { agents: Vec<Node<Msg>> },
	/// Asked the user something: the options and the one picked.
	Ask { question: String, options: Vec<String>, picked: Option<usize> },
}

/// A tool call as drawn.
#[derive(Clone, Debug)]
pub(super) struct Card {
	/// Its key in the transcript.
	pub(super) key:   String,
	/// What it does.
	pub(super) call:  Call,
	/// Where it stands.
	pub(super) stage: Stage,
	/// `file://` link of the file it is about.
	pub(super) href:  Option<String>,
	/// When it began, in ms since the epoch.
	pub(super) at:    u64,
	/// How long it ran, once settled.
	pub(super) took:  Option<u64>,
}

impl Card {
	/// Its node.
	pub(super) fn node(&self) -> Node<Msg> {
		let (name, title, target, kind) = match &self.call {
			Call::Read { path, .. } => ("read", "Read", path.clone(), "path"),
			Call::Glob { pattern, .. } => ("glob", "Glob", pattern.clone(), "pattern"),
			Call::Edit { path, .. } => ("edit", "Edit", path.clone(), "path"),
			Call::Write { path, .. } => ("write", "Write", path.clone(), "path"),
			Call::Bash { intent, .. } => ("bash", "Bash", intent.clone(), "text"),
			Call::Todo { progress, .. } => ("todo", "Todo", progress.clone(), "text"),
			Call::Task { agents } => ("task", "Task", format!("{} agents", agents.len()), "text"),
			Call::Ask { question, .. } => ("ask", "Ask", question.clone(), "text"),
		};
		let inline = matches!(self.call, Call::Read { .. } | Call::Glob { .. });
		let mut node = ui::tool(name)
			.key(self.key.as_str())
			.role(format!("omp.tool.{name}"))
			.title(title)
			.target(target)
			.target_kind(kind)
			.status(self.stage.name())
			.frame(if inline { "inline" } else { "card" })
			.prop("at", self.at)
			.prop("href", &self.href);
		node = match self.took {
			Some(took) => node.took(took),
			None => node.age(0),
		};
		if self.stage == Stage::Cancelled {
			node = node.note("cancelled");
		}
		if let Call::Task { agents } = &self.call {
			return node
				.collapsible(true)
				.collapsed(false)
				.children(agents.iter().cloned())
				.into();
		}
		let folded = |node: ui::Tool<Msg>, preview: ToolPreview| {
			node.collapsible(true).collapsed(true).preview(preview)
		};
		match &self.call {
			Call::Read { lines, .. } => node.prop("meta", [format!("{lines} lines")]).into(),
			Call::Glob { found, .. } => folded(node, ToolPreview::Lines(0))
				.prop("meta", [format!("{} files", found.len())])
				.prop("preview", "none")
				.child(ui::text(found.join("\n")).key("found").wrap("word"))
				.into(),
			Call::Edit { path, diff, added, removed } => {
				if self.stage != Stage::Running {
					node = node.prop("meta", [format!("+{added} −{removed}")]);
				}
				node
					.collapsible(true)
					.collapsed(false)
					.child(ui::diff().key("diff").lang(lang(path)).text(diff.as_str()))
					.into()
			},
			Call::Write { path, text } => {
				let node = node.prop("meta", [format!("+{} −0", text.lines().count())]);
				folded(node, ToolPreview::Lines(10))
					.child(ui::code(text.as_str()).key("text").lang(lang(path)))
					.into()
			},
			Call::Bash { command, intent, output, exit } => {
				if let Some(code) = exit.filter(|&code| code != 0) {
					node = node.exit(i64::from(code));
				}
				node
					.prop("command", command)
					.intent(intent.as_str())
					.collapsible(true)
					.collapsed(true)
					.prop("preview", "children")
					.child(self.run(command, output, *exit))
					.into()
			},
			Call::Todo { phases, .. } => node
				.child(
					ui::checklist()
						.key("list")
						.mode("full")
						.prop("phases", phases),
				)
				.into(),
			Call::Ask { question, options, picked } => node
				.collapsible(true)
				.collapsed(false)
				.child(ui::md(question.as_str()).key("question"))
				.children(options.iter().enumerate().map(|(i, option)| {
					let on = *picked == Some(i);
					let (role, mark, style) = if on {
						("omp.tool.answer", "✓", "success")
					} else {
						("omp.tool.answer.off", "·", "dim")
					};
					ui::row()
						.key(i)
						.role(role)
						.child(ui::text(ui::span(mark).style(style)).key("mark"))
						.child(ui::text(option.as_str()).key("text"))
				}))
				.into(),
			// Returned above.
			Call::Task { .. } => node.into(),
		}
	}

	/// The box of a command run: the command, its output, how it ended.
	fn run(&self, command: &str, output: &str, exit: Option<i32>) -> Node<Msg> {
		let mut run = ui::col().key("run").role("omp.run").gap("none").child(
			ui::code(command)
				.key("input")
				.role("omp.tool.bash.command")
				.lang("bash")
				.wrap(true)
				.prop("preview", json!({ "lines": 6 })),
		);
		if !output.trim().is_empty() {
			run = run.child(
				ui::ansi(output.trim_end())
					.key("output")
					.role("omp.tool.bash.output")
					.follow(true)
					.preview(10),
			);
		}
		let (word, tone) = match self.stage {
			Stage::Pending => return run.into(),
			Stage::Running => (String::from("Running"), "pending"),
			Stage::Done => (String::from("Done"), "success"),
			Stage::Cancelled => (String::from("Cancelled"), "muted"),
			Stage::Failed => (format!("Exit code {}", exit.unwrap_or(1)), "error"),
		};
		if self.stage == Stage::Failed {
			run = run.tone("error");
		}
		let mut time = ui::elapsed()
			.key("time")
			.role("omp.run.time")
			.format("short");
		time = match self.took {
			Some(took) => time
				.age(i64::try_from(took).unwrap_or(i64::MAX))
				.stopped(took),
			None => time.age(0),
		};
		run.child(
			ui::row()
				.key("foot")
				.role("omp.run.foot")
				.gap("sm")
				.align("center")
				.child(ui::text(word).key("state").role("omp.run.state").tone(tone))
				.child(time),
		)
		.into()
	}
}

// ---------------------------------------------------------------- subagents

/// A subagent's face: its row in the Task card and its card in the tray.
pub(super) struct Face<'a> {
	/// Its name.
	pub(super) name:    &'a str,
	/// What it was asked.
	pub(super) task:    &'a str,
	/// Whether it still works.
	pub(super) running: bool,
	/// Whether it was stopped.
	pub(super) stopped: bool,
	/// The tool it uses and what for, or its result in a line.
	pub(super) doing:   (&'a str, &'a str),
	/// Calls so far.
	pub(super) tools:   u32,
	/// Ms it has worked, or worked in all.
	pub(super) age:     u64,
	/// Its model.
	pub(super) model:   &'a str,
}

impl Face<'_> {
	/// Its row in the Task card.
	pub(super) fn row(&self) -> Node<Msg> {
		let mut row = ui::agent(self.name)
			.key(self.name)
			.agent("task")
			.task(self.task)
			.model(self.model)
			.status(match (self.running, self.stopped) {
				(true, _) => "running",
				(false, true) => "aborted",
				(false, false) => "done",
			});
		let mut stats = json!({ "tools": self.tools });
		if self.running {
			stats["age"] = json!(self.age);
			row = row.prop("tool", json!({ "name": self.doing.0, "intent": self.doing.1 }));
		} else {
			stats["took"] = json!(self.age);
		}
		row.prop("stats", stats).into()
	}

	/// Its card in the tray, which the phone lists its agents from.
	fn card(&self) -> Node<Msg> {
		let (status, tone) = match (self.running, self.stopped) {
			(true, _) => ("running", "accent"),
			(false, true) => ("stopped", "warning"),
			(false, false) => ("done", "success"),
		};
		let mut time = ui::elapsed()
			.key("time")
			.role("omp.tray.time")
			.format("short")
			.age(i64::try_from(self.age).unwrap_or(i64::MAX));
		if !self.running {
			time = time.stopped(self.age);
		}
		let (tool, intent) = self.doing;
		ui::col()
			.key(self.name)
			.role("omp.tray.card")
			.prop("item", "agent")
			.prop("ref", self.name)
			.prop("status", status)
			.prop("look", false)
			.tone(tone)
			.aria(format!("{}, {status}, {intent}", self.name))
			.child(
				ui::row()
					.key("head")
					.role("omp.tray.head")
					.gap("xs")
					.align("center")
					.child(
						ui::text(self.name)
							.key("name")
							.role("omp.tray.name")
							.grow(1.0)
							.wrap("none")
							.truncate("end"),
					)
					.child(time)
					.child(
						ui::row()
							.key("tools")
							.role("omp.tray.tools")
							.align("center")
							.child(ui::text(format!("/{}", self.tools)).key("n").wrap("none"))
							.child(ui::icon("gear").key("icon").tone("muted")),
					),
			)
			.child(
				ui::text(vec![
					ui::span(tool).style("dim"),
					ui::span(" · ").style("dim"),
					ui::span(intent),
				])
				.key("doing")
				.role("omp.tray.doing")
				.wrap("none")
				.truncate("end"),
			)
			.child(
				ui::row().key("meta").role("omp.tray.meta").child(
					ui::text(self.model)
						.key("model")
						.role("omp.tray.model")
						.wrap("none")
						.truncate("end"),
				),
			)
			.into()
	}
}

// ---------------------------------------------------------------- dock

/// What the dock shows.
pub(super) struct Dock<'a> {
	/// The draft.
	pub(super) draft:       &'a Draft,
	/// The field's hint.
	pub(super) placeholder: &'a str,
	/// What the agent is doing and for how many ms, while it works.
	pub(super) busy:        Option<(&'a str, i64)>,
	/// The todo list of the work under way.
	pub(super) todo:        Option<&'a Value>,
	/// Prompts waiting for the turn to end.
	pub(super) queue:       Vec<&'a str>,
	/// The subagents of the conversation.
	pub(super) agents:      Vec<Face<'a>>,
	/// Whether the host draws a tray of them.
	pub(super) tray:        bool,
	/// The subagent shown in place of the conversation.
	pub(super) viewing:     Option<&'a str>,
	/// The model's name.
	pub(super) model:       &'a str,
	/// The thinking level.
	pub(super) effort:      &'a str,
	/// The share of the context used, and its size in tokens.
	pub(super) context:     (f64, u64),
	/// The question over the composer.
	pub(super) dialog:      Option<Node<Msg>>,
	/// Whether the composer folds under the question.
	pub(super) folded:      bool,
}

impl Dock<'_> {
	/// The dock's nodes, top to bottom.
	pub(super) fn nodes(&self) -> Vec<Node<Msg>> {
		let mut nodes = Vec::with_capacity(5);
		if !self.tray && !self.agents.is_empty() {
			nodes.push(self.pill());
		}
		if self.busy.is_some() || self.todo.is_some() || !self.agents.is_empty() {
			nodes.push(self.activity());
		}
		if self.tray && !self.agents.is_empty() {
			nodes.push(
				ui::col()
					.key("tray")
					.role("omp.tray")
					.prop("hub", true)
					.prop("readonly", true)
					.prop("quiet", !self.agents.iter().any(|agent| agent.running))
					.on_action("agents.open", Msg::Agents)
					.on_action_with("tray.open", |a| {
						Msg::View(
							a.value
								.as_ref()
								.and_then(Value::as_str)
								.unwrap_or_default()
								.to_owned(),
						)
					})
					.children(self.agents.iter().map(Face::card))
					.into(),
			);
		}
		if !self.queue.is_empty() && self.viewing.is_none() {
			nodes.push(self.queued());
		}
		let mut column = ui::col().key("composer").transition(Transition::Layout);
		if let Some(dialog) = &self.dialog {
			column = column.child(
				ui::col()
					.key("dialog")
					.role("omp.dock.dialog")
					.motion_key("dialog")
					.child(dialog.clone()),
			);
		}
		nodes.push(column.child(self.composer()).into());
		nodes
	}

	/// The agents' pill of a host without a tray.
	fn pill(&self) -> Node<Msg> {
		let running = self.agents.iter().filter(|agent| agent.running).count();
		ui::row()
			.key("hud")
			.role("omp.hud")
			.justify("end")
			.child(
				ui::row()
					.key("pill")
					.role("omp.hud.pill")
					.align("center")
					.child(
						ui::row()
							.key("agents")
							.role("omp.hud.seg")
							.gap("xs")
							.align("center")
							.title("Subagents")
							.aria("Subagents")
							.actions(Actions::new().click("agents.open"))
							.on_click(Msg::Agents)
							.child(ui::icon("users").key("icon").tone("accent"))
							.child(ui::text(running.to_string()).key("count").wrap("none")),
					),
			)
			.into()
	}

	/// The line that says what goes on.
	fn activity(&self) -> Node<Msg> {
		let mut status = ui::col().key("status").role("omp.hud.status");
		if let Some((label, age)) = self.busy {
			status = status.child(
				ui::row()
					.key("working")
					.role("omp.working")
					.align("center")
					.gap("sm")
					.child(ui::spinner().key("spin").style("starburst").tone("accent"))
					.child(ui::elapsed().key("age").age(age))
					.child(ui::text("·").key("sep").role("omp.working.sep"))
					.child(ui::shimmer(label).key("label").role("omp.working.label"))
					.child(ui::row().key("fill").grow(1.0))
					.child(
						ui::row()
							.key("stop")
							.role("omp.working.stop")
							.gap("xs")
							.align("center")
							.title("Stop  esc")
							.actions(Actions::new().click("interrupt"))
							.on_click(Msg::Stop)
							.child(ui::kbd(["esc"]).key("k"))
							.child(ui::text("Stop").key("t")),
					),
			);
		}
		let mut row = ui::row()
			.key("activity")
			.role("omp.hud.activity")
			.align("center")
			.gap("sm")
			.child(status);
		if let Some(phases) = self.todo {
			row = row.child(
				ui::checklist()
					.key("todo")
					.role("omp.hud.todo")
					.mode("hud")
					.prop("phases", phases),
			);
		}
		row.into()
	}

	/// The prompts that wait.
	fn queued(&self) -> Node<Msg> {
		ui::col()
			.key("queue")
			.role("omp.queue")
			.gap("xs")
			.children(self.queue.iter().enumerate().map(|(i, text)| {
				let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
				let mut row = ui::row()
					.key(i)
					.role("omp.queue.item")
					.align("center")
					.gap("sm")
					.child(ui::icon("corner-down-right").key("icon"))
					.child(
						ui::text(line)
							.key("text")
							.wrap("none")
							.truncate("end")
							.grow(1.0),
					);
				if i == 0 {
					row = row.child(
						ui::row()
							.key("edit")
							.role("omp.queue.edit")
							.gap("xs")
							.align("center")
							.title("Edit")
							.actions(Actions::new().click("queue.edit"))
							.on_click(Msg::Unqueue)
							.child(ui::kbd(["alt", "up"]).key("k"))
							.child(ui::text("Edit").key("t")),
					);
				}
				row
			}))
			.into()
	}

	/// The composer.
	fn composer(&self) -> Node<Msg> {
		let mut editor = ui::col()
			.key("editor")
			.role("omp.editor")
			.prop("markdown", true)
			.prop("foldUnfocused", true)
			.on_action("interrupt", Msg::Stop)
			.on_action("focus:Main", Msg::Back);
		for agent in &self.agents {
			editor =
				editor.on_action(format!("focus:{}", agent.name), Msg::View(agent.name.to_owned()));
		}
		if self.folded {
			editor = editor.prop("folded", true);
		}
		if let Some(name) = self.viewing {
			return editor.child(viewing(name)).into();
		}
		let (share, window) = self.context;
		let percent = (share * 100.0).round();
		editor
			.child(
				ui::meter()
					.key("context")
					.role("omp.composer.context")
					.style("bar")
					.prop("value", share)
					.prop("thresholds", json!({ "warn": 0.6, "bad": 0.85 }))
					.label(format!("{percent}%"))
					.total(format!("{}K", window / 1_000))
					.prop("title", format!("Context {percent}% used")),
			)
			.child(
				ui::row()
					.key("chips")
					.role("omp.composer.chips")
					.gap("sm")
					.wrap(true)
					.hidden(self.draft.files.is_empty())
					.children(self.draft.files.iter().map(chip)),
			)
			.child(
				ui::row()
					.key("line")
					.role("omp.composer.line")
					.align("start")
					.gap("sm")
					.child(
						ui::editor()
							.key("input")
							.text(self.draft.text.as_str())
							.cursor(self.draft.cursor())
							.placeholder(self.placeholder)
							.sendable(true)
							.prop("maxLines", 18)
							.on_edit(|edit: &Edit| Msg::Edit(edit.clone()))
							.on_undo(Msg::Undo)
							.on_focus(Msg::Compose)
							.on_send(|text| Msg::Send(text.to_owned())),
					),
			)
			.child(self.bar())
			.into()
	}

	/// The composer's bottom row.
	fn bar(&self) -> Node<Msg> {
		let bar = ui::row()
			.key("bar")
			.role("omp.composer.bar")
			.align("center")
			.gap("sm")
			.child(
				ui::row()
					.key("model")
					.role("omp.composer.model")
					.gap("xs")
					.align("center")
					.title("Switch model")
					.actions(Actions::new().click("status.model"))
					.on_click(Msg::Model)
					.child(ui::icon("model").key("icon"))
					.child(
						ui::text(ui::span(self.model).style("accent"))
							.key("name")
							.wrap("none"),
					)
					.child(ui::icon("chev").key("chev")),
			)
			.child(
				ui::row()
					.key("effort")
					.role("omp.composer.effort")
					.gap("xs")
					.align("center")
					.title("Thinking effort")
					.actions(Actions::new().click("thinking.cycle"))
					.on_click(Msg::Effort(None))
					.on_action_with("thinking.set", |a| {
						Msg::Effort(a.value.as_ref().and_then(Value::as_str).map(str::to_owned))
					})
					.child(ui::effort(self.effort).key("glyph").prop("levels", EFFORTS))
					.child(ui::text(self.effort).key("level").wrap("none")),
			)
			.child(
				ui::status()
					.key("extras")
					.role("omp.composer.extras")
					.transparent(true)
					.grow(1.0),
			);
		if self.busy.is_some() {
			bar.child(
				ui::text("Stop")
					.key("stop")
					.role("omp.composer.stop")
					.tone("error")
					.title("Stop  esc")
					.actions(Actions::new().click("interrupt"))
					.on_click(Msg::Stop),
			)
		} else {
			bar.child(
				ui::kbd(["enter"])
					.key("send")
					.role("omp.composer.send")
					.title("Send")
					.actions(Actions::new().click("submit"))
					.on_click(Msg::Submit),
			)
		}
		.into()
	}
}

/// The composer's place while a subagent's transcript shows.
fn viewing(name: &str) -> Node<Msg> {
	ui::row()
		.key("focus")
		.role("omp.composer.focus")
		.gap("xs")
		.align("center")
		.title(format!("Viewing subagent {name}"))
		.child(ui::icon("eye").key("icon"))
		.child(ui::text("Viewing").key("label").wrap("none"))
		.child(
			ui::text(name)
				.key("agent")
				.role("omp.composer.agent")
				.wrap("none"),
		)
		.child(
			ui::row()
				.key("exit")
				.role("omp.composer.exit")
				.gap("xs")
				.align("center")
				.title("Back to the main session  esc")
				.actions(Actions::new().click("focus:Main"))
				.on_click(Msg::Back)
				.child(ui::kbd(["escape"]).key("key"))
				.child(ui::text("main").key("text").wrap("none")),
		)
		.into()
}

/// An attached file as a pill.
fn pill(file: &Attached) -> ui::Attachment<Msg> {
	ui::attachment(file.name())
		.key(file.id)
		.variant("pill")
		.size(file.size)
		.prop("path", file.path.to_string_lossy())
		.prop("mime", file.kind.map(|kind| kind.mime()))
}

/// An attached file over the draft, with a way to take it off.
fn chip(file: &Attached) -> Node<Msg> {
	let remove = Msg::Detach(file.id);
	let Some(blob) = &file.blob else {
		return pill(file)
			.role("omp.composer.chip")
			.removable(true)
			.on_action("remove", remove)
			.into();
	};
	let close = ui::icon("x")
		.title("Remove")
		.aria("Remove")
		.on_click(remove);
	ui::card()
		.key(file.id)
		.role("omp.composer.chip")
		.prop("kind", "image")
		.head(file.name())
		.end(close)
		.child(
			ui::image()
				.key("picture")
				.blob(blob.as_str())
				.prop("alt", file.name()),
		)
		.child(ui::text(size(file.size)).key("size").wrap("none"))
		.into()
}

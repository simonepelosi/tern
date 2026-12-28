//! What a pane's program asks of its user, read from its terminal alone.
//!
//! A window turns it into its needs-attention inbox
//! ([`crate::session::Session`], [`Alert`]) and the session daemon into
//! what it tells the clients following it ([`crate::daemon`]), so both
//! read a program the same way: its status reports (OSC 7501), a
//! notification (OSC 9/99/777) from a program that reports none, and the
//! structured approval it waits on (an omp tool asking), with the event
//! that answers it from outside its own buttons ([`Approval::event`]): a
//! notification's, or a phone's Lock Screen through the daemon.

use std::ops::ControlFlow;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use stencil_term::{
	Notification, Screen,
	status::{Record, Records, State, invisible},
	surface::{Document, Kind, Node},
};

use crate::{
	agent_snapshot::{edit_stat, find_node, node_text, role, short_question, summarize_question},
	session::Alert,
};

/// Maximum number of answer options offered directly on a Lock Screen or
/// Live Update.
pub const MAX_OPTIONS: usize = 3;

/// What a pane's program is doing, as far as its user is concerned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AttentionState {
	/// At rest, or it never said.
	#[default]
	Idle,
	/// It says it works (OSC 7501 `working`).
	Working,
	/// It waits on the user: it says it is blocked (OSC 7501 `blocked`),
	/// or, not reporting its status, sent a notification (OSC 9/99/777).
	Waiting,
	/// It says it finished a piece of work (OSC 7501 `done`).
	Finished,
	/// It says it failed and stopped (OSC 7501 `error`).
	Failed,
}

impl AttentionState {
	/// The state of a program whose terminal's current status record
	/// (`stencil_term::Event::Status`) says `state`; `None`: no record.
	pub const fn of(state: Option<State>) -> Self {
		match state {
			Some(State::Blocked) => Self::Waiting,
			Some(State::Done) => Self::Finished,
			Some(State::Error) => Self::Failed,
			Some(state) if state.under_way() => Self::Working,
			_ => Self::Idle,
		}
	}

	/// Its name to scripts, one of those `tern agents` and
	/// `cx.agents:list()` give an agent: a program that finished or failed is
	/// idle again.
	pub const fn agent_state(self) -> &'static str {
		match self {
			Self::Working => "working",
			Self::Waiting => "waiting_input",
			Self::Idle | Self::Finished | Self::Failed => "idle",
		}
	}

	/// How the work of a program idle again ended, when it said so.
	pub const fn outcome(self) -> Option<&'static str> {
		match self {
			Self::Finished => Some("done"),
			Self::Failed => Some("error"),
			Self::Idle | Self::Working | Self::Waiting => None,
		}
	}

	/// The state a notification from the program of `screen` puts it in:
	/// waiting, unless the program reports its status, which then says when
	/// it waits or finished (its notices only repeat it).
	pub fn of_notice(screen: &Screen) -> Option<Self> {
		(!screen.status().reported()).then_some(Self::Waiting)
	}

	/// The inbox alert a program entering it raises; `None` when it does
	/// not call for its user.
	pub const fn alert(self) -> Option<Alert> {
		match self {
			Self::Waiting => Some(Alert::Waiting),
			Self::Finished => Some(Alert::Finished),
			Self::Failed => Some(Alert::Failed),
			Self::Idle | Self::Working => None,
		}
	}
}

/// What a status record says, as the Agents widget and the tab lists show
/// it: its message, else its title (a background job's child record carries
/// only a title); `None` when both are blank.
pub fn record_text(record: &Record) -> Option<&str> {
	record
		.msg
		.as_deref()
		.or(record.title.as_deref())
		.map(str::trim)
		.filter(|text| !text.is_empty())
}

/// What `read` takes from `records` in `state`: from the root record (the
/// program itself), else from the most recently updated child that has it.
pub fn read_first<'a, T>(
	records: &'a Records,
	state: State,
	read: impl Fn(&'a Record) -> Option<T>,
) -> Option<T> {
	let mut first = First::NONE;
	for record in records.iter().filter(|r| r.state == state) {
		first.offer(record, read(record));
	}
	first.value
}

/// What [`read_first`] holds of the records seen so far, least recently
/// updated first.
struct First<T> {
	value: Option<T>,
	/// It is the root record's, which no child's replaces.
	root:  bool,
}

impl<T> First<T> {
	const NONE: Self = Self { value: None, root: false };

	/// Takes what `record` has, when it has any and comes first.
	fn offer(&mut self, record: &Record, value: Option<T>) {
		if value.is_some() && !self.root {
			*self = Self { value, root: record.id.is_empty() };
		}
	}
}

/// Whether a program of `records` works without saying at what itself, so
/// that the step its chat shows speaks for it. A job's text is not its own.
pub fn works_silently(records: &Records) -> bool {
	records.current().is_some_and(|r| r.state == State::Working)
		&& records
			.get("")
			.is_none_or(|root| root.state == State::Working && record_text(root).is_none())
}

/// A hash of all a tab's line and mark can read of `records` ([`read_first`],
/// [`works_silently`], [`Records::reported`]), 0 without any: what else a
/// report updates (progress, tokens) leaves it be.
pub fn line_hash(records: &Records) -> u64 {
	if records.is_empty() {
		return 0;
	}
	let mut states = [State::Blocked, State::Error, State::Working, State::Done]
		.map(|state| (state, false, First::NONE, First::NONE));
	for record in records.iter() {
		let held = states.iter_mut().find(|(state, ..)| *state == record.state);
		if let Some((_, any, text, blocker)) = held {
			*any = true;
			text.offer(record, record_text(record));
			blocker.offer(record, record.blocker);
		}
	}
	let read = states.map(|(_, any, text, blocker)| (any, text.value, blocker.value));
	stencil_hash::hash((records.reported(), works_silently(records), read))
}

/// Most bytes of a [`OneLine`], as of a status report's message: a notice and
/// a chat's text have no such limit of their own.
pub(crate) const LINE_LIMIT: usize = 2048;

/// Text on one line, taken piece by piece: whitespace and control characters
/// collapsed to single spaces, invisible formatting dropped, as status reports
/// arrive, and cut with `…` at [`LINE_LIMIT`].
#[derive(Default)]
pub struct OneLine {
	text: String,
	/// A space goes before the next character.
	gap:  bool,
}

impl OneLine {
	/// Adds `text`; breaks once the line is full, after which it takes no
	/// more.
	pub fn push(&mut self, text: &str) -> ControlFlow<()> {
		self
			.text
			.reserve(text.len().min(LINE_LIMIT - self.text.len()));
		for c in text.chars().filter(|&c| !invisible(c)) {
			if c.is_whitespace() || c.is_control() {
				self.gap = !self.text.is_empty();
				continue;
			}
			let gap = std::mem::take(&mut self.gap);
			if self.text.len() + usize::from(gap) + c.len_utf8() > LINE_LIMIT - '…'.len_utf8() {
				self.text.push('…');
				return ControlFlow::Break(());
			}
			if gap {
				self.text.push(' ');
			}
			self.text.push(c);
		}
		ControlFlow::Continue(())
	}

	/// The line.
	pub fn finish(self) -> String {
		self.text
	}
}

/// `text` as [`OneLine`].
pub fn one_line(text: &str) -> String {
	let mut line = OneLine::default();
	let _ = line.push(text);
	line.finish()
}

/// A status report's task label and message for inboxes and notifications;
/// an unlabeled child uses its id so its work can be distinguished.
pub fn status_text(record: Record) -> String {
	let label = record
		.title
		.or_else(|| (!record.id.is_empty()).then_some(record.id));
	match (label, record.msg) {
		(Some(mut label), Some(message)) => {
			label.push_str(": ");
			label.push_str(&message);
			label
		},
		(Some(label), None) => label,
		(None, message) => message.unwrap_or_default(),
	}
}

/// A notification's headline and what stands under it: its title and body,
/// or the body alone when it has no title.
pub fn notice_text(notification: Notification) -> (String, String) {
	if notification.title.is_empty() {
		(notification.body, String::new())
	} else {
		(notification.title, notification.body)
	}
}

/// A notification's headline `text` and what stands under it (`sub`,
/// [`notice_text`]) as the one line said of a pane waiting on it.
pub fn notice_line(text: &str, sub: &str) -> String {
	if sub.is_empty() {
		text.to_owned()
	} else {
		format!("{text}: {sub}")
	}
}

/// A structured tool approval carried on the daemon attention wire protocol
/// (`PaneSummary.approval`): an omp tool node with `status:"ask"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
	/// Its surface.
	pub surface: String,
	/// The asking node.
	pub node:    String,
	/// It offers scopes (once, this session, always).
	pub scopes:  bool,
}

impl Approval {
	/// The action event `answer` sends, as the approval's own buttons do.
	#[must_use]
	pub fn event(&self, answer: Answer) -> Value {
		let (act, value) = match (answer, self.scopes) {
			(Answer::Deny, _) => ("deny", None),
			(Answer::Once | Answer::Option(_), true) => ("allow", Some("once")),
			(Answer::Session, true) => ("allow", Some("session")),
			(Answer::Once | Answer::Session | Answer::Option(_), false) => ("allow", None),
		};
		let mut ev = json!({ "ev": "action", "sf": self.surface, "id": self.node, "act": act });
		if let Some(value) = value {
			ev["value"] = json!(value);
		}
		ev
	}
}

/// What kind of user prompt an agent is waiting on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AskKind {
	/// Tool execution / file edit / command approval.
	#[default]
	Permission,
	/// A question with options or free text.
	Question,
	/// Approval of an implementation plan.
	Plan,
}

impl AskKind {
	/// Wire string representation.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Permission => "permission",
			Self::Question => "question",
			Self::Plan => "plan",
		}
	}
}

/// How an answer from a notification or Lock Screen is delivered back into a
/// waiting surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptAction {
	/// Display-only prompt (no safe single-tap Lock Screen action).
	DisplayOnly,
	/// Tool node with `status: "ask"` (`confirm: "scopes"` when scoped).
	ToolApproval {
		/// Surface id carrying the asking node.
		surface: String,
		/// Node id of the asking tool.
		node:    String,
		/// Whether the tool accepts `once` / `session` scopes.
		scopes:  bool,
	},
	/// `omp.overlay.permission`, whose options are the buttons of its action
	/// row (clicking one picks it).
	PermissionOverlay {
		/// Surface id carrying the permission overlay.
		surface:      String,
		/// Node ids of its option buttons, trailing first (the default answer
		/// first; up to [`MAX_OPTIONS`] from [`prompt`]).
		option_ids:   Vec<String>,
		/// Node id of the default (accent) button, an allow.
		allow_btn_id: Option<String>,
		/// Node id of the button Esc picks (`deny`), a reject.
		deny_btn_id:  Option<String>,
	},
	/// Single-choice `omp.overlay.ask` (`select` picks a radio row, then
	/// clicking submit finishes the sheet).
	AskOverlay {
		/// Surface id carrying the ask overlay.
		surface:       String,
		/// Node id of the `omp.ask.options` list.
		list_id:       String,
		/// Node ids of its selectable option rows (up to [`MAX_OPTIONS`] from
		/// [`prompt`]).
		option_ids:    Vec<String>,
		/// Node id of the submit action button.
		submit_btn_id: String,
		/// Optional node id of the cancel/decline action button.
		cancel_btn_id: Option<String>,
	},
	/// Single-choice `Kind::Questions` step (`change` picks the value, then
	/// `submit` or `next`).
	Questions {
		/// Surface id carrying the questionnaire node.
		surface:       String,
		/// Node id of the `Kind::Questions` node.
		node_id:       String,
		/// Question item id at the active step.
		item_id:       String,
		/// Wire values of its choices (up to [`MAX_OPTIONS`] from [`prompt`]).
		choice_values: Vec<String>,
		/// Answers already recorded on the questionnaire.
		answers:       Map<String, Value>,
		/// Whether this is the final step (send `submit` instead of `next`).
		is_last:       bool,
	},
	/// `omp.overlay.planReview` with explicit approve/deny button nodes.
	PlanReview {
		/// Surface id carrying the plan review overlay.
		surface:        String,
		/// Optional node id of the approve action button.
		approve_btn_id: Option<String>,
		/// Optional node id of the deny/reject action button.
		deny_btn_id:    Option<String>,
	},
}

/// A structured prompt a program waits on (tool approval, permission sheet,
/// question overlay, questionnaire, or plan review), carrying its summarized
/// headline, compact chip text, optional choice labels, and how to deliver an
/// answer back to its surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
	/// Permission, question, or plan review.
	pub kind:    AskKind,
	/// Summarized single-line question or approval headline.
	pub text:    String,
	/// Ultra-short (≤13 char) label for the Dynamic Island and status chip.
	pub short:   String,
	/// Optional subtitle (context description or `+a −r` diff stat).
	pub detail:  Option<String>,
	/// Choice button labels for option-based prompts; empty for classic
	/// Allow / Deny tool approvals.
	pub options: Vec<String>,
	/// Whether a classic tool approval offers session scope.
	pub scopes:  bool,
	/// How to deliver an answer into the program's TSP surface.
	pub action:  PromptAction,
}

impl Prompt {
	/// Whether `other` asks the same: the answers it recorded and what it
	/// says beside the question may differ.
	pub fn asks_same(&self, other: &Self) -> bool {
		self.text == other.text
			&& self.options == other.options
			&& match (&self.action, &other.action) {
				(
					PromptAction::Questions { surface, node_id, item_id, .. },
					PromptAction::Questions {
						surface: other_surface,
						node_id: other_node,
						item_id: other_item,
						..
					},
				) => (surface, node_id, item_id) == (other_surface, other_node, other_item),
				(action, other) => action == other,
			}
	}
}

/// An answer to a [`Prompt`] given outside its own buttons: on a
/// notification, or on a phone's Lock Screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
	/// Allow only this time.
	Once,
	/// Allow for this session.
	Session,
	/// Deny / cancel.
	Deny,
	/// Pick choice N (from 0) of a question or permission overlay; a Lock
	/// Screen's or notification's are `opt:0`..`opt:3`.
	Option(u8),
}

impl Answer {
	/// The answer button `action` gives (`allow-once`, `allow-session`,
	/// `deny`, `opt:0`..`opt:3`); `None` for any other, which answers nothing.
	#[must_use]
	pub fn of(action: &str) -> Option<Self> {
		match action {
			"allow-once" => Some(Self::Once),
			"allow-session" => Some(Self::Session),
			"deny" => Some(Self::Deny),
			"opt:0" => Some(Self::Option(0)),
			"opt:1" => Some(Self::Option(1)),
			"opt:2" => Some(Self::Option(2)),
			"opt:3" => Some(Self::Option(3)),
			_ => None,
		}
	}

	/// Its button's action, as [`Answer::of`] reads it and an answer from a
	/// phone says it.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Once => "allow-once",
			Self::Session => "allow-session",
			Self::Deny => "deny",
			Self::Option(0) => "opt:0",
			Self::Option(1) => "opt:1",
			Self::Option(2) => "opt:2",
			Self::Option(_) => "opt:3",
		}
	}
}

impl Prompt {
	/// Whether this prompt can be answered directly from a Lock Screen or
	/// notification.
	#[must_use]
	pub const fn answerable(&self) -> bool {
		!matches!(self.action, PromptAction::DisplayOnly)
	}

	/// Whether this prompt is a classic tool approval (`allow-once` / `deny`
	/// with optional session scope) suitable for OS notification buttons.
	#[must_use]
	pub const fn is_tool_approval(&self) -> bool {
		matches!(self.action, PromptAction::ToolApproval { .. })
	}

	/// Extracts the wire [`Approval`] when this prompt is a classic tool
	/// approval.
	#[must_use]
	pub fn tool_approval(&self) -> Option<Approval> {
		match &self.action {
			PromptAction::ToolApproval { surface, node, scopes } => {
				Some(Approval { surface: surface.clone(), node: node.clone(), scopes: *scopes })
			},
			_ => None,
		}
	}

	/// The TSP surface event(s) that deliver `answer` into the waiting
	/// surface. Empty when `answer` does not apply to this prompt.
	#[must_use]
	pub fn events(&self, answer: Answer) -> Vec<Value> {
		match &self.action {
			PromptAction::DisplayOnly => Vec::new(),
			PromptAction::ToolApproval { surface, node, scopes } => {
				let (act, value) = match (answer, *scopes) {
					(Answer::Deny, _) => ("deny", None),
					(Answer::Once, true) => ("allow", Some("once")),
					(Answer::Session, true) => ("allow", Some("session")),
					(Answer::Once | Answer::Session, false) => ("allow", None),
					(Answer::Option(_), _) => return Vec::new(),
				};
				let mut ev = json!({ "ev": "action", "sf": surface, "id": node, "act": act });
				if let Some(value) = value {
					ev["value"] = json!(value);
				}
				vec![ev]
			},
			PromptAction::PermissionOverlay { surface, option_ids, allow_btn_id, deny_btn_id } => {
				let button = match answer {
					Answer::Option(i) => option_ids.get(usize::from(i)),
					Answer::Once | Answer::Session => allow_btn_id.as_ref(),
					Answer::Deny => deny_btn_id.as_ref(),
				};
				button
					.map(|btn| vec![json!({ "ev": "action", "sf": surface, "id": btn, "act": "click" })])
					.unwrap_or_default()
			},
			PromptAction::AskOverlay {
				surface,
				list_id,
				option_ids,
				submit_btn_id,
				cancel_btn_id,
			} => match answer {
				Answer::Option(i) => option_ids
					.get(usize::from(i))
					.map(|item| {
						vec![
							json!({ "ev": "select", "sf": surface, "id": list_id, "item": item }),
							json!({ "ev": "action", "sf": surface, "id": submit_btn_id, "act": "click" }),
						]
					})
					.unwrap_or_default(),
				Answer::Deny => cancel_btn_id
					.as_ref()
					.map(|btn| vec![json!({ "ev": "action", "sf": surface, "id": btn, "act": "click" })])
					.unwrap_or_default(),
				Answer::Once | Answer::Session => Vec::new(),
			},
			PromptAction::Questions { surface, node_id, item_id, choice_values, answers, is_last } => {
				let Answer::Option(i) = answer else {
					return Vec::new();
				};
				let Some(val) = choice_values.get(usize::from(i)) else {
					return Vec::new();
				};
				let change = json!({
					"ev": "change",
					"sf": surface,
					"id": node_id,
					"item": item_id,
					"value": val,
				});
				let step = if *is_last {
					let mut merged = answers.clone();
					merged.insert(item_id.clone(), Value::String(val.clone()));
					json!({
						"ev": "action",
						"sf": surface,
						"id": node_id,
						"act": "submit",
						"value": merged,
					})
				} else {
					json!({
						"ev": "action",
						"sf": surface,
						"id": node_id,
						"act": "next",
						"item": item_id,
					})
				};
				vec![change, step]
			},
			PromptAction::PlanReview { surface, approve_btn_id, deny_btn_id } => match answer {
				Answer::Once | Answer::Session => approve_btn_id
					.as_ref()
					.map(|btn| vec![json!({ "ev": "action", "sf": surface, "id": btn, "act": "click" })])
					.unwrap_or_default(),
				Answer::Deny => deny_btn_id
					.as_ref()
					.map(|btn| vec![json!({ "ev": "action", "sf": surface, "id": btn, "act": "click" })])
					.unwrap_or_default(),
				Answer::Option(_) => Vec::new(),
			},
		}
	}
}

/// The structured prompt the program of `screen` waits on, if any: a tool
/// approval (`status:"ask"`), a permission overlay (`omp.overlay.permission`),
/// a question overlay (`omp.overlay.ask`), a questionnaire (`Kind::Questions`),
/// or a plan review (`omp.overlay.planReview`). `fallback_msg` supplies text
/// when the asking node itself carries none.
///
/// At most [`MAX_OPTIONS`] options, as a Lock Screen or notification offers
/// them; [`prompt_all`] reads every one.
#[must_use]
pub fn prompt(screen: &Screen, fallback_msg: &str) -> Option<Prompt> {
	read_prompt(screen, fallback_msg, MAX_OPTIONS)
}

/// The structured prompt the program of `screen` waits on, with every option.
///
/// The desktop's needs-you cards ([`crate::needs`]) answer any of them, where
/// a Lock Screen offers the first [`MAX_OPTIONS`] ([`prompt`]).
#[must_use]
pub fn prompt_all(screen: &Screen, fallback_msg: &str) -> Option<Prompt> {
	read_prompt(screen, fallback_msg, usize::MAX)
}

/// [`prompt`] offering at most `cap` options.
fn read_prompt(screen: &Screen, fallback_msg: &str, cap: usize) -> Option<Prompt> {
	let surface = screen.surfaces().live()?;
	let doc = surface.doc();
	let sf = surface.id();

	// 1. Classic tool approval (`status: "ask"`).
	if let Some(p) = find_tool_approval(doc, sf, fallback_msg) {
		return Some(p);
	}
	// 2. Asking sheets: the modal overlays in `layer`, then the questions
	// docked over the composer in `dock` (the whole doc without regions).
	let regions: Vec<&Node> = ["layer", "dock"]
		.into_iter()
		.filter_map(|id| doc.get(id))
		.collect();
	let scopes = if regions.is_empty() {
		vec![doc.root()]
	} else {
		regions
	};
	for scope in scopes {
		if let Some(p) = find_overlay_prompt(doc, scope, sf, fallback_msg, cap) {
			return Some(p);
		}
	}
	// 3. Inline `Kind::Questions` questionnaire anywhere in the live surface.
	find_questions_prompt(doc, doc.root(), sf, cap)
}

fn find_tool_approval(doc: &Document, sf: &str, fallback_msg: &str) -> Option<Prompt> {
	let mut stack = vec![doc.root()];
	while let Some(node) = stack.pop() {
		if node.prop("status").and_then(Value::as_str) == Some("ask") {
			let scopes = node.prop("confirm").and_then(Value::as_str) == Some("scopes");
			let props = node.props();
			let title = props.get("title").and_then(Value::as_str).unwrap_or("");
			let target = props.get("target").and_then(Value::as_str).unwrap_or("");
			let raw = if !fallback_msg.is_empty() {
				fallback_msg.to_owned()
			} else if !title.is_empty() && !target.is_empty() {
				format!("{title} {target}?")
			} else if !title.is_empty() {
				format!("{title}?")
			} else {
				node_text(doc, node)
			};
			let text = summarize_question(&raw, 96);
			let detail = props
				.get("meta")
				.and_then(Value::as_array)
				.and_then(|meta| {
					meta.iter().find_map(|m| {
						let s = m.as_str()?;
						edit_stat(s).map(|(a, r)| format!("+{a} −{r}"))
					})
				});
			let short = short_question(AskKind::Permission.as_str(), &text);
			return Some(Prompt {
				kind: AskKind::Permission,
				text,
				short,
				detail,
				options: Vec::new(),
				scopes,
				action: PromptAction::ToolApproval {
					surface: sf.to_owned(),
					node: node.id().to_owned(),
					scopes,
				},
			});
		}
		stack.extend(doc.children(node));
	}
	None
}

fn find_overlay_prompt(
	doc: &Document,
	scope: &Node,
	sf: &str,
	fallback_msg: &str,
	cap: usize,
) -> Option<Prompt> {
	// Permission overlay (`omp.overlay.permission`).
	if let Some(overlay) = find_node(doc, scope, &|n| role(n).starts_with("omp.overlay.permission"))
	{
		let raw_q = find_node(doc, overlay, &|n| role(n) == "omp.ask.question")
			.map(|n| node_text(doc, n))
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| fallback_msg.to_owned());
		let text = summarize_question(&raw_q, 96);
		let short = short_question(AskKind::Permission.as_str(), &text);
		// Trailing first: the default answer leads, the rarest drop past the cap.
		let buttons: Vec<&Node> = action_buttons(doc, overlay).collect();
		let mut labels = Vec::new();
		let mut option_ids = Vec::new();
		for button in buttons.iter().rev().take(cap) {
			let label = summarize_question(&node_text(doc, button), 28);
			if !label.is_empty() {
				labels.push(label);
				option_ids.push(button.id().to_owned());
			}
		}
		let allow_btn_id = buttons
			.iter()
			.find(|b| b.props().get("tone").and_then(Value::as_str) == Some("accent"))
			.map(|b| b.id().to_owned());
		let deny_btn_id = find_action_button(doc, overlay, &["deny"]);
		let action = if option_ids.is_empty() {
			PromptAction::DisplayOnly
		} else {
			PromptAction::PermissionOverlay {
				surface: sf.to_owned(),
				option_ids,
				allow_btn_id,
				deny_btn_id,
			}
		};
		return Some(Prompt {
			kind: AskKind::Permission,
			text,
			short,
			detail: None,
			options: labels,
			scopes: false,
			action,
		});
	}

	// Ask overlay (`omp.overlay.ask`).
	if let Some(overlay) = find_node(doc, scope, &|n| role(n).starts_with("omp.overlay.ask")) {
		let raw_q = find_node(doc, overlay, &|n| role(n) == "omp.ask.question")
			.map(|n| node_text(doc, n))
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| fallback_msg.to_owned());
		let text = summarize_question(&raw_q, 96);
		let short = short_question(AskKind::Question.as_str(), &text);
		// Only expose direct single-tap buttons when the sheet is a single radio
		// option list (no typed inputs, no multi-select checkboxes, only 1 list).
		let has_input = find_node(doc, overlay, &|n| role(n) == "omp.ask.input").is_some();
		let has_check = find_node(doc, overlay, &|n| role(n) == "omp.ask.check").is_some();
		let list_count = count_nodes(doc, overlay, &|n| role(n) == "omp.ask.options");
		let submit_btn_id = find_action_button(doc, overlay, &["submit", "choose", "confirm"]);
		let cancel_btn_id = find_action_button(doc, overlay, &["cancel", "decline", "skip"]);
		let (list_id, labels, item_ids, first_detail) = if !has_input && !has_check && list_count == 1
		{
			extract_option_list(doc, overlay, cap)
		} else {
			(None, Vec::new(), Vec::new(), None)
		};
		let action = match (list_id, submit_btn_id) {
			(Some(list_id), Some(submit_btn_id)) if !item_ids.is_empty() => PromptAction::AskOverlay {
				surface: sf.to_owned(),
				list_id,
				option_ids: item_ids,
				submit_btn_id,
				cancel_btn_id,
			},
			_ => PromptAction::DisplayOnly,
		};
		return Some(Prompt {
			kind: AskKind::Question,
			text,
			short,
			detail: first_detail,
			options: labels,
			scopes: false,
			action,
		});
	}

	// Plan review overlay (`omp.overlay.planReview`).
	if let Some(overlay) = find_node(doc, scope, &|n| role(n).starts_with("omp.overlay.planReview"))
	{
		let raw = find_node(doc, overlay, &|n| role(n) == "omp.ask.question")
			.map(|n| node_text(doc, n))
			.filter(|s| !s.is_empty())
			.or_else(|| (!fallback_msg.is_empty()).then(|| fallback_msg.to_owned()))
			.unwrap_or_else(|| String::from("Approve plan?"));
		let text = summarize_question(&raw, 96);
		let approve_btn_id = find_action_button(doc, overlay, &["approve", "submit", "accept"]);
		let deny_btn_id = find_action_button(doc, overlay, &["deny", "reject", "cancel"]);
		let action = if approve_btn_id.is_some() || deny_btn_id.is_some() {
			PromptAction::PlanReview { surface: sf.to_owned(), approve_btn_id, deny_btn_id }
		} else {
			PromptAction::DisplayOnly
		};
		return Some(Prompt {
			kind: AskKind::Plan,
			text,
			short: String::from("Plan?"),
			detail: None,
			options: Vec::new(),
			scopes: false,
			action,
		});
	}

	None
}

fn find_questions_prompt(doc: &Document, scope: &Node, sf: &str, cap: usize) -> Option<Prompt> {
	let node = find_node(doc, scope, &|n| n.kind() == Kind::Questions)?;
	let props = node.props();
	let items = props.get("items")?.as_array()?;
	if items.is_empty() {
		return None;
	}
	let step = props
		.get("step")
		.and_then(Value::as_u64)
		.and_then(|s| usize::try_from(s).ok())
		.unwrap_or(0)
		.min(items.len() - 1);
	let item = &items[step];
	let item_id = item.get("id").and_then(Value::as_str)?.to_owned();
	let prompt_raw = item.get("prompt").and_then(Value::as_str).unwrap_or("");
	let text = summarize_question(prompt_raw, 96);
	let short = short_question(AskKind::Question.as_str(), &text);
	let detail = item
		.get("description")
		.and_then(Value::as_str)
		.map(|d| summarize_question(d, 72))
		.filter(|d| !d.is_empty());
	let multi = item.get("multi").and_then(Value::as_bool).unwrap_or(false);
	let mut labels = Vec::new();
	let mut values = Vec::new();
	if !multi && let Some(choices) = item.get("choices").and_then(Value::as_array) {
		for c in choices.iter().take(cap) {
			if let (Some(val), Some(lbl)) =
				(c.get("value").and_then(Value::as_str), c.get("label").and_then(Value::as_str))
			{
				labels.push(summarize_question(lbl, 28));
				values.push(val.to_owned());
			}
		}
	}
	let answers = props
		.get("answers")
		.and_then(Value::as_object)
		.cloned()
		.unwrap_or_default();
	let action = if !values.is_empty() {
		PromptAction::Questions {
			surface: sf.to_owned(),
			node_id: node.id().to_owned(),
			item_id,
			choice_values: values,
			answers,
			is_last: step + 1 >= items.len(),
		}
	} else {
		PromptAction::DisplayOnly
	};
	Some(Prompt {
		kind: AskKind::Question,
		text,
		short,
		detail,
		options: labels,
		scopes: false,
		action,
	})
}

/// An ask sheet's radio list: its id, then up to `cap` option labels and row
/// ids (the free-text row left out), and the first detail.
fn extract_option_list(
	doc: &Document,
	overlay: &Node,
	cap: usize,
) -> (Option<String>, Vec<String>, Vec<String>, Option<String>) {
	let Some(list) = find_node(doc, overlay, &|n| role(n) == "omp.ask.options") else {
		return (None, Vec::new(), Vec::new(), None);
	};
	let mut labels = Vec::new();
	let mut ids = Vec::new();
	let mut detail: Option<String> = None;
	for child in doc.children(list) {
		if role(child) != "omp.ask.option" {
			continue;
		}
		let lbl = summarize_question(&node_text(doc, child), 28);
		if lbl.is_empty() {
			continue;
		}
		if detail.is_none()
			&& let Some(d) = child.props().get("detail").and_then(|v| {
				v.as_str()
					.map(str::to_owned)
					.or_else(|| v.get("t").and_then(Value::as_str).map(str::to_owned))
			}) {
			let d = summarize_question(&d, 64);
			if !d.is_empty() {
				detail = Some(d);
			}
		}
		labels.push(lbl);
		ids.push(child.id().to_owned());
		if labels.len() >= cap {
			break;
		}
	}
	(Some(list.id().to_owned()), labels, ids, detail)
}

/// The buttons (`omp.btn`) of `overlay`'s action row, left to right.
fn action_buttons<'a>(doc: &'a Document, overlay: &'a Node) -> impl Iterator<Item = &'a Node> {
	find_node(doc, overlay, &|n| role(n) == "omp.actions")
		.into_iter()
		.flat_map(|actions| doc.children(actions))
		.filter(|b| role(b) == "omp.btn")
}

/// The first of `overlay`'s action buttons keyed one of `keys`.
fn find_action_button(doc: &Document, overlay: &Node, keys: &[&str]) -> Option<String> {
	action_buttons(doc, overlay)
		.find(|b| {
			let suffix = b.id().rsplit('.').next().unwrap_or(b.id());
			keys.iter().any(|k| suffix.eq_ignore_ascii_case(k))
		})
		.map(|b| b.id().to_owned())
}

fn count_nodes(doc: &Document, node: &Node, test: &impl Fn(&Node) -> bool) -> usize {
	let own = usize::from(test(node));
	own + doc
		.children(node)
		.map(|c| count_nodes(doc, c, test))
		.sum::<usize>()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_status_maps_to_one_state_and_only_calling_states_alert() {
		let cases = [
			(None, AttentionState::Idle, None),
			(Some(State::Idle), AttentionState::Idle, None),
			(Some(State::Working), AttentionState::Working, None),
			(Some(State::Blocked), AttentionState::Waiting, Some(Alert::Waiting)),
			(Some(State::Done), AttentionState::Finished, Some(Alert::Finished)),
			(Some(State::Error), AttentionState::Failed, Some(Alert::Failed)),
		];
		for (status, state, alert) in cases {
			assert_eq!(AttentionState::of(status), state, "{status:?}");
			assert_eq!(state.alert(), alert, "{state:?}");
		}
	}

	#[test]
	fn a_notice_waits_only_while_its_program_reports_no_status() {
		let mut screen = Screen::new(20, 4);
		assert_eq!(AttentionState::of_notice(&screen), Some(AttentionState::Waiting));
		screen.feed(b"\x1b]7501;state=working\x1b\\");
		assert_eq!(AttentionState::of_notice(&screen), None);
	}

	/// The notification the OSC `bytes` asks a terminal for.
	fn noticed(bytes: &[u8]) -> Notification {
		let mut screen = Screen::new(20, 4);
		screen.feed(bytes);
		screen
			.take_events()
			.into_iter()
			.find_map(|event| match event {
				stencil_term::Event::Notification(notification) => Some(notification),
				_ => None,
			})
			.expect("a notification")
	}

	#[test]
	fn a_notice_reads_as_its_title_alone_or_over_its_body() {
		let (text, sub) = notice_text(noticed(b"\x1b]9;Build done\x07"));
		assert_eq!((text.as_str(), sub.as_str()), ("Build done", ""));
		assert_eq!(notice_line(&text, &sub), "Build done");
		let (text, sub) = notice_text(noticed(b"\x1b]777;notify;omp;Allow edit?\x07"));
		assert_eq!((text.as_str(), sub.as_str()), ("omp", "Allow edit?"));
		assert_eq!(notice_line(&text, &sub), "omp: Allow edit?");
	}

	#[test]
	fn an_answer_is_its_buttons_action_and_nothing_else_answers() {
		for answer in [
			Answer::Once,
			Answer::Session,
			Answer::Deny,
			Answer::Option(0),
			Answer::Option(1),
			Answer::Option(2),
			Answer::Option(3),
		] {
			assert_eq!(Answer::of(answer.as_str()), Some(answer));
		}
		for other in ["open", "allow", "Deny", "allow-always", "opt:4", "opt:", ""] {
			assert_eq!(Answer::of(other), None, "{other}");
		}
	}

	#[test]
	fn an_answer_sends_what_the_approvals_own_buttons_send() {
		let make = |scopes| Prompt {
			kind: AskKind::Permission,
			text: String::from("Allow?"),
			short: String::from("Allow?"),
			detail: None,
			options: Vec::new(),
			scopes,
			action: PromptAction::ToolApproval {
				surface: String::from("s:1"),
				node: String::from("n"),
				scopes,
			},
		};
		let scoped = make(true);
		let said = |act: &str, value: Option<&str>| {
			let mut ev = json!({ "ev": "action", "sf": "s:1", "id": "n", "act": act });
			if let Some(value) = value {
				ev["value"] = json!(value);
			}
			vec![ev]
		};
		assert_eq!(scoped.events(Answer::Once), said("allow", Some("once")));
		assert_eq!(scoped.events(Answer::Session), said("allow", Some("session")));
		assert_eq!(scoped.events(Answer::Deny), said("deny", None));
		assert!(scoped.events(Answer::Option(0)).is_empty());
		// One that offers no scopes takes no scope: either allow is its one.
		let plain = make(false);
		assert_eq!(plain.events(Answer::Once), said("allow", None));
		assert_eq!(plain.events(Answer::Session), said("allow", None));
		assert_eq!(plain.events(Answer::Deny), said("deny", None));
	}

	#[test]
	fn extracts_single_choice_ask_overlay_and_builds_select_plus_submit_events() {
		let mut screen = Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let send = |screen: &mut Screen, verb: &str, body: Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		send(&mut screen, "o", json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		send(
			&mut screen,
			"f",
			json!({
				"sf": "s1",
				"s": 1,
				"ops": [[
					"add", "layer", "s1", null,
					{"id": "layer", "k": "col", "c": [
						{"id": "ask", "k": "overlay", "p": {"role": "omp.overlay.ask"}, "c": [
							{"id": "ask.q", "k": "md", "p": {"role": "omp.ask.question", "md": "**Which database** should sessions use?"}},
							{"id": "ask.opts", "k": "list", "p": {"role": "omp.ask.options"}, "c": [
								{"id": "ask.opts.0", "k": "item", "p": {"role": "omp.ask.option", "spans": [{"t": "SQLite"}], "detail": {"t": "One file, no new service"}}},
								{"id": "ask.opts.1", "k": "item", "p": {"role": "omp.ask.option", "spans": [{"t": "Postgres"}]}}
							]},
							{"id": "ask.actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
								{"id": "ask.actions.cancel", "k": "row", "p": {"role": "omp.btn"}},
								{"id": "ask.actions.submit", "k": "row", "p": {"role": "omp.btn"}}
							]}
						]}
					]}
				]]
			}),
		);
		let p = prompt(&screen, "").expect("ask prompt");
		assert_eq!(p.kind, AskKind::Question);
		assert_eq!(p.text, "Which database should sessions use?");
		assert_eq!(p.short, "Which DB?");
		assert_eq!(p.detail.as_deref(), Some("One file, no new service"));
		assert_eq!(p.options, ["SQLite", "Postgres"]);
		assert!(p.answerable());
		assert_eq!(p.events(Answer::Option(1)), vec![
			json!({"ev": "select", "sf": "s1", "id": "ask.opts", "item": "ask.opts.1"}),
			json!({"ev": "action", "sf": "s1", "id": "ask.actions.submit", "act": "click"}),
		]);
	}

	#[test]
	fn a_permission_sheet_docked_over_the_composer_answers_with_its_buttons_the_default_first() {
		let mut screen = Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let send = |screen: &mut Screen, verb: &str, body: Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		let button = |key: &str, label: &str, tone: Option<&str>| {
			let id = format!("perm.actions.{key}");
			json!({"id": id, "k": "row", "p": {"role": "omp.btn", "tone": tone}, "c": [
				{"id": format!("{id}.label"), "k": "text", "p": {"text": label}}
			]})
		};
		send(&mut screen, "o", json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		send(
			&mut screen,
			"f",
			json!({
				"sf": "s1",
				"s": 1,
				"ops": [[
					"add", "dock", "s1", null,
					{"id": "dock", "k": "col", "c": [
						{"id": "dock.composer", "k": "col", "c": [
							{"id": "dock.composer.dialog", "k": "col", "p": {"role": "omp.dock.dialog"}, "c": [
								{"id": "perm", "k": "col", "p": {"role": "omp.overlay.permission"}, "c": [
									{"id": "perm.q", "k": "md", "p": {"role": "omp.ask.question", "md": "Run `ls`"}},
									{"id": "perm.actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
										button("1", "Never", None),
										button("deny", "Deny", None),
										button("2", "Always allow", None),
										button("0", "Allow", Some("accent")),
									]}
								]}
							]},
							{"id": "dock.composer.editor", "k": "col", "p": {"role": "omp.editor", "folded": true}}
						]}
					]}
				]]
			}),
		);
		let p = prompt(&screen, "").expect("permission prompt");
		assert_eq!(p.kind, AskKind::Permission);
		assert_eq!(
			p.options,
			["Allow", "Always allow", "Deny"],
			"trailing first, Never past the cap"
		);
		let click = |id: &str| vec![json!({"ev": "action", "sf": "s1", "id": id, "act": "click"})];
		assert_eq!(p.events(Answer::Option(0)), click("perm.actions.0"));
		assert_eq!(p.events(Answer::Option(2)), click("perm.actions.deny"));
		assert!(p.events(Answer::Option(3)).is_empty());
		assert_eq!(p.events(Answer::Once), click("perm.actions.0"));
		assert_eq!(p.events(Answer::Session), click("perm.actions.0"));
		assert_eq!(p.events(Answer::Deny), click("perm.actions.deny"));
	}
}

//! Floating panels in the `layer` region (← Hermes `overlay.ts`): a stack
//! whose top overlay sees keys first, every overlay drawn into `layer`,
//! modal ones covering the transcript and taking every key. The questions
//! the agent waits on are docked instead: drawn over the composer in the
//! dock (`omp.dock.dialog`), which stays and folds under them while they
//! hold the keys, and lends it the keys back on a click on its folded row.
//!
//! An overlay never touches the app: keys and node events return a
//! [`Step`], and the [`Effect`] a step carries is what the app does (answer
//! the agent, switch a setting, open a session, open another overlay).

use std::path::PathBuf;

use serde_json::Value;
use stencil_acp::{acp, traffic};
use tern_sdk::{Key, Node, spans, ui, wire::Edit};

use crate::{Target, msg::Msg};

/// What a node of an overlay reported, routed to the overlay by its key.
#[derive(Clone, Debug)]
pub enum Action {
	/// A list or picker row was selected (its item id).
	Select(String),
	/// A list or picker row was activated (its item id).
	Activate(String),
	/// A button or picker action, by name.
	Act(String),
	/// The picker's level slider was released on a step (its id).
	Level(String),
	/// Native editing in the overlay's field.
	Edit(Edit),
	/// Undo in the overlay's field.
	Undo,
	/// A click asked for the keys in field `id`.
	Focus(String),
}

/// What an overlay asks the app to do.
pub enum Effect {
	/// Answer `session/request_permission` `id`.
	Permission {
		/// The request id.
		id:      Value,
		/// The answer.
		outcome: acp::RequestPermissionOutcome,
	},
	/// Answer `elicitation/create` `id`.
	Elicitation {
		/// The request id.
		id:       Value,
		/// The answer.
		response: acp::CreateElicitationResponse,
	},
	/// Sign in with this method.
	Authenticate(crate::overlays::auth::Method),
	/// The sign-in sheet was dismissed.
	NotSignedIn,
	/// Set a session config option.
	SetConfig {
		/// The option.
		id:    acp::SessionConfigId,
		/// Its new value.
		value: acp::SessionConfigOptionValue,
	},
	/// Switch the session mode.
	SetMode(acp::SessionModeId),
	/// Open a stored session in place of this one.
	Load {
		/// The session.
		id:       acp::SessionId,
		/// The folder it runs in (`SessionInfo.cwd`), when known.
		cwd:      Option<PathBuf>,
		/// Its additional workspace roots (`SessionInfo.additionalDirectories`).
		add_dirs: Vec<PathBuf>,
	},
	/// Fetch the next page of sessions from this cursor.
	MoreSessions(String),
	/// Start a new session (the startup session picker was dismissed).
	NewSession,
	/// Leave this chat for another agent.
	Switch(Target),
	/// Open another overlay on top.
	Open(Box<dyn Overlay>),
	/// Delete a stored session (`session/delete`).
	DeleteSession(acp::SessionId),
	/// Sign out of the agent (`logout`).
	Logout,
	/// Switch to the read-only transcript of this launch.
	ViewChild(String),
	/// Answer agent request `id` (Cursor sheets) with `result`.
	Respond {
		/// The request id.
		id:     Value,
		/// The JSON-RPC result.
		result: Value,
	},
	/// Switch the model (the model switcher), then, once the agent agreed,
	/// the thought level: the levels may be the new model's.
	SwitchModel {
		/// The model.
		model:  ModelChoice,
		/// The thought level's value, when the switcher's slider left the
		/// session's.
		effort: Option<acp::SessionConfigValueId>,
	},
	/// Stop the subagent running in this child session (`session/cancel`).
	StopSubagent(String),
	/// List the sessions of this scope: the sessions picker cleared its rows
	/// and waits for the scope's first page ([`Feed::Sessions`]).
	SessionScope(Scope),
	/// Export the ACP traffic log to a file.
	ExportLog,
	/// Put this text on the clipboard.
	Copy(String),
	/// Put this text in the composer in place of the draft.
	Draft(String),
	/// Reopen the session just before this prompt.
	Rewind(usize),
}

/// A model the model switcher picked.
#[derive(Clone, Debug)]
pub enum ModelChoice {
	/// Value `.1` of the `category: model` select option `.0`.
	Config(acp::SessionConfigId, acp::SessionConfigValueId),
	/// A model of the legacy `models` state, set through `session/set_model`.
	Legacy(String),
}

/// Which stored sessions the sessions picker lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
	/// The chat's folder (`session/list` with its cwd).
	Here,
	/// Every folder (`session/list` without a cwd).
	All,
}

impl Scope {
	/// The other scope.
	pub const fn other(self) -> Self {
		match self {
			Self::Here => Self::All,
			Self::All => Self::Here,
		}
	}
}

/// What a key or event did to an overlay (the top overlay takes every
/// key).
pub enum Step {
	/// Handled; the overlay stays.
	Stay,
	/// Handled; the overlay closes.
	Close,
	/// Handled; the overlay stays and the app runs the effect.
	Run(Effect),
	/// Handled; the overlay closes and the app runs the effect.
	Finish(Effect),
}

/// Data an overlay waits for, from the app.
pub enum Feed {
	/// A page of `session/list`.
	Sessions {
		/// The sessions.
		list: Vec<acp::SessionInfo>,
		/// The next page's cursor.
		next: Option<String>,
	},
	/// What the overlay waited for failed.
	Failed(String),
	/// The agent deleted this session.
	Deleted(acp::SessionId),
	/// The subagent roster changed.
	Agents(Vec<crate::transcript::SubagentRow>),
	/// ACP traffic recorded since the last feed, oldest first.
	TrafficAppend(Vec<traffic::Message>),
	/// The session's config options changed.
	Config {
		/// The current config options.
		options: Vec<acp::SessionConfigOption>,
		/// The model switcher's thinking slider.
		level:   Option<crate::overlays::picker::Level>,
	},
}

/// One floating panel in the `layer` region, or a question docked over the
/// composer.
pub trait Overlay {
	/// Unique among open overlays: the node's key.
	fn key(&self) -> &str;

	/// Whether it covers the transcript and takes every key.
	fn modal(&self) -> bool {
		true
	}

	/// Whether it is a question the agent waits on, drawn over the composer
	/// in the dock rather than floating in `layer`; it takes every key
	/// until the composer is given them ([`Stack::lend`]).
	fn docked(&self) -> bool {
		false
	}

	/// The field or row holding the keys, given the overlay's node id
	/// (`layer.<key>`, or under the dock's dialog when
	/// [`docked`](Self::docked)).
	fn focus(&self, _id: &str) -> Option<String> {
		None
	}

	/// The overlay's node, keyed by [`key`](Self::key); `id` is its node id.
	fn node(&self, id: &str) -> Node<Msg>;

	/// A key while this overlay is on top.
	fn key_press(&mut self, key: &Key) -> Step;

	/// An event from one of the overlay's nodes.
	fn action(&mut self, action: Action) -> Step;

	/// Pasted text while this overlay is on top: whether a field of its own
	/// took it (else the composer does).
	fn paste(&mut self, _text: &str) -> bool {
		false
	}

	/// Data the overlay waited for.
	fn feed(&mut self, _feed: Feed) {}
}

/// Lets [`Stack::open`] take a concrete overlay or one already boxed
/// ([`Effect::Open`]) without boxing it twice.
impl<T: Overlay + 'static> From<T> for Box<dyn Overlay> {
	fn from(overlay: T) -> Self {
		Box::new(overlay)
	}
}

/// What the stack did with a key.
pub enum Outcome {
	/// Nobody took it: completion and the composer get it.
	Pass,
	/// Taken, maybe with an effect for the app.
	Taken(Option<Effect>),
}

/// The open overlays, bottom to top.
#[derive(Default)]
pub struct Stack {
	/// Bottom to top.
	list:     Vec<Box<dyn Overlay>>,
	/// The composer holds the keys under the docked question on top (a
	/// click on its folded row lent them).
	composer: bool,
}

impl Stack {
	/// Pushes `overlay` on top, replacing an open one with the same key; it
	/// takes the keys.
	pub fn open(&mut self, overlay: impl Into<Box<dyn Overlay>>) {
		let overlay = overlay.into();
		self.list.retain(|o| o.key() != overlay.key());
		self.list.push(overlay);
		self.composer = false;
	}

	/// Closes the overlay `key`; whether one was open.
	pub fn close(&mut self, key: &str) -> bool {
		let before = self.list.len();
		self.list.retain(|o| o.key() != key);
		self.list.len() != before
	}

	/// Whether overlay `key` is open.
	pub fn contains(&self, key: &str) -> bool {
		self.list.iter().any(|o| o.key() == key)
	}

	/// Whether the top overlay takes every key: a modal one, unless it is
	/// the docked question that lent the composer the keys.
	pub fn modal(&self) -> bool {
		self.list.last().is_some_and(|o| o.modal()) && !self.lent()
	}

	/// Whether the composer holds the keys under the docked question on top.
	fn lent(&self) -> bool {
		self.composer && self.list.last().is_some_and(|o| o.docked())
	}

	/// Gives the composer the keys under the docked question on top (a click
	/// on its folded row); whether it took them.
	pub fn lend(&mut self) -> bool {
		let lend = !self.lent() && self.list.last().is_some_and(|o| o.docked());
		self.composer |= lend;
		lend
	}

	/// Gives the keys back to the docked question the composer held them
	/// under; whether it had them.
	pub fn reclaim(&mut self) -> bool {
		std::mem::take(&mut self.composer) && self.list.last().is_some_and(|o| o.docked())
	}

	/// Whether the composer folds under a docked question that holds the
	/// keys.
	pub fn folded(&self) -> bool {
		self.list.iter().any(|o| o.docked()) && !self.lent()
	}

	/// Hands `feed` to overlay `key`, when open.
	pub fn feed(&mut self, key: &str, feed: Feed) {
		if let Some(o) = self.list.iter_mut().find(|o| o.key() == key) {
			o.feed(feed);
		}
	}

	/// A key for the top overlay, unless it lent the composer the keys.
	pub fn key_press(&mut self, key: &Key) -> Outcome {
		if self.lent() {
			return Outcome::Pass;
		}
		let Some(top) = self.list.last_mut() else {
			return Outcome::Pass;
		};
		let step = top.key_press(key);
		Outcome::Taken(self.apply(self.list.len() - 1, step))
	}

	/// Pasted text for the top overlay's field, unless it lent the composer
	/// the keys; whether it took it.
	pub fn paste(&mut self, text: &str) -> bool {
		!self.lent() && self.list.last_mut().is_some_and(|top| top.paste(text))
	}

	/// An event from overlay `key`'s nodes; a docked question used takes the
	/// keys back from the composer.
	pub fn action(&mut self, key: &str, action: Action) -> Option<Effect> {
		let at = self.list.iter().position(|o| o.key() == key)?;
		if self.list[at].docked() {
			self.composer = false;
		}
		let step = self.list[at].action(action);
		self.apply(at, step)
	}

	/// Applies `step` of the overlay at `at`.
	fn apply(&mut self, at: usize, step: Step) -> Option<Effect> {
		match step {
			Step::Stay => None,
			Step::Close => {
				self.list.remove(at);
				None
			},
			Step::Run(effect) => Some(effect),
			Step::Finish(effect) => {
				self.list.remove(at);
				Some(effect)
			},
		}
	}

	/// The node id of overlay `o`: under `layer`, or under `dialog` (the
	/// dock's dialog id) when docked.
	fn id(o: &dyn Overlay, dialog: &str) -> String {
		let parent = if o.docked() { dialog } else { "layer" };
		format!("{parent}.{}", o.key())
	}

	/// The floating overlays' nodes, bottom to top, for `layer`.
	pub fn nodes(&self) -> Vec<Node<Msg>> {
		self
			.list
			.iter()
			.filter(|o| !o.docked())
			.map(|o| o.node(&format!("layer.{}", o.key())))
			.collect()
	}

	/// The topmost docked question's node, for the dock's dialog `dialog`
	/// (its id); one shows at a time.
	pub fn dialog(&self, dialog: &str) -> Option<Node<Msg>> {
		let o = self.list.iter().rev().find(|o| o.docked())?;
		Some(o.node(&Self::id(o.as_ref(), dialog)))
	}

	/// Focus follows the top overlay, falling back to the composer outside a
	/// modal and while a docked question lent it the keys; `dialog` is the
	/// dock's dialog id.
	pub fn focus(&self, input: &str, dialog: &str) -> Option<String> {
		match self.list.last() {
			None => Some(input.to_owned()),
			Some(_) if self.lent() => Some(input.to_owned()),
			Some(top) => {
				let field = top.focus(&Self::id(top.as_ref(), dialog));
				if field.is_some() || top.modal() {
					field
				} else {
					Some(input.to_owned())
				}
			},
		}
	}
}

/// The message overlay `key`'s node sends for `action`.
pub fn msg(key: &str, action: Action) -> Msg {
	Msg::Overlay(key.to_owned(), action)
}

/// One button of an overlay's action row.
pub struct Button<'a> {
	/// The button's key, sent as [`Action::Act`].
	pub act:     &'a str,
	/// Its label.
	pub label:   &'a str,
	/// The keycaps shown.
	pub keys:    &'a [&'a str],
	/// The tooltip's key hint.
	pub hint:    &'a str,
	/// The accent button.
	pub primary: bool,
}

/// The row of buttons at the bottom of an ask sheet (`omp.actions`, keyed
/// `actions`): the sheet's (or its body's) last child.
pub fn actions_row(key: &str, buttons: &[Button<'_>]) -> Node<Msg> {
	ui::row()
		.align("center")
		.gap("sm")
		.key("actions")
		.role("omp.actions")
		.child(ui::spacer().grow(1.0).key("fill"))
		.children(buttons.iter().map(|b| {
			let row = ui::row()
				.align("center")
				.gap("xs")
				.key(b.act)
				.role("omp.btn")
				.title(format!("{}  {}", b.label, b.hint))
				.on_click(msg(key, Action::Act(b.act.to_owned())))
				.child(ui::text(b.label).key("label"))
				.child(ui::kbd(b.keys.iter().copied()).key("keys"));
			if b.primary { row.tone("accent") } else { row }
		}))
		.into()
}

/// One row of an ask sheet's option list.
pub struct Choice {
	/// The row's key (unique in the list, no `.`).
	pub id:          String,
	/// Its label.
	pub label:       String,
	/// A second line.
	pub detail:      Option<String>,
	/// An icon before the label.
	pub icon:        Option<&'static str>,
	/// A checked checkbox row.
	pub checked:     bool,
	/// `omp.ask.option` (radio), `omp.ask.check` or `omp.ask.other`.
	pub role:        &'static str,
	/// Marked as the recommended answer.
	pub recommended: bool,
}

impl Choice {
	/// A radio row.
	pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
		Self {
			id:          id.into(),
			label:       label.into(),
			detail:      None,
			icon:        None,
			checked:     false,
			role:        "omp.ask.option",
			recommended: false,
		}
	}
}

/// An ask sheet's choices. Only the list holding the keys highlights a row.
pub fn option_list(key: &str, choices: &[Choice], selected: Option<String>) -> Node<Msg> {
	let (select, activate) = (key.to_owned(), key.to_owned());
	let mut list = ui::list()
		.key("options")
		.role("omp.ask.options")
		.on_select(move |item| msg(&select, Action::Select(item.to_owned())))
		.on_activate(move |item| msg(&activate, Action::Activate(item.to_owned())));
	if let Some(row) = selected {
		list = list.selected(row);
	}
	list
		.children(choices.iter().map(|c| {
			let mut item = ui::item(spans![c.label.as_str()])
				.key(c.id.as_str())
				.role(c.role);
			if let Some(detail) = &c.detail {
				let span = ui::span(detail.as_str());
				item = item.detail(if c.role == "omp.ask.other" {
					span.style("dim")
				} else {
					span
				});
			}
			// chosen: a radio fills with its dot, a checkbox with a check (as
			// omp's ask)
			if c.checked {
				item = item.tone("success");
				if c.role == "omp.ask.check" {
					item = item.icon("check");
				}
			} else if let Some(icon) = c.icon {
				item = item.icon(icon);
			}
			if c.recommended {
				item = item.value(ui::span(stencil_i18n::tr!("overlay.recommended")).style("accent"));
			}
			item
		}))
		.into()
}

/// The last component of a derived item id: the row's key.
pub fn item_key(item: &str) -> &str {
	item.rsplit('.').next().unwrap_or(item)
}

/// ↑/↓ (⌃P/⌃N) through `count` rows, wrapping; `None` when `key` isn't a
/// move.
pub fn moved(key: &Key, at: usize, count: usize) -> Option<usize> {
	if count == 0 {
		return None;
	}
	if key.is("up") || key.is("ctrl+p") {
		Some((at + count - 1) % count)
	} else if key.is("down") || key.is("ctrl+n") {
		Some((at + 1) % count)
	} else {
		None
	}
}

/// The row a digit key 1–9 picks among `count`, 0-based.
pub fn digit(key: &Key, count: usize) -> Option<usize> {
	if key.ctrl || key.alt || key.meta {
		return None;
	}
	let n = key.name.parse::<usize>().ok()?;
	(1..=count.min(9)).contains(&n).then(|| n - 1)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An overlay with one field, docked or floating.
	struct Sheet {
		key:    &'static str,
		docked: bool,
	}

	impl Overlay for Sheet {
		fn key(&self) -> &str {
			self.key
		}

		fn docked(&self) -> bool {
			self.docked
		}

		fn focus(&self, id: &str) -> Option<String> {
			Some(format!("{id}.field"))
		}

		fn node(&self, _id: &str) -> Node<Msg> {
			ui::col().key(self.key).into()
		}

		fn key_press(&mut self, _key: &Key) -> Step {
			Step::Stay
		}

		fn action(&mut self, _action: Action) -> Step {
			Step::Stay
		}
	}

	fn taken(outcome: Outcome) -> bool {
		matches!(outcome, Outcome::Taken(_))
	}

	#[test]
	fn a_docked_question_holds_the_keys_until_it_lends_them_to_the_composer() {
		let mut stack = Stack::default();
		stack.open(Sheet { key: "ask", docked: true });
		assert!(stack.nodes().is_empty(), "nothing floats in the layer");
		assert!(stack.dialog("dialog").is_some());
		assert!(stack.folded());
		assert_eq!(stack.focus("input", "dialog").as_deref(), Some("dialog.ask.field"));
		assert!(taken(stack.key_press(&Key::named("x"))));

		assert!(stack.lend(), "a click on the folded composer");
		assert!(!stack.lend(), "lent once");
		assert!(!stack.modal() && !stack.folded());
		assert_eq!(stack.focus("input", "dialog").as_deref(), Some("input"));
		assert!(!taken(stack.key_press(&Key::named("x"))), "the composer types");

		assert!(stack.reclaim(), "Esc in the composer");
		assert!(!stack.reclaim());
		assert_eq!(stack.focus("input", "dialog").as_deref(), Some("dialog.ask.field"));

		stack.lend();
		stack.action("ask", Action::Focus("field".into()));
		assert!(stack.folded(), "a click in the question takes the keys back");

		stack.lend();
		stack.open(Sheet { key: "picker", docked: false });
		assert_eq!(stack.nodes().len(), 1);
		assert_eq!(stack.focus("input", "dialog").as_deref(), Some("layer.picker.field"));
		stack.close("picker");
		assert_eq!(
			stack.focus("input", "dialog").as_deref(),
			Some("dialog.ask.field"),
			"the question has the keys again once the picker over it closes"
		);
	}
}

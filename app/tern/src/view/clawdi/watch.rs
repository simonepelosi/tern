//! What the pet hears of one window's agent panes: omp (and Hermes)
//! sessions, read from what Tern already knows of them, with no hooks.
//!
//! Each sync after the window rendered while the pet is out, [`Watch::look`]
//! compares every agent pane ([`Pane::is_agent`]) with what it saw last:
//!
//! - working: its program says it works (OSC 7501, or OSC 9;4 standing in),
//!   with the model its chat's dock shows (its composer's model part, or omp's
//!   status bar segment: [`part::model`]);
//! - finished: it said it finished more often ([`Pane::turns`]), with the
//!   session's title;
//! - waiting: an ask, plan review or permission overlay opened in its chat's
//!   `layer` region, else its status report says it is blocked on a question, a
//!   permission or a login ([`Blocker`]);
//! - edits: a tool card in its chat ([`part::omp_tool`]) turned `done` with a
//!   `+a −r` stat and a file path, while the session works (a resumed session's
//!   replayed history never counts).
//!
//! A pane seen for the first time, or a chat replaced by a new one, only
//! sets the baseline. The walk for tool cards visits only the subtrees that
//! changed since the last look ([`Document::subtree_epoch`] stamps).

use std::collections::{HashSet, hash_map::Entry};

use stencil_i18n::tr;
use stencil_term::{
	status::{Blocker, State},
	surface::{Document, EpochId, Kind, Node, SurfaceId, part},
};
use tern_clawdi::agents::{AgentNews, Ask, FileEdit};

use crate::{
	plugins::ops::agents::{chat, content, exited, find, role},
	program::Program,
	session::{Pane, Session},
};

/// What a window watches of its agent panes for the pet.
#[derive(Default)]
pub struct Watch {
	/// The agent panes, by id.
	panes:   stencil_hash::HashMap<u64, Watched>,
	/// The models of its working sessions, as last reported.
	working: Vec<String>,
}

/// The chat's surface handle and restorable document identity.
type ChatStamp = (SurfaceId, EpochId);

/// One completed parse, observed without taking the parser's screen.
#[derive(Clone, Copy)]
struct Activity {
	doc:     Option<ChatStamp>,
	busy:    bool,
	blocker: Option<Blocker>,
}

impl Activity {
	fn of(pane: &Pane) -> Option<Self> {
		pane.with_agent_summary(|summary| Self {
			doc:     summary.chat_doc,
			busy:    summary
				.status
				.is_some_and(|(state, _)| state == State::Working),
			blocker: summary.status.and_then(|(_, blocker)| blocker),
		})
	}
}

/// What [`Watch::look`] last saw of one agent pane.
struct Watched {
	/// Still an agent in this pass.
	seen:            bool,
	/// Its program said it works.
	working:         bool,
	/// Its finished turns.
	turns:           u32,
	/// What it asks of the user: its chat's overlays', else its blocked
	/// status report's.
	waiting:         Option<Ask>,
	/// What its chat's overlays asked of the user.
	overlay:         Option<Ask>,
	/// The chat looked at, and its document version then.
	doc:             Option<ChatStamp>,
	/// [`Document::agents_epoch`] when `agent_rows` last walked `main`.
	agents_epoch:    Option<EpochId>,
	/// [`Document::tools_epoch`] when `tools` last walked `main`.
	tools_epoch:     Option<EpochId>,
	/// The model its chat showed then.
	model:           String,
	/// Tool calls already reported, or done before the watch began, by key.
	tools:           HashSet<String>,
	/// Each agent's latest transcript row, by name (see [`agent_rows`]),
	/// kept across reads.
	agent_rows:      Vec<(String, bool, String)>,
	/// The composer's focused subagent, as a transcript row spells it.
	focused_name:    Option<String>,
	/// Whether that focused subagent's editor shows it running.
	focused_running: bool,
	/// Models of the live subagents in the latest chat.
	subagents:       Vec<String>,
	/// Whether the composer is showing a subagent.
	focused:         bool,
	/// The tray's main-agent state, when present.
	main:            Option<MainState>,
}

impl Watch {
	/// The news of `session`'s agent panes since the last look, and the
	/// models of its working sessions when they changed.
	pub fn look(&mut self, session: &Session) -> (Vec<AgentNews>, Option<Vec<String>>) {
		let mut news = Vec::new();
		let mut working = Vec::new();
		for pane in &session.panes {
			let Some(activity) = Activity::of(pane) else {
				continue;
			};
			let watched = match self.panes.entry(pane.id) {
				Entry::Vacant(entry) => entry.insert(Watched::baseline(pane, activity)),
				Entry::Occupied(entry) => {
					let watched = entry.into_mut();
					watched.look(pane, activity, &mut news);
					watched
				},
			};
			watched.seen = true;
			if !exited(pane) {
				if watched
					.main
					.map_or(activity.busy, |state| state == MainState::Working)
				{
					working.push(if watched.focused {
						String::new()
					} else {
						watched.model.clone()
					});
				}
				working.extend(watched.subagents.iter().cloned());
			}
		}
		self
			.panes
			.retain(|_, watched| std::mem::take(&mut watched.seen));
		let changed = (working != self.working).then(|| {
			self.working.clone_from(&working);
			working
		});
		(news, changed)
	}
}

impl Watched {
	/// The baseline of `pane`: what it shows now is no news.
	fn baseline(pane: &Pane, activity: Activity) -> Self {
		let mut watched = Self {
			seen:            false,
			working:         activity.busy,
			turns:           pane.signals.turns,
			waiting:         None,
			overlay:         None,
			doc:             None,
			agents_epoch:    None,
			tools_epoch:     None,
			model:           String::new(),
			tools:           HashSet::new(),
			agent_rows:      Vec::new(),
			focused_name:    None,
			focused_running: false,
			subagents:       Vec::new(),
			focused:         false,
			main:            None,
		};
		watched.read(pane, activity, None);
		watched
	}

	/// Adds what changed in `pane` since the last look to `news`.
	fn look(&mut self, pane: &Pane, activity: Activity, news: &mut Vec<AgentNews>) {
		let previous_main = self.main;
		let had_subagents = !self.subagents.is_empty();
		let was = self.waiting;
		self.read(pane, activity, Some(&mut *news));
		// A child completing, or the main session yielding to its children,
		// is not a completion for the user. The tray describes the main
		// separately from the viewed composer and remains live while idle.
		if pane.signals.turns > self.turns
			&& finished(
				previous_main,
				self.main,
				self.focused,
				had_subagents,
				!self.subagents.is_empty(),
				Program::of(pane) != Program::Omp
					|| pane.status().is_none_or(|record| record.id.is_empty()),
			) {
			news.push(AgentNews::Finished { agent: name(pane), title: title(pane) });
		}
		self.turns = pane.signals.turns;
		if let Some(ask) = self.waiting
			&& was != Some(ask)
		{
			news.push(AgentNews::Waiting { agent: name(pane), ask, title: title(pane) });
		}
		self.working = activity.busy;
	}

	/// Reads what `pane` asks of the user, and its chat
	/// ([`Watched::read_chat`]).
	fn read(&mut self, pane: &Pane, activity: Activity, news: Option<&mut Vec<AgentNews>>) {
		if self.doc != activity.doc {
			self.read_chat(pane, activity.doc, activity.busy || self.working, news);
		}
		self.waiting = self.overlay.or_else(|| activity.blocker.map(blocked));
	}

	/// Reads `pane`'s chat where it changed: its model, what its overlays
	/// ask, and (into `news`, while `busy`) the files its tool calls edited.
	/// Without `news`, or in a chat it did not see before, it takes in the
	/// history without telling.
	fn read_chat(
		&mut self,
		pane: &Pane,
		stamp: Option<ChatStamp>,
		busy: bool,
		news: Option<&mut Vec<AgentNews>>,
	) {
		let Some(surface) = stamp.and_then(|_| chat(pane)) else {
			self.doc = None;
			self.agents_epoch = None;
			self.tools_epoch = None;
			self.overlay = None;
			self.subagents.clear();
			self.agent_rows.clear();
			self.focused = false;
			self.main = None;
			return;
		};
		let doc = surface.doc();
		let epoch = doc.epoch();
		if self.doc.is_some_and(|(_, seen)| seen == epoch) {
			return;
		}
		// What was read of this document instance; nothing of one read anew
		// (a restored snapshot at the same sequence included).
		let since = epoch.baseline(self.doc.map(|(_, seen)| seen));
		self.doc = Some((surface.key(), epoch));
		let dock = doc.get("dock");
		let dock_changed =
			since.is_none() || dock.is_none_or(|dock| doc.subtree_epoch(dock).newer_than(since));
		if dock_changed {
			self.model = dock
				.and_then(|dock| find(doc, dock, &part::model))
				.map_or_default(|node| content(doc, node));
			self.focused_name = dock
				.and_then(|dock| find(doc, dock, &|n| role(n) == "omp.composer.agent"))
				.map(|node| content(doc, node).replace('>', "."));
			self.focused_running = dock
				.and_then(|dock| find(doc, dock, &|n| role(n).starts_with("omp.editor")))
				.is_some_and(|editor| {
					editor.props().get("tone").and_then(|v| v.as_str()) == Some("pending")
				});
		}
		// What asks: a modal overlay in `layer`, else a question docked over
		// the composer (acpchat's sheets).
		let layer = doc.get("layer");
		if dock_changed
			|| since.is_none()
			|| layer.is_none_or(|layer| doc.subtree_epoch(layer).newer_than(since))
		{
			self.overlay = layer
				.and_then(|layer| asks(doc, layer))
				.or_else(|| dock.and_then(|dock| asks(doc, dock)));
		}
		if since.is_none() {
			self.agents_epoch = None;
			self.tools_epoch = None;
			self.agent_rows.clear();
		}
		let main = doc.get("main");
		let rows_changed = if let Some(main) = main {
			let agents_epoch = doc.agents_epoch();
			if since.is_some() && self.agents_epoch == Some(agents_epoch) {
				false
			} else {
				let changed = agent_rows(doc, main, since, &mut self.agent_rows);
				self.agents_epoch = Some(agents_epoch);
				changed
			}
		} else {
			self.agents_epoch = None;
			let changed = !self.agent_rows.is_empty();
			self.agent_rows.clear();
			changed
		};
		if dock_changed || rows_changed {
			let agents = subagents(
				doc,
				&self.model,
				&self.agent_rows,
				self.focused_name.as_deref(),
				self.focused_running,
			);
			self.subagents = agents.models;
			self.focused = agents.focused;
			self.main = agents.main;
		}
		let Some(main) = main else {
			self.tools_epoch = None;
			return;
		};
		let tools_epoch = doc.tools_epoch();
		if since.is_some() && self.tools_epoch == Some(tools_epoch) {
			return;
		}
		let mut edits = Vec::new();
		tools(doc, main, since, &mut self.tools, &mut edits);
		self.tools_epoch = Some(tools_epoch);
		if let (Some(news), Some(_), true, false) = (news, since, busy, edits.is_empty()) {
			news.push(AgentNews::Edited {
				cwd: Some(pane.dir.path.to_string_lossy().into_owned()),
				edits,
			});
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainState {
	Working,
	Waiting,
	Idle,
}

/// Whether a reported turn end can be attributed to the main session,
/// rather than a child or the main yielding while its children continue.
#[expect(
	clippy::fn_params_excessive_bools,
	reason = "a pure predicate over independent observed flags, tested as a truth table"
)]
fn finished(
	previous: Option<MainState>,
	current: Option<MainState>,
	focused: bool,
	had_subagents: bool,
	has_subagents: bool,
	root: bool,
) -> bool {
	root
		&& !has_subagents
		&& current.map_or(!focused && !had_subagents, |state| {
			state == MainState::Idle
				&& matches!(previous, Some(MainState::Working | MainState::Waiting))
		})
}

/// A chat's currently working subagents and main session.
struct Subagents {
	models:  Vec<String>,
	focused: bool,
	main:    Option<MainState>,
}

/// Reads the tray as the authority when present: old transcript rows may
/// still say running after a resumed session. Without a tray, the latest row
/// for each name is the best available view of the roster. The main
/// session's state is the tray's `main` prop, when it says one.
fn subagents(
	doc: &Document,
	composer_model: &str,
	rows: &[(String, bool, String)],
	focused_name: Option<&str>,
	focused_running: bool,
) -> Subagents {
	let focused = focused_name.is_some_and(|name| !name.is_empty());
	let dock = doc.get("dock");
	let tray = dock.and_then(|dock| doc.children(dock).find(|n| role(n) == "omp.tray"));
	// omp leaves out `main` while the tray holds no cards (it is hidden
	// then): the pane's status tells the main session's state.
	let main = tray
		.and_then(|tray| tray.props().get("main").and_then(|v| v.as_str()))
		.map(|main| match main {
			"working" => MainState::Working,
			"waiting" => MainState::Waiting,
			_ => MainState::Idle,
		});
	let mut models = Vec::new();
	let mut focused_counted = false;
	let mut focused_in_tray = false;
	if let Some(tray) = tray {
		let mut seen = HashSet::new();
		for card in doc.children(tray) {
			let props = card.props();
			if role(card) != "omp.tray.card"
				|| props
					.get("item")
					.and_then(|v| v.as_str())
					.unwrap_or("agent")
					!= "agent"
			{
				continue;
			}
			let Some(id) = props
				.get("ref")
				.and_then(|v| v.as_str())
				.filter(|s| !s.is_empty())
			else {
				continue;
			};
			let is_focused = focused_name.is_some_and(|name| agent_matches(id, name));
			focused_in_tray |= is_focused;
			if props
				.get("status")
				.and_then(|v| v.as_str())
				.unwrap_or("running")
				!= "running"
				|| !seen.insert(id)
			{
				continue;
			}
			focused_counted |= is_focused;
			let model = find(doc, card, &|n| role(n) == "omp.tray.model")
				.map(|node| content(doc, node))
				.filter(|model| !model.is_empty())
				.or_else(|| {
					rows
						.iter()
						.find(|(name, _, model)| name == id && !model.is_empty())
						.map(|(_, _, model)| model.clone())
				})
				.unwrap_or_else(|| {
					if is_focused {
						composer_model.to_owned()
					} else {
						String::new()
					}
				});
			models.push(model);
		}
	} else {
		for (id, running, model) in rows {
			if *running {
				let is_focused = focused_name.is_some_and(|name| agent_matches(id, name));
				focused_counted |= is_focused;
				models.push(if model.is_empty() && is_focused {
					composer_model.to_owned()
				} else {
					model.clone()
				});
			}
		}
	}
	// The focused agent can be nested and absent from the main tray/roster.
	if focused && focused_running && !focused_counted && !focused_in_tray {
		models.push(composer_model.to_owned());
	}
	Subagents { models, focused, main }
}

/// omp displays nesting with `>` in transcript rows and `.` in tray refs.
/// The focused header can show just the final segment.
fn agent_matches(id: &str, name: &str) -> bool {
	id == name || id.rsplit('.').next() == Some(name)
}

/// Collect each agent's last transcript row changed after `since`, including
/// settled rows so that they replace an earlier running row with the same
/// name. Returns whether any kept row changed. Only the subtrees changed
/// after `since` ([`Document::subtree_epoch`]) are visited.
fn agent_rows(
	doc: &Document,
	node: &Node,
	since: Option<EpochId>,
	rows: &mut Vec<(String, bool, String)>,
) -> bool {
	if node.subtree_agents() == 0 || !doc.subtree_epoch(node).newer_than(since) {
		return false;
	}
	let is_agent = node.kind() == Kind::Agent;
	let mut changed = is_agent && doc.node_epoch(node).newer_than(since);
	if changed {
		let props = node.props();
		if let Some(name) = props
			.get("name")
			.and_then(|v| v.as_str())
			.filter(|s| !s.is_empty())
		{
			let row = (
				name.replace('>', "."),
				props.get("status").and_then(|v| v.as_str()) == Some("running"),
				props
					.get("model")
					.and_then(|v| v.as_str())
					.unwrap_or_default()
					.to_owned(),
			);
			if let Some(existing) = rows.iter_mut().find(|(id, ..)| *id == row.0) {
				*existing = row;
			} else {
				rows.push(row);
			}
		} else {
			changed = false;
		}
	}
	if node.subtree_agents() > u32::from(is_agent) {
		for child in doc.children(node) {
			if child.subtree_agents() > 0 {
				changed |= agent_rows(doc, child, since, rows);
			}
		}
	}
	changed
}

/// What the overlays at or below `node` ask of the user, if anything.
fn asks(doc: &Document, node: &Node) -> Option<Ask> {
	let ask = match role(node) {
		r if r.starts_with("omp.overlay.ask") => Some(Ask::Question),
		r if r.starts_with("omp.overlay.planReview") => Some(Ask::Plan),
		r if r.starts_with("omp.overlay.permission") => Some(Ask::Permission),
		_ => None,
	};
	ask.or_else(|| doc.children(node).find_map(|child| asks(doc, child)))
}

/// What `pane`'s status report is blocked on, as the pet tells it: a login
/// is a permission it needs.
const fn blocked(blocker: Blocker) -> Ask {
	match blocker {
		Blocker::Question => Ask::Question,
		Blocker::Permission | Blocker::Auth => Ask::Permission,
	}
}

/// Collects into `edits` the file edits of the tool cards at or below
/// `node` changed after stamp `since` that turned `done` and are not in
/// `seen` (which takes them in).
fn tools(
	doc: &Document,
	node: &Node,
	since: Option<EpochId>,
	seen: &mut HashSet<String>,
	edits: &mut Vec<FileEdit>,
) {
	if node.subtree_omp_tools() == 0 || !doc.subtree_epoch(node).newer_than(since) {
		return;
	}
	let is_tool = part::omp_tool(node).is_some();
	if is_tool
		&& doc.node_epoch(node).newer_than(since)
		&& node.props().get("status").and_then(|s| s.as_str()) == Some("done")
		&& let Some(key) = node.props().get("key").and_then(|k| k.as_str())
		&& seen.insert(key.to_owned())
		&& let Some(edit) = edit(node)
	{
		edits.push(edit);
	}
	if node.subtree_omp_tools() > u32::from(is_tool) {
		for child in doc.children(node) {
			if child.subtree_omp_tools() > 0 {
				tools(doc, child, since, seen, edits);
			}
		}
	}
}

/// The file and line counts a done tool card shows, delegating to the
/// shared snapshot parser.
fn edit(node: &Node) -> Option<FileEdit> {
	let (path, added, removed) = crate::agent_snapshot::tool_edit(node)?;
	Some(FileEdit { path, added, removed })
}

/// The agent's name on the pet's bubbles.
fn name(pane: &Pane) -> String {
	match Program::of(pane) {
		Program::Hermes => "Hermes",
		Program::Omp => "omp",
		program @ (Program::Claude | Program::Codex) => program.label(),
		_ => return tr!("widgets.clawdi_watch.your_agent").into_owned(),
	}
	.to_owned()
}

/// The session's title.
fn title(pane: &Pane) -> Option<String> {
	pane.title().map(std::borrow::Cow::into_owned)
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};
	use stencil_term::{Config, Screen};

	use super::*;

	fn screen(main: Value, dock: Value) -> Screen {
		let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
		let send = |screen: &mut Screen, verb: &str, body: Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		send(&mut screen, "o", json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		send(
			&mut screen,
			"f",
			json!({"sf": "s1", "s": 1, "ops": [
				["add", "main", "s1", null, {"id": "main", "k": "col", "c": main}],
				["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": dock}],
			]}),
		);
		screen
	}

	fn card(id: &str, status: &str, model: &str) -> Value {
		json!({"id": format!("card-{id}"), "k": "col", "p": {
			"role": "omp.tray.card", "item": "agent", "ref": id, "status": status
		}, "c": [{"id": format!("model-{id}"), "k": "text", "p": {
			"role": "omp.tray.model", "text": model
		}}]})
	}

	/// [`subagents`] as [`Watched::read_chat`] calls it: with the chat's
	/// transcript rows and its composer's focus.
	fn read_subagents(doc: &Document, composer_model: &str) -> Subagents {
		let mut rows = Vec::new();
		if let Some(main) = doc.get("main") {
			agent_rows(doc, main, None, &mut rows);
		}
		let dock = doc.get("dock");
		let name = dock
			.and_then(|dock| find(doc, dock, &|n| role(n) == "omp.composer.agent"))
			.map(|node| content(doc, node).replace('>', "."));
		let running = dock
			.and_then(|dock| find(doc, dock, &|n| role(n).starts_with("omp.editor")))
			.is_some_and(|editor| {
				editor.props().get("tone").and_then(|v| v.as_str()) == Some("pending")
			});
		subagents(doc, composer_model, &rows, name.as_deref(), running)
	}

	#[test]
	fn tray_counts_running_agents_not_jobs_history_or_duplicate_rows() {
		let main = json!([
			{"id": "old", "k": "agent", "p": {"name": "old", "status": "running", "model": "old-model"}},
			{"id": "a", "k": "agent", "p": {"name": "A", "status": "running", "model": "row-model"}}
		]);
		let dock = json!([{"id": "tray", "k": "col", "p": {"role": "omp.tray", "main": "idle"}, "c": [
			card("A", "running", "anthropic/sonnet"),
			card("B", "done", "done-model"),
			card("C", "queued", "queued-model"),
			{"id": "job", "k": "col", "p": {"role": "omp.tray.card", "item": "job", "ref": "job", "status": "running"}},
			{"id": "duplicate", "k": "col", "p": {"role": "omp.tray.card", "item": "agent", "ref": "A", "status": "running"}}
		]}]);
		let screen = screen(main, dock);
		let doc = screen.surfaces().live().expect("surface").doc();
		let agents = read_subagents(doc, "");
		assert_eq!(agents.models, ["anthropic/sonnet"]);
		assert!(agents.main == Some(MainState::Idle));
	}

	#[test]
	fn focused_agent_is_counted_once_and_roster_keeps_latest_status() {
		let main = json!([
			{"id": "a1", "k": "agent", "p": {"name": "A", "status": "running", "model": "old"}},
			{"id": "a2", "k": "agent", "p": {"name": "A", "status": "done"}},
			{"id": "b", "k": "agent", "p": {"name": "Parent>B", "status": "running"}}
		]);
		let dock = json!([
			{"id": "focus", "k": "text", "p": {"role": "omp.composer.agent", "text": "B"}},
			{"id": "editor", "k": "col", "p": {"role": "omp.editor", "tone": "pending"}}
		]);
		let screen = screen(main, dock);
		let doc = screen.surfaces().live().expect("surface").doc();
		let agents = read_subagents(doc, "openai/model");
		assert!(agents.focused);
		assert_eq!(agents.models, ["openai/model"]);
		assert!(agents.main.is_none());
	}

	#[test]
	fn focused_tray_agent_is_not_double_counted_and_can_use_composer_model() {
		let dock = json!([
			{"id": "tray", "k": "col", "p": {"role": "omp.tray", "main": "working"}, "c": [
				card("Parent.B", "running", ""),
				card("other", "running", "anthropic/model")
			]},
			{"id": "focus", "k": "text", "p": {"role": "omp.composer.agent", "text": "B"}},
			{"id": "editor", "k": "col", "p": {"role": "omp.editor", "tone": "pending"}}
		]);
		let screen = screen(json!([]), dock);
		let agents = read_subagents(screen.surfaces().live().expect("surface").doc(), "openai/model");
		assert_eq!(agents.models, ["openai/model", "anthropic/model"]);
		assert!(agents.main == Some(MainState::Working));
	}

	/// omp's tray without cards is hidden and leaves out `main`: the main
	/// session's state is then its status report's, not idle.
	#[test]
	fn hidden_tray_without_main_defers_to_the_status() {
		let dock = json!([{"id": "tray", "k": "col", "p": {"role": "omp.tray", "hidden": true}}]);
		let screen = screen(json!([]), dock);
		let agents =
			read_subagents(screen.surfaces().live().expect("surface").doc(), "anthropic/model");
		assert!(agents.models.is_empty());
		assert!(agents.main.is_none());
	}

	#[test]
	fn completion_is_only_for_the_main_session_not_yields() {
		use MainState::{Idle, Waiting, Working};
		assert!(finished(None, None, false, false, false, true));
		assert!(finished(Some(Working), Some(Idle), false, false, false, true));
		assert!(finished(Some(Waiting), Some(Idle), false, false, false, true));
		assert!(!finished(Some(Working), Some(Idle), false, false, true, true));
		assert!(!finished(Some(Working), Some(Waiting), false, false, false, true));
		assert!(!finished(Some(Idle), Some(Idle), true, true, false, true));
		assert!(!finished(None, None, true, true, false, true));
		assert!(!finished(None, None, false, false, false, false));
	}

	#[test]
	fn reads_line_stats() {
		assert_eq!(crate::agent_snapshot::edit_stat("+2 −1"), Some((2, 1)));
		assert_eq!(crate::agent_snapshot::edit_stat("+34 -0"), Some((34, 0)));
		assert_eq!(crate::agent_snapshot::edit_stat("4 steps"), None);
		assert_eq!(crate::agent_snapshot::edit_stat("+2 −1 lines"), None);
	}
}

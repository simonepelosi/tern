//! omp's subagents on the phone ([`Env::phone`]): the way into an agent, the
//! way home, and who you are talking to. On the desktop it only marks the
//! composer of a viewed agent (`.ag-viewing`).
//!
//! - The Task card's agent rows ([`crate::kinds::work`]) enter their agent on a
//!   tap (`focus:<id>` on the composer, the action the viewing header's crumbs
//!   send) and wear a chevron (`.ag-enter`, `span.ag-chev`); a long press
//!   offers Open, the row's details and the agent hub ([`row_menu`]).
//! - Holding the composer lists the session's agents to jump to (the main
//!   session first while omp shows one of them, running ones before the rest),
//!   then the hub and, while a turn runs, Stop ([`list`]): the menu rises out
//!   of the composer (`from` of [`Output::Menu`]), so a tap on the composer
//!   types and a hold goes to an agent. The hub opens on the click of the HUD's
//!   agents segment (the `omp.hud.seg` whose click is `agents.open`), or on a
//!   host with the `tray` feature of omp's tray (`omp.tray`, [`crate::tray`])
//!   when it says it opens one (`hub`). An older omp's tray opens none: there
//!   the hold lists every agent, All agents raises that list ([`open`]) and
//!   Kill goes through the tray's card action ([`kill`]). Neither shows on the
//!   phone: the segment gives way (`.ag-seg`), as the tray does.
//! - The folded composer's caption says who a message goes to: the agent omp
//!   shows, else the program ([`addressee`]).
//! - [`viewing`] tells the host which agent omp shows, for its title.
//! - The composer wears `.ag-viewing` while it holds the viewing header
//!   (`omp.composer.focus`), on every host: Esc then goes back to the main
//!   session, so the chat styles that name it on Stop leave it out.
//! - The menus answer with local actions (`agent:<verb>[:<id>]`, [`local`]):
//!   they act on other nodes than the one the menu is for, or confirm first.

use serde_json::{Value, json};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_term::{
	Document, Kind, Node,
	surface::part::{self, Chat},
};
use stencil_ui::{Document as UiDocument, Event, EventKind, Modifiers, NodeId, PointerButton};

use crate::{
	Haptic,
	props::Props,
	text,
	view::{self, Cx, MenuItem, MenuRow, Output, State, queue_act},
};

/// The hub's click action on the HUD's agents segment.
const HUB_ACT: &str = "agents.open";
/// The prefix of the composer's actions that show an agent (`focus:<id>`).
const FOCUS_ACT: &str = "focus:";
/// The prefix of the local actions the menus answer with ([`local`]).
const LOCAL: &str = "agent:";
/// Most agents the composer's hold lists ([`list`]); the hub has the rest.
const LISTED: usize = 6;

/// What the phone keeps for omp's subagents between syncs (a field of
/// [`State`]).
#[derive(Default)]
pub(crate) struct Agents {
	/// The composer's node (its `focus:<id>` actions show an agent).
	composer: Option<String>,
	/// The way back to the main session: the node and its click action.
	main:     Option<(String, String)>,
	/// The node whose click opens the hub: the HUD's agents segment, else
	/// omp's tray.
	hub:      Option<String>,
	/// `hub` is omp's tray, which stays in the dock without agents: the
	/// session's agents say whether there is a way in ([`Agents::has_hub`]).
	tray:     bool,
	/// `hub` is a tray that opens no hub (it carries no `hub`, from before
	/// omp opened one there): the phone lists the agents itself ([`open`])
	/// and kills through the tray's cards ([`kill`]).
	lists:    bool,
	/// A turn runs (the composer's `pending` tone): Stop is offered.
	running:  bool,
	/// The host is a phone: holding the composer lists the agents.
	phone:    bool,
	/// The agents the transcript's Task cards name, in order, and the
	/// `main` subtree revision they were read at (a document read anew at
	/// the same sequence is another revision).
	roster:   (Option<stencil_term::surface::EpochId>, Vec<Agent>),
	/// The agents omp's tray has a card for (`omp.tray`), in its order.
	carded:   Vec<Agent>,
	/// Where the last agent menu opened (viewport px): its confirm opens
	/// there too.
	at:       Vec2,
	/// Hub pickers switched to their tree, by node id.
	treed:    HashSet<String>,
	/// The open hub's rows: each agent's status dot.
	dots:     HashMap<String, String>,
	/// The picker element listened on for a row's hold.
	held:     HashSet<NodeId>,
	/// A hub action asked for before the hub opened (`kill`, the agent): it
	/// runs on that agent as the hub's Agents tab draws.
	pending:  Option<(String, String)>,
}

impl Agents {
	/// Whether there is a way into the session's agents ([`open`]): omp's
	/// hub, or on a tray host any agent to list.
	pub(crate) const fn has_hub(&self) -> bool {
		self.hub.is_some() && !(self.tray && self.roster.1.is_empty() && self.carded.is_empty())
	}

	/// The composer's node, whose actions show an agent or stop the turn.
	pub(crate) fn composer(&self) -> Option<String> {
		self.composer.clone()
	}
}

/// An agent a Task card names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Agent {
	/// Its id (what `focus:` takes).
	id:     String,
	/// Its status (`running`, `done`, `failed`, …).
	status: String,
	/// What it was asked, on one line.
	task:   String,
}

/// The subagent omp shows ([`viewing`]): what its composer and transcript
/// say about it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Viewing {
	/// Its name.
	pub agent:      String,
	/// How many levels are above it (the main session is one).
	pub depth:      usize,
	/// The level right above it (`Main` for a top-level agent).
	pub parent:     String,
	/// Its turn runs.
	pub running:    bool,
	/// The model its composer names, when it names one.
	pub model:      Option<String>,
	/// What it has cost (its composer's usage), when known.
	pub cost:       Option<String>,
	/// How full its context is (0–1) and that as words (`19K / 200K`).
	pub context:    Option<(f32, String)>,
	/// What it was asked: its transcript's first user turn.
	pub assignment: Option<String>,
}

/// The subagent omp shows (its viewing header, `omp.composer.agent`), with
/// its depth, whether its turn runs and its model; `None` on the main
/// session.
pub fn viewing(doc: &Document) -> Option<Viewing> {
	let dock = doc.get("dock")?;
	let agent = first(doc, dock, |n| role(n) == Some("omp.composer.agent"))?;
	let name = plain(agent);
	if name.is_empty() {
		return None;
	}
	let composer = first(doc, dock, |n| role(n).is_some_and(|r| r.starts_with("omp.editor")));
	let running = composer.is_some_and(|c| Props(c.props()).tone() == Some("pending"));
	let part = |r: &str| {
		composer
			.and_then(|c| first(doc, c, |n| role(n) == Some(r)))
			.map(|m| leaf_text(doc, m))
			.filter(|m| !m.is_empty())
	};
	let context = composer
		.and_then(|c| first(doc, c, |n| role(n) == Some("omp.composer.context")))
		.and_then(|m| {
			let p = Props(m.props());
			#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
			let v = p.num("value")?.clamp(0.0, 1.0) as f32;
			let label = p.str("label").unwrap_or_default();
			let label = match p.str("total") {
				Some(total) if !label.is_empty() => {
					tr!("agents.progress", label = label, total = total)
				},
				_ => label.to_owned(),
			};
			Some((v, label))
		});
	let assignment = doc
		.get("main")
		.and_then(|m| first(doc, m, |n| part::chat(n) == Some(Chat::Prompt)))
		.map(|u| leaf_text(doc, u))
		.filter(|a| !a.is_empty());
	let above = view::ancestors(doc);
	Some(Viewing {
		agent: name,
		depth: above.len(),
		parent: above.last().map_or_default(|l| l.label.clone()),
		running,
		model: part("omp.composer.model"),
		cost: part("omp.composer.usage"),
		context,
		assignment,
	})
}

/// Who the folded composer's caption on a phone says a message goes to: the
/// subagent omp shows (its viewing header's `omp.composer.agent`), else the
/// program (`omp`).
pub(crate) fn addressee(cx: &Cx<'_>) -> String {
	let doc = cx.doc();
	view::composer_node(cx.st, doc)
		.and_then(|c| first(doc, c, |n| role(n) == Some("omp.composer.agent")))
		.map(plain)
		.filter(|n| !n.is_empty())
		.unwrap_or_else(|| cx.env.surfaces.app().unwrap_or("omp").to_owned())
}

/// Keeps what the phone's agent controls act on (see the module docs): the
/// composer, the way home, the hub and the agents to list; and on the phone
/// the HUD's agents segment gives way to the composer's hold (`.ag-seg`).
/// Marks the composer of a viewed agent (`.ag-viewing`) on every host.
pub(crate) fn sync(cx: &mut Cx<'_>) {
	let doc = cx.doc();
	let phone = cx.env.phone;
	let composer = view::composer_node(cx.st, doc);
	let above = view::ancestors(doc);
	let ag = &mut cx.st.chrome.agents;
	ag.phone = phone;
	ag.composer = composer.map(|n| n.id().to_owned());
	ag.running = composer.is_some_and(|c| Props(c.props()).tone() == Some("pending"));
	ag.main = above.first().map(|l| (l.node.clone(), l.act.clone()));
	let dock = doc.get("dock");
	let seg = dock
		.and_then(|d| first(doc, d, |n| role(n) == Some("omp.hud.seg") && click(n) == Some(HUB_ACT)));
	// omp's tray takes `agents.open` as its pill's segment did, once it says so.
	let tray = dock.and_then(|d| doc.children(d).find(|n| crate::tray::is_tray(n)));
	ag.hub = seg.or(tray).map(|n| n.id().to_owned());
	ag.tray = seg.is_none() && tray.is_some();
	ag.lists = ag.tray && tray.is_some_and(|t| !Props(t.props()).flag("hub"));
	if phone && let Some(main) = doc.get("main") {
		let stamp = doc.subtree_epoch(main);
		if ag.roster.0 != Some(stamp) {
			ag.roster = (Some(stamp), roster(doc, main));
		}
	}
	ag.carded = match tray {
		Some(t) if phone => tray_agents(doc, t),
		_ => Vec::new(),
	};
	let lists = phone && ag.hub.is_some();
	if let Some(el) = seg.and_then(|n| cx.st.nodes.get(n.id())).map(|m| m.el) {
		cx.ui.toggle_class(el, "ag-seg", phone);
	}
	// The composer's hold lists the agents ([`list`]); else it is the field's
	// menu.
	if let Some(node) = composer
		&& let Some(el) = cx.st.nodes.get(node.id()).map(|m| m.el)
	{
		cx.ui.toggle_class(el, "ag-hold", lists);
		let viewed = first(doc, node, |n| role(n) == Some("omp.composer.focus")).is_some();
		if cx.ui.has_class(el, "ag-viewing") != viewed {
			cx.ui.toggle_class(el, "ag-viewing", viewed);
			// Stop loses or regains its key: the bar's items measure anew.
			cx.st.composer.bar.refit();
		}
	}
}

/// The agents the transcript's Task cards name, in order of first mention,
/// each with its latest status.
fn roster(doc: &Document, main: &Node) -> Vec<Agent> {
	let mut out: Vec<Agent> = Vec::new();
	let mut stack = vec![main];
	while let Some(node) = stack.pop() {
		if node.kind() == Kind::Agent {
			let p = Props(node.props());
			if let Some(name) = p.str("name").filter(|n| !n.is_empty()) {
				let agent = Agent {
					id:     agent_id(name),
					status: p.str("status").unwrap_or("pending").to_owned(),
					task:   text::plain(&p.text("task")),
				};
				match out.iter_mut().find(|a| a.id == agent.id) {
					Some(a) => *a = agent,
					None => out.push(agent),
				}
			}
		}
		let at = stack.len();
		stack.extend(doc.children(node));
		stack[at..].reverse();
	}
	out
}

/// The agents omp's tray `tray` has a card for: each card's `ref` (the id
/// focusing takes), status and what it does.
fn tray_agents(doc: &Document, tray: &Node) -> Vec<Agent> {
	doc.children(tray)
		.filter(|c| {
			let p = Props(c.props());
			p.str("role") == Some("omp.tray.card") && p.str("item") == Some("agent")
		})
		.filter_map(|c| {
			let p = Props(c.props());
			let task = first(doc, c, |n| role(n) == Some("omp.tray.doing")).map_or_default(plain);
			Some(Agent {
				id: p.str("ref")?.to_owned(),
				status: p.str("status").unwrap_or("running").to_owned(),
				task,
			})
		})
		.collect()
}

/// The id omp focuses an agent by, from the name its Task card shows
/// (nesting drawn as `A>B` is `A.B`).
pub(crate) fn agent_id(name: &str) -> String {
	name.replace('>', ".")
}

/// Holding the composer (element `from`, the finger at viewport `x`, `y`) on
/// a phone whose session has agents: the agents to jump to, the main session
/// first while omp shows one of them and running ones before the rest, at
/// most [`LISTED`], then the hub and, while a turn runs, Stop; the menu rises
/// out of `from` (a medium impact as it lifts). On a tray that opens no hub
/// (an older omp's) it lists every agent. False elsewhere, while omp shows no
/// hub, and on a tray host with nothing to list.
pub(crate) fn list(st: &mut State, from: NodeId, x: f32, y: f32) -> bool {
	if !menu(st, from, x, y) {
		return false;
	}
	st.out.push(Output::Haptic(Haptic::Medium));
	true
}

/// The menu [`list`] raises, without its impact; whether there was one.
fn menu(st: &mut State, from: NodeId, x: f32, y: f32) -> bool {
	let ag = &st.chrome.agents;
	let (true, Some(hub), Some(_)) = (ag.phone, ag.hub.clone(), ag.composer.as_ref()) else {
		return false;
	};
	let carded = ag
		.carded
		.iter()
		.filter(|c| ag.roster.1.iter().all(|a| a.id != c.id));
	let mut agents: Vec<&Agent> = ag.roster.1.iter().chain(carded).collect();
	if ag.tray && agents.is_empty() && ag.main.is_none() {
		return false;
	}
	// A stable sort: each group keeps the order the session named them in.
	agents.sort_by_key(|a| !matches!(a.status.as_str(), "running" | "pending"));
	let shown = if ag.lists { agents.len() } else { LISTED };
	let mut items: Vec<MenuItem> = Vec::with_capacity(agents.len().min(shown) + 5);
	items.push(MenuItem {
		row: MenuRow::Header,
		label: tr!("agents.jump_to").into(),
		..MenuItem::default()
	});
	if ag.main.is_some() {
		items.push(MenuItem {
			icon: Some("home".into()),
			..MenuItem::new(format!("{LOCAL}main"), tr!("agents.main"))
		});
	}
	for a in agents.iter().take(shown) {
		items.push(MenuItem {
			icon: Some(status_icon(&a.status).into()),
			detail: (!a.task.is_empty()).then(|| a.task.clone()),
			..MenuItem::new(format!("{LOCAL}open:{}", a.id), a.id.clone())
		});
	}
	let stop = ag.running && agents.iter().any(|a| a.status == "running");
	if !ag.lists {
		items.push(MenuItem { row: MenuRow::Separator, ..MenuItem::default() });
		let all = if agents.len() > LISTED {
			tr!("agents.all_agents", count = agents.len())
		} else {
			tr!("agents.all_agents_unspecified").into_owned()
		};
		items.push(MenuItem { icon: Some("users".into()), ..MenuItem::new(HUB_ACT, all) });
	} else if stop {
		items.push(MenuItem { row: MenuRow::Separator, ..MenuItem::default() });
	}
	if stop {
		items.push(MenuItem {
			icon: Some("stop".into()),
			danger: true,
			detail: Some(tr!("agents.stops_this_turn_and_the_agents").into()),
			..MenuItem::new(format!("{LOCAL}stop"), tr!("agents.stop_running_agents"))
		});
	}
	st.chrome.agents.at = Vec2::new(x, y);
	st.out
		.push(Output::Menu { node: hub, item: None, x, y, items, from: Some(from) });
	true
}

/// Opens the way into the session's agents (the phone's All agents, its
/// agent pill): omp's hub on the next sync, as a click on the HUD's agents
/// segment does, or, when omp's tray opens none (an older omp's), the list
/// the composer's hold raises ([`list`]), rising out of the composer. False
/// while omp shows neither.
pub(crate) fn open(st: &mut State, ui: &mut UiDocument) -> bool {
	let ag = &st.chrome.agents;
	let Some(hub) = ag.hub.clone() else {
		return false;
	};
	if !ag.lists {
		queue_act(st, &hub, None, HUB_ACT, Modifiers::default());
		return true;
	}
	let Some(from) = ag
		.composer
		.as_ref()
		.and_then(|c| st.nodes.get(c))
		.map(|m| m.el)
	else {
		return false;
	};
	let r = ui.rect(from).raw();
	menu(st, from, r.center().x, r.y)
}

/// Kills subagent `agent`: by opening the hub, which runs its Kill on that
/// agent as it draws ([`picker`]), or through the card action of a tray that
/// opens no hub. False while omp shows no hub.
pub(crate) fn kill(st: &mut State, agent: &str) -> bool {
	let Some(hub) = st.chrome.agents.hub.clone() else {
		return false;
	};
	if st.chrome.agents.lists {
		st.event(json!({ "ev": "action", "id": hub, "act": "tray.kill", "value": agent_id(agent) }));
	} else {
		queue_act(st, &hub, None, HUB_ACT, Modifiers::default());
		st.chrome.agents.pending = Some(("kill".to_owned(), agent.to_owned()));
	}
	true
}

/// The icon a menu row shows for an agent's `status`.
fn status_icon(status: &str) -> &'static str {
	match status {
		"running" | "pending" => "activity",
		"done" | "idle" => "check",
		"failed" => "x",
		"aborted" => "slash",
		_ => "pause",
	}
}

/// Whether a click on Task card row `row` entered its agent (the phone's
/// `.ag-enter` rows): `focus:<id>` goes to the composer, as a crumb's does.
pub(crate) fn enter(st: &mut State, ui: &mut UiDocument, row: NodeId, ev: &Event) -> bool {
	if !ui.has_class(row, "ag-enter") {
		return false;
	}
	let (Some(id), Some(composer)) = (
		ui.attr(row, "data-agent")
			.and_then(|v| v.text())
			.map(|t| t.to_string()),
		st.chrome.agents.composer.clone(),
	) else {
		return false;
	};
	view::run_action(st, ui, &composer, &format!("{FOCUS_ACT}{id}"), ev);
	true
}

/// A long press on Task card row `row` of agent node `node`: Open, the
/// row's details (when it folds) and the agent hub; a medium impact as it
/// lifts.
pub(crate) fn row_menu(
	st: &mut State,
	ui: &mut UiDocument,
	node: &str,
	row: NodeId,
	ev: &mut Event,
) {
	if ev.button != PointerButton::Secondary || !ui.has_class(row, "ag-enter") {
		return;
	}
	let Some(id) = ui
		.attr(row, "data-agent")
		.and_then(|v| v.text())
		.map(|t| t.to_string())
	else {
		return;
	};
	ev.prevent();
	ev.stop();
	let r = ui.rect(row).raw();
	let mut items = vec![MenuItem {
		icon: Some("open".into()),
		..MenuItem::new(format!("{LOCAL}open:{id}"), tr!("agents.open_agent", id = id))
	}];
	if ui.has_class(ui.parent(row).unwrap_or(row), "collapsible") {
		let open = !ui.has_class(ui.parent(row).unwrap_or(row), "collapsed");
		items.push(MenuItem {
			icon: Some(if open { "minimize" } else { "expand" }.into()),
			..MenuItem::new(
				format!("{LOCAL}details"),
				if open {
					tr!("agents.hide_details")
				} else {
					tr!("agents.show_details")
				},
			)
		});
	}
	if st.chrome.agents.has_hub() {
		items.push(MenuItem {
			icon: Some("users".into()),
			..MenuItem::new(format!("{LOCAL}hub"), tr!("agents.all_agents_unspecified"))
		});
	}
	st.chrome.agents.at = Vec2::new(r.x + 16.0, r.y + r.h);
	st.out.push(Output::Haptic(Haptic::Medium));
	st.out.push(Output::Menu {
		node: node.to_owned(),
		item: None,
		x: r.x + 16.0,
		y: r.y + r.h,
		items,
		from: None,
	});
}

/// Runs local action `act` chosen from a menu on node `id` (`agent:…`, see
/// the module docs); false for any other action, which resolves as usual.
pub(crate) fn local(cx: &mut Cx<'_>, id: &str, act: &str) -> bool {
	let Some(rest) = act.strip_prefix(LOCAL) else {
		return false;
	};
	let (verb, arg) = rest.split_once(':').unwrap_or((rest, ""));
	let ag = &cx.st.chrome.agents;
	match verb {
		"open" => {
			if let Some(c) = ag.composer.clone() {
				cx.st
					.event(json!({ "ev": "action", "id": c, "act": format!("{FOCUS_ACT}{arg}") }));
			}
		},
		"main" => {
			if let Some((node, act)) = ag.main.clone() {
				cx.st
					.event(json!({ "ev": "action", "id": node, "act": act }));
			}
		},
		"details" => {
			cx.st.toggle(cx.ui, id);
		},
		"hub" => {
			open(cx.st, cx.ui);
		},
		"stop" => {
			if let Some(c) = ag.composer.clone() {
				cx.st
					.event(json!({ "ev": "action", "id": c, "act": "interrupt" }));
				cx.st.out.push(Output::Haptic(Haptic::Rigid));
			}
		},
		_ => return hub_local(cx, id, verb, arg),
	}
	true
}

/// Marks omp's agent pickers on the phone and wires their rows' holds
/// (called last in [`crate::kinds::picker::render`]): the hub's Agents tab
/// (`.ag-hub`), always drawn as the tree (it asks omp for its By parent
/// projection once), its Activity tab (`.ag-acts`) and the agent types
/// (`.ag-defs`, omp's agents config). A hold on a hub row selects it and
/// offers Open, Revive and Kill… (which confirms); on an agent type, Customize
/// override…, its switch, Model… and Reload.
pub(crate) fn picker(cx: &mut Cx<'_>, node: &Node, root: NodeId) {
	let p = Props(node.props());
	let hub = p
		.arr("tabs")
		.iter()
		.any(|t| t.get("id").and_then(Value::as_str) == Some("activity"));
	let defs = !hub && p.str("noun") == Some("agents");
	let acts = hub && p.str("tab") == Some("activity");
	let phone = cx.env.phone;
	cx.ui.toggle_class(root, "ag-hub", phone && hub && !acts);
	cx.ui.toggle_class(root, "ag-acts", phone && acts);
	cx.ui.toggle_class(root, "ag-defs", phone && defs);
	if !phone || !(hub || defs) {
		return;
	}
	let id = node.id().to_owned();
	if hub && !acts {
		let flat = p.arr("actions").iter().any(|a| {
			a.get("id").and_then(Value::as_str) == Some("view")
				&& a.get("on").and_then(Value::as_bool) == Some(false)
		});
		if flat && cx.st.chrome.agents.treed.insert(id.clone()) {
			cx.st
				.event(json!({ "ev": "action", "id": id, "act": "view" }));
		}
		if let Some((act, agent)) = cx.st.chrome.agents.pending.take() {
			cx.st
				.event(json!({ "ev": "select", "id": id, "item": agent }));
			cx.st.event(json!({ "ev": "action", "id": id, "act": act }));
			cx.st.out.push(Output::Haptic(Haptic::Success));
		}
		cx.st.chrome.agents.dots = p
			.arr("items")
			.iter()
			.filter_map(|v| {
				let i = Props(v.as_object()?);
				Some((i.str("id")?.to_owned(), i.str("dot").unwrap_or_default().to_owned()))
			})
			.collect();
	}
	if cx.st.chrome.agents.held.insert(root) {
		cx.on(root, EventKind::PointerDown, move |st: &mut State, ui, ev| hub_menu(st, ui, &id, ev));
	}
}

/// A hold on a row of agent picker `picker` (see [`picker`]).
fn hub_menu(st: &mut State, ui: &mut UiDocument, picker: &str, ev: &mut Event) {
	if ev.button != PointerButton::Secondary {
		return;
	}
	let root = ev.current;
	let Some(row) = ui
		.inclusive_ancestors(ev.target)
		.take_while(|&a| a != root)
		.find(|&a| {
			ui.attr(a, "data-pk")
				.and_then(|v| v.text())
				.is_some_and(|v| &*v == "row")
		})
	else {
		return;
	};
	let Some(item) = ui
		.attr(row, "data-v")
		.and_then(|v| v.text())
		.map(|v| v.to_string())
	else {
		return;
	};
	let items = if ui.has_class(root, "ag-hub") {
		let dot = st.chrome.agents.dots.get(&item).map_or("", String::as_str);
		let revivable = matches!(dot, "muted" | "error");
		vec![
			MenuItem { row: MenuRow::Header, label: item.clone(), ..MenuItem::default() },
			MenuItem {
				icon: Some("open".into()),
				..MenuItem::new(format!("{LOCAL}enter:{item}"), tr!("agents.open_chat"))
			},
			MenuItem {
				icon: Some("refresh".into()),
				disabled: (!revivable)
					.then(|| tr!("agents.only_parked_or_killed_agents_can").into_owned()),
				..MenuItem::new(format!("{LOCAL}do:revive:{item}"), tr!("agents.revive"))
			},
			MenuItem { row: MenuRow::Separator, ..MenuItem::default() },
			MenuItem {
				icon: Some("x-circle".into()),
				danger: true,
				disabled: (dot == "error").then(|| tr!("agents.already_killed").into_owned()),
				..MenuItem::new(format!("{LOCAL}kill:{item}"), tr!("agents.kill_2"))
			},
		]
	} else if ui.has_class(root, "ag-defs") {
		let on = !ui.has_class(row, "off");
		vec![
			MenuItem {
				icon: Some("pen".into()),
				..MenuItem::new(format!("{LOCAL}do:configure:{item}"), tr!("agents.customize_override"))
			},
			MenuItem {
				checked: Some(on),
				..MenuItem::new(format!("{LOCAL}do:toggle:{item}"), tr!("agents.enabled"))
			},
			MenuItem {
				icon: Some("cpu".into()),
				..MenuItem::new(format!("{LOCAL}do:model:{item}"), tr!("agents.model"))
			},
			MenuItem { row: MenuRow::Separator, ..MenuItem::default() },
			MenuItem {
				icon: Some("refresh".into()),
				..MenuItem::new(format!("{LOCAL}do:reload:{item}"), tr!("agents.reload"))
			},
		]
	} else {
		return;
	};
	ev.prevent();
	ev.stop();
	let r = ui.rect(row).raw();
	st.event(json!({ "ev": "select", "id": picker, "item": item }));
	st.chrome.agents.at = Vec2::new(r.x + 16.0, r.y + r.h);
	st.out.push(Output::Haptic(Haptic::Medium));
	st.out.push(Output::Menu {
		node: picker.to_owned(),
		item: None,
		x: r.x + 16.0,
		y: r.y + r.h,
		items,
		from: None,
	});
}

/// Runs a hub menu's local action `verb` (`arg` the agent, or `act:agent`)
/// on picker `picker`; false for a verb it doesn't know.
fn hub_local(cx: &mut Cx<'_>, picker: &str, verb: &str, arg: &str) -> bool {
	match verb {
		"enter" => {
			cx.st
				.event(json!({ "ev": "activate", "id": picker, "item": arg }));
		},
		"kill" => {
			// Kill can't be taken back: it says what stops and what stays first.
			let (x, y) = (cx.st.chrome.agents.at.x, cx.st.chrome.agents.at.y);
			let items = vec![
				MenuItem {
					row: MenuRow::Header,
					label: tr!("agents.confirm_kill", name = arg),
					..MenuItem::default()
				},
				MenuItem {
					disabled: Some(String::new()),
					..MenuItem::new("", tr!("agents.its_turn_stops_now_its_transcript"))
				},
				MenuItem { row: MenuRow::Separator, ..MenuItem::default() },
				MenuItem {
					icon: Some("x-circle".into()),
					danger: true,
					..MenuItem::new(format!("{LOCAL}do:kill:{arg}"), tr!("agents.kill", name = arg))
				},
				MenuItem::new(format!("{LOCAL}cancel"), tr!("agents.cancel")),
			];
			cx.st.out.push(Output::Haptic(Haptic::Warning));
			cx.st.out.push(Output::Menu {
				node: picker.to_owned(),
				item: None,
				x,
				y,
				items,
				from: None,
			});
		},
		"do" => {
			let Some((act, item)) = arg.split_once(':') else {
				return true;
			};
			cx.st
				.event(json!({ "ev": "select", "id": picker, "item": item }));
			cx.st
				.event(json!({ "ev": "action", "id": picker, "act": act }));
			if matches!(act, "kill" | "revive") {
				cx.st.out.push(Output::Haptic(Haptic::Success));
			}
		},
		"cancel" => {},
		_ => return false,
	}
	true
}

/// The `role` prop of `node`.
fn role(node: &Node) -> Option<&str> {
	Props(node.props()).str("role")
}

/// The `actions.click` of `node`.
fn click(node: &Node) -> Option<&str> {
	Props(node.props())
		.obj("actions")
		.and_then(|a| a.str("click"))
}

/// `node`'s own text (`text` or `spans`), plain.
fn plain(node: &Node) -> String {
	text::plain(&Props(node.props()).spans_or_text())
}

/// The text of `node`'s first descendant (itself included) that has any.
fn leaf_text(doc: &Document, node: &Node) -> String {
	first(doc, node, |n| !plain(n).is_empty()).map_or_default(plain)
}

/// The first node under `root` (itself included) satisfying `want`, depth
/// first.
fn first<'d>(doc: &'d Document, root: &'d Node, want: impl Fn(&Node) -> bool) -> Option<&'d Node> {
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		if want(node) {
			return Some(node);
		}
		let at = stack.len();
		stack.extend(doc.children(node));
		stack[at..].reverse();
	}
	None
}

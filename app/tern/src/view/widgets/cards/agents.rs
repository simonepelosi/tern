//! The Agents widget's card: every agent pane across every tab and session,
//! grouped by what it asks of you — waiting on you, failed, working, done
//! (seen or not, while its program says so), then idle — so the bar's three
//! counts become the agents themselves.
//!
//! The head counts them all; a tally under it splits that count by state as
//! one segmented bar with a legend. Each row is the pane's app icon (its
//! deck tile, wearing the same state pip as its tab), its title, what its
//! program says it does or waits on (a waiting agent's blocker as a tag:
//! approval, question, sign-in), how long it has been at it
//! ([`Pane::state_since`]) and where it lives (its tab, its session when
//! another, or parked). A click on a row goes to that pane and puts the
//! card away; the foot opens a new agent block. With no agent anywhere the
//! card says so and offers the same.
//!
//! The widget's own click keeps going to the agent that most needs you
//! (`face::agents`): the card, which shows on a rest, lists the rest.
//!
//! Reading compares a small model ([`Model`]) built from the session's panes
//! (no background work); painting patches the retained tally and rows keyed
//! by group and pane, so the elapsed times tick each minute without
//! remounting the tiles, whose working pips keep breathing, and an agent that
//! comes, goes or changes group adds, removes or moves only its row. A
//! click on a row is a typed action the app carries out.

use std::{borrow::Cow, fmt::Write as _};

use jiff::Timestamp;
use stencil_i18n::tr;
use stencil_kit::Kbds;
use stencil_term::status::Blocker;
use stencil_ui::{Document, NodeId, ui};
use tern_icons::Icon;

use super::{Card, Cx, Tern};
use crate::{
	session::{Alert, Pane, Session},
	view::{
		commands::Command,
		deck::{self, Deck},
		stage,
		standing::{Group, span},
	},
};

/// The Agents widget's card.
pub fn card() -> Box<dyn Card> {
	Box::new(Agents::default())
}

/// One agent's row.
#[derive(Clone, Debug, PartialEq)]
struct Row {
	/// The pane.
	pane:  u64,
	/// Its section.
	group: Group,
	/// Its icon: the pane's deck tile.
	tile:  deck::Card,
	/// What to call it, without the session icon its tile wears.
	title: String,
	/// A waiting agent's blocker, as a tag before the line.
	tag:   Option<std::borrow::Cow<'static, str>>,
	/// What it does, waits on or finished; else where it works.
	line:  String,
	/// How long it has been at it, or how long ago it stopped; progress
	/// first when its program reports one (`45% · 4m`).
	at:    String,
	/// Where it lives: its tab (and session when another), `Parked`, or
	/// `Here` for the pane in front of you.
	place: String,
}

impl Row {
	/// What the row says to assistive technology: its title and group,
	/// then its tag, line, time and place where it has them.
	fn label(&self) -> String {
		let mut label = format!("{}, {}", self.title, self.group.heading().to_lowercase());
		for part in [self.tag.as_deref().unwrap_or_default(), &self.line, &self.at, &self.place] {
			if !part.is_empty() {
				let _ = write!(label, ", {part}");
			}
		}
		label
	}
}

/// What the card shows.
#[derive(PartialEq)]
struct Model {
	/// Every agent, grouped in [`Group::ALL`]'s order.
	rows: Vec<Row>,
	/// The New agent block chord's keycaps.
	keys: Vec<Cow<'static, str>>,
}

impl Model {
	/// How many agents are in `group`.
	fn count(&self, group: Group) -> usize {
		self.rows.iter().filter(|r| r.group == group).count()
	}

	/// The groups with agents, with their counts, in [`Group::ALL`]'s order.
	fn tally(&self) -> Vec<(Group, usize)> {
		Group::ALL
			.into_iter()
			.map(|g| (g, self.count(g)))
			.filter(|&(_, n)| n > 0)
			.collect()
	}
}

#[derive(Clone, Copy)]
enum Action {
	Go(u64),
	New,
}

/// The session data read for the next paint.
#[derive(Default)]
struct Agents {
	model: Option<Model>,
}

impl Card for Agents {
	fn read(&mut self, cx: &Cx<'_>) -> bool {
		let model =
			Model { rows: rows(&cx.app.session, cx.now), keys: Command::NewAgentBlock.keys() };
		if self.model.as_ref() == Some(&model) {
			return false;
		}
		self.model = Some(model);
		true
	}

	fn paint(&mut self, doc: &mut Document, body: NodeId) {
		let Some(model) = &self.model else { return };
		let total = model.rows.len();
		let counts = model.tally();
		doc.memo::<Action, _>(body, (), |doc, body| {
			doc.on_action::<Action>(body, |doc, &action| {
				crate::view::defer(doc, move |app| match action {
					Action::Go(pane) => go(app, pane),
					Action::New => {
						super::close(app);
						Command::NewAgentBlock.run(app);
					},
				});
				true
			});
		});
		ui!(patch doc, body =>
			<div class={if total == 0 { "wgc-agents-none" } else { "" }}>
				<div class="wgc-head">
					<span class="wgc-ico" aria-hidden="true"><i:sparkle/></span>
					<span class="wgc-title">{tr!("widgets.cards_agents.agents")}</span>
					<span class="wgc-meta">{total}</span>
				</div>
				{|doc, parent| tally(doc, parent, &counts)}
				{|doc, parent| list(doc, parent, model, &counts)}
				if total == 0 {
					<div class="wgc-empty wgc-agents-empty">
						<span class="wgc-agents-et">{tr!("widgets.cards_agents.no_agents_in_any_tab")}</span>
						<span class="wgc-agents-es">{tr!("widgets.cards_agents.agent_blocks_and_omp_or_claude_started_in_a_shell_show")}</span>
					</div>
				}
				<div class="wgc-foot">
					<span class="wgc-hint">{tr!("widgets.cards_agents.click_an_agent_to_go_to_it")}</span>
					<button class="wgc-btn" type="button" on:click={Action::New}>
						<i:plus/>
						<span>{tr!("widgets.cards_agents.new_agent")}</span>
						<span class="wgc-agents-keys"><Kbds keys={&model.keys}/></span>
					</button>
				</div>
			</div>
		);
	}
}

/// The tally under the head: one segmented bar and its legend, a part per
/// group with agents. Retained: a count that changes patches its part.
fn tally(doc: &mut Document, body: NodeId, tally: &[(Group, usize)]) -> NodeId {
	ui!(retain doc, body =>
		<div class={if tally.is_empty() { "wgc-agents-tally none" } else { "wgc-agents-tally" }}>
			<div class="wgc-agents-bar" aria-hidden="true">
				for &(group, n) in tally, key = group.key() {
					<span class="wgc-agents-seg" memo={n} data-group={group.key()} style:flex-grow={n}/>
				}
			</div>
			<div class="wgc-agents-legend">
				for &(group, n) in tally, key = group.key() {
					<span class="wgc-agents-lg" data-group={group.key()}>
						<span class="wgc-agents-dot" aria-hidden="true"/>
						<span class="wgc-agents-n">{n}</span>
						{group.word()}
					</span>
				}
			</div>
		</div>
	)
}

/// The sections: a group's heading over its agents' rows, keyed by group and
/// by pane, so an agent that ticks or changes its line keeps its row (and its
/// tile's breathing pip), and one that changes group moves to its new
/// section's row. The key scope spans all sections.
fn list(doc: &mut Document, body: NodeId, model: &Model, counts: &[(Group, usize)]) -> NodeId {
	ui!(retain doc, body =>
		<div class="wgc-agents-list">
			for &(group, count) in counts, key = group.key() {
				<div class="wgc-sec wgc-agents-sec" role="group" aria-label={group.heading()} data-group={group.key()}>
					<div class="wgc-sh">
						<span>{group.heading()}</span>
						<span class="wgc-agents-shn">{count}</span>
					</div>
					for row in model.rows.iter().filter(|r| r.group == group), key = row.pane {
						<button key-scope=agents class="wgc-agents-row" type="button" data-group={group.key()}
							aria-label={row.label()} on:click={Action::Go(row.pane)}>
							<span class="wgc-agents-ic" aria-hidden="true" memo={row.tile}>
								{|doc, parent| deck::mount(doc, parent, &Deck { cards: vec![row.tile], ..Deck::default() }, None)}
							</span>
							<span class="wgc-agents-tx">
								<span class="wgc-agents-l1">
									<span class="wgc-agents-t">{row.title.as_str()}</span>
									<span class="wgc-agents-at">{row.at.as_str()}</span>
								</span>
								<span class="wgc-agents-l2">
									<span class={if row.tag.is_some() { "wgc-agents-tag" } else { "wgc-agents-tag none" }}>{row.tag.as_deref().unwrap_or_default()}</span>
									<span class="wgc-agents-line">{row.line.as_str()}</span>
									<span class="wgc-agents-where">{row.place.as_str()}</span>
								</span>
							</span>
						</button>
					}
				</div>
			}
		</div>
	)
}

/// Goes to agent pane `pane` (switching tab and session), putting the card
/// away.
fn go(app: &mut Tern, pane: u64) {
	super::close(app);
	app.session.focus(pane);
	stage::focus_grid(app);
	app.render();
}

/// Every agent pane of session `s` as a row, grouped, at `now`.
///
/// Within a group: the longest at it first while under way, the most recent
/// first once stopped, then in the order of the panes.
fn rows(s: &Session, now: Timestamp) -> Vec<Row> {
	let focused = s.focus_id();
	let mut rows: Vec<(Row, Option<Timestamp>, usize)> = s
		.panes
		.iter()
		.enumerate()
		.filter(|(_, p)| p.is_agent())
		.map(|(at, p)| (row(s, p, now, focused == Some(p.id)), p.signals.since, at))
		.collect();
	rows.sort_by(|(a, sa, ia), (b, sb, ib)| {
		let by_time = if a.group.under_way() {
			sa.cmp(sb)
		} else {
			sb.cmp(sa)
		};
		a.group.cmp(&b.group).then(by_time).then(ia.cmp(ib))
	});
	rows.into_iter().map(|(row, ..)| row).collect()
}

/// Agent pane `p`'s row in session `s` at `now`; `here`: it is the pane in
/// front of you.
fn row(s: &Session, p: &Pane, now: Timestamp, here: bool) -> Row {
	let group = Group::of(p);
	let tile = deck::Card::of(s, p);
	let title = tile.beside(p.label());
	let record = p.status();
	let msg = record
		.and_then(crate::attention::record_text)
		.map(str::to_owned);
	let tag = (group == Group::Waiting)
		.then(|| record.and_then(|r| r.blocker))
		.flatten()
		.map(|b| match b {
			Blocker::Permission => tr!("widgets.cards_agents.approval"),
			Blocker::Question => tr!("widgets.cards_agents.question"),
			Blocker::Auth => tr!("widgets.cards_agents.sign_in"),
		});
	let said = |fallback: &str| msg.clone().unwrap_or_else(|| fallback.to_owned());
	let line = match group {
		Group::Waiting => {
			if tag.is_some() {
				said("")
			} else {
				said(&tr!("widgets.cards_agents.waiting_for_you"))
			}
		},
		Group::Failed => msg.clone().unwrap_or_else(|| failed(p)),
		Group::Done => said(&tr!("widgets.cards_agents.finished")),
		Group::Working | Group::Idle => match (&msg, p.exited) {
			(Some(msg), None) if group == Group::Working => msg.clone(),
			(_, Some(status)) => {
				tr!("widgets.cards_agents.exited_with", status = stencil_i18n::Arg::display(&status),)
			},
			_ => s.place(p).label,
		},
	};
	let progress = record
		.filter(|r| r.state.under_way())
		.and_then(|r| r.progress);
	let elapsed = p.signals.since.map(|since| span(group, since, now));
	let at = [progress.map(|n| format!("{n}%")), elapsed]
		.into_iter()
		.flatten()
		.collect::<Vec<_>>()
		.join(" · ");
	Row { pane: p.id, group, tile, title, tag, line, at, place: place(s, p, here) }
}

/// What a failed agent pane's line says without a message from its
/// program: how it exited, else that it failed.
fn failed(p: &Pane) -> String {
	match (p.exited, p.signals.alert) {
		(Some(status), _) | (_, Some(Alert::Exited(status) | Alert::Done(status))) => {
			tr!("widgets.cards_agents.exited_with", status = stencil_i18n::Arg::display(&status))
		},
		_ => tr!("widgets.cards_run.failed").into_owned(),
	}
}

/// Where pane `p` lives in session `s`: `Here` in front of you, else its tab
/// (its name, else `Tab 2`) and its session's name when another, else
/// `Parked`.
fn place(s: &Session, p: &Pane, here: bool) -> String {
	if here {
		return tr!("widgets.cards_agents.here").into_owned();
	}
	let Some(tab) = s.pane_tab(p.id) else {
		return tr!("widgets.cards_agents.parked").into_owned();
	};
	let mut out = tab.name.clone().unwrap_or_else(|| {
		let n = s
			.tabs
			.iter()
			.filter(|t| t.space == tab.space)
			.position(|t| t.id == tab.id)
			.map_or(1, |at| at + 1);
		tr!("widgets.cards_agents.tab", n = stencil_i18n::Arg::display(&n))
	});
	if tab.space != s.space
		&& let Some(space) = s.space_of(tab.space)
	{
		out.push_str(" · ");
		out.push_str(&space.name);
	}
	out
}

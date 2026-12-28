//! The Agents widget in the bar: the agent panes of every tab and session
//! at a glance, most pressing first, and a click that goes to the one that
//! most needs you (waiting on you, then failed, then finished, then
//! working).
//!
//! - **Dots** (the default): one dot per agent in its state's color (needs you
//!   and failed `--bad`, working `--live` breathing as its tab's pip does, done
//!   `--ok`, idle a hollow ring), then what matters most in words (`1 needs
//!   you`, `2 working`). Glanceable and narrow, and it still says the one thing
//!   worth reading.
//! - **Tiles**: the agents' app icons side by side like avatars, each wearing
//!   its state's pip, `+N` past [`TILES`].
//! - **Chips**: a tinted count per state that has any (needs you, failed,
//!   working, done; idle only when nothing else), each with its glyph.
//! - **Text**: the counts in words (the generic face).
//!
//! Each style keeps one shape while agents come and go (fixed slots, hidden
//! when empty), so the bar updates in place; only an app icon changing
//! mounts the tiles again.

use std::fmt::Write as _;

use stencil_i18n::tr;
use tern_icons::Icon;

use super::{Cx, Face, StyleDef};
use crate::{
	program::Program,
	session::{Pane, Session},
	view::{
		deck::Mark,
		widgets::{
			draw::{Act, Glyph, Tree},
			tree::El,
		},
	},
	widgets::{Builtin, Style},
};

/// Its styles, the default first.
pub const STYLES: &[StyleDef] = &[
	StyleDef { word: "dots", label: "widgets.skins_agents.dots" },
	StyleDef { word: "tiles", label: "widgets.skins_agents.tiles" },
	StyleDef { word: "chips", label: "widgets.skins_agents.chips" },
	Style::Text.def(),
];

/// Most dots drawn; past it the rest are counted (`+3`).
const DOTS: usize = 6;
/// Most app icons drawn; past it the rest are counted (`+3`).
const TILES: usize = 4;

/// What it shows in style `style` (a word of [`STYLES`]).
pub fn face(cx: &Cx<'_>, style: &str) -> Face {
	let agents = agents(&cx.app.session);
	let els = match style {
		"dots" => dots(&agents),
		"tiles" => tiles(&agents),
		"chips" => chips(&agents),
		_ => return super::generic(cx, Builtin::Agents, style),
	};
	Face::Tree(Tree {
		els,
		title: title(&agents),
		level: None,
		tone: agents.is_empty().then(|| String::from("muted")),
		click: neediest(&agents).map(Act::Focus),
	})
}

/// What an agent asks of you, most pressing first (as the Agents card
/// groups them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
	/// Its program waits on you.
	Waiting,
	/// It failed, or exited failing unseen.
	Failed,
	/// It works.
	Working,
	/// It finished a piece of work: its program still says so, seen or not,
	/// or it finished unseen.
	Done,
	/// It rests between turns.
	Idle,
}

impl Group {
	/// Every group, most pressing first.
	const ALL: [Self; 5] = [Self::Waiting, Self::Failed, Self::Working, Self::Done, Self::Idle];

	/// Pane `p`'s group: what its program says now, and what happened there
	/// unseen ([`Mark::of`]), a bell aside. A finish its program still
	/// reports counts once seen, when its tab's icon no longer shows it.
	fn of(p: &Pane) -> Self {
		match Mark::of(p) {
			Some(Mark::Waiting) => Self::Waiting,
			Some(Mark::Failed) => Self::Failed,
			Some(Mark::Working) => Self::Working,
			Some(Mark::Done) => Self::Done,
			Some(Mark::Bell) | None => Self::Idle,
		}
	}

	/// Its `data-group` value (`skins/agents.css`).
	const fn key(self) -> &'static str {
		match self {
			Self::Waiting => "waiting",
			Self::Failed => "failed",
			Self::Working => "working",
			Self::Done => "done",
			Self::Idle => "idle",
		}
	}

	/// What `n` agents of it are, in words (`2 working`, `1 needs you`).
	fn count(self, n: usize) -> String {
		match self {
			Self::Waiting => tr!("widgets.skins_agents.need_you", n = n),
			Self::Failed => tr!("widgets.skins_agents.failed", n = stencil_i18n::Arg::display(&n)),
			Self::Working => tr!("widgets.skins_agents.working", n = stencil_i18n::Arg::display(&n)),
			Self::Done => tr!("widgets.skins_agents.done", n = stencil_i18n::Arg::display(&n)),
			Self::Idle => tr!("widgets.skins_agents.idle", n = stencil_i18n::Arg::display(&n)),
		}
	}

	/// What one agent of it is doing, for the tooltip.
	fn phrase(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Waiting => tr!("widgets.skins_agents.phrase_waiting"),
			Self::Failed => tr!("widgets.skins_agents.phrase_failed"),
			Self::Working => tr!("widgets.skins_agents.phrase_working"),
			Self::Done => tr!("widgets.skins_agents.phrase_done"),
			Self::Idle => tr!("widgets.skins_agents.phrase_idle"),
		}
	}

	/// The glyph its chip wears.
	const fn icon(self) -> Icon {
		match self {
			Self::Waiting => Icon::Hand,
			Self::Failed => Icon::Warn,
			Self::Working => Icon::Activity,
			Self::Done => Icon::Check,
			Self::Idle => Icon::Pause,
		}
	}

	/// How much a click wants it: the neediest agent is the one with the
	/// highest (`None`: a click never goes to it).
	const fn need(self) -> Option<u8> {
		match self {
			Self::Waiting => Some(4),
			Self::Failed => Some(3),
			Self::Done => Some(2),
			Self::Working => Some(1),
			Self::Idle => None,
		}
	}
}

/// One agent pane.
struct Agent {
	/// The pane.
	id:    u64,
	/// What it asks of you.
	group: Group,
	/// Its app icon (the one chosen for its program, else the program's).
	icon:  Icon,
	/// What to call it.
	label: String,
}

/// Every agent pane of session `s`, most pressing first (then in the order
/// of the panes).
fn agents(s: &Session) -> Vec<Agent> {
	let mut out: Vec<Agent> = s
		.panes
		.iter()
		.filter(|p| p.is_agent())
		.map(|p| {
			let program = Program::of(p);
			Agent {
				id:    p.id,
				group: Group::of(p),
				icon:  s.program_icon(p, program).unwrap_or_else(|| program.icon()),
				label: p.label(),
			}
		})
		.collect();
	out.sort_by_key(|a| a.group);
	out
}

/// How many of `agents` are in `group`.
fn count(agents: &[Agent], group: Group) -> usize {
	agents.iter().filter(|a| a.group == group).count()
}

/// The pane a click goes to: the agent that most needs you.
fn neediest(agents: &[Agent]) -> Option<u64> {
	agents
		.iter()
		.filter_map(|a| a.group.need().map(|need| (need, a.id)))
		.fold(None, |best: Option<(u8, u64)>, (need, id)| match best {
			Some((was, _)) if was >= need => best,
			_ => Some((need, id)),
		})
		.map(|(_, id)| id)
}

/// The tooltip: the counts, then each agent and what it does.
fn title(agents: &[Agent]) -> String {
	if agents.is_empty() {
		return tr!("widgets.skins_agents.no_agent_in_any_tab").into_owned();
	}
	let mut out = Group::ALL
		.into_iter()
		.map(|g| (g, count(agents, g)))
		.filter(|&(_, n)| n > 0)
		.map(|(g, n)| g.count(n))
		.collect::<Vec<_>>()
		.join(" · ");
	for a in agents {
		let _ = write!(out, "\n{}: {}", a.label, a.group.phrase());
	}
	out
}

/// What matters most in words: the most pressing group's count, `idle`
/// when every agent rests, `No agents` without one.
fn headline(agents: &[Agent]) -> (String, Option<Group>) {
	let Some(top) = agents.first().map(|a| a.group) else {
		return (tr!("widgets.skins_agents.no_agents").into_owned(), None);
	};
	match top {
		Group::Idle => (Group::Idle.phrase().into_owned(), Some(Group::Idle)),
		group => (group.count(count(agents, group)), Some(group)),
	}
}

/// The `+N` past `shown` of `agents`, hidden when none are left over.
fn more(agents: &[Agent], shown: usize) -> El {
	let rest = agents.len().saturating_sub(shown);
	El::span("wg-agents-more")
		.class_if("off", rest == 0)
		.text(format!("+{rest}"))
}

/// The sparkle that names the widget.
fn mark() -> El {
	El::icon("wg-ico", Glyph::Icon(Icon::Sparkle))
}

/// Dots: the sparkle, a dot per agent ([`DOTS`] at most, then `+N`), and
/// the headline.
fn dots(agents: &[Agent]) -> Vec<El> {
	let (say, group) = headline(agents);
	let row = El::span("wg-agents-dots")
		.attr("aria-hidden", "true")
		.kids((0..DOTS).map(|at| {
			let agent = agents.get(at);
			El::span("wg-agents-dot")
				.class_if("off", agent.is_none())
				.attr("data-group", agent.map_or("idle", |a| a.group.key()))
		}))
		.kid(more(agents, DOTS))
		.class_if("off", agents.is_empty());
	vec![
		mark(),
		row,
		El::span("wg-v wg-agents-say")
			.attr("data-group", group.map_or("none", Group::key))
			.text(say),
	]
}

/// Tiles: each agent's app icon ([`TILES`] at most) with its state's pip,
/// then `+N`; the sparkle and `No agents` without one.
fn tiles(agents: &[Agent]) -> Vec<El> {
	if agents.is_empty() {
		return vec![mark(), El::span("wg-v").text(tr!("widgets.skins_agents.no_agents"))];
	}
	let row = El::span("wg-agents-tiles")
		.attr("aria-hidden", "true")
		.kids(agents.iter().take(TILES).map(|a| {
			El::span("wg-agents-tile")
				.attr("data-group", a.group.key())
				.kid(El::icon("wg-agents-art", Glyph::Icon(a.icon)))
		}))
		.kid(more(agents, TILES));
	vec![row]
}

/// Chips: the sparkle, then a tinted count per group that has any (idle
/// only when no other has), or `No agents`.
fn chips(agents: &[Agent]) -> Vec<El> {
	let busy = agents.iter().any(|a| a.group != Group::Idle);
	let chips = Group::ALL.into_iter().map(|g| {
		let n = count(agents, g);
		let shown = n > 0 && (g != Group::Idle || !busy);
		El::span("wg-agents-chip")
			.class_if("off", !shown)
			.attr("data-group", g.key())
			.kid(El::icon("wg-agents-ci", Glyph::Icon(g.icon())))
			.kid(El::span("wg-agents-cn").text(n.to_string()))
	});
	vec![
		mark(),
		El::span("wg-agents-chips")
			.kids(chips)
			.class_if("off", agents.is_empty()),
		El::span("wg-v")
			.class_if("off", !agents.is_empty())
			.text(tr!("widgets.skins_agents.no_agents")),
	]
}

#[cfg(test)]
mod tests {
	use super::*;

	fn agent(id: u64, group: Group) -> Agent {
		Agent { id, group, icon: Icon::Sparkle, label: format!("a{id}") }
	}

	#[test]
	fn clicks_go_to_the_neediest_and_say_the_most_pressing() {
		let mut list =
			vec![agent(1, Group::Working), agent(2, Group::Done), agent(3, Group::Waiting)];
		list.sort_by_key(|a| a.group);
		assert_eq!(neediest(&list), Some(3));
		assert_eq!(headline(&list).0, "1 needs you");
		assert_eq!(neediest(&[agent(1, Group::Idle)]), None);
		assert_eq!(headline(&[agent(1, Group::Idle)]).0, "idle");
		assert_eq!(headline(&[]).0, "No agents");
		let two = [agent(1, Group::Working), agent(2, Group::Working)];
		assert_eq!((neediest(&two), headline(&two).0.as_str()), (Some(1), "2 working"));
	}
}

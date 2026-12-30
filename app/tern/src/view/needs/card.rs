//! One needs-you card: what it shows ([`Face`]), the answers it offers
//! ([`Choice`]) and its clock ([`Tone`], [`clock`]).

use stencil_i18n::tr;
use stencil_term::{Capture, CaptureFormat};
use stencil_ui::{Document, NodeId, PointerButton, Tag, ui};
use tern_icons::Icon;

use super::{
	super::{Tern, banners, deck, inbox::child, keymap, tabbar},
	Action,
};
use crate::{
	attention::{Answer, AskKind, PromptAction},
	needs::{Answered, Group, Item, Key, Outcome},
	program::Program,
	session::{Alert, Session},
};

/// Most options a card answers by number (1–9): past it, Peek.
pub const MAX_PICK: usize = 9;
/// Lines of a pane's screen a card expanded shows.
const PREVIEW: usize = 6;
/// The clock turns warning (ms waited).
const WARN_MS: f64 = 30_000.0;
/// The clock turns error and the eyebrow shows (ms waited).
const LATE_MS: f64 = 120_000.0;

/// What a card's answer row, Options item or key does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
	/// Answers the structured prompt.
	Answer(Answer),
	/// Allows every pane of a folded card once.
	AllowAll,
	/// Sends a Return to a program waiting on its notification.
	SendReturn,
	/// Peeks at the pane.
	Peek,
	/// Goes to the pane's tab.
	GoTo,
	/// Snoozes the card.
	Snooze,
	/// Mutes the pane's tab.
	Mute,
	/// Copies a sign-in's device code.
	Copy(String),
	/// Opens a sign-in's link.
	Open(String),
}

/// One answer row (or Options item): its label, its key hint and what it
/// does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
	/// What it says.
	pub label: String,
	/// The keys that pick it on a selected card (`↵`, `⇧↵`, `1`…), or empty.
	pub keys:  String,
	/// What it does.
	pub act:   Act,
}

impl Choice {
	fn new(label: impl Into<String>, keys: &str, act: Act) -> Self {
		Self { label: label.into(), keys: keys.to_owned(), act }
	}

	fn numbered(&self) -> bool {
		!self.keys.is_empty() && self.keys.bytes().all(|ch| ch.is_ascii_digit())
	}

	/// An answer keeps its button when an unrelated option is added or
	/// its text changes. A numbered choice belongs to the prompt's index.
	fn identity(&self) -> (std::mem::Discriminant<Act>, Option<u8>) {
		let answer = match self.act {
			Act::Answer(Answer::Once) => Some(0),
			Act::Answer(Answer::Session) => Some(1),
			Act::Answer(Answer::Deny) => Some(2),
			Act::Answer(Answer::Option(index)) => Some(index + 3),
			_ => None,
		};
		(std::mem::discriminant(&self.act), answer)
	}
}

/// The ask's own answers, as rows and atop its Options: a permission's
/// allow and deny, a question's options (none past [`MAX_PICK`]), a plan's
/// approve and deny, a sign-in's code and link, Send Return for a
/// notification. Empty for a failure and what can't be answered in a card.
pub fn answers(item: &Item) -> Vec<Choice> {
	let enter = keymap::chord_label("enter");
	if let Some(prompt) = item.prompt.as_ref().filter(|p| p.answerable()) {
		return match (&prompt.action, prompt.kind) {
			(PromptAction::ToolApproval { scopes, .. }, _) => {
				let mut out =
					vec![Choice::new(tr!("stage.needs.allow_once"), &enter, Act::Answer(Answer::Once))];
				if *scopes {
					out.push(Choice::new(
						tr!("stage.needs.allow_for_this_session"),
						&keymap::chord_label("shift+enter"),
						Act::Answer(Answer::Session),
					));
				}
				out.push(Choice::new(tr!("stage.needs.deny"), "", Act::Answer(Answer::Deny)));
				out
			},
			(PromptAction::PlanReview { .. }, _) | (_, AskKind::Plan) => vec![
				Choice::new(tr!("stage.needs.approve"), &enter, Act::Answer(Answer::Once)),
				Choice::new(tr!("stage.needs.deny"), "", Act::Answer(Answer::Deny)),
			],
			_ if prompt.options.len() > MAX_PICK => Vec::new(),
			_ => prompt
				.options
				.iter()
				.enumerate()
				.map(|(i, label)| {
					let n = u8::try_from(i).unwrap_or(u8::MAX);
					Choice::new(label.clone(), &(i + 1).to_string(), Act::Answer(Answer::Option(n)))
				})
				.collect(),
		};
	}
	if item.prompt.is_some() || item.group == Group::Failed {
		return Vec::new();
	}
	let mut out = Vec::new();
	if item.group == Group::SignIns {
		if let Some(code) = device_code(&item.title) {
			out.push(Choice::new(
				tr!("stage.needs.copy_code", code = stencil_i18n::Arg::display(&code)),
				"",
				Act::Copy(code),
			));
		}
		if let Some(url) = link(&item.title) {
			out.push(Choice::new(tr!("stage.needs.open_link"), "", Act::Open(url)));
		}
	}
	if item.notice {
		out.push(Choice::new(tr!("stage.needs.send_return"), &enter, Act::SendReturn));
	}
	out
}

/// The rows a card expanded shows: its answers ([`answers`]); a failure's
/// Peek and Go to tab; Peek for what can't be answered here.
pub fn rows(item: &Item) -> Vec<Choice> {
	if item.group == Group::Failed {
		return vec![
			Choice::new(tr!("stage.needs.peek"), "P", Act::Peek),
			Choice::new(tr!("stage.needs.go_to_tab"), "", Act::GoTo),
		];
	}
	let mut rows = answers(item);
	if rows.is_empty() && !item.reply {
		rows.push(Choice::new(tr!("stage.needs.peek"), "P", Act::Peek));
	}
	rows
}

/// What Enter does on a collapsed card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Primary {
	/// Runs this.
	Act(Act),
	/// Expands it, its first row highlighted.
	Expand,
}

/// A collapsed card's Enter: a permission's Allow once; a question, plan
/// or sign-in expands; anything else peeks.
pub fn primary(item: &Item) -> Primary {
	let answerable = item.prompt.as_ref().is_some_and(|p| p.answerable());
	match item.group {
		Group::Approvals if answerable => Primary::Act(Act::Answer(Answer::Once)),
		Group::Questions | Group::Plans | Group::SignIns
			if item.reply || rows(item).iter().any(|r| r.act != Act::Peek) =>
		{
			Primary::Expand
		},
		_ => Primary::Act(Act::Peek),
	}
}

/// A device code in `text` (`ABCD-1234`).
fn device_code(text: &str) -> Option<String> {
	text
		.split(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | ';' | '(' | ')' | '"'))
		.map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
		.find(|w| {
			let mut parts = w.split('-');
			let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
				return false;
			};
			let part = |p: &str| {
				p.len() >= 4
					&& p
						.chars()
						.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
			};
			part(a) && part(b)
		})
		.map(str::to_owned)
}

/// The first link in `text`.
fn link(text: &str) -> Option<String> {
	text
		.split_whitespace()
		.find(|w| w.starts_with("https://") || w.starts_with("http://"))
		.map(|w| w.trim_end_matches(['.', ',', ')', ';', '"']).to_owned())
}

/// How long a card's item has waited, as its clock's color says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
	/// Under 30 s: muted.
	Calm,
	/// 30 s to 2 min: warning.
	Warn,
	/// 2 min and more: error, with the eyebrow.
	Late,
	/// A failure: its time is when it happened.
	Past,
}

impl Tone {
	/// The tone of `item` at document time `now`.
	pub fn of(item: &Item, now: f64) -> Self {
		if item.group == Group::Failed {
			return Self::Past;
		}
		match item.waited(now) {
			w if w < WARN_MS => Self::Calm,
			w if w < LATE_MS => Self::Warn,
			_ => Self::Late,
		}
	}

	/// Its class.
	pub const fn class(self) -> &'static str {
		match self {
			Self::Calm => "t-calm",
			Self::Warn => "t-warn",
			Self::Late => "t-late",
			Self::Past => "t-past",
		}
	}
}

/// What a card's clock and eyebrow say at `now`: `m:ss` up to 59:59, then
/// `1h 2m`; a failure's "4m ago" (none headless); the eyebrow "Waiting N
/// min" from 2 min.
pub fn clock(item: &Item, now: f64) -> (String, String) {
	if item.group == Group::Failed {
		let ago = item.at.map_or_default(|at| {
			stencil_time::ago(
				i64::try_from(at.elapsed().as_secs()).unwrap_or(i64::MAX),
				0,
				stencil_time::Format { max: stencil_time::Unit::Day, ..stencil_time::Format::COMPACT },
			)
		});
		return (ago, String::new());
	}
	let secs = (item.waited(now) / 1000.0) as u64;
	// Snoozed (the Center lists it): how long until it comes back.
	if let Some(until) = item.snoozed {
		let left = ((until - now).max(0.0) / 1000.0).ceil() as u64;
		let time = format!("{}:{:02}", left / 60, left % 60);
		return (tr!("stage.needs.snoozed_left", time = time.as_str()), String::new());
	}
	let time = if secs < 3600 {
		format!("{}:{:02}", secs / 60, secs % 60)
	} else {
		format!("{}h {}m", secs / 3600, secs / 60 % 60)
	};
	let eyebrow = if item.waited(now) >= LATE_MS {
		tr!("stage.needs.waiting_min", minutes = stencil_i18n::Arg::display(&(secs / 60)))
	} else {
		String::new()
	};
	(time, eyebrow)
}

/// What a card shows besides its clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Face {
	/// What it asks.
	pub title:    String,
	/// Panes asking it (folded identical asks: ×N past one).
	pub panes:    usize,
	/// Where: the tab (and session) · the app.
	pub place:    String,
	/// The muted third line.
	pub line:     String,
	/// The badge its icon wears.
	pub alert:    Alert,
	/// Its pane's app icon.
	pub icon:     Option<deck::Card>,
	/// The stack's count on its icon (the front of a folded stack), else 0.
	pub count:    usize,
	/// What an answer from it did, while it says so.
	pub answered: Option<Outcome>,
	/// Expanded: its preview, rows and reply field show.
	pub expanded: bool,
	/// Its rows (expanded).
	pub rows:     Vec<Choice>,
	/// The pane's last lines, or the prompt's text (expanded).
	pub preview:  Vec<String>,
	/// It takes a typed reply (expanded).
	pub reply:    bool,
}

impl Face {
	/// Card `item` (folding `panes` panes) in session `s`; `count`: the
	/// stack's count its icon wears; `home`: the home directory paths
	/// shorten under.
	pub fn of(
		app: &Tern,
		item: &Item,
		panes: usize,
		count: usize,
		expanded: bool,
		home: &std::path::Path,
	) -> Self {
		let s = &app.session;
		let pane = s.pane(item.key.pane());
		let line = item
			.prompt
			.as_ref()
			.and_then(|p| {
				p.detail.clone().or_else(|| {
					(!p.options.is_empty()).then(|| {
						tr!("stage.needs.n_choices", count = stencil_i18n::Arg::display(&p.options.len()))
					})
				})
			})
			.or_else(|| pane.map(|p| tilde(&p.dir.path, home)))
			.unwrap_or_default();
		let answered = match item.answered {
			Some(Answered::Says(outcome, _)) => Some(outcome),
			_ => None,
		};
		Self {
			title: item.title.clone(),
			panes,
			place: place(app, item.key.pane()),
			line,
			alert: item.alert,
			icon: pane.map(|p| deck::Card { mark: None, ..deck::Card::of(s, p) }),
			count,
			answered,
			expanded,
			rows: if expanded { rows(item) } else { Vec::new() },
			preview: if expanded {
				preview(s, item)
			} else {
				Vec::new()
			},
			reply: expanded && item.reply,
		}
	}
}

/// Where pane `pane` is: its tab's name (and its session's when that is
/// another one) · its app.
pub fn place(app: &Tern, pane: u64) -> String {
	let s = &app.session;
	let Some(p) = s.pane(pane) else {
		return String::new();
	};
	let tab = s.pane_tab(pane);
	let mut parts = Vec::with_capacity(3);
	parts.push(
		tab.and_then(|t| tabbar::tab_name(s, &app.plugins, t))
			.unwrap_or_else(|| p.label()),
	);
	if let Some(name) = tab
		.map(|t| t.space)
		.filter(|&space| space != s.space)
		.and_then(|space| s.space_of(space))
		.map(|sp| sp.name.clone())
	{
		parts.push(name);
	}
	let program = p
		.with_screen_summary(|s| s.status_app.map(str::to_owned))
		.unwrap_or_else(|| Program::of(p).label().to_owned());
	if !program.is_empty() {
		parts.push(program);
	}
	parts.join(" · ")
}

/// `path` with the home directory shortened to `~`.
fn tilde(path: &std::path::Path, home: &std::path::Path) -> String {
	match path.strip_prefix(home) {
		Ok(rest) if rest.as_os_str().is_empty() => String::from("~"),
		Ok(rest) => format!("~/{}", rest.display()),
		Err(_) => path.display().to_string(),
	}
}

/// What a card expanded previews of item `item`'s pane: the prompt's text
/// and detail for a program drawing a surface, else the last non-empty
/// lines of its screen.
fn preview(s: &Session, item: &Item) -> Vec<String> {
	let Some(screen) = s
		.pane(item.key.pane())
		.and_then(|p| p.term.as_ref().or(p.ended.as_ref()))
		.map(|t| t.screen())
	else {
		return Vec::new();
	};
	if screen.surfaces().live().is_some() {
		return item.prompt.as_ref().map_or_default(|p| {
			std::iter::once(p.text.clone())
				.chain(p.detail.clone())
				.collect()
		});
	}
	let text = screen.capture(CaptureFormat::Text, Capture::default());
	let mut lines: Vec<String> = text
		.lines()
		.rev()
		.filter(|l| !l.trim().is_empty())
		.take(PREVIEW)
		.map(str::to_owned)
		.collect();
	lines.reverse();
	lines
}

/// Identity and geometry needed across motion transactions. The patch
/// owns all controls, including the reply editor and its live selection.
#[derive(Debug)]
pub struct CardNodes {
	pub key:      Key,
	pub root:     NodeId,
	pub plate:    bool,
	pub spot:     (usize, usize),
	pub armed_at: f64,
}

pub fn mount(ui: &mut Document, parent: NodeId, key: Key, armed_at: f64) -> CardNodes {
	let root = ui.create(Tag::Div);
	ui.append(parent, root);
	CardNodes { key, root, plate: false, spot: (usize::MAX, usize::MAX), armed_at }
}

/// Patch the card, returning its stack-count anchor for the join motion.
pub fn patch(ui: &mut Document, c: &mut CardNodes, face: &Face, stage: bool) -> NodeId {
	let key = c.key;
	let mut icon = NodeId::default();
	let mut count = NodeId::default();
	let mut x = NodeId::default();
	let mut xp = NodeId::default();
	let toggle = if face.expanded {
		tr!("stage.needs.collapse")
	} else {
		tr!("stage.needs.expand")
	};
	ui!(patch ui, c.root =>
		<div class="tn-nd-card" role="listitem" class:done={face.answered.is_some()}
			class:denied={face.answered == Some(Outcome::Denied)} class:xp={face.expanded}
			aria-expanded={if face.expanded { "true" } else { "false" }}
			aria-label={format!("{} · {}", face.title, face.place)}
			on:pointerenter={Action::Hover(key, true)} on:pointerleave={Action::Hover(key, false)}
			on:pointerdown={move |doc, ev| {
				if ev.button == PointerButton::Secondary && !doc.has_class(ev.current, "plate") {
					ev.prevent();
					ev.stop();
					doc.emit(ev.current, Action::Options(key, Some((ev.x, ev.y))));
				}
			}}>
			<div class="tn-nd-face" on:click={Action::Body(key)} on:dblclick={Action::Go(key)}>
				<span ref={&mut icon} class="tn-bn-ic tn-nd-ic" aria-hidden="true"/>
				<span ref={&mut count} class="tn-nd-count" aria-hidden="true" hidden={face.count <= 1}>
					{(face.count > 1).then(|| face.count.to_string())}
				</span>
				<div class="tn-nd-tx">
					<div class="tn-nd-done" aria-live="polite">
						<div class="tn-nd-di">
							<span class="tn-nd-tick" aria-hidden="true"><i:check/></span>
							<span class="tn-nd-dl">{face.answered.map(|o| o.label())}</span>
						</div>
					</div>
					<div class="tn-nd-eye" hidden><div class="tn-nd-eyt"/></div>
					<div class="tn-nd-hd">
						<span class="tn-nd-t">{&face.title}</span>
						<span class="tn-nd-fold">{(face.panes > 1).then(|| format!("×{}", face.panes))}</span>
					</div>
					<div class="tn-nd-p">{&face.place}</div>
					<div class="tn-nd-l">{&face.line}</div>
				</div>
				<span class="tn-nd-time"/>
			</div>
			<button ref={&mut x} class="tn-nd-x" tabindex="-1" aria-label={tr!("stage.needs.later")}
				title={tr!("stage.needs.later")} on:click={Action::Later(key)}><i:x/></button>
			<button class="tn-nd-more" tabindex="-1" aria-label={&*toggle} title={&*toggle}
				on:click={Action::Expand(key)}><i:chev-r/></button>
			<button class="tn-nd-opt" tabindex="-1" aria-haspopup="menu" on:click={Action::Options(key, None)}>
				<span class="tn-nd-ol">{tr!("stage.needs.options")}</span><i:chev/>
			</button>
			<div ref={&mut xp} class="tn-nd-xp" hidden={!face.expanded} inert={!face.expanded}/>
		</div>
	);
	if stage {
		ui.set_native_hole(x, true);
	}
	banners::icon(ui, icon, face.icon, face.alert);
	// The contents stay mounted under a closing fold. Reopening retains
	// the input and patches only what changed in the prompt.
	if face.expanded {
		ui!(patch ui, xp =>
			<div>
				<div class="tn-nd-xpi">
					<div class="tn-nd-pre" aria-hidden="true" hidden={face.preview.is_empty()}>
						for (i, line) in face.preview.iter().enumerate(), key = i {
							<div class="tn-nd-pl">{line}</div>
						}
					</div>
					<div class="tn-nd-rows" role="group">
						for (index, row) in face.rows.iter().enumerate(), key = row.identity() {
							<button class="tn-nd-row" class:numbered={row.numbered()}
								tabindex="-1" on:click={Action::Row(key, index)}>
								<span class="tn-nd-rn" aria-hidden="true" hidden={!row.numbered()}>{&row.keys}</span>
								<span class="tn-nd-rl">{&row.label}</span>
								<span class="tn-nd-rh" aria-hidden="true" hidden={row.numbered() || row.keys.is_empty()}>{&row.keys}</span>
							</button>
						}
					</div>
					<input class="tn-nd-reply" tabindex="-1" autocomplete="off" spellcheck="false"
						placeholder={tr!("stage.needs.reply")} aria-label={tr!("stage.needs.reply")} hidden={!face.reply}/>
				</div>
			</div>
		);
	}
	count
}

fn expanded(ui: &Document, c: &CardNodes) -> Option<NodeId> {
	ui.has_class(c.root, "xp")
		.then(|| child(ui, child(ui, c.root, "tn-nd-xp"), "tn-nd-xpi"))
}

pub fn answers_host(ui: &Document, c: &CardNodes) -> Option<NodeId> {
	expanded(ui, c).map(|xp| child(ui, xp, "tn-nd-rows"))
}

pub fn buttons<'a>(ui: &'a Document, c: &CardNodes) -> &'a [NodeId] {
	answers_host(ui, c).map_or(&[], |host| ui.children(host))
}

pub fn reply(ui: &Document, c: &CardNodes) -> Option<NodeId> {
	let field = child(ui, expanded(ui, c)?, "tn-nd-reply");
	ui.attr(field, "hidden").is_none().then_some(field)
}

pub fn controls(ui: &Document, c: &CardNodes) -> Vec<NodeId> {
	let mut out = vec![
		child(ui, c.root, "tn-nd-x"),
		child(ui, c.root, "tn-nd-more"),
		child(ui, c.root, "tn-nd-opt"),
	];
	out.extend_from_slice(buttons(ui, c));
	out.extend(reply(ui, c));
	out
}

/// The clock alone ticks on a collapsed card. Keep the eyebrow's words
/// under its closing fold.
pub fn tick(ui: &mut Document, c: &CardNodes, item: &Item, now: f64) {
	let face = child(ui, c.root, "tn-nd-face");
	let time = child(ui, face, "tn-nd-time");
	let eye = child(ui, child(ui, face, "tn-nd-tx"), "tn-nd-eye");
	let (text, eyebrow) = clock(item, now);
	ui!(patch ui, c.root => <div class={Tone::of(item, now).class()}/>);
	ui!(patch ui, time => <span>{text}</span>);
	ui.set_attr(eye, "hidden", eyebrow.is_empty());
	if !eyebrow.is_empty() {
		let caption = child(ui, eye, "tn-nd-eyt");
		ui!(patch ui, caption => <div>{eyebrow}</div>);
	}
}

/// Whether item `key` waits (a live clock), rather than failed.
pub const fn ticks(key: Key) -> bool {
	matches!(key, Key::Waits(_))
}

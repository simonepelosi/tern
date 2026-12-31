//! The Scrollback widget's card: everything the focused terminal keeps
//! behind its screen, and the ways through it.
//!
//! - The headline: the lines kept, against the scrollback limit (Settings ›
//!   Terminal, a click on it opens there) as a gauge that warns once the oldest
//!   lines start going.
//! - A map of the whole scrollback, oldest on the left: a tick per command the
//!   shell marked (`OSC 133` prompt bars; failed ones red, a running one live)
//!   and the window the view shows. A press or a drag on it scrolls there; its
//!   heading says where the view is.
//! - The commands it holds (a click on the failed ones goes to the last one),
//!   the memory it takes in this window, and how many lines the limit let go.
//! - Find, Top, End and Clear, the scrollback's own commands (no Clear for a
//!   lost host's text).
//!
//! Everything comes off the terminal the window already holds: the bars'
//! index and a walk over the packed pages' sizes, none unpacked, so a read
//! stays cheap on the UI thread.

use std::{fmt::Write as _, rc::Rc};

use stencil_i18n::tr;
use stencil_term::Screen;
use stencil_ui::{Document, Event, NodeId, css::Length, ui};
use tern_icons::Icon;

use super::{Card, Cx, Tern};
use crate::{
	session::Pane,
	view::{
		commands::Command,
		prefs::{self, Page},
	},
};

/// The map's width in its viewBox units: the card's inner width (px).
const MAP_W: u16 = 272;
/// The map's height in its viewBox units (px).
const MAP_H: u16 = 24;
/// How often (ms) the card looks whether the view moved: scrolling redraws
/// the grid alone, without the render that reads the card.
const WATCH_MS: f64 = 200.0;

/// The focused pane and how far back its view is, as the card last read
/// them.
type Seen = Option<(u64, usize)>;

/// The Scrollback widget's card.
pub fn card() -> Box<dyn Card> {
	Box::new(Lines::default())
}

/// What a command's tick on the map says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tick {
	/// It finished with status 0.
	Ok,
	/// It failed.
	Failed,
	/// It runs.
	Running,
}

/// The commands the scrollback holds, as the shell marked them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Commands {
	/// Commands run (the prompt waiting for one is none yet).
	run:     usize,
	/// Those that failed.
	failed:  usize,
	/// One runs now.
	running: bool,
}

/// What the card shows of the focused terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Kept {
	/// The watch follows this pane even when its label is shared.
	pane:     u64,
	/// The pane's name.
	name:     String,
	/// Lines in the scrollback.
	lines:    usize,
	/// The screen's rows.
	rows:     usize,
	/// The most lines it keeps.
	limit:    usize,
	/// Lines the view is scrolled back.
	offset:   usize,
	/// A full-screen program has the screen.
	alt:      bool,
	/// It is a lost host's text ([`Pane::keeps_text`]), with no program to
	/// clear.
	lost:     bool,
	/// Lines the limit let go, once it is reached.
	dropped:  u64,
	/// The commands marked; `None` when the shell marks none.
	commands: Option<Commands>,
	/// The map's ticks: the column of each, the strongest tick per column,
	/// left to right.
	ticks:    Rc<Vec<(u16, Tick)>>,
	/// The memory it takes, as shown (`1.4 MB`).
	memory:   String,
}

#[derive(Default)]
struct Lines {
	kept: Option<Kept>,
}

impl Card for Lines {
	fn read(&mut self, cx: &Cx<'_>) -> bool {
		let kept = read(cx.app);
		let changed = self.kept != kept;
		self.kept = kept;
		changed
	}

	fn paint(&mut self, doc: &mut Document, body: NodeId) {
		let kept = self.kept.as_ref();
		watch(doc, body, kept.map(|k| (k.pane, k.offset)));
		let name = kept.map(|k| k.name.as_str());
		ui!(patch doc, body =>
			<div>
				<div class="wgc-head">
					<span class="wgc-ico" aria-hidden="true"><i:list/></span>
					<span class="wgc-title">{tr!("widgets.cards_lines.scrollback")}</span>
					<span class="wgc-meta" title={name}>{name}</span>
				</div>
				if let Some(k) = kept {
					{|doc, parent| scrollback(doc, parent, k)}
				} else {
					<div class="wgc-empty">{tr!("widgets.cards_lines.the_focused_pane_keeps_no_scrollback")}</div>
				}
			</div>
		);
	}
}

/// The grid can scroll without a session render. Each paint restarts the
/// watch at the offset it read; closing the popover cancels it.
fn watch(doc: &mut Document, body: NodeId, was: Seen) {
	doc.debounce(body, WATCH_MS, move |doc| {
		crate::view::defer(doc, move |app| {
			if !app.ui.contains(body) || app.ui.is_exiting(body) {
				return;
			}
			let now = app
				.session
				.focused()
				.and_then(|pane| Some((pane.id, pane.navigable()?.screen().display_offset())));
			if now == was {
				watch(&mut app.ui, body, was);
			} else {
				crate::view::widgets::sync(app);
			}
		});
	});
}

/// What the focused terminal keeps now; `None` for a pane without one.
fn read(app: &Tern) -> Option<Kept> {
	let pane = app.session.focused()?;
	let screen = pane.navigable()?.screen();
	let lines = screen.history_len();
	let rows = usize::from(screen.rows());
	let limit = app.session.settings.scrollback_lines.max(rows);
	let total = lines + rows;
	let mut commands = Commands::default();
	let mut marked = false;
	let mut ticks: Vec<(u16, Tick)> = Vec::new();
	// Nor does a lost host's text say one runs.
	let idle = screen.at_shell_prompt() || pane.term.is_none();
	let mut bars = screen.history_bars().chain(screen.grid_bars()).peekable();
	while let Some((row, bar)) = bars.next() {
		marked = true;
		let tick = match bar.status() {
			Some(0) => Tick::Ok,
			Some(_) => Tick::Failed,
			// The newest bar's command runs unless its prompt waits; an
			// older one without a status never ran one.
			None if !idle && bars.peek().is_none() => Tick::Running,
			None => continue,
		};
		match tick {
			Tick::Failed => commands.failed += 1,
			Tick::Running => commands.running = true,
			Tick::Ok => {},
		}
		commands.run += 1;
		let at = (lines as i64 + row).clamp(0, total as i64) as usize;
		let x = column(at, total);
		match ticks.last_mut() {
			Some((last, was)) if *last == x => *was = (*was).max(tick),
			_ => ticks.push((x, tick)),
		}
	}
	let dropped = screen.lines_pushed().saturating_sub(lines as u64);
	Some(Kept {
		pane: pane.id,
		name: pane.label(),
		lines,
		rows,
		limit,
		offset: screen.display_offset(),
		alt: screen.alt_screen(),
		lost: pane.keeps_text(),
		dropped: if lines >= limit { dropped } else { 0 },
		commands: marked.then_some(commands),
		ticks: Rc::new(ticks),
		memory: stencil_editor::human_size(screen.history_bytes() as u64),
	})
}

/// The map column of line `at` (from the oldest) of `total`.
fn column(at: usize, total: usize) -> u16 {
	if total == 0 {
		return 0;
	}
	let x = at as u64 * u64::from(MAP_W - 1) / total as u64;
	u16::try_from(x).unwrap_or(MAP_W - 1)
}

fn scrollback(doc: &mut Document, body: NodeId, k: &Kept) -> NodeId {
	let full = k.lines >= k.limit;
	let cap = if full {
		tr!(
			"widgets.cards_lines.full",
			value = stencil_i18n::Arg::display(&(grouped(k.limit as u64)))
		)
	} else {
		tr!(
			"widgets.cards_lines.of",
			value1 = stencil_i18n::Arg::display(&(percent(k.lines, k.limit))),
			value2 = stencil_i18n::Arg::display(&(grouped(k.limit as u64))),
		)
	};
	let share = (k.lines as f32 / k.limit.max(1) as f32).min(1.0);
	let total = (k.lines + k.rows).max(1) as f32;
	let top = k.lines.saturating_sub(k.offset) as f32 / total;
	let width = k.rows as f32 / total;
	let scrolls = k.lines > 0 && !k.alt;
	let keys = Command::Find.shortcut();
	let find_title =
		tr!("widgets.cards_lines.find_in_scrollback", value = stencil_i18n::Arg::display(&keys),);
	let clear_title = tr!(
		"widgets.cards_lines.clear_screen_and_scrollback",
		value = stencil_i18n::Arg::display(&(Command::Clear.shortcut())),
	);
	ui!(retain doc, body =>
		<div class="wgc-lines">
			<div class="wgc-hero">
				<span class="wgc-num">{grouped(k.lines as u64)}</span>
				<span class="wgc-unit">{if k.lines == 1 { "line" } else { "lines" }}</span>
				<button class="wgc-cap wgc-lines-limit" title={tr!("widgets.cards_lines.change_the_scrollback_limit_in_settings")}
					on:click={|doc, ev| {
						ev.stop();
						crate::view::defer(doc, |app| {
							super::close(app);
							prefs::open(app, Some(Page::Terminal));
						});
					}}>{cap}</button>
			</div>
			<div class="wgc-lines-gauge">
				<div class="wgc-meter" data-level={full.then_some("warn")}>
					<div class="wgc-fill" style:--v={share}/>
				</div>
			</div>
			<div class="wgc-sec">
				<div class="wgc-sh"><span>{tr!("widgets.cards_lines.view")}</span><span class="wgc-lines-pos">{position(k)}</span></div>
				<div class="wgc-lines-map" class:alt={k.alt} role="scrollbar" aria-label={tr!("widgets.cards_lines.scrollback_map")}
					title={tr!("widgets.cards_lines.press_or_drag_to_scroll_there")}
					on:pointerdown={|doc, ev| {
						ev.stop();
						ev.keep_focus();
						doc.set_state(ev.current, Scrub);
						doc.set_pointer_capture(ev.current);
						scrub(doc, ev);
					}}
					on:pointermove={|doc, ev| {
						if doc.state::<Scrub>(ev.current).is_some() {
							scrub(doc, ev);
						}
					}}
					on:pointerup={|doc, ev| release(doc, ev)}
					on:pointercancel={|doc, ev| release(doc, ev)}>
					<svg class="wgc-lines-ticks" memo={Rc::clone(&k.ticks)} viewBox={format!("0 0 {MAP_W} {MAP_H}")} preserveAspectRatio="none" aria-hidden="true">
						<path class="wgc-lines-ok" d={ticks(&k.ticks, Tick::Ok)} fill="none" stroke="currentColor" stroke-width="1"/>
						<path class="wgc-lines-failed" d={ticks(&k.ticks, Tick::Failed)} fill="none" stroke="currentColor" stroke-width="1"/>
						<path class="wgc-lines-running" d={ticks(&k.ticks, Tick::Running)} fill="none" stroke="currentColor" stroke-width="1.5"/>
					</svg>
					<div class="wgc-lines-win" style:left={Length::Percent(top * 100.0)} style:width={Length::Percent(width * 100.0)}/>
				</div>
				<div class="wgc-lines-ends" class:wgc-lines-gone={k.alt}><span>{tr!("widgets.cards_lines.oldest")}</span><span>{tr!("widgets.cards_lines.newest")}</span></div>
				<div class="wgc-lines-note" class:wgc-lines-gone={!k.alt}>{tr!("widgets.cards_lines.a_full_screen_program_has_the_screen_the_scrollback_wai")}</div>
			</div>
			<div class="wgc-sec">
				<div class="wgc-row">
					<span class="wgc-k">{tr!("widgets.cards_lines.commands")}</span>
					<span class="wgc-v">
						if let Some(c) = &k.commands {
							<span>{grouped(c.run as u64)}</span>
							<button class="wgc-lines-bad" class:wgc-lines-gone={c.failed == 0}
								title={tr!("widgets.cards_lines.go_to_the_last_failed_command")}
								on:click={|doc, ev| {
									ev.stop();
									crate::view::defer(doc, last_failed);
								}}>{tr!("widgets.cards_lines.failed", value = stencil_i18n::Arg::display(&(grouped(c.failed as u64))))}</button>
							<span class="wgc-lines-live" class:wgc-lines-gone={!c.running}>{tr!("widgets.cards_lines.label_1_running")}</span>
						} else {
							<span class="wgc-lines-dim">{tr!("widgets.cards_lines.not_marked")}</span>
						}
					</span>
				</div>
				<div class="wgc-row" title={tr!("widgets.cards_lines.the_scrollback_in_this_window_s_memory_compressed_past")}>
					<span class="wgc-k">{tr!("widgets.cards_lines.memory")}</span>
					<span class="wgc-v">{&k.memory}</span>
				</div>
				<div class="wgc-row" class:wgc-lines-gone={k.dropped == 0} title={tr!("widgets.cards_lines.the_oldest_lines_the_scrollback_limit_let_go")}>
					<span class="wgc-k">{tr!("widgets.cards_lines.dropped")}</span>
					<span class="wgc-v">{tr!("widgets.cards_lines.lines", value = stencil_i18n::Arg::display(&(grouped(k.dropped))))}</span>
				</div>
			</div>
			<div class="wgc-foot wgc-lines-acts">
				<button class="wgc-btn wgc-lines-find" title={find_title}
					on:click={|doc, ev| run(doc, ev, Command::Find)}><i:search/><span>{tr!("widgets.cards_lines.find")}</span><span class="wgc-lines-key">{keys}</span></button>
				<button class="wgc-btn" class:off={!scrolls || k.offset >= k.lines} title={Command::ScrollTop.title()}
					on:click={|doc, ev| run(doc, ev, Command::ScrollTop)}><i:arrow-up/><span>{tr!("widgets.cards_lines.top")}</span></button>
				<button class="wgc-btn" class:off={!scrolls || k.offset == 0} title={Command::ScrollBottom.title()}
					on:click={|doc, ev| run(doc, ev, Command::ScrollBottom)}><i:arrow-down/><span>{tr!("widgets.cards_lines.end")}</span></button>
				if !k.lost {
					<button class="wgc-btn danger wgc-lines-clear" aria-label={tr!("widgets.cards_lines.clear_scrollback")} title={clear_title}
						on:click={|doc, ev| run(doc, ev, Command::Clear)}><i:eraser/></button>
				}
			</div>
		</div>
	)
}

fn ticks(ticks: &[(u16, Tick)], want: Tick) -> String {
	let (top, bottom) = if want == Tick::Ok {
		(6, MAP_H - 6)
	} else {
		(3, MAP_H - 3)
	};
	let mut d = String::new();
	for (x, _) in ticks.iter().filter(|(_, t)| *t == want) {
		let _ = write!(d, "M{x}.5 {top}V{bottom}");
	}
	d
}

fn run(doc: &mut Document, ev: &mut Event, command: Command) {
	ev.stop();
	crate::view::defer(doc, move |app| {
		if matches!(command, Command::Find) {
			super::close(app);
			command.run(app);
		} else {
			command.run(app);
			crate::view::widgets::sync(app);
		}
	});
}

/// Present on the map only for the lifetime of a held press.
struct Scrub;

fn scrub(doc: &mut Document, ev: &Event) {
	let r = doc.rect(ev.current).raw();
	let at = ((ev.x - r.x) / r.w.max(1.0)).clamp(0.0, 1.0);
	crate::view::defer(doc, move |app| scrub_to(app, at));
}

fn release(doc: &mut Document, ev: &Event) {
	if doc.take_state::<Scrub>(ev.current).is_some() {
		doc.release_pointer_capture();
	}
}

/// Where the view is: `At the end`, `At the top`, `1,204 lines up`.
fn position(k: &Kept) -> String {
	if k.alt {
		tr!("widgets.cards_lines.full_screen_program").into_owned()
	} else if k.offset == 0 {
		tr!("widgets.cards_lines.at_the_end").into_owned()
	} else if k.offset >= k.lines {
		tr!("widgets.cards_lines.at_the_top").into_owned()
	} else if k.offset == 1 {
		tr!("widgets.cards_lines.label_1_line_up").into_owned()
	} else {
		tr!(
			"widgets.cards_lines.lines_up",
			value = stencil_i18n::Arg::display(&(grouped(k.offset as u64))),
		)
	}
}

/// `part` of `whole` as a whole percent, `<1%` for a sliver.
fn percent(part: usize, whole: usize) -> String {
	if part == 0 {
		return String::from("0%");
	}
	let share = part as f64 * 100.0 / whole.max(1) as f64;
	if share < 1.0 {
		String::from("<1%")
	} else {
		format!("{share:.0}%")
	}
}

/// `n` with thousands grouped (`2,048`).
fn grouped(n: u64) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// Center the view on this fraction of the map.
fn scrub_to(app: &mut Tern, at: f32) {
	let Some(screen) = focused_screen(app) else {
		return;
	};
	if screen.alt_screen() {
		return;
	}
	let lines = screen.history_len();
	let rows = usize::from(screen.rows());
	let center = (at * (lines + rows) as f32) as usize;
	let top = center.saturating_sub(rows / 2).min(lines);
	scroll_to(app, lines - top);
}

/// Scrolls the focused terminal to its last failed command's prompt.
fn last_failed(app: &mut Tern) {
	let Some(screen) = focused_screen(app) else {
		return;
	};
	let failed = screen
		.history_bars()
		.chain(screen.grid_bars())
		.filter(|(_, bar)| bar.status().is_some_and(|s| s != 0))
		.map(|(row, _)| row)
		.last();
	if let Some(row) = failed {
		scroll_to(app, usize::try_from(-row).unwrap_or(0));
	}
}

/// The focused pane's screen.
fn focused_screen(app: &Tern) -> Option<&Screen> {
	Some(app.session.focused()?.navigable()?.screen())
}

/// Scrolls the focused terminal's view to `offset` lines back.
fn scroll_to(app: &mut Tern, offset: usize) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Tern { ui, session, stage, .. } = app;
	let (Some(term), Some(handle)) =
		(session.pane_mut(id).and_then(Pane::navigable_mut), stage.grid_handle(id))
	else {
		return;
	};
	let now = term.screen().display_offset();
	let delta = offset as i64 - now as i64;
	if delta == 0 {
		return;
	}
	handle.with_grid(ui, |grid, doc| {
		grid.scroll_by(doc, term, i32::try_from(delta).unwrap_or(i32::MAX));
	});
	crate::view::widgets::sync(app);
}

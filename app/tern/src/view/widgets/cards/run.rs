//! The Last command widget's card: what the focused shell runs, or how its
//! last command ended, and what it ran before, with the next step at hand.
//!
//! - Running: a live dot (gray while its program rests between turns), the
//!   elapsed time ticking in the head, the command line; when it started, how
//!   long it runs and whether it works or the progress it reports (also a
//!   gauge). The foot interrupts it (^C) or shows where its output starts.
//! - Ended: a check, or a cross naming how it ended (`Failed`, `Interrupted`,
//!   `Killed`, `Command not found` …), and how long ago; the command line; its
//!   exit status (with the signal's name), its duration and the time it
//!   finished. The foot runs it again, scrolls the pane to its output, and
//!   copies the command or its output.
//! - Earlier: the commands before it (a pane keeps its last
//!   [`RAN`](crate::session::RAN), [`Pane::ran`]), newest first: how each
//!   ended, how long it took and how long ago. A click scrolls the pane to its
//!   output while the scrollback keeps it; on hover a row offers to run it
//!   again or copy it.
//!
//! A block that is not a terminal (an image, whose pixel readout the widget
//! shows) gets the plain card. Nothing ran yet, the widget is blank and
//! hidden, so no card shows.
//!
//! While it shows, a tick has the bar read again every second as a command
//! runs (its elapsed time), else every [`IDLE_TICK_MS`] (the ages).
//!
//! Its look: `styles/cards/run.css` (`.wgc-run-*`).

use std::{rc::Rc, time::Duration};

use jiff::Timestamp;
use stencil_i18n::tr;
use stencil_kit::{DotState, StatusDot};
use stencil_term::ProgressState;
use stencil_termview::{Align, Target};
use stencil_ui::{Document, NodeId, ui};
use tern_icons::Icon;

use super::{Card, Plain, Tern};
use crate::{
	session::{Pane, duration},
	view::widgets::face::Cx,
	widgets::{Builtin, Placed},
};

/// How often (ms) the card reads again while a command runs.
const RUN_TICK_MS: u32 = 1_000;
/// How often (ms) the card reads again otherwise: the ages it tells.
const IDLE_TICK_MS: u32 = 15_000;
/// Readline's end of line then kill to its start: clears what is typed on
/// the prompt before a command runs again (zsh's ZLE and bash's readline
/// alike).
const CLEAR_LINE: &[u8] = b"\x05\x15";

/// The Last command widget's card.
pub fn card() -> Box<dyn Card> {
	Box::new(RunCard { plain: Plain::new(Placed::new(Builtin::Run.id())), shell: None })
}

struct RunCard {
	plain: Plain,
	shell: Option<Shell>,
}

struct Shell {
	pane:    u64,
	live:    Option<Live>,
	/// Newest first, including the head when the shell is idle.
	history: Vec<Past>,
	ready:   bool,
}

struct Live {
	line:     String,
	started:  Timestamp,
	seconds:  u64,
	busy:     bool,
	progress: Option<(ProgressState, u8)>,
	output:   Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
struct Past {
	line:   Rc<str>,
	status: i32,
	took:   Duration,
	at:     Timestamp,
	age:    Age,
	row:    Option<u64>,
}

/// How a command's ending reads: its color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
	/// It succeeded.
	Ok,
	/// Someone stopped it (^C, a closed pipe, a hangup).
	Warn,
	/// It failed or crashed.
	Bad,
}

impl Tone {
	/// The `data-tone` value.
	const fn attr(self) -> &'static str {
		match self {
			Self::Ok => "ok",
			Self::Warn => "warn",
			Self::Bad => "bad",
		}
	}

	/// The mark it wears.
	const fn icon(self) -> Icon {
		match self {
			Self::Ok => Icon::Check,
			Self::Warn => Icon::Stop,
			Self::Bad => Icon::X,
		}
	}
}

impl Card for RunCard {
	fn read(&mut self, cx: &Cx<'_>) -> bool {
		let pane = cx.facts.and_then(|f| cx.app.session.pane(f.pane));
		let Some((pane, term)) = pane
			.and_then(|p| Some((p, p.navigable()?)))
			.filter(|(p, _)| {
				p.commands.running.is_some() || !p.commands.ran.is_empty() || p.commands.last.is_some()
			})
		else {
			let switched = self.shell.take().is_some();
			return self.plain.read(cx) || switched;
		};
		let screen = term.screen();
		let kept = screen
			.lines_pushed()
			.saturating_sub(screen.history_len() as u64);
		let reach = |row: Option<u64>| row.filter(|&r| r >= kept);
		// A lost host's text has no prompt to run a command at.
		let ready = pane.commands.running.is_none() && pane.exited.is_none() && pane.term.is_some();
		let shell = self.shell.get_or_insert_with(|| Shell {
			pane: pane.id,
			live: None,
			history: Vec::new(),
			ready,
		});
		let mut changed = shell.pane != pane.id || shell.ready != ready;
		shell.pane = pane.id;
		shell.ready = ready;
		if let Some(run) = &pane.commands.running {
			let (started, row) = pane.commands.run_mark.unwrap_or((cx.now, None));
			let seconds = stencil_time::clock::since(run.started).as_secs();
			let busy = pane.busy();
			let progress = pane.progress();
			let output = reach(row);
			let line = run.line.trim();
			if shell.live.as_ref().is_none_or(|old| {
				old.seconds != seconds
					|| old.busy != busy
					|| old.progress != progress
					|| old.output != output
					|| old.started.as_second() != started.as_second()
					|| old.line != line
			}) {
				let mut text = shell.live.take().map_or_default(|l| l.line);
				if text != line {
					line.clone_into(&mut text);
				}
				shell.live = Some(Live { line: text, started, seconds, busy, progress, output });
				changed = true;
			}
		} else {
			changed |= shell.live.take().is_some();
		}
		let mut count = 0;
		let mut record = |line: &str, status, took, at, row| {
			let age = Age::at(at, cx.now);
			if let Some(old) = shell.history.get_mut(count) {
				if old.line.as_ref() != line {
					old.line = Rc::from(line);
					changed = true;
				}
				if (old.status, old.took, old.at, old.age, old.row) != (status, took, at, age, row) {
					(old.status, old.took, old.at, old.age, old.row) = (status, took, at, age, row);
					changed = true;
				}
			} else {
				shell
					.history
					.push(Past { line: Rc::from(line), status, took, at, age, row });
				changed = true;
			}
			count += 1;
		};
		let running = shell.live.is_some();
		let head = usize::from(!running);
		for (_, entry) in pane
			.commands
			.ran
			.iter()
			.enumerate()
			.filter(|(i, r)| *i < head || !r.line.trim().is_empty())
			.take(crate::session::RAN - 1 + head)
		{
			record(entry.line.trim(), entry.status, entry.took, entry.at, reach(entry.row));
		}
		// A last command supplied outside the shell reports has no timestamp.
		if !running
			&& pane.commands.ran.is_empty()
			&& let Some(last) = &pane.commands.last
		{
			let at = Timestamp::from_second(cx.now.as_second()).unwrap_or(cx.now);
			record(last.line.trim(), last.status, last.took, at, None);
		}
		changed |= shell.history.len() != count;
		shell.history.truncate(count);
		changed
	}

	fn paint(&mut self, doc: &mut Document, body: NodeId) {
		let state = self
			.shell
			.as_ref()
			.map(|s| if s.live.is_some() { "running" } else { "ended" });
		ui!(patch doc, body =>
			<div data-state={state}>
				if let Some(shell) = &self.shell {
					{|doc, parent| shell.render(doc, parent)}
				} else {
					{|doc, parent| {
						let slot = ui!(retain doc, parent => <div style="display:contents"/>);
						self.plain.paint(doc, slot);
						slot
					}}
				}
			</div>
		);
	}
}

impl Shell {
	fn render(&self, doc: &mut Document, parent: NodeId) -> NodeId {
		let running = self.live.is_some();
		let earlier = &self.history[usize::from(!running)..];
		let (title, meta, line, tone, output, cells) = if let Some(live) = &self.live {
			let state = match live.progress {
				Some((ProgressState::Set | ProgressState::Error | ProgressState::Paused, pct)) => {
					format!("{pct}%")
				},
				_ if live.busy => String::from(tr!("widgets.cards_run.working")),
				_ => String::from(tr!("widgets.cards_run.waiting")),
			};
			let elapsed = elapsed(Duration::from_secs(live.seconds));
			let cells = [
				(tr!("widgets.cards_run.started"), clock_time(live.started)),
				(tr!("widgets.cards_run.elapsed"), elapsed.clone()),
				(
					if live.progress.is_some() {
						tr!("widgets.cards_run.progress")
					} else {
						tr!("widgets.cards_run.state")
					},
					state,
				),
			];
			(tr!("widgets.cards_run.running"), elapsed, live.line.as_str(), None, live.output, cells)
		} else {
			let last = &self.history[0];
			let (word, tone) = verdict(last.status);
			let ago = if last.age == Age::Now {
				tr!("widgets.cards_run.just_now").into_owned()
			} else {
				tr!("widgets.cards_run.ago", value = stencil_i18n::Arg::display(&last.age.label()))
			};
			let cells = [
				(tr!("widgets.cards_run.exit_status"), exit_text(last.status)),
				(tr!("widgets.cards_run.duration"), duration(last.took)),
				(tr!("widgets.cards_run.finished"), clock_time(last.at)),
			];
			(word, ago, last.line.as_ref(), Some(tone), last.row, cells)
		};
		let badge = tone.map_or_else(
			|| {
				if self.live.as_ref().is_some_and(|l| l.busy) {
					"live"
				} else {
					"rest"
				}
			},
			Tone::attr,
		);
		let progress = self.live.as_ref().and_then(|live| live.progress);
		let sweep = matches!(progress, Some((ProgressState::Indeterminate, _)));
		let level = match progress {
			Some((ProgressState::Error, _)) => Some("bad"),
			Some((ProgressState::Paused, _)) => Some("warn"),
			_ => None,
		};
		let width = progress.map_or(0.0, |(_, pct)| {
			if sweep {
				0.32
			} else {
				f32::from(pct.min(100)) / 100.0
			}
		});
		let root = ui!(retain doc, parent =>
			<div style="display:contents">
				<div class="wgc-head">
					<span class="wgc-ico wgc-run-badge" aria-hidden="true" data-tone={badge} memo={badge}>
						if let Some(tone) = tone {
							<i:{tone.icon()}/>
						} else {
							<StatusDot props={StatusDot::new(if badge == "live" { DotState::Live } else { DotState::Idle })}/>
						}
					</span>
					<span class="wgc-title">{title}</span>
					<span class="wgc-meta">{meta}</span>
				</div>
				<div class="wgc-run-cmd">
					<span class="wgc-run-ps" aria-hidden="true">{"❯"}</span>
					<span class="wgc-run-line" class:none={line.is_empty()} title={line}>
						{if line.is_empty() { tr!("widgets.cards_run.the_shell_did_not_report_the_command_line") } else { std::borrow::Cow::Borrowed(line) }}
					</span>
				</div>
				<div class="wgc-run-stats">
					for (i, (name, value)) in cells.into_iter().enumerate(), key = i {
						<div class="wgc-run-stat">
							<span class="wgc-run-sk">{name}</span>
							<span class="wgc-run-sv" data-tone={tone.filter(|_| i == 0).map(Tone::attr)}>{value}</span>
						</div>
					}
				</div>
				<div class="wgc-meter wgc-run-meter" aria-hidden="true" memo={progress} hidden={progress.is_none()} class:sweep={sweep} data-level={level}>
					<span class="wgc-fill" style:--v={width}/>
				</div>
				<div class="wgc-sec wgc-run-earlier" hidden={earlier.is_empty()}>
					<div class="wgc-sh"><span>{tr!("widgets.cards_run.earlier_in_pane")}</span><span class="wgc-run-count">{earlier.len()}</span></div>
					<div class="wgc-run-list" role="list">
						for (i, past) in earlier.iter().enumerate(), key = (self.pane, past.at, earlier[..i].iter().filter(|p| p.at == past.at).count()) {
							<div class="wgc-run-row" role="listitem" memo={(past.clone(), self.ready)}
								class:jumps={past.row.is_some()} data-tone={verdict(past.status).1.attr()}
								title={format!("{} · {} · {} · {}", past.line, verdict(past.status).0, duration(past.took), clock_time(past.at))}
								on:click={RunAction::Show(past.row)}>
								<span class="wgc-run-mark" aria-hidden="true"><i:{verdict(past.status).1.icon()}/></span>
								<span class="wgc-run-rl">{past.line.as_ref()}</span>
								<span class="wgc-run-code" hidden={past.status == 0}>{(past.status != 0).then_some(past.status)}</span>
								<span class="wgc-run-took">{duration(past.took)}</span>
								<span class="wgc-run-ago">{past.age.label()}</span>
								<span class="wgc-run-tools" on:click={|_, ev| ev.stop()}>
									<button class="wgc-act" hidden={!self.ready} aria-label={tr!("widgets.cards_run.run_again")} title={tr!("widgets.cards_run.run_again")} on:click={RunAction::Again(Rc::clone(&past.line))}><i:repeat/></button>
									<button class="wgc-act" aria-label={tr!("widgets.cards_run.copy_command")} title={tr!("widgets.cards_run.copy_command")} on:click={RunAction::Copy(Rc::clone(&past.line))}><i:copy/></button>
								</span>
							</div>
						}
					</div>
				</div>
				<div class="wgc-foot" memo={(running, self.ready, line.is_empty(), output)}>
					<button class="wgc-act" aria-label={tr!("widgets.cards_run.copy_command")} title={tr!("widgets.cards_run.copy_command")} on:click={RunAction::CopyCurrent}><i:copy/></button>
					<button class="wgc-act" hidden={running} aria-label={tr!("widgets.cards_run.copy_output")} title={tr!("widgets.cards_run.copy_output")} on:click={RunAction::CopyOutput}><i:clipboard/></button>
					<span class="wgc-hint"/>
					<button class="wgc-btn" hidden={output.is_none()} title={tr!("widgets.cards_run.scroll_the_pane_to_where_its_output_starts")} on:click={RunAction::Show(output)}><i:corner-down-right/><span>{tr!("widgets.cards_run.show_output")}</span></button>
					<button class="wgc-btn" hidden={!self.ready || line.is_empty()} title={tr!("widgets.cards_run.type_the_command_on_the_prompt_again_and_run_it")} on:click={RunAction::Repeat}><i:repeat/><span>{tr!("widgets.cards_run.run_again")}</span></button>
					<button class="wgc-btn danger" hidden={!running} title={tr!("widgets.cards_run.send_c_to_the_program")} on:click={RunAction::Interrupt}><i:stop/><span>{tr!("widgets.cards_run.interrupt")}</span><span class="wgc-run-kbd">{stencil_kit::named_chord(&["ctrl", "c"])}</span></button>
				</div>
			</div>
		);
		doc.memo::<RunAction, _>(root, self.pane, |doc, root| {
			let pane = self.pane;
			doc.on_action::<RunAction>(root, move |doc, action| {
				let action = action.clone();
				crate::view::defer(doc, move |app| {
					if app.session.focus_id() != Some(pane) {
						return;
					}
					match action {
						RunAction::Show(Some(row)) => show_output(app, pane, row),
						RunAction::Show(None) => {},
						RunAction::Again(line) => run_again(app, pane, &line),
						RunAction::Copy(line) => copy_command(app, &line),
						RunAction::Repeat => {
							if let Some(line) = app.session.focused().and_then(last_line) {
								run_again(app, pane, &line);
							}
						},
						RunAction::Interrupt => interrupt(app),
						RunAction::CopyCurrent => {
							let line = app.session.focused().and_then(|p| {
								p.commands
									.running
									.as_ref()
									.map(|r| r.line.clone())
									.filter(|l| !l.trim().is_empty())
									.or_else(|| last_line(p))
							});
							if let Some(line) = line {
								copy_command(app, &line);
							}
						},
						RunAction::CopyOutput => copy_output(app),
					}
				});
				true
			});
		});
		doc.memo::<Shell, _>(root, running, |doc, root| {
			tick(doc, root, if running { RUN_TICK_MS } else { IDLE_TICK_MS });
		});
		root
	}
}

#[derive(Clone)]
enum RunAction {
	Show(Option<u64>),
	Again(Rc<str>),
	Copy(Rc<str>),
	Repeat,
	Interrupt,
	CopyCurrent,
	CopyOutput,
}

/// The shell branch owns the timer. Changing pace replaces the pending tick;
/// switching to the plain card or closing the popover drops it altogether.
fn tick(doc: &mut Document, root: NodeId, ms: u32) {
	doc.debounce(root, f64::from(ms), move |doc| {
		tick(doc, root, ms);
		crate::view::defer(doc, crate::view::widgets::sync);
	});
}

/// Pane `p`'s last command line, unless empty.
fn last_line(p: &Pane) -> Option<String> {
	p.commands
		.last
		.as_ref()
		.map(|l| l.line.trim().to_owned())
		.filter(|l| !l.is_empty())
}

/// Puts `line` on pane `pane`'s prompt in place of what is typed there and
/// runs it, when its shell waits at the prompt.
fn run_again(app: &mut Tern, pane: u64, line: &str) {
	let Some(p) = app.session.pane_mut(pane) else {
		return;
	};
	if p.commands.running.is_some() || p.exited.is_some() {
		return;
	}
	let Some(term) = p.term.as_mut() else {
		return;
	};
	tracing::debug!(pane, "run card runs a command again");
	term.write(CLEAR_LINE);
	// Pasted, so a command of several lines arrives whole.
	term.paste(line, Vec::new());
	term.write(b"\r");
	crate::view::widgets::sync(app);
}

/// Sends ^C to the focused pane's program.
fn interrupt(app: &mut Tern) {
	let Some(pane) = app.session.focus_id() else {
		return;
	};
	if let Some(term) = app.session.pane_mut(pane).and_then(|p| p.term.as_mut()) {
		tracing::debug!(pane, "run card interrupts the command");
		term.write(b"\x03");
	}
	crate::view::widgets::sync(app);
}

/// Scrolls pane `pane` back to the command whose output starts at absolute
/// row `row` (its command line on the view's top row), or to the live
/// screen when that holds it.
fn show_output(app: &mut Tern, pane: u64, row: u64) {
	let Tern { ui, session, stage, .. } = app;
	let (Some(term), Some(handle)) =
		(session.pane_mut(pane).and_then(Pane::navigable_mut), stage.grid_handle(pane))
	else {
		return;
	};
	let screen = term.screen();
	// The command line sits just above its output. Give the grid its range
	// row so it counts inline blocks at their full height, even on the live
	// screen.
	let first = screen
		.lines_pushed()
		.saturating_sub(screen.history_len() as u64);
	let top = row.saturating_sub(1).max(first);
	let target = Target::Row(top.wrapping_sub(screen.lines_pushed()).cast_signed());
	handle.with_grid(ui, |grid, doc| grid.reveal(doc, term, target, Align::Start));
	app.render();
}

/// Puts command line `line` on the clipboard.
fn copy_command(app: &mut Tern, line: &str) {
	app.ui.copy(line.to_owned());
	stencil_kit::toast(&mut app.ui, &tr!("widgets.cards_run.copied"), line);
}

/// Puts the focused pane's last command's output on the clipboard.
fn copy_output(app: &mut Tern) {
	let text = app
		.session
		.focused()
		.and_then(Pane::navigable)
		.and_then(|t| t.screen().last_command_output())
		.filter(|t| !t.trim().is_empty());
	match text {
		Some(text) => {
			let lines = xutf::lines_str(text.trim_end(), xutf::LineEnds::Lf).count();
			let sub = tr!("widgets.cards_run.lines_of_output", lines = lines);
			app.ui.copy(text);
			stencil_kit::toast(&mut app.ui, &tr!("widgets.cards_run.copied"), &sub);
		},
		None => stencil_kit::toast(
			&mut app.ui,
			&tr!("widgets.cards_run.no_output_to_copy"),
			&tr!("widgets.cards_run.the_command_printed_nothing"),
		),
	}
}

/// How a command that ended with `status` reads: a word and its tone.
fn verdict(status: i32) -> (std::borrow::Cow<'static, str>, Tone) {
	match status {
		0 => (tr!("widgets.cards_run.succeeded"), Tone::Ok),
		126 => (tr!("widgets.cards_run.not_executable"), Tone::Bad),
		127 => (tr!("widgets.cards_run.command_not_found"), Tone::Bad),
		129 => (tr!("widgets.cards_run.hung_up"), Tone::Warn),
		130 => (tr!("widgets.cards_run.interrupted"), Tone::Warn),
		131 => (tr!("widgets.cards_run.quit"), Tone::Warn),
		134 => (tr!("widgets.cards_run.aborted"), Tone::Bad),
		137 => (tr!("widgets.cards_run.killed"), Tone::Bad),
		132 | 136 | 139 => (tr!("widgets.cards_run.crashed"), Tone::Bad),
		141 => (tr!("widgets.cards_run.broken_pipe"), Tone::Warn),
		143 => (tr!("widgets.cards_run.terminated"), Tone::Warn),
		_ => (tr!("widgets.cards_run.failed"), Tone::Bad),
	}
}

/// The signal a shell's status above 128 names (the same numbers on macOS
/// and Linux).
const fn signal(status: i32) -> Option<&'static str> {
	Some(match status.wrapping_sub(128) {
		1 => "SIGHUP",
		2 => "SIGINT",
		3 => "SIGQUIT",
		4 => "SIGILL",
		5 => "SIGTRAP",
		6 => "SIGABRT",
		8 => "SIGFPE",
		9 => "SIGKILL",
		11 => "SIGSEGV",
		13 => "SIGPIPE",
		14 => "SIGALRM",
		15 => "SIGTERM",
		_ => return None,
	})
}

/// An exit status as the card says it: `1`, `130 · SIGINT`.
fn exit_text(status: i32) -> String {
	match signal(status) {
		Some(name) => format!("{status} · {name}"),
		None => status.to_string(),
	}
}

/// A running command's elapsed time, as a stopwatch: `0:07`, `12:30`,
/// `1:02:03`.
fn elapsed(d: Duration) -> String {
	let s = d.as_secs();
	if s < 3_600 {
		format!("{}:{:02}", s / 60, s % 60)
	} else {
		format!("{}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60)
	}
}

/// Quantize before formatting so unrelated widget reads allocate nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Age {
	Now,
	Minutes(i64),
	Hours(i64),
	Days(i64),
}

impl Age {
	fn at(at: Timestamp, now: Timestamp) -> Self {
		match now.duration_since(at).as_secs() {
			..60 => Self::Now,
			s @ 60..3_600 => Self::Minutes(s / 60),
			s @ 3_600..86_400 => Self::Hours(s / 3_600),
			s => Self::Days(s / 86_400),
		}
	}

	fn label(self) -> String {
		match self {
			Self::Now => tr!("widgets.cards_gpu.now").into_owned(),
			Self::Minutes(n) => tr!("widgets.cards_run.m", value = stencil_i18n::Arg::display(&n)),
			Self::Hours(n) => tr!("widgets.cards_run.h", value = stencil_i18n::Arg::display(&n)),
			Self::Days(n) => tr!("widgets.cards_run.d", value = stencil_i18n::Arg::display(&n)),
		}
	}
}

/// `at` on the clock (`14:02:11`): in UTC while the harness pins the clock,
/// so shots match everywhere, as the Clock widget tells it.
fn clock_time(at: Timestamp) -> String {
	let tz = if stencil_time::clock::pinned().is_some() {
		jiff::tz::TimeZone::UTC
	} else {
		jiff::tz::TimeZone::system()
	};
	at.to_zoned(tz).strftime("%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn run_card_names_how_commands_ended() {
		let (word, tone) = verdict(0);
		assert_eq!((word.as_ref(), tone), ("Succeeded", Tone::Ok));
		assert_eq!(verdict(1).0, "Failed");
		assert_eq!(exit_text(1), "1");
		assert_eq!(exit_text(130), "130 · SIGINT");
		let (word, tone) = verdict(130);
		assert_eq!((word.as_ref(), tone), ("Interrupted", Tone::Warn));
		assert_eq!(exit_text(137), "137 · SIGKILL");
		assert_eq!(exit_text(200), "200");
		assert_eq!(elapsed(Duration::from_secs(7)), "0:07");
		assert_eq!(elapsed(Duration::from_secs(3_723)), "1:02:03");
	}
}

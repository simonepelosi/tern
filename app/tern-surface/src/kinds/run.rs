//! Shell code blocks run from a transcript (`docs/src/elements/text.md`).
//!
//! Every `sh`, `shell`, `bash` and `zsh` fence of an `md` node in `main` has
//! a Run button in its head while the host runs code where the program works
//! ([`Env::run_code`]), and what the run writes streams in under the code.
//!
//! A click asks the host to run the code ([`Output::Run`]); the host reports
//! what it wrote and how it ended ([`View::ran`]). While it runs the button
//! is Stop, which asks the host to interrupt it ([`Output::Stop`]). Under the
//! code a mini terminal ([`Panel`]) shows the tail of the output (the last
//! [`PREVIEW`] lines; "N earlier lines" above them shows all of it) over a
//! foot line: running and for how long, then how it ended (Done, `exit 1`,
//! Stopped) and its duration, with a Clear button once it is over. Running it
//! again replaces the output. Not offered while the fence's message still
//! streams in, nor in a copy of the view (a thumbnail).
//!
//! Runs live in the view's state ([`Runs`]), not in the DOM: a code block a
//! window or a re-render draws anew shows its run again, found by its place
//! in the document ([`Spot`]) while it holds the code that ran. A run whose
//! block leaves the document is forgotten, and the host told to end it if it
//! still runs ([`Output::Forget`]).
//!
//! An `md` node's props shape its code blocks ([`CodeOpts`]): `cwd` the
//! folder Run runs in (the host resolves it), `run = false` no Run at all,
//! `icons` an icon-only head (the language's icon in its color, Run a play
//! icon, Copy a copy icon turning into a check; their words in `title` and
//! `aria-label`; the default in Reader and Spine chats), `head = "always"` a
//! head that always shows instead of on hover, as it does on a phone shell
//! ([`crate::Env::phone`]), where nothing hovers.
//!
//! DOM: `button.btn.sm.quiet.code-run` (`.code-icon` in an icon head) before
//! Copy in `div.code-head`; the card is `.head-shown` with a head that always
//! shows, `.head-icons` with an icon head;
//! `div.code-out` after the `pre`: the panel (its `button.sf-ansi-more.tail`
//! before the clip while it clamps), then `div.code-out-foot >
//! span.code-out-state[data-tone] + span.code-out-time +
//! button.code-out-clear`. The card is `.runnable` with a Run button, `.ran`
//! with output under it, `.running` while it runs and `.failed` after a
//! non-zero exit or a failed start.
//!
//! [`Env::run_code`]: crate::Env::run_code
//! [`View::ran`]: crate::View::ran

use std::sync::atomic::{AtomicU64, Ordering};

use stencil_i18n::tr;
use stencil_markdown_view::Fence;
use stencil_math::Size;
use stencil_term::{Document as TermDoc, Node};
use stencil_ui::{Document, EventKind, NodeId, Tag};
use tern_icons::Icon;

use crate::{
	clock::{self, Format, Timer},
	kinds::{chips, term::Panel},
	props::Props,
	view::{Chat, Cx, Output, Resources, State},
};

/// Lines of the output's tail the panel shows under "N earlier lines".
const PREVIEW: usize = 16;
/// Output a run keeps (bytes); older output gives way a line at a time.
const KEPT: usize = 4 << 20;

/// The next [`RunId`], process-wide.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// The shell a code block's Run runs its code with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shell {
	/// `sh`: fences in `sh` or `shell`.
	Sh,
	/// `bash`.
	Bash,
	/// `zsh`.
	Zsh,
}

impl Shell {
	/// The shell code in fence language `lang` (lowercased, as
	/// [`Fence::lang`]) runs with; `None` for any other language.
	pub fn of(lang: &str) -> Option<Self> {
		match lang {
			"sh" | "shell" => Some(Self::Sh),
			"bash" => Some(Self::Bash),
			"zsh" => Some(Self::Zsh),
			_ => None,
		}
	}

	/// The program the host starts as `<program> -c <code>`.
	pub const fn program(self) -> &'static str {
		match self {
			Self::Sh => "sh",
			Self::Bash => "bash",
			Self::Zsh => "zsh",
		}
	}
}

/// How an `md` node's code blocks run and show their heads, from its props
/// (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeOpts {
	/// The folder Run runs in, as the node names it (`cwd`); `None`: where
	/// the program works.
	cwd:              Option<String>,
	/// Shell code offers Run (`run`, unless `false`).
	run:              bool,
	/// The head's language and buttons are icons (`icons`, else the chat
	/// style's [`Chat::icon_heads`]).
	pub(crate) icons: bool,
	/// The head always shows (`head = "always"`), not on hover alone.
	shown:            bool,
}

impl CodeOpts {
	/// The node's `cwd`: where its file locations resolve.
	pub(crate) fn cwd(&self) -> Option<&str> {
		self.cwd.as_deref()
	}
}

impl CodeOpts {
	/// The options node props `p` give in a surface wearing chat style `skin`.
	pub(crate) fn of(p: Props<'_>, skin: Option<Chat>) -> Self {
		Self {
			cwd:   p
				.str("cwd")
				.filter(|c| !c.trim().is_empty())
				.map(str::to_owned),
			run:   p.bool("run") != Some(false),
			icons: p
				.bool("icons")
				.unwrap_or_else(|| skin.is_some_and(Chat::icon_heads)),
			shown: p.str("head") == Some("always"),
		}
	}
}

impl Default for CodeOpts {
	fn default() -> Self {
		Self { cwd: None, run: true, icons: false, shown: false }
	}
}

/// What a code block's Run runs.
#[derive(Clone, Copy)]
struct Job<'c> {
	/// The shell.
	shell: Shell,
	/// The code.
	code:  &'c str,
	/// The folder ([`CodeOpts::cwd`]).
	cwd:   Option<&'c str>,
}

/// One run of a code block: what [`Output::Run`] starts and
/// [`crate::View::ran`] reports on. Unique in the process, so a view
/// mounted again never takes another's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId(u64);

impl RunId {
	/// A new id.
	fn next() -> Self {
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// What became of a run, as its host reports it ([`crate::View::ran`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ran<'a> {
	/// It wrote this: stdout and stderr together, as written.
	Output(&'a [u8]),
	/// It ended after `ms` milliseconds with exit code `code` (`None`: a
	/// signal ended it).
	Exited {
		/// The exit code.
		code: Option<i32>,
		/// How long it ran (ms).
		ms:   f64,
	},
	/// It could not start: why.
	Failed(&'a str),
}

/// Where a run's code block is: its `md` node, the byte its chunk starts at
/// in the node's text, and the block's ordinal there ([`Fence::index`]).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Spot {
	node:  String,
	chunk: usize,
	fence: u32,
}

/// How a run stands.
#[derive(Clone, Debug, PartialEq)]
enum Phase {
	/// Running since `since` (document ms); `stopping` once Stop was pressed.
	Running { since: f64, stopping: bool },
	/// Over after `ms`, with exit code `code` (`None`: a signal ended it);
	/// `stopped`: after Stop.
	Ended { code: Option<i32>, ms: f64, stopped: bool },
	/// It could not start: why.
	Failed(String),
}

/// The latest run of a code block.
struct Run {
	id:       RunId,
	spot:     Spot,
	shell:    Shell,
	/// The code that ran: a block holding other code no longer shows it.
	code:     String,
	/// What it wrote, its last [`KEPT`] bytes.
	out:      Vec<u8>,
	phase:    Phase,
	/// The user expanded the clamped output.
	expanded: bool,
	/// Its DOM, while its code block is drawn.
	shown:    Option<Shown>,
}

/// A run's DOM in its drawn code block.
pub(crate) struct Shown {
	/// `div.code`.
	card:             NodeId,
	/// The Run button (none where the block offers no Run).
	button:           Option<NodeId>,
	/// `div.code-out`.
	pub(crate) el:    NodeId,
	/// The output.
	panel:            Panel,
	/// `span.code-out-state`.
	pub(crate) state: NodeId,
	/// `span.code-out-time`.
	time:             NodeId,
	/// `button.code-out-clear`.
	clear:            NodeId,
}

/// The runs of a view, whether their code blocks are drawn or not
/// (`Resources::runs`).
#[derive(Default)]
pub(crate) struct Runs {
	/// One per code block that ran.
	list: Vec<Run>,
}

impl Runs {
	/// Lets go of the DOM of node `node`'s runs (of its chunk at `chunk`
	/// only, when given), which went with their elements.
	pub(crate) fn hide(&mut self, node: &str, chunk: Option<usize>) {
		for run in &mut self.list {
			if run.spot.node == node && chunk.is_none_or(|at| run.spot.chunk == at) {
				run.shown = None;
			}
		}
	}

	/// Node `node`'s chunks moved (text before them changed), each `(from,
	/// to)` the byte it started at and starts at now: their runs move with
	/// them, each once.
	pub(crate) fn relocate(&mut self, node: &str, moves: &[(usize, usize)]) {
		for run in self.list.iter_mut().filter(|run| run.spot.node == node) {
			if let Some(&(_, to)) = moves.iter().find(|&&(from, _)| from == run.spot.chunk) {
				run.spot.chunk = to;
			}
		}
	}

	/// When the next tick changes a running run's clock (document ms).
	pub(crate) fn tick(&self, ui: &mut Document, now: f64) -> Option<f64> {
		let mut next: Option<f64> = None;
		for run in &self.list {
			let Phase::Running { since, .. } = run.phase else {
				continue;
			};
			let Some(shown) = run.live(ui) else {
				continue;
			};
			let timer = clock_of(since);
			ui.set_frame_text(shown.time, &timer.text(now));
			if let Some(due) = timer.due(now) {
				next = Some(next.map_or(due, |n| n.min(due)));
			}
		}
		next
	}
}

impl Run {
	/// Its DOM, when its elements are still in the document.
	fn live(&self, ui: &Document) -> Option<&Shown> {
		self.shown.as_ref().filter(|s| ui.contains(s.el))
	}

	/// [`Run::live`], mutably.
	fn live_mut(&mut self, ui: &Document) -> Option<&mut Shown> {
		self.shown.as_mut().filter(|s| ui.contains(s.el))
	}

	/// Whether it still runs.
	const fn running(&self) -> bool {
		matches!(self.phase, Phase::Running { .. })
	}

	/// Draws it in code block `card`, its Run button `button`, in the
	/// terminal's font, cell and face advance (px, `St::grid`) under the
	/// region's `zoom`.
	fn show(
		&mut self,
		ui: &mut Document,
		(grid, zoom, tab_width): ((f32, Size, f32), f32, u8),
		card: NodeId,
		button: Option<NodeId>,
	) {
		let el = ui.create(Tag::Div);
		ui.add_class(el, "code-out");
		ui.append(card, el);
		let mut panel = Panel::mount(ui, el, true, tab_width);
		panel.look(ui, grid, zoom);
		panel.preview = Some(PREVIEW);
		panel.follow = true;
		panel.expanded = self.expanded;
		panel.feed(&self.out, true);
		let foot = ui.create(Tag::Div);
		ui.add_class(foot, "code-out-foot");
		ui.append(el, foot);
		let state = ui.create(Tag::Span);
		ui.add_class(state, "code-out-state");
		ui.append(foot, state);
		let time = ui.create(Tag::Span);
		ui.add_class(time, "code-out-time");
		ui.append(foot, time);
		let clear = ui.create(Tag::Button);
		for class in ["btn", "sm", "quiet", "code-out-clear"] {
			ui.add_class(clear, class);
		}
		ui.set_attr(clear, "title", tr!("run.clear_output"));
		ui.set_attr(clear, "aria-label", tr!("run.clear_output"));
		chips::append_icon(ui, clear, Icon::X);
		ui.append(foot, clear);
		ui.add_class(card, "ran");
		self.shown = Some(Shown { card, button, el, panel, state, time, clear });
		self.draw(ui);
	}

	/// Takes its DOM out of its code block, which offers Run again.
	fn unshow(&mut self, ui: &mut Document) {
		let Some(shown) = self.shown.take().filter(|s| ui.contains(s.el)) else {
			return;
		};
		ui.remove(shown.el);
		for class in ["ran", "running", "failed"] {
			ui.remove_class(shown.card, class);
		}
		if let Some(button) = shown.button {
			label(ui, button, self.shell, None);
		}
	}

	/// Keeps more output and feeds it to the panel shown.
	fn write(&mut self, ui: &Document, bytes: &[u8]) {
		self.out.extend_from_slice(bytes);
		if self.out.len() > KEPT {
			let over = self.out.len() - KEPT;
			let cut = self.out[over..]
				.iter()
				.position(|&b| b == b'\n')
				.map_or(over, |nl| over + nl + 1);
			self.out.drain(..cut);
		}
		if let Some(shown) = self.live_mut(ui) {
			shown.panel.feed(bytes, true);
		}
	}

	/// Shows how it stands on its DOM: the foot line, the button and the
	/// card's classes.
	fn draw(&self, ui: &mut Document) {
		let Some(shown) = self.live(ui) else {
			return;
		};
		let (state, tone, time) = match &self.phase {
			Phase::Running { since, stopping } => {
				let state = if *stopping {
					tr!("run.stopping")
				} else {
					tr!("run.running")
				};
				(state.into_owned(), "live", clock_of(*since).text(ui.now))
			},
			Phase::Ended { code: Some(0), ms, .. } => {
				(tr!("run.done").into_owned(), "ok", clock::format(*ms, Format::Short))
			},
			Phase::Ended { code: Some(code), ms, stopped: false } => {
				(tr!("run.exit_code", code = *code), "bad", clock::format(*ms, Format::Short))
			},
			Phase::Ended { ms, stopped, .. } => (
				if *stopped {
					tr!("run.stopped")
				} else {
					tr!("run.killed")
				}
				.into_owned(),
				"muted",
				clock::format(*ms, Format::Short),
			),
			Phase::Failed(why) => (tr!("run.failed_to_start", reason = why), "bad", String::new()),
		};
		let (el, clock_el) = (shown.state, shown.time);
		if ui.text_content(el) != state {
			ui.set_text(el, &state);
		}
		ui.set_attr(el, "data-tone", tone);
		ui.set_frame_text(clock_el, &time);
		let running = match self.phase {
			Phase::Running { stopping, .. } => Some(stopping),
			_ => None,
		};
		ui.toggle_class(shown.clear, "sf-hidden", running.is_some());
		ui.toggle_class(shown.card, "running", running.is_some());
		let failed = match self.phase {
			Phase::Failed(_) => true,
			Phase::Ended { code: Some(code), stopped: false, .. } => code != 0,
			_ => false,
		};
		ui.toggle_class(shown.card, "failed", failed);
		if let Some(button) = shown.button {
			label(ui, button, self.shell, running);
		}
	}
}

/// The clock of a run started at `since` (document ms).
const fn clock_of(since: f64) -> Timer {
	Timer { anchor: since, countdown: false, stopped: None, format: Format::Short }
}

/// Draws Run button `button`: Run, Stop while its run runs (`Some(false)`),
/// Stopping… once Stop was pressed (`Some(true)`); an icon head's
/// (`.code-icon`) is the icon alone, the word its accessible name.
fn label(ui: &mut Document, button: NodeId, shell: Shell, running: Option<bool>) {
	let (icon, text) = match running {
		None => (Icon::Play, tr!("run.run")),
		Some(false) => (Icon::Stop, tr!("run.stop")),
		Some(true) => (Icon::Stop, tr!("run.stopping")),
	};
	let named = ui
		.attr(button, "aria-label")
		.and_then(|v| v.text())
		.is_some_and(|name| name == text.as_ref());
	if named {
		return;
	}
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum Part {
		Icon,
		Text,
	}
	let icon_only = ui.has_class(button, "code-icon");
	let rows: Vec<(NodeId, Part, ())> = if icon_only {
		vec![(button, Part::Icon, ())]
	} else {
		vec![(button, Part::Icon, ()), (button, Part::Text, ())]
	};
	ui.reconcile_children(
		button,
		rows,
		|doc, p, part, ()| match part {
			Part::Icon => chips::append_icon(doc, p, icon),
			Part::Text => {
				let t = doc.create_text(&text);
				doc.append(p, t);
				t
			},
		},
		|doc, node, part, ()| match part {
			Part::Icon => chips::patch_icon_node(doc, node, icon),
			Part::Text => doc.set_text(node, &text),
		},
	);
	ui.set_attr(button, "aria-label", text);
	let title = match running {
		None => tr!("run.run_shell", shell = shell.program()),
		Some(false) => tr!("run.stop_interrupt_the_command").into_owned(),
		Some(true) => tr!("run.stopping_command").into_owned(),
	};
	ui.set_attr(button, "title", title);
	if running == Some(true) {
		ui.set_attr(button, "aria-disabled", "true");
	} else {
		ui.remove_attr(button, "aria-disabled");
	}
}

#[derive(Clone)]
struct RunButton {
	spot:  Spot,
	shell: Shell,
	code:  String,
	cwd:   Option<String>,
	card:  NodeId,
}

/// Triggers a Run button press (used by the full-page view's copied Run
/// button).
pub(crate) fn trigger(st: &mut State, ui: &mut Document, button: NodeId) {
	let Some(btn) = ui.state::<RunButton>(button).cloned() else {
		return;
	};
	let job = Job { shell: btn.shell, code: &btn.code, cwd: btn.cwd.as_deref() };
	press(st, ui, &btn.spot, job, btn.card, button);
}

/// Offers Run on the shell code blocks of `md` node `node`'s chunk starting
/// at byte `chunk`, which a render just drew as `fences`, as the node's
/// `opts` say, shows the output of those that ran, and shapes every block's
/// head. `streaming`: the chunk is still arriving.
pub(crate) fn decorate(
	cx: &mut Cx<'_>,
	node: &str,
	chunk: usize,
	streaming: bool,
	fences: Vec<Fence>,
	opts: &CodeOpts,
) {
	let offer =
		opts.run && cx.env.run_code && !cx.st.host.copy && !streaming && in_main(cx.doc(), node);
	// Nothing hovers on a phone: its heads always show.
	let pinned = opts.shown || cx.env.phone;
	let grid = cx.st.grid();
	let look = (grid, cx.st.zoom, cx.env.tab_width);
	let mut shown = false;
	for fence in fences {
		cx.ui.toggle_class(fence.card, "head-shown", pinned);
		cx.ui.toggle_class(fence.card, "head-icons", opts.icons);
		let Some(shell) = Shell::of(&fence.lang) else {
			continue;
		};
		let spot = Spot { node: node.to_owned(), chunk, fence: fence.index };
		let ran = cx
			.st
			.resources
			.runs
			.list
			.iter()
			.position(|run| run.spot == spot && run.code == fence.code());
		if !offer && ran.is_none() {
			continue;
		}
		let button = offer.then(|| {
			let button = cx.ui.create(Tag::Button);
			for class in ["btn", "sm", "quiet", "code-run"] {
				cx.ui.add_class(button, class);
			}
			if opts.icons {
				cx.ui.add_class(button, "code-icon");
			}
			cx.ui.insert_before(fence.head, button, Some(fence.copy));
			cx.ui.add_class(fence.card, "runnable");
			label(cx.ui, button, shell, None);
			cx.ui.set_state(button, RunButton {
				spot: spot.clone(),
				shell,
				code: fence.code().to_owned(),
				cwd: opts.cwd.clone(),
				card: fence.card,
			});
			button
		});
		// One handler on the card takes its controls' clicks: the panel's
		// come and go without a handler of their own.
		let card = fence.card;
		let code = fence.code().to_owned();
		let cwd = opts.cwd.clone();
		cx.on(card, EventKind::Click, move |st: &mut State, ui, ev| {
			if let Some(button) = hit(ui, ev.target, card, "code-run") {
				ev.stop();
				let job = Job { shell, code: &code, cwd: cwd.as_deref() };
				press(st, ui, &spot, job, card, button);
			} else if hit(ui, ev.target, card, "code-out-clear").is_some() {
				ev.stop();
				clear(st, ui, &spot);
			} else if hit(ui, ev.target, card, "sf-ansi-more").is_some() {
				ev.stop();
				expand(st, ui, &spot);
			}
		});
		if let Some(i) = ran {
			cx.st.resources.runs.list[i].show(cx.ui, look, card, button);
			shown = true;
		}
	}
	if shown {
		refit(cx.st, node.to_owned());
	}
}

/// The element with `class` that `target` is in, below `card`.
fn hit(ui: &Document, target: NodeId, card: NodeId, class: &str) -> Option<NodeId> {
	ui.inclusive_ancestors(target)
		.take_while(|&n| n != card)
		.find(|&n| ui.has_class(n, class))
}

/// Whether node `id` is in `main`.
pub(super) fn in_main(doc: &TermDoc, id: &str) -> bool {
	let mut at = Some(id);
	while let Some(id) = at {
		if id == "main" {
			return true;
		}
		at = doc.get(id).and_then(Node::parent);
	}
	false
}

/// The Run button `button` of the code block at `spot` (running `job`, in
/// `card`) was pressed: Stop while its run runs, else a new run.
fn press(
	st: &mut State,
	ui: &mut Document,
	spot: &Spot,
	job: Job<'_>,
	card: NodeId,
	button: NodeId,
) {
	let Job { shell, code, cwd } = job;
	if let Some(i) = st
		.resources
		.runs
		.list
		.iter()
		.position(|run| run.spot == *spot)
	{
		let run = &mut st.resources.runs.list[i];
		match run.phase {
			Phase::Running { since, stopping: false } if run.code == code => {
				run.phase = Phase::Running { since, stopping: true };
				st.out.push(Output::Stop(run.id));
				run.draw(ui);
				st.dirty = true;
				return;
			},
			Phase::Running { stopping: true, .. } if run.code == code => return,
			_ => {
				let mut old = st.resources.runs.list.remove(i);
				if old.running() {
					st.out.push(Output::Forget(old.id));
				}
				old.unshow(ui);
			},
		}
	}
	let mut run = Run {
		id: RunId::next(),
		spot: spot.clone(),
		shell,
		code: code.to_owned(),
		out: Vec::new(),
		phase: Phase::Running { since: ui.now, stopping: false },
		expanded: false,
		shown: None,
	};
	st.out.push(Output::Run {
		id: run.id,
		shell,
		code: code.to_owned(),
		cwd: cwd.map(str::to_owned),
	});
	let grid = st.grid();
	run.show(ui, (grid, st.zoom, st.look.tab_width), card, Some(button));
	st.resources.runs.list.push(run);
	refit(st, spot.node.clone());
}

/// Clears the output of the code block at `spot`, once its run is over.
fn clear(st: &mut State, ui: &mut Document, spot: &Spot) {
	let Some(i) = st
		.resources
		.runs
		.list
		.iter()
		.position(|run| run.spot == *spot && !run.running())
	else {
		return;
	};
	let mut run = st.resources.runs.list.remove(i);
	run.unshow(ui);
	refit(st, spot.node.clone());
}

/// Shows all of the output of the code block at `spot`, or its tail again.
fn expand(st: &mut State, ui: &mut Document, spot: &Spot) {
	let Some(run) = st
		.resources
		.runs
		.list
		.iter_mut()
		.find(|run| run.spot == *spot)
	else {
		return;
	};
	run.expanded = !run.expanded;
	let expanded = run.expanded;
	if let Some(shown) = run.live_mut(ui) {
		shown.panel.expanded = expanded;
	}
	refit(st, spot.node.clone());
	st.folded(ui, &spot.node, expanded);
}

/// Shows what became of run `id` ([`crate::View::ran`]).
pub(crate) fn ran(st: &mut State, ui: &mut Document, id: RunId, ran: Ran<'_>) {
	let Some(run) = st.resources.runs.list.iter_mut().find(|run| run.id == id) else {
		return;
	};
	let stopping = match run.phase {
		Phase::Running { stopping, .. } => Some(stopping),
		_ => None,
	};
	match (ran, stopping) {
		(Ran::Output(bytes), _) => run.write(ui, bytes),
		(Ran::Exited { code, ms }, Some(stopped)) => {
			run.phase = Phase::Ended { code, ms, stopped };
			run.draw(ui);
		},
		(Ran::Failed(why), Some(_)) => {
			run.phase = Phase::Failed(why.to_owned());
			run.draw(ui);
		},
		_ => return,
	}
	let node = run.spot.node.clone();
	refit(st, node);
}

/// The mounted output (if drawn) and owning `md` node, or `None` for a
/// run the view no longer keeps.
pub(crate) fn place<'a>(
	st: &'a State,
	ui: &Document,
	id: RunId,
) -> Option<(Option<&'a Shown>, &'a str)> {
	let run = st.resources.runs.list.iter().find(|run| run.id == id)?;
	Some((run.live(ui), run.spot.node.as_str()))
}

/// Fits the output panels drawn in `md` node `node` to their width and
/// clamp; true when their geometry moved (the node measures again).
pub(crate) fn fit(cx: &mut Cx<'_>, node: &str) -> bool {
	let zoom = cx.st.zoom;
	let mut moved = false;
	for run in cx
		.st
		.resources
		.runs
		.list
		.iter_mut()
		.filter(|run| run.spot.node == node)
	{
		if let Some(shown) = run.shown.as_mut().filter(|s| cx.ui.contains(s.el)) {
			moved |= shown
				.panel
				.fit(cx.ui, false, zoom, cx.env.tab_width, &run.out);
		}
	}
	moved
}

/// Paints the visible lines of the output panels drawn in `md` node
/// `node`, once their fits are laid out.
pub(crate) fn settle(cx: &mut Cx<'_>, node: &str) {
	let drawn: Vec<(usize, NodeId)> = cx
		.st
		.resources
		.runs
		.list
		.iter()
		.enumerate()
		.filter(|(_, run)| run.spot.node == node)
		.filter_map(|(i, run)| Some((i, run.live(cx.ui)?.el)))
		.collect();
	for (i, el) in drawn {
		let visible = cx.ui.visible_part(el).map(|[top, bottom]| (top, bottom));
		if let Some(shown) = cx.st.resources.runs.list[i].shown.as_mut() {
			shown.panel.settle(cx.ui, el, visible, false);
		}
	}
}

/// Forgets the runs of node `node`'s chunk at byte `chunk` whose code it no
/// longer `holds` (its text changed or it went), telling the host to end
/// those still running.
pub(crate) fn lose(st: &mut State, node: &str, chunk: usize, holds: impl Fn(&str) -> bool) {
	let State { resources: Resources { runs, .. }, out, .. } = st;
	runs.list.retain(|run| {
		let kept = run.spot.node != node || run.spot.chunk != chunk || holds(&run.code);
		if !kept && run.running() {
			out.push(Output::Forget(run.id));
		}
		kept
	});
}

/// Forgets the runs of nodes gone from `doc` (their DOM went with them),
/// telling the host to end those still running.
pub(crate) fn prune(st: &mut State, doc: &TermDoc) {
	let State { resources: Resources { runs, .. }, out, .. } = st;
	runs.list.retain(|run| {
		let kept = doc.get(&run.spot.node).is_some();
		if !kept && run.running() {
			out.push(Output::Forget(run.id));
		}
		kept
	});
}

/// Has `md` node `node` and `main` measure again: a panel changed size.
fn refit(st: &mut State, node: String) {
	st.refit.push(node);
	st.refit.push(String::from("main"));
	st.dirty = true;
}

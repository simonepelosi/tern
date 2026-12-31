//! The host runtime: plugins' host halves on worker threads.
//!
//! One worker thread per Ready plugin with a `host` entry owns that
//! plugin's [`Vm`](crate::vm::Vm). The owner (the session daemon, or a
//! window without one) never runs Lua: it sends [`In`]s (block input, lens
//! lines, hooks) through the runtime and drains [`Out`]s (pane output,
//! native frames, lens views, effects) after `wake`. Blocks and lens captures
//! reach their worker through a [`Router`], so a reload hands running blocks to
//! the new worker (restarted from their last saved state) while running lens
//! captures finish on the worker that opened them. Each plugin's
//! `tern.process.run` children stay the runtime's across its workers
//! ([`Children`]): one that ends after its worker is gone reaches the new
//! worker's `process_exit` handlers, and a daemon handing itself over passes
//! them on (`Runtime::hand_over`, `Runtime::adopt`, Unix). The workers' timers
//! run on the runtime's [`Clock`]: real time, or a headless session's
//! virtual time, which wakes them as it reaches their timers. The widgets
//! host halves offer the widget bar (`tern.chrome.widget`) render on their
//! workers; the owner hears [`Out::Widgets`] when they change and hands
//! [`Runtime::widgets`] to every window.

use std::{
	collections::{BTreeMap, HashMap, VecDeque},
	sync::{
		Arc,
		atomic::{AtomicU8, AtomicU64, Ordering},
	},
	thread::JoinHandle,
	time::Duration,
};

use flume::{RecvTimeoutError, Sender};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use stencil_i18n::{Locale, active_locale, tr};
use stencil_thread::Wake;
use tern_lens::{Invocation, OutputLine, Registry, command::Command};

#[cfg(unix)]
use crate::vm::{ProcessExit, Running};
use crate::{
	block::input::{ExitCell, Input, LuaLink},
	catalog::{Catalog, Entry, Status},
	clock::Clock,
	effect::Effect,
	lens::{HostLenses, Lenses, Rules},
	manifest::{self, Paths, Switches},
	vm::Children,
	watch::Watcher,
	widget::{HostWidget, WidgetAction},
};

mod worker;

/// Longest the daemon waits for one plugin's `spawn` or `reopen` filter.
const FILTER_WAIT: Duration = Duration::from_millis(50);
/// Longest a reload waits for a retiring worker to let go of its blocks.
const RETIRE_WAIT: Duration = Duration::from_secs(3);
/// Longest [`Runtime::quiet`] waits for one worker to answer.
const QUIET_WAIT: Duration = Duration::from_millis(50);
/// Most lens blocks whose plugin the router remembers for block events.
const LENS_OWNERS: usize = 4096;

/// Where effects go.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
	/// Every window of the pane's window key.
	Pane(u64),
	/// Every window.
	All,
	/// The one window, connection `conn`, whose input the handler was
	/// handling ([`Origin`]); `pane`: the block's pane, when a block.
	Client {
		/// The pane the effect came from.
		pane: Option<u64>,
		/// The window's connection.
		conn: u64,
	},
	/// Every window of window key `key` (`cx:open(url, { window = key })`).
	Window {
		/// The pane the effect came from.
		pane: Option<u64>,
		/// The window key.
		key:  String,
	},
}

/// The window whose input a block or lens is handling: `cx:open` acts there,
/// and block events name it (`ev.window`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Origin {
	/// Its connection to the daemon.
	pub conn:   u64,
	/// Its window key.
	pub window: String,
}

/// A pane event host hooks hear (`tern.on`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvent {
	/// `command_started`: a shell command began.
	CommandStarted {
		/// The pane.
		pane: u64,
		/// The command line.
		line: String,
		/// The shell's working directory.
		cwd:  Option<String>,
	},
	/// `command_finished`: a shell command ended.
	CommandFinished {
		/// The pane.
		pane:    u64,
		/// The command line.
		line:    String,
		/// Its exit status.
		status:  i32,
		/// How long it ran.
		took_ms: u64,
	},
	/// `cwd`: the pane's working directory changed.
	Cwd {
		/// The pane.
		pane: u64,
		/// The new directory.
		path: String,
	},
	/// `title`: the pane's title changed.
	Title {
		/// The pane.
		pane:  u64,
		/// The new title.
		title: String,
	},
	/// `pane_exited`: the pane's program exited.
	PaneExited {
		/// The pane.
		pane:   u64,
		/// Its exit status.
		status: i32,
	},
}

impl HostEvent {
	/// The hook name (`tern.on`).
	#[must_use]
	pub const fn name(&self) -> &'static str {
		match self {
			Self::CommandStarted { .. } => "command_started",
			Self::CommandFinished { .. } => "command_finished",
			Self::Cwd { .. } => "cwd",
			Self::Title { .. } => "title",
			Self::PaneExited { .. } => "pane_exited",
		}
	}

	/// The pane it concerns.
	#[must_use]
	pub const fn pane(&self) -> u64 {
		match self {
			Self::CommandStarted { pane, .. }
			| Self::CommandFinished { pane, .. }
			| Self::Cwd { pane, .. }
			| Self::Title { pane, .. }
			| Self::PaneExited { pane, .. } => *pane,
		}
	}
}

/// A shell pane about to spawn, as the `spawn` hook filters it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnSpec {
	/// The program.
	pub program: String,
	/// Its arguments.
	pub args:    Vec<String>,
	/// Its working directory.
	pub cwd:     Option<String>,
	/// Variables set on top of the pane's environment, in order.
	pub env:     Vec<(String, String)>,
}

/// A chat session a pane is about to open again, as the `reopen` hook
/// filters it.
///
/// The daemon relaunches or types `command`, then the flag (`--resume`,
/// `--restore`, `--fork`) and the session, so a plugin can keep a wrapper
/// (`sandbox -k omp`) Tern cannot know of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reopening {
	/// The pane that ran the chat: the pane a restart starts again, or the
	/// pane a fork copies.
	pub pane:    u64,
	/// Where it opens.
	pub cwd:     String,
	/// The pane's shell, whose command line `command` goes into.
	pub shell:   String,
	/// The chat: `omp`, or `acp` for a `tern acp` chat.
	pub agent:   &'static str,
	/// An omp's session file, or a `tern acp` chat's `<agent>:<session>`.
	pub session: String,
	/// How it opens: `resume`, `restore` or `fork`.
	pub how:     &'static str,
	/// What runs before the flag and the session (`omp`); the filters'
	/// result.
	pub command: String,
	/// The command line the pane's shell was running (`sandbox -k omp`),
	/// when known.
	pub line:    Option<String>,
}

/// What a lens block keeps, for re-running its lens on a worker that never
/// saw the capture (after a reload or a daemon restart).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LensSeed {
	/// The command line the lens matched.
	pub line:  String,
	/// The line as typed.
	pub typed: String,
	/// The shell's working directory.
	pub cwd:   Option<String>,
	/// The block's raw output.
	pub raw:   String,
	/// The width it was captured at.
	pub cols:  u16,
	/// The exit status, once the command finished.
	pub exit:  Option<i32>,
}

/// A pane, as `tern.pane.list()` reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneInfo {
	/// The pane.
	pub pane:    u64,
	/// Its working directory.
	pub cwd:     Option<String>,
	/// Its program.
	pub program: String,
	/// Its title.
	pub title:   String,
	/// Whether shell integration reports a running command.
	pub busy:    bool,
}

/// What a plugin block pane runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockLaunch {
	/// The block kind, `plugin.block`.
	pub kind:  String,
	/// Launch arguments (`init`'s `args`).
	pub args:  Vec<String>,
	/// The last `save` result, JSON (`init`'s `saved`).
	pub state: Option<String>,
	/// The pane's working directory (`cx.cwd`).
	pub cwd:   Option<String>,
}

/// The command a lens claimed, as its `open` sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LensRun {
	/// The lens id within its plugin.
	pub lens:    String,
	/// The command line.
	pub line:    String,
	/// The line as typed.
	pub typed:   String,
	/// The shell's working directory.
	pub cwd:     Option<String>,
	/// The program, after wrappers and `VAR=` prefixes.
	pub program: String,
	/// Its arguments.
	pub args:    Vec<String>,
}

impl LensRun {
	/// The run of lens `lens` for `cmd`, parsed from `run`.
	#[must_use]
	pub fn new(lens: &str, run: &Invocation<'_>, cmd: &Command<'_>) -> Self {
		Self {
			lens:    lens.to_owned(),
			line:    run.line.to_owned(),
			typed:   run.typed.to_owned(),
			cwd:     run.cwd.map(|p| p.display().to_string()),
			program: cmd.program.clone(),
			args:    cmd.args.clone(),
		}
	}
}

/// A request to a plugin's worker.
#[derive(Debug)]
pub enum In {
	/// Mount (or checkpoint) a browser's private UI VM.
	UiSubscribe {
		/// Pane requested by the subscriber.
		pane: u64,
		/// Browser connection owning the VM.
		conn: u64,
	},
	/// Input from a direct replica, not a terminal link.
	UiInput {
		/// Target service pane.
		pane:   u64,
		/// Event and the instance epoch it came from.
		input:  crate::replica::UiInput,
		/// Window or browser that supplied the event.
		origin: Option<Origin>,
	},
	/// Release a departed browser's private VMs.
	UiDisconnect(u64),
	/// The broker or the user's approvals changed: every browser VM leases
	/// its capabilities anew (revoking the old lease) and redraws.
	UiRegrant,
	/// Start a new instance of the block in `pane`.
	BlockStart {
		/// The pane.
		pane:   u64,
		/// The instance the router will accept frames and input for.
		epoch:  u64,
		/// Block kind, arguments, saved state and working directory.
		launch: BlockLaunch,
		/// Width in cells.
		cols:   u16,
		/// Height in cells.
		rows:   u16,
	},
	/// Keys and events for a block (decoded by [`LuaLink`]).
	BlockInput {
		/// The pane.
		pane:   u64,
		/// What arrived.
		input:  Vec<Input>,
		/// The window that sent it, when known.
		origin: Option<Origin>,
	},
	/// A block's pane resized.
	BlockResize {
		/// The pane.
		pane: u64,
		/// Width in cells.
		cols: u16,
		/// Height in cells.
		rows: u16,
	},
	/// Text pasted into a block.
	BlockPaste {
		/// The pane.
		pane: u64,
		/// The text.
		text: String,
	},
	/// A block's pane was cleared.
	BlockClear {
		/// The pane.
		pane: u64,
	},
	/// A block's pane closed.
	BlockStop {
		/// The pane.
		pane: u64,
	},
	/// A lens capture began in block `block` of `pane`.
	LensOpen {
		/// The pane.
		pane:  u64,
		/// The lens block.
		block: u32,
		/// The command.
		run:   LensRun,
	},
	/// An output line of a capture.
	LensLine {
		/// The pane.
		pane:  u64,
		/// The lens block.
		block: u32,
		/// The line.
		line:  OutputLine,
	},
	/// A capture's command finished.
	LensFinish {
		/// The pane.
		pane:   u64,
		/// The lens block.
		block:  u32,
		/// Its exit status.
		status: i32,
	},
	/// A capture ended without finishing (aborted, pane gone).
	LensDrop {
		/// The pane.
		pane:  u64,
		/// The lens block.
		block: u32,
	},
	/// A user event from a lens block's view.
	LensEvent {
		/// The pane.
		pane:      u64,
		/// The lens block.
		block:     u32,
		/// The event, JSON (`{"ev": …}`).
		event:     String,
		/// What to re-run the lens from when the worker has no state for it.
		rehydrate: Option<LensSeed>,
		/// The window that sent it, when known.
		origin:    Option<Origin>,
	},
	/// A pane event for `tern.on` hooks.
	Hook(HostEvent),
	/// A click on a button of one of the plugin's widget cards, for its
	/// `widget_action` hooks.
	WidgetAction {
		/// The click.
		action: WidgetAction,
		/// The window it came from, when known.
		origin: Option<Origin>,
	},
	/// A message from the plugin's window half (`cx.hosts:send`), for its
	/// `message` hooks; their answer goes back as [`Out::Answer`].
	Message {
		/// The window's call.
		ticket: u64,
		/// The message (JSON).
		data:   String,
		/// The window it came from (`None`: this process's own window).
		origin: Option<Origin>,
	},
	/// Run the `spawn` filters on `spec`; the filtered spec comes back on
	/// `reply`.
	Spawn {
		/// The pane about to spawn.
		spec:  SpawnSpec,
		/// Where the result goes.
		reply: Sender<SpawnSpec>,
	},
	/// Run the `reopen` filters on `reopening`; the filtered one comes back
	/// on `reply`.
	Reopen {
		/// The session about to open again.
		reopening: Reopening,
		/// Where the result goes.
		reply:     Sender<Reopening>,
	},
}

/// A `tern.on` hook the owner waits for, whose handlers return what it
/// goes on with ([`Runtime::filter_spawn`], [`Runtime::filter_reopen`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
	/// `spawn`: a shell pane about to start.
	Spawn,
	/// `reopen`: a chat session about to open again.
	Reopen,
}

impl Filter {
	/// The filter hook `name` names, if it is one.
	fn named(name: &str) -> Option<Self> {
		match name {
			"spawn" => Some(Self::Spawn),
			"reopen" => Some(Self::Reopen),
			_ => None,
		}
	}

	/// Its hook name.
	const fn name(self) -> &'static str {
		match self {
			Self::Spawn => "spawn",
			Self::Reopen => "reopen",
		}
	}

	/// Its bit in [`Filters`].
	const fn bit(self) -> u8 {
		1 << self as u8
	}
}

/// The filters a plugin registered handlers for, set from its worker as it
/// does, so the owner asks only plugins that filter.
#[derive(Debug, Default)]
struct Filters(AtomicU8);

impl Filters {
	/// Notes a handler for `filter`.
	fn add(&self, filter: Filter) {
		self.0.fetch_or(filter.bit(), Ordering::Release);
	}

	/// Whether a handler for `filter` exists.
	fn has(&self, filter: Filter) -> bool {
		self.0.load(Ordering::Acquire) & filter.bit() != 0
	}
}

/// What workers ask of the runtime's owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
	/// Service model and typed headless UI delta for one pane.
	UiFrame {
		/// Native replicas' service pane.
		pane:  u64,
		/// Its current model and revision.
		frame: crate::replica::Frame,
	},
	/// Put `text` on connection `conn`'s clipboard: a browser VM's
	/// `clipboard` capability answering a gesture there. Never another
	/// connection's, and nothing when `conn` left.
	Copy {
		/// The browser connection.
		conn: u64,
		/// The text.
		text: String,
	},
	/// A restricted VM's native operations for its browser connection only.
	UiReplica {
		/// Pane whose private UI VM emitted the operations.
		pane:  u64,
		/// Only connection that should receive this frame.
		conn:  u64,
		/// Browser delta or checkpoint.
		frame: crate::replica::Frame,
	},
	/// Program output of block pane `pane` (push into its `Inbox`).
	PaneBytes {
		/// The pane.
		pane:  u64,
		/// The bytes.
		bytes: Vec<u8>,
	},
	/// Native mutation of a legacy block or canvas surface in output order.
	SurfaceFrame {
		/// The pane.
		pane:  u64,
		/// The terminal document's operations for this revision.
		frame: stencil_term::surface::Frame,
	},
	/// Block pane `pane` exited.
	PaneExit {
		/// The pane.
		pane:   u64,
		/// Its exit status.
		status: i32,
	},
	/// Block pane `pane` saved state (persist it with the pane).
	PaneState {
		/// The pane.
		pane:  u64,
		/// The state, JSON.
		state: String,
	},
	/// Lens block `block`'s native view (`None`: raw output).
	LensView {
		/// The pane.
		pane:  u64,
		/// The lens block.
		block: u32,
		/// The view node.
		view:  Option<Value>,
	},
	/// Effects for windows.
	Effects {
		/// Which windows.
		to:      Target,
		/// What to do.
		effects: Vec<Effect>,
	},
	/// Input for a pane's pty (`tern.pane.write`).
	PaneWrite {
		/// The pane.
		pane:  u64,
		/// The bytes.
		bytes: Vec<u8>,
	},
	/// The host halves' widgets changed: hand [`Runtime::widgets`] to every
	/// window.
	Widgets,
	/// The answer to message `ticket` ([`In::Message`]) for the window on
	/// connection `conn` (`None`: this process's own window): the JSON a
	/// `message` hook answered with, or why none did.
	Answer {
		/// The window's connection.
		conn:   Option<u64>,
		/// Its call.
		ticket: u64,
		/// The answer (JSON), or why there is none.
		result: Result<String, String>,
	},
}

/// What a worker's channel carries.
#[derive(Debug)]
pub(crate) enum Msg {
	/// A request.
	In(In),
	/// The host's active locale changed.
	SetLocale(Locale),
	/// A timer, process or fetch callback may be due.
	Poke,
	/// Answer on the sender once everything sent before is handled and its
	/// outputs are queued ([`Runtime::quiet`]).
	Sync(Sender<()>),
	/// A reload replaced the worker: run the `unload` handlers, drop blocks
	/// and hooks, finish the lens captures in flight, then end; acknowledge
	/// on the sender.
	Retire(Sender<()>),
	/// End now.
	Stop,
}

/// A plugin's `tern.process.run` child crossing a daemon handover
/// ([`Runtime::hand_over`], [`Runtime::adopt`]).
#[cfg(unix)]
#[derive(Debug)]
pub struct Handed {
	/// The plugin that started it.
	pub plugin: String,
	/// Whether it runs on, or what it ended with.
	pub child:  HandedChild,
}

/// Where a [`Handed`] child stands.
#[cfg(unix)]
#[derive(Debug)]
pub enum HandedChild {
	/// It runs: the new image watches it on.
	Running(Running),
	/// It ended with no VM of the plugin there to hear it: the new image
	/// hands its end to the plugin's `process_exit` handlers.
	Ended(ProcessExit),
}

/// A running plugin block, as the runtime restarts it after a reload.
#[derive(Debug)]
struct BlockRecord {
	/// Its plugin.
	plugin:     String,
	/// What it runs, `state` kept current.
	launch:     BlockLaunch,
	/// Width in cells.
	cols:       u16,
	/// Height in cells.
	rows:       u16,
	/// Whether a UI entry draws it (`Entry::block_ui`), not a surface.
	direct:     bool,
	/// The current launch, withdrawn before retiring its worker. A checkpoint
	/// may still be displayed while the replacement has yet to draw.
	epoch:      Option<u64>,
	/// Complete UI image for subscribers attaching after the last update.
	checkpoint: Option<crate::replica::Frame>,
	/// Highest input admitted from each remote link, across its reconnects.
	receipts:   std::collections::HashMap<u64, u64>,
	/// Its exit status, shared with its [`LuaLink`].
	exit:       ExitCell,
}

/// Which plugin captured each recent lens block.
#[derive(Debug, Default)]
struct LensOwners {
	/// `(pane, block)` → plugin.
	map:   HashMap<(u64, u32), String>,
	/// Insertion order, for forgetting the oldest.
	order: VecDeque<(u64, u32)>,
}

/// The routes every link, lens and the runtime share.
#[derive(Debug, Default)]
struct Routes {
	/// Each running plugin's current worker.
	workers: RwLock<HashMap<String, Sender<Msg>>>,
	/// Running blocks by pane.
	blocks:  Mutex<HashMap<u64, BlockRecord>>,
	/// Recent lens blocks' plugins.
	lenses:  Mutex<LensOwners>,
	/// The window whose input is being written to blocks now.
	origin:  Mutex<Option<Origin>>,
}

/// Routes blocks' and lenses' traffic to the worker currently serving their
/// plugin, and keeps what a reload needs to restart blocks.
#[derive(Clone, Debug, Default)]
pub struct Router(Arc<Routes>);

impl Router {
	/// Route to the live epoch, never to a block reopened under the same pane
	/// id.
	pub fn ui_event(&self, pane: u64, input: crate::replica::UiInput, origin: Option<Origin>) {
		self.deliver_ui_event(pane, input, origin, 0, 0);
	}

	/// Admits an event once to the live worker. A link resends its unanswered
	/// suffix in order, so a high-water mark covers even a late original.
	/// `writer` is the owner's link handle, not a peer's nonce. The owner
	/// retires it with [`Self::forget_ui_writer`] after its reconnect window.
	/// Sequence zero is local or untracked and is never deduplicated.
	pub fn deliver_ui_event(
		&self,
		pane: u64,
		input: crate::replica::UiInput,
		origin: Option<Origin>,
		writer: u64,
		sequence: u64,
	) -> bool {
		let mut blocks = self.0.blocks.lock();
		let Some(block) = blocks.get_mut(&pane) else {
			return false;
		};
		if block.epoch != Some(input.epoch)
			|| block
				.checkpoint
				.as_ref()
				.is_none_or(|s| s.epoch != input.epoch)
		{
			return false;
		}
		if sequence != 0
			&& block
				.receipts
				.get(&writer)
				.is_some_and(|&last| sequence <= last)
		{
			return true;
		}
		if !self.send(&block.plugin, In::UiInput { pane, input, origin }) {
			return false;
		}
		if sequence != 0 {
			block.receipts.insert(writer, sequence);
		}
		true
	}

	/// Release receipts for a detached link no longer kept for reconnect.
	pub fn forget_ui_writer(&self, writer: u64) {
		for block in self.0.blocks.lock().values_mut() {
			block.receipts.remove(&writer);
		}
	}

	/// Stop admitting input before the retire message enters the queue, even
	/// if the worker is slow to finish and publishes one last model.
	fn retire_ui(&self, only: Option<&str>) {
		for block in self.0.blocks.lock().values_mut() {
			if only.is_none_or(|id| block.plugin == id) {
				block.epoch = None;
				block.receipts.clear();
			}
		}
	}

	/// `plugin`'s current worker.
	pub(crate) fn sender(&self, plugin: &str) -> Option<Sender<Msg>> {
		self.0.workers.read().get(plugin).cloned()
	}

	/// Sends `input` to `plugin`'s current worker; false when it has none.
	pub(crate) fn send(&self, plugin: &str, input: In) -> bool {
		self
			.sender(plugin)
			.is_some_and(|tx| tx.send(Msg::In(input)).is_ok())
	}

	/// The window whose input is being written to blocks now.
	pub(crate) fn origin(&self) -> Option<Origin> {
		self.0.origin.lock().clone()
	}

	/// Remembers that `plugin` captured lens block `block` of `pane`.
	pub(crate) fn lens_opened(&self, pane: u64, block: u32, plugin: &str) {
		let mut owners = self.0.lenses.lock();
		if owners
			.map
			.insert((pane, block), plugin.to_owned())
			.is_none()
		{
			owners.order.push_back((pane, block));
		}
		while owners.order.len() > LENS_OWNERS {
			if let Some(old) = owners.order.pop_front() {
				owners.map.remove(&old);
			}
		}
	}

	/// The plugin that captured lens block `block` of `pane`.
	fn lens_owner(&self, pane: u64, block: u32) -> Option<String> {
		self.0.lenses.lock().map.get(&(pane, block)).cloned()
	}

	/// Block `pane` resized.
	pub(crate) fn block_resized(&self, pane: u64, cols: u16, rows: u16) {
		if let Some(record) = self.0.blocks.lock().get_mut(&pane) {
			record.cols = cols;
			record.rows = rows;
		}
	}

	/// Block `pane` saved `state`.
	pub(crate) fn block_saved(&self, pane: u64, state: &str) {
		if let Some(record) = self.0.blocks.lock().get_mut(&pane) {
			record.launch.state = Some(state.to_owned());
		}
	}

	/// Block `pane` exited with `status`: no reload restarts it.
	pub(crate) fn block_exited(&self, pane: u64, status: i32) {
		let record = self.0.blocks.lock().remove(&pane);
		if let Some(record) = record {
			*record.exit.lock() = Some(status);
		}
	}

	/// Forgets block `pane` (its pane closed); whether it was running.
	pub(crate) fn forget_block(&self, pane: u64) -> bool {
		self.0.blocks.lock().remove(&pane).is_some()
	}
}

/// Each plugin's widgets with the worker generation that rendered them.
type WidgetsByPlugin = BTreeMap<String, (u64, Vec<HostWidget>)>;

/// Asks a worker (from any thread) to let a browser VM hear its
/// capabilities' news: their pump runs there on the next turn.
pub type Poke = Arc<dyn Fn() + Send + Sync>;

/// What the owner's broker grants one browser VM: providers over the host's
/// own resources (registered once each, by name) and the pump that
/// publishes their news on the worker after a [`Poke`]. The worker leases
/// the registry to the VM's authorized names; the broker never widens it.
pub struct BrokerGrant {
	/// The providers, by capability name.
	pub caps: crate::replica::cap::Caps,
	/// Publishes the providers' news on the worker thread.
	pub pump: Option<std::rc::Rc<dyn Fn()>>,
}

/// What the worker hands the broker for one lease: how to wake it, the
/// host's panes (`tern.pane.list()`'s), and the one connection's clipboard,
/// never another's.
pub struct BrokerCx {
	/// Asks the worker to run the grant's pump.
	pub poke:  Poke,
	/// The host's panes as the owner last set them ([`Runtime::set_panes`]).
	pub panes: Arc<RwLock<Vec<PaneInfo>>>,
	/// Puts text on the lease's connection's clipboard ([`Out::Copy`]).
	pub copy:  std::rc::Rc<dyn Fn(String)>,
	/// Changes one of that connection's own settings
	/// ([`crate::effect::Effect::Setting`]), where they live.
	pub set:   std::rc::Rc<dyn Fn(String, serde_json::Value)>,
}

/// Builds a browser VM's providers on its worker thread for an already
/// authorized lease ([`crate::replica::cap::authorize`]).
pub type Broker =
	Arc<dyn Fn(&std::rc::Rc<crate::replica::cap::Access>, BrokerCx) -> BrokerGrant + Send + Sync>;

/// What workers share with the runtime's owner.
#[derive(Clone)]
pub(crate) struct Shared {
	/// The owner's capability broker; `None` grants nothing.
	pub(crate) broker:    Arc<RwLock<Option<Broker>>>,
	/// The user's approvals, from the host's settings.
	pub(crate) approvals: Arc<RwLock<crate::replica::cap::Approvals>>,
	/// Active locale, also used by workers starting after a change.
	locale:               Arc<RwLock<Locale>>,
	/// Outputs not yet drained.
	outbox:               Arc<Mutex<Vec<Out>>>,
	/// Wakes the owner.
	wake:                 Wake,
	/// What the workers' timers read.
	clock:                Clock,
	/// The routes.
	router:               Router,
	/// What `tern.pane.list()` returns.
	panes:                Arc<RwLock<Vec<PaneInfo>>>,
	/// Each plugin's hooks paused now for running over their budget, as
	/// its worker last told ([`Runtime::catalog_json`] lists them).
	paused:               Arc<Mutex<BTreeMap<String, Vec<String>>>>,
	/// Each plugin's widgets, as the worker that last told them
	/// (its [`Shared::generation`]) rendered them.
	widgets:              Arc<Mutex<WidgetsByPlugin>>,
	/// The last generation handed to a worker.
	generations:          Arc<AtomicU64>,
}

impl Shared {
	/// Queues `outs` for the owner and wakes it.
	pub(crate) fn push(&self, outs: Vec<Out>) {
		if outs.is_empty() {
			return;
		}
		self.outbox.lock().extend(outs);
		self.wake.wake();
	}

	/// A generation for a new worker, later than every earlier worker's.
	pub(crate) fn generation(&self) -> u64 {
		self.generations.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// Makes `widgets` plugin `plugin`'s, as its worker of generation
	/// `generation` rendered them (a worker a reload replaced loses to its
	/// successor), and tells the owner when that changed them.
	pub(crate) fn set_widgets(&self, plugin: &str, generation: u64, widgets: Vec<HostWidget>) {
		let mut all = self.widgets.lock();
		let changed = match all.get(plugin) {
			Some((current, _)) if *current > generation => return,
			Some((_, old)) => *old != widgets,
			None => !widgets.is_empty(),
		};
		if widgets.is_empty() {
			all.remove(plugin);
		} else {
			all.insert(plugin.to_owned(), (generation, widgets));
		}
		drop(all);
		if changed {
			self.push(vec![Out::Widgets]);
		}
	}

	/// Forgets the widgets of every plugin `keep` refuses, telling the owner
	/// when some went.
	fn retain_widgets(&self, keep: impl Fn(&str) -> bool) {
		let mut all = self.widgets.lock();
		let before = all.len();
		all.retain(|plugin, _| keep(plugin));
		let changed = all.len() != before;
		drop(all);
		if changed {
			self.push(vec![Out::Widgets]);
		}
	}
}

/// A worker thread and how to reach it.
struct Worker {
	/// Its plugin.
	id:      String,
	/// Its channel.
	tx:      Sender<Msg>,
	/// The filters it registered.
	filters: Arc<Filters>,
	/// The thread.
	thread:  Option<JoinHandle<()>>,
}

impl Worker {
	/// Tells the worker to end and waits for it.
	fn stop(&mut self) {
		let _ = self.tx.send(Msg::Stop);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// The host halves of a machine's plugins.
pub struct Runtime {
	/// Where plugins and their data live.
	paths:    Option<Paths>,
	/// The `plugins` settings.
	switches: Switches,
	/// What workers share.
	shared:   Shared,
	/// The catalog.
	catalog:  Catalog,
	/// The catalog as JSON.
	json:     String,
	/// The lens claims every pane's lenses read.
	rules:    Rules,
	/// Routes shared by panes that start on this runtime.
	lenses:   HostLenses,
	/// Current workers, by plugin id.
	workers:  Vec<Worker>,
	/// Workers a reload replaced, finishing their lens captures.
	retired:  Vec<Worker>,
	/// The plugins directory watch.
	watcher:  Option<Watcher>,
	/// Each plugin's `tern.process.run` children, kept across its workers.
	children: HashMap<String, Children>,
}

impl std::fmt::Debug for Runtime {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Runtime")
			.field("paths", &self.paths)
			.field("catalog", &self.catalog)
			.finish_non_exhaustive()
	}
}

impl Runtime {
	/// Loads the plugins in `paths.plugins` that `switches` allow, starting a
	/// worker per host half whose timers read `clock`; `wake` is called (from
	/// any thread) when outputs wait in [`Runtime::drain`], the directory
	/// changed, or a worker's next timer on a manual clock came earlier or
	/// ran ([`Clock::behind`], [`Clock::next_due_ms`]).
	#[must_use]
	pub fn load(paths: Paths, switches: Switches, wake: Wake, clock: Clock) -> Self {
		Self::create(Some(paths), switches, wake, clock)
	}

	/// Starts native blocks without loading or watching a plugin directory.
	#[must_use]
	pub fn native(wake: Wake, clock: Clock) -> Self {
		Self::create(None, Switches::default(), wake, clock)
	}

	fn create(paths: Option<Paths>, switches: Switches, wake: Wake, clock: Clock) -> Self {
		let shared = Shared {
			broker: Arc::default(),
			approvals: Arc::default(),
			locale: Arc::new(RwLock::new(active_locale())),
			outbox: Arc::default(),
			wake,
			clock,
			router: Router::default(),
			panes: Arc::default(),
			paused: Arc::default(),
			widgets: Arc::default(),
			// A restarted daemon must not reuse an old connection's instance
			// epoch.
			generations: {
				use std::hash::{BuildHasher as _, Hasher as _};
				let seed = std::collections::hash_map::RandomState::new()
					.build_hasher()
					.finish()
					>> 12;
				Arc::new(AtomicU64::new(seed))
			},
		};
		let mut runtime = Self {
			paths,
			switches,
			shared,
			catalog: Catalog::default(),
			json: String::new(),
			rules: Rules::default(),
			lenses: HostLenses::default(),
			workers: Vec::new(),
			retired: Vec::new(),
			watcher: None,
			children: HashMap::new(),
		};
		runtime.start();
		runtime.rules.set(runtime.catalog.clone());
		runtime.bind_lenses(&runtime.lenses);
		runtime
	}

	/// Reads the plugins directory, starts a worker per allowed host half and
	/// builds the catalog.
	fn start(&mut self) {
		let Some(paths) = &self.paths else {
			self.catalog = Catalog { canvas: true, ..Catalog::default() };
			self.json = self.catalog.to_json();
			return;
		};
		let installed = manifest::load(&paths.plugins);
		let mut entries: Vec<Entry> = Vec::with_capacity(installed.packages.len());
		let mut starting = Vec::new();
		for (at, package) in installed.packages.iter().enumerate() {
			if !self.switches.allows(package.id()) {
				entries.push(package.entry(Status::Disabled));
				continue;
			}
			entries.push(package.entry(Status::Ready));
			if package.manifest.host.is_none()
				&& (package.ui.is_empty() || package.manifest.blocks.is_empty())
			{
				continue;
			}
			let data = package.data_dir(paths);
			let children = self
				.children
				.entry(package.id().to_owned())
				.or_default()
				.clone();
			match worker::spawn(
				package.clone(),
				entries[at].clone(),
				data,
				self.shared.clone(),
				children,
			) {
				Ok(spawned) => starting.push((at, spawned)),
				Err(error) => entries[at].status = Status::Failed(error),
			}
		}
		let mut jit = false;
		let mut routes = HashMap::new();
		for (at, spawned) in starting {
			let mut worker = Worker {
				id:      entries[at].id.clone(),
				tx:      spawned.tx,
				filters: spawned.filters,
				thread:  Some(spawned.thread),
			};
			match spawned.loaded.recv() {
				Ok(Ok(vm_jit)) => {
					jit |= vm_jit;
					routes.insert(worker.id.clone(), worker.tx.clone());
					self.workers.push(worker);
				},
				Ok(Err(error)) => {
					tracing::warn!(plugin = worker.id, %error, "plugin failed to load");
					entries[at].status = Status::Failed(error);
					worker.stop();
				},
				Err(_) => {
					entries[at].status = Status::Failed(tr!("host.worker_stopped").into_owned());
					worker.stop();
				},
			}
		}
		*self.shared.router.0.workers.write() = routes;
		self.drop_stale_widgets();
		self.catalog =
			Catalog { plugins: entries, problems: installed.problems.clone(), jit, canvas: true };
		self.json = self.catalog.to_json();
		self.watcher = Some(Watcher::new(&paths.plugins, &installed, self.shared.wake.clone()));
	}

	/// Sets the locale for current and future workers. Changed workers notify
	/// `tern.on("locale", ...)` handlers before rerendering their surfaces.
	pub fn set_locale(&self, locale: Locale) {
		let mut current = self.shared.locale.write();
		if *current == locale {
			return;
		}
		*current = locale.clone();
		for worker in &self.workers {
			let _ = worker.tx.send(Msg::SetLocale(locale.clone()));
		}
	}

	/// Reloads every plugin with `switches`: workers restart, running blocks
	/// restart from their last saved state on the new workers, running lens
	/// captures finish on the old ones. True when the catalog JSON changed.
	pub fn reload(&mut self, switches: Switches) -> bool {
		let before = std::mem::take(&mut self.json);
		self.switches = switches;
		self.shared.router.retire_ui(None);
		let retiring: Vec<(Worker, flume::Receiver<()>)> = self
			.workers
			.drain(..)
			.map(|w| {
				let (ack, done) = flume::bounded(1);
				let _ = w.tx.send(Msg::Retire(ack));
				(w, done)
			})
			.collect();
		for (worker, done) in retiring {
			if done.recv_timeout(RETIRE_WAIT).is_err() {
				tracing::warn!(plugin = worker.id, "plugin worker didn't retire in time");
			}
			self.retired.push(worker);
		}
		self
			.retired
			.retain(|w| w.thread.as_ref().is_some_and(|t| !t.is_finished()));
		self.shared.router.0.workers.write().clear();
		self.shared.paused.lock().clear();
		self.start();
		self.rules.set(self.catalog.clone());
		self.restart_blocks(None);
		self.json != before
	}

	/// Reloads only plugin `id` with `switches`; the others keep running.
	/// Its worker restarts, its running blocks restart on the new worker
	/// from their last saved state, its running lens captures finish on the
	/// old one. A plugin gone from the directory leaves the catalog. True
	/// when the catalog JSON changed.
	pub fn reload_one(&mut self, id: &str, switches: Switches) -> bool {
		let before = self.json.clone();
		self.switches = switches;
		self.shared.router.retire_ui(Some(id));
		if let Some(at) = self.workers.iter().position(|w| w.id == id) {
			let worker = self.workers.remove(at);
			let (ack, done) = flume::bounded(1);
			let _ = worker.tx.send(Msg::Retire(ack));
			if done.recv_timeout(RETIRE_WAIT).is_err() {
				tracing::warn!(plugin = worker.id, "plugin worker didn't retire in time");
			}
			self.retired.push(worker);
		}
		self
			.retired
			.retain(|w| w.thread.as_ref().is_some_and(|t| !t.is_finished()));
		self.shared.router.0.workers.write().remove(id);
		self.shared.paused.lock().remove(id);
		let Some(paths) = self.paths.clone() else {
			return false;
		};
		let mut installed = manifest::load(&paths.plugins);
		self.catalog.plugins.retain(|e| e.id != id);
		// The directory's problems are read again: one the reload fixed
		// (a link target that is back) must not outlive it.
		self.catalog.problems = std::mem::take(&mut installed.problems);
		if let Some(package) = installed.packages.iter().find(|p| p.id() == id) {
			let children = self.children.entry(id.to_owned()).or_default().clone();
			let (entry, worker) = self.launch_one(package, &paths, children);
			if let Some((worker, jit)) = worker {
				self.catalog.jit |= jit;
				self
					.shared
					.router
					.0
					.workers
					.write()
					.insert(worker.id.clone(), worker.tx.clone());
				self.workers.push(worker);
			}
			self.catalog.plugins.push(entry);
			self.catalog.plugins.sort_by(|a, b| a.id.cmp(&b.id));
		}
		self.drop_stale_widgets();
		self.json = self.catalog.to_json();
		self.rules.set(self.catalog.clone());
		self.restart_blocks(Some(id));
		self.json != before
	}

	/// Forgets the widgets of plugins no worker runs now (turned off,
	/// removed, or failing to load since).
	fn drop_stale_widgets(&self) {
		let running: Vec<&str> = self.workers.iter().map(|w| w.id.as_str()).collect();
		self
			.shared
			.retain_widgets(|plugin| running.contains(&plugin));
	}

	/// Plugin `package`'s catalog entry and, when its host half loaded,
	/// its worker (its processes joining `children`) and whether its VM
	/// generates native code.
	fn launch_one(
		&self,
		package: &manifest::Package,
		paths: &Paths,
		children: Children,
	) -> (Entry, Option<(Worker, bool)>) {
		if !self.switches.allows(package.id()) {
			return (package.entry(Status::Disabled), None);
		}
		let mut entry = package.entry(Status::Ready);
		if package.manifest.host.is_none()
			&& (package.ui.is_empty() || package.manifest.blocks.is_empty())
		{
			return (entry, None);
		}
		let data = package.data_dir(paths);
		let spawned =
			match worker::spawn(package.clone(), entry.clone(), data, self.shared.clone(), children) {
				Ok(spawned) => spawned,
				Err(error) => {
					entry.status = Status::Failed(error);
					return (entry, None);
				},
			};
		let mut worker = Worker {
			id:      entry.id.clone(),
			tx:      spawned.tx,
			filters: spawned.filters,
			thread:  Some(spawned.thread),
		};
		match spawned.loaded.recv() {
			Ok(Ok(jit)) => (entry, Some((worker, jit))),
			Ok(Err(error)) => {
				tracing::warn!(plugin = worker.id, %error, "plugin failed to load");
				entry.status = Status::Failed(error);
				worker.stop();
				(entry, None)
			},
			Err(_) => {
				entry.status = Status::Failed(tr!("host.worker_stopped").into_owned());
				worker.stop();
				(entry, None)
			},
		}
	}

	/// Starts every running block (of plugin `only`, when given) on its
	/// plugin's new worker; ends those whose plugin or block type is gone.
	/// Drops what a block showed as the other kind: its UI image, with the
	/// frames still queued, once `view` draws it, its surface once a UI entry
	/// does.
	fn restart_blocks(&self, only: Option<&str>) {
		let router = &self.shared.router;
		let mut gone = Vec::new();
		let mut outs = Vec::new();
		{
			let mut blocks = router.0.blocks.lock();
			for (&pane, record) in blocks.iter_mut() {
				if only.is_some_and(|id| record.plugin != id) {
					continue;
				}
				let epoch = self.shared.generation();
				record.epoch = Some(epoch);
				let start = In::BlockStart {
					pane,
					epoch,
					launch: record.launch.clone(),
					cols: record.cols,
					rows: record.rows,
				};
				let Some((entry, ty)) = self.catalog.block(&record.launch.kind) else {
					gone.push((pane, record.launch.kind.clone()));
					continue;
				};
				let direct = entry.block_ui(ty).is_some();
				if direct != record.direct {
					record.direct = direct;
					record.checkpoint = None;
					if direct {
						let mut bytes = Vec::new();
						crate::block::close(&mut bytes, None, false);
						outs.push(Out::PaneBytes { pane, bytes });
					} else {
						self.shared.outbox.lock().retain(|out| {
							!matches!(out, Out::UiFrame { pane: p, .. } | Out::UiReplica { pane: p, .. } if *p == pane)
						});
					}
				}
				if !router.send(&record.plugin, start) {
					gone.push((pane, record.launch.kind.clone()));
				}
			}
		}
		for (pane, kind) in gone {
			let mut bytes = Vec::new();
			let error = tr!("host.no_block", kind = kind.as_str());
			crate::block::close(&mut bytes, Some(&error), false);
			outs.push(Out::PaneBytes { pane, bytes });
			outs.push(Out::PaneExit { pane, status: 1 });
			router.block_exited(pane, 1);
		}
		self.shared.push(outs);
	}

	/// The catalog as JSON (`Welcome.plugins`), with the hooks each plugin
	/// has paused now.
	#[must_use]
	pub fn catalog_json(&self) -> String {
		let paused = self.shared.paused.lock();
		if paused.values().all(Vec::is_empty) {
			return self.json.clone();
		}
		let mut catalog = self.catalog.clone();
		for entry in &mut catalog.plugins {
			if let Some(hooks) = paused.get(&entry.id) {
				entry.paused.clone_from(hooks);
			}
		}
		catalog.to_json()
	}

	/// The lens claims, shared with every pane's lenses and updated in place
	/// by [`Runtime::reload`].
	#[must_use]
	pub fn rules(&self) -> Rules {
		self.rules.clone()
	}

	/// Routes new lens captures from existing panes to this runtime.
	pub fn bind_lenses(&self, lenses: &HostLenses) {
		lenses.set(self.rules.clone(), self.shared.router.clone());
	}

	/// The lenses of pane `pane`: plugin claims run on the plugins' workers,
	/// the rest go to `builtin`, Tern's built-in lenses.
	#[must_use]
	pub fn lenses_for(&self, pane: u64, builtin: Registry) -> Arc<dyn stencil_term::Lenses> {
		Lenses::host(pane, self.lenses.clone(), builtin)
	}

	/// Starts plugin or native canvas block `launch.kind` in pane `pane`; output
	/// arrives as [`Out::PaneBytes`] and [`Out::SurfaceFrame`] in order for
	/// the pane's `Inbox`. The returned link is the pane's `Terminal::remote`
	/// link.
	///
	/// # Errors
	/// `no block type KIND on this host` when no Ready plugin defines it,
	/// or invalid saved state for a native canvas.
	pub fn start_block(
		&self,
		pane: u64,
		launch: &BlockLaunch,
		cols: u16,
		rows: u16,
	) -> Result<Box<dyn stencil_term::Link>, String> {
		if launch.kind == crate::catalog::CANVAS {
			return crate::block::canvas::CanvasLink::new(
				pane,
				launch.state.as_deref(),
				self.shared.clone(),
			)
			.map(|link| Box::new(link) as Box<dyn stencil_term::Link>);
		}
		let missing = || tr!("host.no_block", kind = launch.kind.as_str());
		let (entry, ty) = self.catalog.block(&launch.kind).ok_or_else(missing)?;
		let plugin = entry.id.clone();
		let router = &self.shared.router;
		let exit = ExitCell::default();
		let epoch = self.shared.generation();
		router.0.blocks.lock().insert(pane, BlockRecord {
			epoch: Some(epoch),
			plugin: plugin.clone(),
			launch: launch.clone(),
			direct: entry.block_ui(ty).is_some(),
			checkpoint: None,
			receipts: Default::default(),
			cols,
			rows,
			exit: Arc::clone(&exit),
		});
		let start = In::BlockStart { pane, epoch, launch: launch.clone(), cols, rows };
		if !router.send(&plugin, start) {
			router.forget_block(pane);
			return Err(missing());
		}
		Ok(Box::new(LuaLink::new(pane, plugin, router.clone(), exit)))
	}

	/// The complete UI state for a reconnect; never depends on retained terminal
	/// bytes.
	pub fn ui_checkpoint(&self, pane: u64) -> Option<crate::replica::Frame> {
		self
			.shared
			.router
			.0
			.blocks
			.lock()
			.get(&pane)?
			.checkpoint
			.clone()
	}

	/// A browser requests its own VM's initial image or a retransmission.
	pub fn ui_subscribe(&self, pane: u64, conn: u64) {
		let plugin = self
			.shared
			.router
			.0
			.blocks
			.lock()
			.get(&pane)
			.map(|b| b.plugin.clone());
		if let Some(plugin) = plugin {
			self
				.shared
				.router
				.send(&plugin, In::UiSubscribe { pane, conn });
		}
	}

	/// Stop every restricted VM owned by the departing connection.
	pub fn ui_disconnect(&self, conn: u64) {
		for w in &self.workers {
			let _ = w.tx.send(Msg::In(In::UiDisconnect(conn)));
		}
	}

	/// The catalog: what each plugin's UI entries declare, for authorizing a
	/// window's request on their behalf.
	#[must_use]
	pub const fn catalog(&self) -> &Catalog {
		&self.catalog
	}

	/// Install the owner's capability broker for browser VMs; running ones
	/// lease anew.
	pub fn set_broker(&self, broker: Broker) {
		*self.shared.broker.write() = Some(broker);
		self.regrant();
	}

	/// The user's approvals changed (host settings `plugin_grants`): browser
	/// VMs lease anew, so a withdrawn name is gone at once.
	pub fn set_approvals(&self, approvals: crate::replica::cap::Approvals) {
		if *self.shared.approvals.read() == approvals {
			return;
		}
		*self.shared.approvals.write() = approvals;
		self.regrant();
	}

	fn regrant(&self) {
		for w in &self.workers {
			let _ = w.tx.send(Msg::In(In::UiRegrant));
		}
	}

	/// Sends one keyed UI input to the service that actually owns the pane.
	pub fn ui_event(&self, pane: u64, input: crate::replica::UiInput, origin: Option<Origin>) {
		self.shared.router.ui_event(pane, input, origin);
	}

	/// A cloneable route for sending pane UI events outside the host borrow.
	pub fn ui_router(&self) -> Router {
		self.shared.router.clone()
	}

	/// Names `origin` as the window whose input the owner writes to block
	/// panes until the next call (`None`: none known): handlers of that
	/// input see it as `ev.window`, and their `cx:open` acts in it.
	pub fn set_origin(&self, origin: Option<Origin>) {
		*self.shared.router.0.origin.lock() = origin;
	}

	/// A user event `event` (JSON) from lens block `block` of `pane`, sent by
	/// window `origin` when known; `seed` re-runs the lens when its worker has
	/// no state for the block.
	pub fn lens_event(
		&self,
		pane: u64,
		block: u32,
		event: String,
		seed: Option<LensSeed>,
		origin: Option<Origin>,
	) {
		let router = &self.shared.router;
		let claimed = seed.as_ref().and_then(|s| {
			let run = Invocation { line: &s.line, typed: &s.typed, cwd: None };
			let claim = self.catalog.claim(&Command::parse(&run)?)?;
			claim.split_once('.').map(|(plugin, _)| plugin.to_owned())
		});
		let Some(plugin) = claimed.or_else(|| router.lens_owner(pane, block)) else {
			tracing::debug!(pane, block, "lens event for a block no plugin claims");
			return;
		};
		router.send(&plugin, In::LensEvent { pane, block, event, rehydrate: seed, origin });
	}

	/// Hands `action`, a click on a button of plugin `plugin`'s widget card
	/// in window `origin` when known, to that plugin's `widget_action`
	/// hooks.
	pub fn widget_action(&self, plugin: &str, action: WidgetAction, origin: Option<Origin>) {
		if !self
			.shared
			.router
			.send(plugin, In::WidgetAction { action, origin })
		{
			tracing::debug!(plugin, "widget action for a plugin that isn't running");
		}
	}

	/// Hands `data` (JSON), a message from plugin `plugin`'s window half in
	/// window `origin` (`None`: this process's own), to the plugin's
	/// `message` hooks, which answer [`Out::Answer`] with `ticket`. False
	/// when the plugin isn't running here: nothing will answer.
	pub fn message(&self, plugin: &str, ticket: u64, data: String, origin: Option<Origin>) -> bool {
		self
			.shared
			.router
			.send(plugin, In::Message { ticket, data, origin })
	}

	/// Runs the `tern.on` hooks of every plugin on `event`.
	pub fn hook(&self, event: HostEvent) {
		for worker in &self.workers {
			let _ = worker.tx.send(Msg::In(In::Hook(event.clone())));
		}
	}

	/// Runs each plugin's `spawn` filter on `spec`, in id order, waiting at
	/// most 50 ms for each; a filter that takes longer is left out.
	pub fn filter_spawn(&self, spec: &mut SpawnSpec) {
		self.filter(Filter::Spawn, spec, |spec, reply| In::Spawn { spec, reply });
	}

	/// Runs each plugin's `reopen` filter on `reopening`, in id order,
	/// waiting at most 50 ms for each; a filter that takes longer is left
	/// out.
	pub fn filter_reopen(&self, reopening: &mut Reopening) {
		self.filter(Filter::Reopen, reopening, |reopening, reply| In::Reopen { reopening, reply });
	}

	/// Whether any plugin has a `reopen` filter.
	pub fn filters_reopen(&self) -> bool {
		self.workers.iter().any(|w| w.filters.has(Filter::Reopen))
	}

	/// Hands `value` to each plugin's `filter`, in id order, through the
	/// `request` it makes, each seeing the result before it; an answer
	/// later than [`FILTER_WAIT`] is left out.
	fn filter<T: Clone>(&self, filter: Filter, value: &mut T, request: fn(T, Sender<T>) -> In) {
		for worker in self.workers.iter().filter(|w| w.filters.has(filter)) {
			let (reply, answer) = flume::bounded(1);
			if worker
				.tx
				.send(Msg::In(request(value.clone(), reply)))
				.is_err()
			{
				continue;
			}
			match answer.recv_timeout(FILTER_WAIT) {
				Ok(filtered) => *value = filtered,
				Err(RecvTimeoutError::Timeout) => {
					tracing::warn!(
						plugin = worker.id,
						"plugin {} filter took over 50 ms; skipped",
						filter.name()
					);
				},
				Err(RecvTimeoutError::Disconnected) => {},
			}
		}
	}

	/// Sets what `tern.pane.list()` returns.
	pub fn set_panes(&self, panes: Vec<PaneInfo>) {
		*self.shared.panes.write() = panes;
	}

	/// Whether the plugins directory changed since the last call: the owner
	/// re-reads its settings and calls [`Runtime::reload`].
	pub fn stale(&self) -> bool {
		self.watcher.as_ref().is_some_and(Watcher::dirty)
	}

	/// The widgets the host halves offer the widget bar now, by plugin id
	/// then registration order, each with its last render.
	#[must_use]
	pub fn widgets(&self) -> Vec<HostWidget> {
		self
			.shared
			.widgets
			.lock()
			.values()
			.flat_map(|(_, widgets)| widgets.iter().cloned())
			.collect()
	}

	/// The outputs workers queued.
	pub fn drain(&self) -> Vec<Out> {
		std::mem::take(&mut *self.shared.outbox.lock())
	}

	/// Whether outputs wait for [`Runtime::drain`].
	#[must_use]
	pub fn has_outs(&self) -> bool {
		!self.shared.outbox.lock().is_empty()
	}

	/// Whether every worker handled what it was sent so far and nothing
	/// waits for [`Runtime::drain`]: what the plugins do next waits for
	/// their timers or for the world (a process, a request, more input). A
	/// worker that takes over [`QUIET_WAIT`] to answer is busy.
	#[must_use]
	pub fn quiet(&self) -> bool {
		for worker in &self.workers {
			let (ack, answer) = flume::bounded(1);
			if worker.tx.send(Msg::Sync(ack)).is_err() {
				continue;
			}
			if answer.recv_timeout(QUIET_WAIT).is_err() {
				return false;
			}
		}
		!self.has_outs()
	}

	/// Stops every worker (blocks end without output).
	pub fn stop(&mut self) {
		self.shared.router.retire_ui(None);
		self.shared.router.0.workers.write().clear();
		for worker in self.workers.iter_mut().chain(self.retired.iter_mut()) {
			let _ = worker.tx.send(Msg::Stop);
		}
		for mut worker in self.workers.drain(..).chain(self.retired.drain(..)) {
			worker.stop();
		}
		self.watcher = None;
	}

	/// The plugins' `tern.process.run` children for the image a daemon
	/// `exec`s ([`Runtime::adopt`]), after [`Runtime::stop`]: each running
	/// one, which this runtime no longer watches or reaps, and the ends no
	/// worker heard.
	#[cfg(unix)]
	#[must_use]
	pub fn hand_over(&self) -> Vec<Handed> {
		let mut handed = Vec::new();
		for (plugin, children) in &self.children {
			let (running, ended) = children.hand_over();
			let hand = |child| Handed { plugin: plugin.clone(), child };
			handed.extend(running.into_iter().map(HandedChild::Running).map(hand));
			handed.extend(ended.into_iter().map(HandedChild::Ended).map(hand));
		}
		handed
	}

	/// Takes over the children an earlier image handed over
	/// ([`Runtime::hand_over`]): running ones are watched on, reaped and
	/// killed at their `timeout_ms`; each end reaches its plugin's
	/// `process_exit` handlers.
	#[cfg(unix)]
	pub fn adopt(&mut self, handed: Vec<Handed>) {
		for Handed { plugin, child } in handed {
			let children = self.children.entry(plugin).or_default();
			match child {
				HandedChild::Running(running) => children.adopt(running),
				HandedChild::Ended(exit) => children.orphan(exit),
			}
		}
	}
}

impl Drop for Runtime {
	fn drop(&mut self) {
		self.stop();
	}
}

#[cfg(test)]
mod tests;

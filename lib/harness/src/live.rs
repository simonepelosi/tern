//! The live control channel: the control protocol ([`crate::control`])
//! driving real windows (`<app> --control EP`), through each window's
//! control channel ([`stencil_window::set_channels`]).
//!
//! One process-wide hub (on the UI thread) queues requests from the
//! endpoint's client threads and routes each to a window by its first word
//! ([`Commands::owner`]): scenario input and inspection commands to the
//! `target` window (`main` until `target <name>` switches), world commands,
//! the extensions' commands and `state` to the main window. A window runs
//! its requests when it pumps its channel ([`ChannelHooks::pump`]); commands
//! that take time (`wait`, typing delays, settles) reply when it has passed,
//! without blocking the UI thread, and later requests queue behind them. The
//! hub runs without an endpoint too: control sources a document adds as it
//! attaches ([`control::add_source`]: e.g. `<app> ctl` in one of its panes)
//! hand their lines to that window, which takes them when their sender wakes
//! it and runs them on itself, whatever `target` names, before the
//! endpoint's next.
//!
//! Input commands synthesize the platform events AppKit would deliver and
//! feed them through the window's `App::event`, the path real `NSEvent`s take,
//! with the same coordinates (view points = CSS px); the OS cursor and
//! keyboard are never touched, and an injected pointer's cursor shape is not
//! pushed to the OS. Gestures (`pinch`, `rotate`, `swipe`, `force-click`,
//! `touch move`) play their events one display frame apart, replying after
//! the last. `size W H` resizes the window's content (then settles
//! 300 ms like the harness), `shot <name>` renders the window's current
//! frame at its pixel size to `<out>/<name>.png` plus its layout dump, replying
//! once the GPU drew it, which the window does not wait for.
//! `menu <id>` delivers the `Event::Menu` choosing the item would (closing
//! the open context menu first when the item is in it; the platform's
//! `MenuClosed` follows), `menu-close` closes the context menu. `a11y ACTION
//! SELECTOR` delivers the `Event::AccessibilityAction` a screen reader's
//! request would; `a11y` alone snapshots the window's accessibility tree
//! without touching the updates it sends the platform. `drop` delivers the
//! `DragEnter`, `DragOver` and (when accepted) `Drop` a system drag from
//! another app would, or `DragLeave` when the document rejects it. A drag
//! out requested by injected input is not handed to the system (it can only
//! drag from a real press); `drag-end` delivers its `DragEnded`.
//! `stencil_window::system`'s words (`dialog`, `notification-click`, `system`,
//! …) and `stencil-spelling`'s `spelling` are their extensions' own.
//! `css NAME PATH` restyles the window from a file on
//! disk (replacing the sheet named `NAME`) and `css reload` from every
//! sheet's edited file, bringing it up to date at once, so styles can be
//! iterated on without a rebuild. An extension's words (`devtools
//! [open|close]`, `stencil-webview`'s `webcall`) run on the main window,
//! whichever window is targeted
//! ([`Extension::command`](stencil_window::Extension::command)), replying
//! at once or, when the extension says so, once its reply is ready (or after
//! the channel's timeout;
//! [`Extension::reply`](stencil_window::Extension::reply)).
//!
//! `quit` ends the app, whichever window runs it: its reply goes out first,
//! the endpoint's socket file goes at once, then the platform quits (every
//! window closes and the process exits). It is woken for rather than timed
//! by a frame, since frames stop while a window is out of sight; and a
//! teardown that has not ended the process [`EXIT_GRACE`] later is logged
//! and cut short, so `quit` never leaves a windowless process behind.

use std::{
	any::Any,
	cell::RefCell,
	collections::VecDeque,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use serde_json::{Value, json};
use stencil_platform::{
	self as platform, EditCommand, Event, Host, Pointer, PointerButton, Proxy, Size, Vec2,
};
use stencil_thread::{Builder, Later, Qos, Wake};
use stencil_trace::profile::Stopping;
use stencil_ui::gfx;
use stencil_window::{
	Channel, ChannelHooks, ChannelWindow, MAIN,
	grammar::{Grammar as _, Token, tokenize},
	no_menus_json, set_channels,
};

use crate::{
	Awaiting, Harness, Settle,
	capture::{Capture, Caret},
	commands::{Commands, Owner},
	control::{self, Control, Endpoint, Listener, PerfCmd, Request, TraceCmd},
	dump,
	scenario::{self, ClickButton, ClickTarget, Op, World as _},
	session::{FRAME_MS, MOVE_STEPS, RESIZE_MS, TYPE_DELAY_MS, write_shot},
	synth::{self, Script},
};

/// How long the platform's quit may take to end the process after `quit`
/// before it is cut short ([`watch_exit`]).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
/// Time the log writer gets for the stall's error line before the kill.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const LOG_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);
/// How often a pending wait is re-checked (s).
const POLL_S: f64 = 0.05;

/// The process's control hub.
struct Hub {
	/// App name (layout dump `page`).
	page:     &'static str,
	/// Requests from client threads.
	rx:       flume::Receiver<Request>,
	/// Requests not yet run, in arrival order.
	queue:    VecDeque<Request>,
	/// Registered windows in attach order: name, [`Registration`] number,
	/// local wake or forwarding destination.
	windows:  Vec<(&'static str, u64, Destination)>,
	/// One forwarded request holds the endpoint queue until the child replies.
	remote:   Option<Forwarded>,
	/// The last [`Registration`] number given.
	issued:   u64,
	/// Where client threads' wakes go (the main window, once it registers).
	main:     Later,
	/// The window scenario input goes to.
	target:   String,
	/// The window whose request is waiting on time; later ones queue.
	held:     Option<&'static str>,
	/// Where `shot` writes.
	out:      PathBuf,
	/// The app's command sets: which window a line goes to.
	commands: Commands,
	/// The endpoint served, until `quit` removes its socket file.
	endpoint: Option<Endpoint>,
}

/// Where the next control request for a registered window is executed.
enum Destination {
	Local(Proxy),
	Remote(flume::Sender<Request>),
}

/// A control reply returning over an extension's private transport.
struct Forwarded {
	id:     u64,
	client: flume::Sender<String>,
	answer: flume::Receiver<String>,
}

impl Forwarded {
	/// Delivers the answer; a closed transport is a command failure, never
	/// a stalled client. `closed` also cancels a still-pending answer.
	fn finish(&self, closed: bool) -> bool {
		let text = match self.answer.try_recv() {
			Ok(text) => text,
			Err(flume::TryRecvError::Empty) if !closed => return false,
			Err(_) => control::reply(Err("target window disconnected".to_owned())),
		};
		let _ = self.client.send(text);
		true
	}
}

/// The shot directory passed to a standalone document of a live session.
pub const REMOTE_OUT: &str = "STENCIL_CONTROL_SHOT_DIR";

/// A standalone document's place among the live `target` windows. Hold it
/// on the UI thread; dropping it unregisters the target and answers any
/// client still waiting on it.
#[must_use]
pub struct RemoteTarget {
	_registration: Registration,
	out:           PathBuf,
	_ui_thread:    std::marker::PhantomData<std::rc::Rc<()>>,
}

impl RemoteTarget {
	/// Where the parent writes its live shots; pass to the child as
	/// [`REMOTE_OUT`], so a shot of either document goes to the same folder.
	pub fn out(&self) -> &Path {
		&self.out
	}
}

/// Registers an extension child with the live control hub, if installed.
///
/// `requests` must accept a request without waiting (e.g. unbounded).
/// Forward its `line` to the child and return the child's JSON reply on its
/// `reply` sender, then wake the inspected window. At most one forwarded
/// command is outstanding across the whole endpoint.
pub fn remote_target(name: &'static str, requests: flume::Sender<Request>) -> Option<RemoteTarget> {
	HUB.with_borrow_mut(|hub| {
		let hub = hub.as_mut()?;
		let registration = hub.register(name, Destination::Remote(requests));
		Some(RemoteTarget {
			_registration: registration,
			out:           hub.out.clone(),
			_ui_thread:    std::marker::PhantomData,
		})
	})
}

/// Installs only the child document's live control channel when the parent
/// runs the harness. No listener or world commands: the parent routes
/// commands to the child through an [`add_source`] queue.
pub fn install_remote_source(page: &'static str) {
	if let Some(out) = std::env::var_os(REMOTE_OUT) {
		install_hub(page, Commands::runtime(), None, PathBuf::from(out));
		set_channels(|_| Channel { state: Box::new(Live::default()), hooks: &HOOKS });
	}
}

thread_local! {
	/// The control hub of a process running windows ([`install`]).
	static HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
	/// The control sources documents added ([`control::add_source`]) that
	/// no window took yet ([`adopt`]).
	static SOURCES: RefCell<Vec<(&'static str, flume::Receiver<Request>)>> =
		const { RefCell::new(Vec::new()) };
}

/// Hands `requests` to the window attaching now ([`control::add_source`]).
pub fn add_source(name: &'static str, requests: flume::Receiver<Request>) {
	SOURCES.with_borrow_mut(|sources| sources.push((name, requests)));
}

/// Starts the hub of this process's windows for app `A` (call before the
/// platform runs), serving `listener` when there is one and routing by
/// `A`'s command sets ([`Commands::of`]); shots go to `out`. Every window
/// opened from now on gets its control channel: the app's own windows run
/// `A`'s world commands too.
pub fn install<A: Harness>(listener: Option<Listener>, out: PathBuf) {
	install_hub(A::NAME, Commands::of::<A>(), listener, out);
	set_channels(channel::<A>);
}

fn install_hub(page: &'static str, commands: Commands, listener: Option<Listener>, out: PathBuf) {
	let main = Later::default();
	let endpoint = listener.as_ref().map(|listener| listener.endpoint.clone());
	// No listener: a channel whose sender is gone, so never a request.
	let rx = listener
		.map_or_else(|| flume::bounded(0).1, |listener| listener.spawn(Wake::Later(main.clone())));
	let hub = Hub {
		page,
		rx,
		queue: VecDeque::new(),
		windows: Vec::new(),
		remote: None,
		issued: 0,
		main,
		target: MAIN.to_owned(),
		held: None,
		out,
		commands,
		endpoint,
	};
	HUB.with_borrow_mut(|h| *h = Some(hub));
}

/// What a window calls on its channel.
static HOOKS: ChannelHooks = ChannelHooks { attach, adopt, woke, pump, run: run_for_extension };

/// The control channel of a window of app `A`: one of the app's own
/// (`app`: its command sets, world commands and timeout) or another (the
/// runtime's commands alone).
fn channel<A: Harness>(app: bool) -> Channel {
	let live = if app {
		Live {
			world: Some(run_world::<A>),
			commands: Commands::of::<A>(),
			timeout: A::TIMEOUT.as_secs_f64(),
			..Live::default()
		}
	} else {
		Live::default()
	};
	Channel { state: Box::new(live), hooks: &HOOKS }
}

/// A window's place among the windows requests reach, held by the window's
/// channel ([`register`]); dropping it (the window closed) forgets the
/// window.
#[must_use]
struct Registration(u64);

impl Drop for Registration {
	/// Requests for the window's name go to the earliest other window of
	/// that name still open, else fail; the `target` falls back to the main
	/// window when none is left, and requests left waiting for it are
	/// answered.
	fn drop(&mut self) {
		let wake = HUB
			.try_with(|hub| {
				let mut hub = hub.try_borrow_mut().ok()?;
				let hub = hub.as_mut()?;
				let at = hub.windows.iter().position(|(_, n, _)| *n == self.0)?;
				let (name, ..) = hub.windows.remove(at);
				if hub
					.remote
					.as_ref()
					.is_some_and(|request| request.id == self.0)
					&& let Some(request) = hub.remote.take()
				{
					request.finish(true);
				}
				if hub.target == name && !hub.windows.iter().any(|(n, ..)| *n == name) {
					MAIN.clone_into(&mut hub.target);
				}
				(!hub.queue.is_empty()).then(|| Wake::Later(hub.main.clone()))
			})
			.ok()
			.flatten();
		if let Some(main) = wake {
			main.wake();
		}
	}
}

/// Registers the window `name` (at attach): requests for `name` reach it
/// while it holds the registration (the earliest open window of a shared
/// name), `None` without a hub.
fn register(name: &'static str, proxy: Proxy) -> Option<Registration> {
	HUB.with_borrow_mut(|hub| {
		let hub = hub.as_mut()?;
		if name == MAIN {
			let proxy = proxy.clone();
			hub.main.set(Wake::new(move || proxy.wake()));
		}
		Some(hub.register(name, Destination::Local(proxy)))
	})
}

impl Hub {
	fn register(&mut self, name: &'static str, destination: Destination) -> Registration {
		self.issued += 1;
		self.windows.push((name, self.issued, destination));
		Registration(self.issued)
	}
}

/// Which window runs `line`, by the set its first word belongs to: `None`
/// for the hub itself (`target`).
fn route(commands: &Commands, line: &str, target: &str) -> Option<String> {
	let head = line.split_whitespace().next().unwrap_or("");
	match commands.owner(head) {
		Some(Owner::Control) if matches!(head, "state" | "quit") => Some(MAIN.to_owned()),
		Some(Owner::Scenario) if head == "target" => None,
		Some(Owner::Control | Owner::Scenario) => Some(target.to_owned()),
		// The app's and its extensions' words (the devtools inspect the main
		// window) run on the main window, whichever one is targeted.
		Some(Owner::Extension(_) | Owner::World) | None => Some(MAIN.to_owned()),
	}
}

/// The next request for window `me`, if it is at the front of the queue and
/// no other window holds it; wakes the window it is for otherwise. Runs
/// `target` commands itself.
fn next(me: &'static str) -> Option<Request> {
	HUB.with_borrow_mut(|hub| {
		let hub = hub.as_mut()?;
		loop {
			while let Ok(request) = hub.rx.try_recv() {
				hub.queue.push_back(request);
			}
			if let Some(pending) = &hub.remote {
				if !pending.finish(false) {
					return None;
				}
				hub.remote = None;
			}
			if hub.held.is_some_and(|h| h != me) {
				return None;
			}
			let front = hub.queue.front()?;
			let Some(window) = route(&hub.commands, &front.line, &hub.target) else {
				let request = hub.queue.pop_front()?;
				let result = match scenario::parse_op(&request.line) {
					Ok(Some(Op::Target(name))) if hub.windows.iter().any(|(n, ..)| *n == name) => {
						hub.target = name;
						Ok(None)
					},
					Ok(Some(Op::Target(name))) => Err(stencil_i18n::tr!(
						"control.window_not_found",
						name = name,
						windows = names(hub),
					)),
					_ => Ok(None),
				};
				let _ = request.reply.send(control::reply(result));
				continue;
			};
			// `quit` ends the app from any window: the main one, else the
			// earliest still open.
			let window = match hub.windows.first() {
				Some((first, ..))
					if window == MAIN
						&& front.line.split_whitespace().next() == Some("quit")
						&& !hub.windows.iter().any(|(n, ..)| *n == MAIN) =>
				{
					(*first).to_owned()
				},
				_ => window,
			};
			if window == me {
				return hub.queue.pop_front();
			}
			if let Some((_, id, destination)) = hub.windows.iter().find(|(n, ..)| *n == window) {
				match destination {
					Destination::Local(proxy) => proxy.wake(),
					Destination::Remote(send) => {
						let Request { line, reply: client } = hub.queue.pop_front()?;
						let (reply, answer) = flume::bounded(1);
						if let Err(error) = send.try_send(Request { line, reply }) {
							let _ = client.send(control::reply(Err(error.to_string())));
							continue;
						}
						hub.remote = Some(Forwarded { id: *id, client, answer });
					},
				}
				return None;
			}
			let request = hub.queue.pop_front()?;
			let error =
				stencil_i18n::tr!("control.window_not_found", name = window, windows = names(hub),);
			let _ = request.reply.send(control::reply(Err(error)));
		}
	})
}

/// The registered windows' names, comma-separated.
fn names(hub: &Hub) -> String {
	hub.windows
		.iter()
		.map(|(n, ..)| *n)
		.collect::<Vec<_>>()
		.join(", ")
}

/// Holds the queue for window `me` (`Some`) or releases it (`None`).
fn hold(me: Option<&'static str>) {
	HUB.with_borrow_mut(|hub| {
		if let Some(hub) = hub {
			hub.held = me;
		}
	});
}

/// Where `shot` writes, and the app name for its layout dump.
fn shot_target() -> Option<(PathBuf, &'static str)> {
	HUB.with_borrow(|hub| hub.as_ref().map(|h| (h.out.clone(), h.page)))
}

/// A condition on the app (a world command's [`Settle`]), over its value.
type Cond = Box<dyn Fn(&dyn Any) -> bool>;

/// A world command's [`Settle`] over the app's value.
enum Settled {
	/// [`Settle::After`].
	After(f64),
	/// [`Settle::Until`] and [`Settle::Await`] (a window's clock is real).
	Until(Cond, f64),
	/// [`Settle::Retry`].
	Retry(Cond),
}

/// Reads and runs a line of the app's world commands on its value; its
/// settle and what it answers ([`crate::scenario::World::answer`]).
type WorldFn = fn(&mut dyn Any, &[Token]) -> Result<(Settled, Option<Value>), String>;

/// `done` over the value of app `A`.
fn erase<A: 'static>(done: fn(&A) -> bool) -> Cond {
	Box::new(move |app| app.downcast_ref::<A>().is_some_and(done))
}

/// Reads `line` as a world command of `A` and runs it on `app`.
fn run_world<A: Harness>(
	app: &mut dyn Any,
	line: &[Token],
) -> Result<(Settled, Option<Value>), String> {
	let app = app
		.downcast_mut::<A>()
		.ok_or_else(|| stencil_i18n::tr!("control.world_main_only").into_owned())?;
	let (settle, answer) = match A::World::from_tokens(line) {
		Some(Ok(world)) => {
			let settle = world.run(app).map_err(|e| e.to_string())?;
			(settle, world.answer(app))
		},
		Some(Err(message)) => return Err(message),
		None => {
			let head = line.first().map_or("", |t| t.text.as_str());
			return Err(stencil_i18n::tr!("control.unknown_command", command = format!("{head:?}")));
		},
	};
	let settled = match settle {
		Settle::After(ms) => Settled::After(ms),
		Settle::Until { done, then } => Settled::Until(erase(done), then),
		Settle::Await { on, then } => Settled::Until(
			Box::new(move |app| {
				app.downcast_ref::<A>()
					.is_some_and(|app| on(app) == Awaiting::Nothing)
			}),
			then,
		),
		Settle::Retry(ready) => Settled::Retry(erase(ready)),
	};
	Ok((settled, answer))
}

/// What a request is waiting for before its reply goes out.
enum Wait {
	/// Host time (s).
	Until(f64),
	/// A condition on the app, then `then` ms.
	Done(Cond, f64),
	/// A condition on the app, then the request runs again.
	Retry(Cond, String),
	/// The renderer's courier thread being done with its frame ([`landing`]),
	/// then the request runs.
	Landed(String),
	/// The reply the extension whose command set is named so leaves for
	/// later ([`Extension::reply`](stencil_window::Extension::reply)).
	Reply(&'static str),
	/// A stopped profile's writer finishing its file (`trace stop`): the
	/// reply is the finished file ([`control::stopped_json`]).
	Trace(Stopping),
	/// A shot the GPU still draws (`shot`, `compare`).
	Shot(Box<Shooting>),
	/// A gesture's remaining events, the first due at host time `at` (s).
	Play {
		/// The events and the frames each waits after the previous one.
		script: VecDeque<(u32, Event)>,
		/// When the first is due (s).
		at:     f64,
	},
}

/// A request whose reply waits.
struct Busy {
	/// The client's reply channel.
	reply:    flume::Sender<String>,
	/// The reply.
	result:   Result<Option<Value>, String>,
	/// What it waits for.
	wait:     Wait,
	/// Host time (s) after which a condition wait fails.
	deadline: f64,
}

/// A window's control-channel state ([`Channel::state`]).
struct Live {
	/// Runs world commands (the app's windows only).
	world:        Option<WorldFn>,
	/// The command sets the window runs: the app's on its windows, the
	/// runtime's alone on others.
	commands:     Commands,
	/// The request waiting on time or a condition.
	busy:         Option<Busy>,
	/// Injected pointer position (view points).
	pointer:      Vec2,
	/// The injected primary button is down.
	pressed:      bool,
	/// Injected fingers on the touch screen.
	touches:      synth::Touches,
	/// The modifier keys injected down (`keydown Meta` until `keyup
	/// Meta`): the injected pointer and key events report them, as a
	/// host's do.
	held:         platform::Modifiers,
	/// Where a `quit` this window ran is ([`begin_quit`]).
	quit:         Quit,
	/// The longest a request waits for a condition (s;
	/// [`Harness::TIMEOUT`]).
	timeout:      f64,
	/// The control sources the document added as it attached
	/// ([`control::add_source`]).
	sources:      Vec<(&'static str, flume::Receiver<Request>)>,
	/// Lines its control sources brought, not run yet.
	own:          VecDeque<Request>,
	/// The window among those requests reach, until it closes (drops this).
	registration: Option<Registration>,
}

impl Default for Live {
	fn default() -> Self {
		Self {
			world:        None,
			commands:     Commands::runtime(),
			busy:         None,
			pointer:      Vec2::splat(0.0),
			pressed:      false,
			touches:      synth::Touches::default(),
			held:         platform::Modifiers::default(),
			quit:         Quit::No,
			timeout:      20.0,
			sources:      Vec::new(),
			own:          VecDeque::new(),
			registration: None,
		}
	}
}

/// The channel state of `window`, which only this hub's hooks reach.
fn live(window: &mut dyn ChannelWindow) -> &mut Live {
	window
		.channel()
		.and_then(|state| state.downcast_mut())
		.expect("the hub's hooks run on the hub's channels")
}

/// Whether `cond` holds for `window`'s app.
fn holds(window: &mut dyn ChannelWindow, cond: &Cond) -> bool {
	cond(window.pane().lent().any())
}

/// Whether running `line` changes what the renderer's frames use, which waits
/// for the frame its courier thread still has. A shot waits by itself
/// ([`Shooting::advance`]).
fn settles_frames(line: &str) -> bool {
	matches!(
		Control::parse(line),
		Some(Ok(Control::Perf(PerfCmd::On | PerfCmd::Off | PerfCmd::Reset)))
	)
}

/// Whether `line` would wait on this thread for a frame the courier still
/// submits or presents, which a slow driver can hold for seconds: `wake`
/// then runs once it is done. Never blocks.
fn landing(renderer: &gfx::Renderer, line: &str, wake: impl FnOnce() + Send + 'static) -> bool {
	settles_frames(line) && renderer.when_landed(wake)
}

/// [`landing`] for `window`, which wakes to pump again.
fn window_landing(window: &mut dyn ChannelWindow, host: &Host, line: &str) -> bool {
	let proxy = host.proxy();
	let (_, renderer, _) = window.gpu();
	landing(renderer, line, move || proxy.wake())
}

/// Whether what `wait` runs its request again for has come.
fn runs_again(window: &mut dyn ChannelWindow, host: &Host, wait: &Wait) -> bool {
	match wait {
		Wait::Retry(ready, _) => holds(window, ready),
		Wait::Landed(line) => !window_landing(window, host, line),
		_ => false,
	}
}

/// [`ChannelHooks::attach`]: registers the window with the hub.
fn attach(window: &mut dyn ChannelWindow, host: &mut Host) {
	let registration = register(window.name(), host.proxy());
	live(window).registration = registration;
}

/// [`ChannelHooks::adopt`]: takes the control sources the document added as
/// it attached ([`control::add_source`]).
fn adopt(window: &mut dyn ChannelWindow) {
	live(window)
		.sources
		.extend(SOURCES.with_borrow_mut(std::mem::take));
	// A source handed over before attach could already have received lines
	// (and their wake before the document had a waker).
	woke(window);
}

/// [`ChannelHooks::woke`]: queues the lines the control sources brought
/// (their senders wake the window), forgetting sources whose sender is gone.
fn woke(window: &mut dyn ChannelWindow) {
	let live = live(window);
	let own = &mut live.own;
	live.sources.retain(|(name, requests)| {
		let before = own.len();
		own.extend(requests.try_iter());
		if own.len() > before {
			tracing::debug!(source = name, lines = own.len() - before, "control source lines");
		}
		!requests.is_disconnected()
	});
}

/// [`ChannelHooks::run`]: runs `line` for an extension
/// ([`Driver::run`](stencil_window::Driver::run)) as the control channel
/// would, replying at once: what the command waits for (a gesture's later
/// events, a settle) still runs, holding the channel's queue meanwhile as a
/// client's command would. A shot, whose reply says what it wrote, is taken
/// before this returns.
///
/// # Errors
/// The line does not parse or fails, or it would retarget windows or is
/// the asking extension's own (it is out of place meanwhile: `no
/// extension runs …`); other extensions' words run.
fn run_for_extension(
	window: &mut dyn ChannelWindow,
	host: &mut Host,
	line: &str,
) -> Result<Value, String> {
	let head = line.split_whitespace().next().unwrap_or("");
	if head == "target" {
		return Err(stencil_i18n::tr!("control.not_extension", head = head));
	}
	let (result, wait) = match run(window, host, line) {
		// Its reply is the shot written, which cannot come later.
		(_, Some(Wait::Shot(shot))) => (shot.finish(window), None),
		done => done,
	};
	if let Some(wait) = wait
		&& live(window).busy.is_none()
	{
		// Nobody reads this reply.
		let (unread, _) = flume::unbounded();
		reply(window, host, unread, result.clone(), Some(wait));
	}
	result.map(Option::unwrap_or_default)
}

/// A command's outcome: its result and what the reply waits for.
type Done = (Result<Option<Value>, String>, Option<Wait>);

/// [`ChannelHooks::pump`]: runs the window's queued control requests until
/// one has to wait (it then schedules a frame to check again) or none are
/// left: its control sources' first ([`control::add_source`]), then the
/// endpoint's.
fn pump(window: &mut dyn ChannelWindow, host: &mut Host) {
	if !matches!(live(window).quit, Quit::No) {
		advance_quit(window, host);
		return;
	}
	loop {
		if let Some(busy) = live(window).busy.take() {
			match settle(window, host, busy) {
				Some(busy) => {
					live(window).busy = Some(busy);
					return;
				},
				None => hold(None),
			}
		}
		let name = window.name();
		let Some(request) = live(window).own.pop_front().or_else(|| next(name)) else {
			return;
		};
		let (result, wait) = if window_landing(window, host, &request.line) {
			(Ok(None), Some(Wait::Landed(request.line)))
		} else {
			run(window, host, &request.line)
		};
		if let Err(error) = &result {
			tracing::debug!(%error, "control command failed");
		}
		if matches!(live(window).quit, Quit::Asked) {
			let delivered = request.reply.clone();
			reply(window, host, request.reply, result, wait);
			begin_quit(window, host, Some(delivered));
			return;
		}
		reply(window, host, request.reply, result, wait);
	}
}

/// Where a `quit` a window ran is.
enum Quit {
	/// None was asked.
	No,
	/// Asked; its reply has not gone out yet.
	Asked,
	/// Its reply went out once the flag is set (or the wait for it gave up):
	/// the window quits the app as it next pumps.
	Waiting(Arc<AtomicBool>),
	/// The platform was asked to quit.
	Quitting,
}

/// Moves a `quit` on: one asked without a reply to wait for (an
/// extension ran it) starts, and one whose reply went out quits the app.
fn advance_quit(window: &mut dyn ChannelWindow, host: &mut Host) {
	match std::mem::replace(&mut live(window).quit, Quit::No) {
		Quit::No => {},
		Quit::Asked => begin_quit(window, host, None),
		Quit::Waiting(sent) if sent.load(Ordering::Acquire) => {
			live(window).quit = Quit::Quitting;
			host.quit();
		},
		state => live(window).quit = state,
	}
}

/// Starts ending the app for a `quit` whose reply goes out on `delivered`
/// (`None`: nobody reads it). The endpoint's socket file goes now, so no
/// new client reaches a process on its way out. A thread waits for the
/// reply to go out ([`control::await_delivery`]), then wakes the window,
/// which quits the app on that wake ([`advance_quit`]): not on a frame,
/// which a window out of sight (or an App Napped app) may not get for a
/// long while. The same thread then watches the process end
/// ([`watch_exit`]).
fn begin_quit(
	window: &mut dyn ChannelWindow,
	host: &mut Host,
	delivered: Option<flume::Sender<String>>,
) {
	let sent = Arc::new(AtomicBool::new(false));
	live(window).quit = Quit::Waiting(Arc::clone(&sent));
	close_endpoint();
	let proxy = host.proxy();
	let spawned = Builder::new("stencil-control-quit", Qos::User).spawn(move || {
		if let Some(delivered) = delivered {
			control::await_delivery(&delivered, control::QUIT_REPLY_WAIT);
		}
		sent.store(true, Ordering::Release);
		proxy.wake();
		watch_exit();
	});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot wait for the quit reply; quitting now");
		live(window).quit = Quit::Quitting;
		host.quit();
	}
}

/// Removes the endpoint's socket file (TCP: nothing), once.
fn close_endpoint() {
	let endpoint = HUB.with_borrow_mut(|hub| hub.as_mut()?.endpoint.take());
	if let Some(endpoint) = endpoint
		&& let Err(error) = Listener::remove(&endpoint)
		&& error.kind() != std::io::ErrorKind::NotFound
	{
		tracing::warn!(%endpoint, %error, "cannot remove the control endpoint");
	}
}

/// Ends the process when the platform's quit has not [`EXIT_GRACE`] after
/// `quit` (a teardown step stuck, e.g. on a loaded machine): logs it, then
/// kills the process, as nothing else would end it.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn watch_exit() {
	std::thread::sleep(EXIT_GRACE);
	tracing::error!(
		grace_s = EXIT_GRACE.as_secs(),
		"the app did not end after `quit` over the control channel; killing it"
	);
	// An error wakes the log's writer: give it the time to write the line.
	std::thread::sleep(LOG_DRAIN);
	let _ = stencil_os::process::signal(std::process::id(), stencil_os::process::Signal::Kill);
}

/// Phone apps do not quit ([`Control::Quit`] refuses), so nothing to watch.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const fn watch_exit() {}

/// Sends a reply now, or parks it until `wait` is over.
fn reply(
	window: &mut dyn ChannelWindow,
	host: &Host,
	reply: flume::Sender<String>,
	result: Result<Option<Value>, String>,
	wait: Option<Wait>,
) {
	match wait {
		None => {
			let _ = reply.send(control::reply(result));
		},
		Some(wait) => {
			hold(Some(window.name()));
			let live = live(window);
			let deadline = host.now() + live.timeout;
			live.busy = Some(Busy { reply, result, wait, deadline });
		},
	}
}

/// Advances a waiting request: `None` once its reply went out.
fn settle(window: &mut dyn ChannelWindow, host: &mut Host, mut busy: Busy) -> Option<Busy> {
	let now = host.now();
	loop {
		match busy.wait {
			Wait::Play { ref mut script, ref mut at } => {
				if now < *at {
					host.request_frame_after(*at - now);
					return Some(busy);
				}
				// This frame's event and those that go with it.
				while let Some((_, event)) = script.pop_front() {
					window.inject(host, event);
					match script.front() {
						Some((0, _)) => {},
						Some((frames, _)) => {
							*at = now + f64::from(*frames) * FRAME_MS / 1000.0;
							break;
						},
						None => break,
					}
				}
				if script.is_empty() {
					let _ = busy.reply.send(control::reply(busy.result));
					return None;
				}
				host.request_frame_after(*at - now);
				return Some(busy);
			},
			Wait::Until(at) if now >= at => {
				let _ = busy.reply.send(control::reply(busy.result));
				return None;
			},
			Wait::Until(at) => {
				host.request_frame_after(at - now);
				return Some(busy);
			},
			Wait::Done(ref done, then) if holds(window, done) => {
				busy.wait = Wait::Until(now + then / 1000.0);
			},
			Wait::Trace(ref stopping) if stopping.done() => {
				if let Wait::Trace(stopping) = std::mem::replace(&mut busy.wait, Wait::Until(now)) {
					busy.result = control::stopped_json(stopping.wait());
				}
			},
			Wait::Shot(mut shot) => {
				if let Some(result) = shot.advance(window, &host.proxy()) {
					let _ = busy.reply.send(control::reply(result));
					return None;
				}
				if now >= busy.deadline {
					shot.give_up(window);
					let error = stencil_i18n::tr!("control.timeout", seconds = live(window).timeout);
					let _ = busy.reply.send(control::reply(Err(error)));
					return None;
				}
				// It wakes the window as the GPU is done.
				host.request_frame_after(busy.deadline - now);
				busy.wait = Wait::Shot(shot);
				return Some(busy);
			},
			Wait::Reply(set) => {
				if let Some(result) = window.reply(host, set) {
					let _ = busy.reply.send(control::reply(result));
					return None;
				}
				if now > busy.deadline {
					let error = stencil_i18n::tr!("control.timeout", seconds = live(window).timeout);
					let _ = busy.reply.send(control::reply(Err(error)));
					return None;
				}
				host.request_frame_after(POLL_S);
				return Some(busy);
			},
			Wait::Retry(_, ref line) | Wait::Landed(ref line)
				if runs_again(window, host, &busy.wait) =>
			{
				let line = line.clone();
				let (result, wait) = run(window, host, &line);
				match wait {
					None => {
						let _ = busy.reply.send(control::reply(result));
						return None;
					},
					Some(wait) => (busy.result, busy.wait) = (result, wait),
				}
			},
			_ if now > busy.deadline => {
				let error = stencil_i18n::tr!("control.timeout", seconds = live(window).timeout);
				let _ = busy.reply.send(control::reply(Err(error)));
				return None;
			},
			_ => {
				host.request_frame_after(POLL_S);
				return Some(busy);
			},
		}
	}
}

/// Runs one request line: the set its first word belongs to reads it
/// ([`Commands::owner`]).
fn run(window: &mut dyn ChannelWindow, host: &mut Host, line: &str) -> Done {
	let _span = tracing::trace_span!("control", head = line.split_whitespace().next()).entered();
	let tokens = match tokenize(line) {
		Ok(tokens) => tokens,
		Err(message) => return (Err(message), None),
	};
	let Some(head) = tokens.first().map(|t| t.text.as_str()) else {
		return (Ok(None), None);
	};
	let owner = live(window).commands.owner(head);
	let world = match owner {
		// Bare `a11y` inspects; with arguments it is the scenario command.
		Some(Owner::Control | Owner::Scenario) => {
			if let Some(control) = Control::parse(line) {
				return match control {
					Ok(control) => inspect(window, host, control),
					Err(message) => (Err(message), None),
				};
			}
			return match scenario::parse_op(line) {
				Ok(Some(op)) => self::op(window, host, &op),
				Ok(None) => (
					Err(stencil_i18n::tr!("control.unknown_command", command = format!("{head:?}"),)),
					None,
				),
				Err(message) => (Err(message), None),
			};
		},
		Some(Owner::Extension(set)) => {
			let result = window.command(host, set, line, &tokens);
			let later = matches!(result, Ok(None)) && window.awaits(set);
			return (result, later.then_some(Wait::Reply(set)));
		},
		Some(Owner::World) => live(window).world,
		None => None,
	};
	let Some(world) = world else {
		return if live(window).world.is_some() {
			(Err(stencil_i18n::tr!("control.unknown_command", command = format!("{head:?}"))), None)
		} else {
			(Err(stencil_i18n::tr!("control.not_window_command", line = format!("{line:?}"))), None)
		};
	};
	match world(window.pane().lent().any(), &tokens) {
		Err(message) => (Err(message), None),
		Ok((settle, answer)) => {
			host.request_frame();
			let now = host.now();
			let wait = match settle {
				Settled::After(ms) if ms <= 0.0 => None,
				Settled::After(ms) => Some(Wait::Until(now + ms / 1000.0)),
				Settled::Until(done, then) => Some(Wait::Done(done, then)),
				Settled::Retry(ready) => Some(Wait::Retry(ready, line.to_owned())),
			};
			(Ok(answer), wait)
		},
	}
}

/// Replies after `ms` of real time.
fn after(host: &Host, ms: f64) -> Option<Wait> {
	(ms > 0.0).then(|| Wait::Until(host.now() + ms / 1000.0))
}

/// Runs an inspection or driver command.
fn inspect(window: &mut dyn ChannelWindow, host: &mut Host, control: Control) -> Done {
	let now = |result| (result, None);
	match control {
		Control::Dump(selector) => {
			let page = shot_target().map_or("app", |(_, page)| page);
			now(
				dump::dump_json(window.pane().inspect_document(), page, "live", selector.as_deref())
					.map(Some),
			)
		},
		Control::Tree(selector) => {
			now(dump::tree_json(window.pane().inspect_document(), selector.as_deref()).map(Some))
		},
		Control::Pick(at) => {
			now(Ok(Some(dump::pick_json(window.pane().inspect_document(), at.x, at.y))))
		},
		Control::State => now(Ok(Some(window.state()))),
		Control::Stats => now(Ok(Some(stats(window)))),
		Control::Layers => now(Ok(Some(control::layers_json(window.pane().doc())))),
		Control::A11y => {
			let title = window.title().to_owned();
			now(Ok(Some(control::a11y_json(window.pane().inspect_document(), Some(&title)))))
		},
		Control::Menus => now(Ok(Some(
			window
				.pane()
				.menus()
				.map_or_else(no_menus_json, |menus| menus.json()),
		))),
		Control::Css(cmd) => {
			let result = control::css_json(window.pane().doc(), &cmd);
			if result.is_ok() {
				window.update();
				host.request_frame();
			}
			now(result.map(Some))
		},
		Control::Perf(PerfCmd::Summary) => now(Ok(Some(window.perf().summary()))),
		Control::Perf(PerfCmd::Mark) => {
			window.perf().mark();
			now(Ok(None))
		},
		Control::Perf(PerfCmd::Since) => now(window.perf().since().map(Some)),
		Control::Perf(cmd) => {
			window.perf().reset();
			let on = cmd != PerfCmd::Off;
			let (gpu, renderer, _) = window.gpu();
			let gpu = renderer.set_gpu_timing(gpu, on);
			now(Ok(Some(json!({ "gpuTiming": gpu }))))
		},
		Control::Resize(size) => {
			host.set_content_size(size);
			now(Ok(None))
		},
		Control::Trace(TraceCmd::Stop) => match control::stop_trace() {
			Ok(stopping) => (Ok(None), Some(Wait::Trace(stopping))),
			Err(error) => now(Err(error)),
		},
		Control::Trace(cmd) => now(control::trace_json(&cmd)),
		Control::Quit if cfg!(not(hosts)) => {
			now(Err(stencil_i18n::tr!("control.phone_quit",).into_owned()))
		},
		Control::Quit => {
			tracing::info!(window = window.name(), "quit requested over the control channel");
			live(window).quit = Quit::Asked;
			now(Ok(None))
		},
	}
}

/// The center of the first element matching `target`'s selector, or its
/// point.
fn aim(window: &mut dyn ChannelWindow, target: &ClickTarget) -> Result<Vec2, String> {
	match target {
		ClickTarget::At(at) => Ok(*at),
		ClickTarget::Selector(selector) => {
			dump::center_of(window.pane().inspect_document(), selector)
		},
	}
}

/// Runs one harness command against the window.
fn op(window: &mut dyn ChannelWindow, host: &mut Host, op: &Op) -> Done {
	let done = |result: Result<Option<Value>, String>| (result, None);
	match op {
		Op::Size { w, h, .. } => {
			host.set_content_size(Size::new(*w, *h));
			(Ok(None), after(host, RESIZE_MS))
		},
		Op::Wait(ms) => (Ok(None), after(host, *ms)),
		Op::EstimateFrameCosts => {
			done(Err(stencil_i18n::tr!("control.estimate_headless",).into_owned()))
		},
		Op::Move { x, y } => {
			let held = live(window).held;
			move_to(window, host, Vec2::new(*x, *y), MOVE_STEPS, held);
			done(Ok(None))
		},
		Op::Down(at) | Op::Up(at) => {
			let held = live(window).held;
			if let Some(at) = at {
				move_to(window, host, *at, 1, held);
			}
			let down = matches!(op, Op::Down(_));
			button(window, host, down, 1, PointerButton::Primary, held);
			done(Ok(None))
		},
		Op::Click { target, clicks, opts } => {
			let at = match aim(window, target) {
				Ok(at) => at,
				Err(message) => return done(Err(message)),
			};
			let mods = synth::with_held(opts.mods, live(window).held);
			move_to(window, host, at, 1, mods);
			let which = match opts.button {
				ClickButton::Left => PointerButton::Primary,
				ClickButton::Right => PointerButton::Secondary,
				ClickButton::Middle => PointerButton::Auxiliary,
			};
			for n in 1..=*clicks {
				button(window, host, true, n, which, mods);
				button(window, host, false, n, which, mods);
			}
			let focused = dump::focused_json(window.pane().doc());
			done(Ok(Some(json!({ "at": at.to_array(), "focused": focused }))))
		},
		Op::Hover(selector) => match dump::center_of(window.pane().inspect_document(), selector) {
			Ok(at) => {
				let held = live(window).held;
				move_to(window, host, at, 1, held);
				done(Ok(Some(json!({ "at": at.to_array() }))))
			},
			Err(message) => done(Err(message)),
		},
		Op::Wheel { dx, dy, opts } => {
			let live = live(window);
			let pos = live.pointer;
			let mods = synth::with_held(opts.mods, live.held);
			let (pressed, pointer) = (live.pressed, Pointer::MOUSE);
			window.inject(host, Event::PointerMove { pos, pressed, pointer, mods });
			window.inject(host, Event::Scroll {
				pos,
				dx: f64::from(*dx),
				dy: f64::from(*dy),
				precise: !opts.lines,
				phase: opts.phase,
				momentum: opts.momentum,
				mods,
			});
			done(Ok(None))
		},
		Op::Pinch { at, scale, steps } => {
			let pos = move_to_point(window, host, *at);
			(Ok(None), play(window, host, synth::pinch(pos, f64::from(*scale), *steps)))
		},
		Op::Rotate { at, degrees, steps } => {
			let pos = move_to_point(window, host, *at);
			(Ok(None), play(window, host, synth::rotate(pos, f64::from(*degrees), *steps)))
		},
		Op::SmartMagnify(at) => {
			let pos = move_to_point(window, host, *at);
			window.inject(host, Event::SmartMagnify { pos });
			done(Ok(None))
		},
		Op::Swipe { direction, at, discrete } => {
			let from = at.unwrap_or(live(window).pointer);
			let pos = move_to_point(window, host, from);
			let script = if *discrete {
				vec![(0, Event::Swipe { pos, direction: *direction })]
			} else {
				synth::swipe(pos, *direction, f64::from(window.pane().doc().viewport.w))
			};
			(Ok(None), play(window, host, script))
		},
		Op::FingerSwipe { direction, at, to, hold } => {
			let from = at.unwrap_or(live(window).pointer);
			let pos = move_to_point(window, host, from);
			let distance = window.pane().doc().host_config().tuning.swipe.distance;
			let script = synth::finger_swipe(pos, *direction, *to, distance, *hold);
			(Ok(None), play(window, host, script))
		},
		Op::ForceClick(target) => {
			let at = match aim(window, target) {
				Ok(at) => at,
				Err(message) => return done(Err(message)),
			};
			let pos = move_to_point(window, host, at);
			(Ok(Some(json!({ "at": at.to_array() }))), play(window, host, synth::force_click(pos)))
		},
		Op::Touch { id, action } => match live(window).touches.run(*id, *action) {
			Ok(script) => (Ok(None), play(window, host, script)),
			Err(message) => done(Err(message)),
		},
		Op::Key(combo) => match synth::combo(combo) {
			Ok((key, mods)) => {
				press(window, host, key, mods, None, None);
				done(Ok(Some(json!({ "focused": dump::focused_json(window.pane().doc()) }))))
			},
			Err(message) => done(Err(message)),
		},
		Op::KeyDown(combo) | Op::KeyUp(combo) => {
			match synth::key_event(combo, matches!(op, Op::KeyDown(_)), &mut live(window).held) {
				Ok(event) => {
					window.inject(host, event);
					done(Ok(None))
				},
				Err(message) => done(Err(message)),
			}
		},
		Op::Type(text) => {
			for ch in text.chars() {
				let (key, mods) = synth::typed_key(ch);
				press(window, host, key, mods, Some(ch), None);
			}
			let delay = TYPE_DELAY_MS * text.chars().count() as f64;
			(
				Ok(Some(json!({ "focused": dump::focused_json(window.pane().doc()) }))),
				after(host, delay),
			)
		},
		Op::Preedit(text) => {
			let end = text.len();
			window.inject(host, Event::Preedit { text: text.clone(), cursor: Some((end, end)) });
			done(Ok(None))
		},
		Op::Commit { text, key: None } => {
			window.inject(host, Event::Text(text.clone()));
			done(Ok(None))
		},
		Op::SelectText { anchor, focus } => {
			window.inject(host, Event::SelectText { anchor: *anchor, focus: *focus });
			done(Ok(None))
		},
		Op::Commit { text, key: Some(combo) } => match synth::combo(combo) {
			Ok((key, mods)) => {
				press(window, host, key, mods, None, Some(text));
				done(Ok(None))
			},
			Err(message) => done(Err(message)),
		},
		Op::WindowFocus(on) => {
			window.inject(host, Event::WindowFocus(*on));
			done(Ok(None))
		},
		Op::Appearance(dark) => {
			window.inject(host, Event::Appearance { dark: *dark });
			done(Ok(None))
		},
		Op::Locale(tag) => {
			match scenario::locale_override(tag) {
				Ok(Some(locale)) => stencil_i18n::set_locale(locale),
				Ok(None) => {
					stencil_i18n::apply_preference(&stencil_i18n::LanguagePref::Auto);
				},
				Err(err) => return done(Err(err.to_string())),
			}
			window.sync_locale();
			host.request_frame();
			done(Ok(None))
		},
		Op::ReduceMotion(on) => {
			window.inject(host, Event::ReduceMotion(*on));
			done(Ok(None))
		},
		Op::Battery(on) => {
			window.set_battery(host, *on);
			done(Ok(None))
		},
		#[cfg(feature = "reduce-transparency")]
		Op::ReduceTransparency(on) => {
			window.inject(host, Event::ReduceTransparency(*on));
			done(Ok(None))
		},
		Op::IncreaseContrast(on) => {
			window.inject(host, Event::IncreaseContrast(*on));
			done(Ok(None))
		},
		Op::DifferentiateWithoutColor(on) => {
			window.inject(host, Event::DifferentiateWithoutColor(*on));
			done(Ok(None))
		},
		Op::FreezeAnims => {
			let now = window.now();
			window.clock().freeze(now);
			done(Ok(None))
		},
		Op::Thaw => {
			let now = window.now();
			window.clock().thaw(now);
			host.request_frame();
			done(Ok(None))
		},
		Op::MotionAt(ms) => {
			let now = window.now();
			window.clock().freeze(now);
			window.pane().doc().seek_animations(*ms);
			host.request_frame();
			done(Ok(None))
		},
		Op::Menu(id) => match window.pane().menus().and_then(|menus| menus.find(id)) {
			Some(in_popup) => {
				if in_popup {
					// `MenuClosed` follows.
					window.close_popup(host);
				}
				window.inject(host, Event::Menu(id.clone()));
				done(Ok(None))
			},
			None => done(Err(stencil_i18n::tr!("control.menu_item_missing", id = id))),
		},
		Op::MenuClose => {
			if window
				.pane()
				.menus()
				.is_some_and(|menus| menus.popup_open())
			{
				window.close_popup(host);
				done(Ok(None))
			} else {
				done(Err(stencil_i18n::tr!("control.close_menu_missing").into_owned()))
			}
		},
		Op::A11y { action, selector, data } => {
			let request =
				match dump::a11y_request(window.pane().inspect_document(), selector, *action, data) {
					Ok(request) => request,
					Err(message) => return done(Err(message)),
				};
			if window.inject(host, Event::AccessibilityAction(request)) {
				done(Ok(Some(json!({ "focused": dump::focused_json(window.pane().doc()) }))))
			} else {
				done(Err(stencil_i18n::tr!("control.a11y_not_performed", command = op.to_string())))
			}
		},
		Op::Drop { target, data, op, hold } => {
			let at = match aim(window, target) {
				Ok(at) => at,
				Err(message) => return done(Err(message)),
			};
			let pos = at;
			for event in synth::drag_in(pos, data, *op) {
				window.inject(host, event);
			}
			let answer = window.pane().doc().input().drop_operation();
			let Some(op) = answer else {
				window.inject(host, Event::DragLeave);
				return done(Err(synth::drop_rejected(pos)));
			};
			if *hold {
				return done(Ok(Some(
					json!({ "at": at.to_array(), "op": scenario::drop_op_name(op), "held": true }),
				)));
			}
			window.inject(host, Event::Drop { pos, data: data.clone(), op });
			done(Ok(Some(json!({ "at": at.to_array(), "op": scenario::drop_op_name(op) }))))
		},
		Op::DragEnd(op) => {
			if window.pane().doc().input().drag_out().is_none() {
				return done(Err(stencil_i18n::tr!("control.no_drag").into_owned()));
			}
			// The window releases the button the drag loop swallowed.
			window.inject(host, Event::DragEnded(*op));
			live(window).pressed = false;
			done(Ok(None))
		},
		Op::Clipboard(fill) => done(fill.data().map(|data| {
			host.set_clipboard(&data);
			None
		})),
		Op::Shot(name) => shoot(window, host, name, None),
		Op::Compare { name, reference } => shoot(window, host, name, Some(reference)),
		Op::Boxes(selector) => {
			window.update();
			done(
				crate::dump::layout_text(window.pane().doc(), selector.as_deref())
					.map(|text| Some(json!({ "layout": text }))),
			)
		},
		Op::Advance(_) => done(Err(stencil_i18n::tr!("control.advance_headless").into_owned())),
		Op::Record(_) => done(Err(stencil_i18n::tr!("control.record_headless").into_owned())),
		// Routed to the hub, never here.
		Op::Target(_) => done(Ok(None)),
	}
}

/// Moves the injected pointer to `to` in `steps` interpolated moves
/// (Playwright `mouse.move`).
fn move_to(
	window: &mut dyn ChannelWindow,
	host: &mut Host,
	to: Vec2,
	steps: u32,
	mods: platform::Modifiers,
) {
	let from = live(window).pointer;
	let steps = steps.max(1);
	for i in 1..=steps {
		let t = i as f32 / steps as f32;
		let at = from + (to - from) * t;
		let (pressed, pointer) = (live(window).pressed, Pointer::MOUSE);
		window.inject(host, Event::PointerMove { pos: at, pressed, pointer, mods });
	}
	live(window).pointer = to;
}

/// Moves the injected pointer to `to` in one move (the cursor sits where
/// a trackpad gesture happens); returns it as a view point.
fn move_to_point(window: &mut dyn ChannelWindow, host: &mut Host, to: Vec2) -> Vec2 {
	move_to(window, host, to, 1, platform::Modifiers::default());
	to
}

/// Injects a gesture's leading events now and schedules the rest one
/// display frame (or more) apart: what the reply waits for, if any.
fn play(window: &mut dyn ChannelWindow, host: &mut Host, mut script: Script) -> Option<Wait> {
	let lead = script.iter().take_while(|(frames, _)| *frames == 0).count();
	for (_, event) in script.drain(..lead) {
		window.inject(host, event);
	}
	let delay = f64::from(script.first()?.0) * FRAME_MS / 1000.0;
	host.request_frame_after(delay);
	Some(Wait::Play { script: script.into(), at: host.now() + delay })
}

/// Presses or releases an injected button at the pointer; `clicks` is the
/// AppKit click count.
fn button(
	window: &mut dyn ChannelWindow,
	host: &mut Host,
	down: bool,
	clicks: u32,
	button: PointerButton,
	mods: platform::Modifiers,
) {
	let live = live(window);
	let (pos, pointer) = (live.pointer, Pointer::MOUSE);
	if button == PointerButton::Primary {
		live.pressed = down;
	}
	window.inject(
		host,
		if down {
			Event::PointerDown { pos, button, clicks, pointer, mods }
		} else {
			Event::PointerUp { pos, button, pointer, mods }
		},
	);
}

/// One key press as AppKit delivers it: key down; unconsumed, a focused
/// field gets the IME's `commit`, if it commits on the key, then the key
/// binding's command or the typed text (and ⌘ menu equivalents reach the
/// Edit menu's actions without one); key up.
fn press(
	window: &mut dyn ChannelWindow,
	host: &mut Host,
	key: platform::Key,
	mods: platform::Modifiers,
	typed: Option<char>,
	commit: Option<&str>,
) {
	let mods = synth::with_held(mods, live(window).held);
	let chars = typed
		.map(String::from)
		.or_else(|| synth::key_text(key, mods))
		.unwrap_or_default();
	let (code, unshifted) = key.us_physical();
	let down =
		Event::Key { key, code, unshifted, chars: chars.clone(), mods, repeat: false, down: true };
	let handled = window.inject(host, down);
	let field = window.pane().doc().input().caret().is_some();
	let command = synth::edit_command(key, mods);
	let menu = mods.primary
		&& matches!(
			command,
			Some(
				EditCommand::SelectAll
					| EditCommand::Copy
					| EditCommand::Cut
					| EditCommand::Paste
					| EditCommand::Undo
					| EditCommand::Redo
			)
		);
	if !handled
		&& field
		&& let Some(text) = commit
	{
		window.inject(host, Event::Text(text.to_owned()));
	}
	if !handled && (field || menu) {
		match command {
			Some(command) => {
				window.inject(host, Event::Command(command));
			},
			None if !chars.is_empty() => {
				window.inject(host, Event::Text(chars.clone()));
			},
			None => {},
		}
	}
	window.inject(host, Event::Key {
		key,
		code,
		unshifted,
		chars,
		mods,
		repeat: false,
		down: false,
	});
}

/// `shot <name>` and `compare <name> <reference>`: bring the document up to
/// date and render it at the window's pixel size to `<out>/<name>.png` plus
/// its layout dump ([`write_shot`]), diffed against the reference
/// ([`crate::compare::shoot`]). The GPU draws each render of the
/// [`Capture`] beside the UI thread ([`gfx::Renderer::begin_image`]); the
/// window runs on meanwhile.
struct Shooting {
	/// The hub's shot directory and page name.
	out:       PathBuf,
	page:      &'static str,
	name:      String,
	/// What `compare` diffs it against.
	reference: Option<PathBuf>,
	/// The render under way (`None`: not started).
	drawing:   Option<Drawing>,
}

/// A render of a [`Shooting`] the GPU has.
struct Drawing {
	capture: Capture,
	image:   gfx::PendingImage,
	/// The document as it renders, which may move on before the pixels come.
	layout:  dump::Layout<'static>,
	/// Its elements, for `compare` (else empty).
	outline: Vec<dump::Outlined>,
}

impl Shooting {
	/// A shot to take, compared to `reference` if any.
	///
	/// # Errors
	/// No hub runs.
	fn new(name: &str, reference: Option<&Path>) -> Result<Self, String> {
		let (out, page) =
			shot_target().ok_or_else(|| stencil_i18n::tr!("control.no_hub").into_owned())?;
		let reference = reference.map(Path::to_owned);
		Ok(Self { out, page, name: name.to_owned(), reference, drawing: None })
	}

	/// Goes on until a step would wait for the GPU, a driver or a frame
	/// before (`None`: `wake` runs once it would not), or the shot is written.
	fn advance(
		&mut self,
		window: &mut dyn ChannelWindow,
		wake: &Proxy,
	) -> Option<Result<Option<Value>, String>> {
		loop {
			let ready = self
				.drawing
				.as_ref()
				.is_some_and(|drawing| drawing.image.ready());
			let proxy = wake.clone();
			// Not ready yet but landed since: the step has nothing to wait for.
			if !ready && window.gpu().1.when_landed(move || proxy.wake()) {
				return None;
			}
			if let Some(result) = self.step(window) {
				return Some(result);
			}
		}
	}

	/// Takes the shot at once, waiting where [`Self::advance`] would not.
	fn finish(mut self, window: &mut dyn ChannelWindow) -> Result<Option<Value>, String> {
		loop {
			if let Some(result) = self.step(window) {
				return result;
			}
		}
	}

	/// Collects the render under way and starts the next; the reply once
	/// there is none.
	fn step(&mut self, window: &mut dyn ChannelWindow) -> Option<Result<Option<Value>, String>> {
		let Some(Drawing { mut capture, image, layout, outline }) = self.drawing.take() else {
			window.update();
			let (transparent, now) = (window.transparent(), window.now());
			let (gpu, renderer, pane) = window.gpu();
			let capture = Capture::begin(pane, gpu, renderer, transparent, now, Caret::Hidden);
			self.draw(window, capture);
			return None;
		};
		let image = image.finish();
		let (gpu, renderer, pane) = window.gpu();
		if capture.again(pane, gpu, renderer) {
			self.draw(window, capture);
			return None;
		}
		capture.end(pane);
		window.redraw();
		Some(match &self.reference {
			None => write_shot(&layout, &image, &self.out).map(Some),
			Some(reference) => crate::compare::shoot(&layout, &outline, &image, reference, &self.out)
				.map(|(shot, _)| Some(shot)),
		})
	}

	/// Has the GPU draw the frame `capture` painted.
	fn draw(&mut self, window: &mut dyn ChannelWindow, capture: Capture) {
		let (gpu, renderer, pane) = window.gpu();
		let image = capture.render(pane, gpu, renderer, gfx::Renderer::begin_image);
		let doc = pane.doc();
		let layout = dump::Layout::new(doc, self.page, "live", self.name.clone());
		let outline = self
			.reference
			.as_ref()
			.map_or_default(|_| dump::outline(doc));
		self.drawing = Some(Drawing { capture, image, layout, outline });
	}

	/// Leaves the shot untaken.
	fn give_up(self, window: &mut dyn ChannelWindow) {
		if let Some(Drawing { capture, .. }) = self.drawing {
			capture.end(window.pane());
			window.redraw();
		}
	}
}

/// The reply to a shot ([`Shooting`]), or what it waits for.
fn shoot(
	window: &mut dyn ChannelWindow,
	host: &Host,
	name: &str,
	reference: Option<&Path>,
) -> Done {
	let mut shot = match Shooting::new(name, reference) {
		Ok(shot) => shot,
		Err(error) => return (Err(error), None),
	};
	match shot.advance(window, &host.proxy()) {
		Some(result) => (result, None),
		None => (Ok(None), Some(Wait::Shot(Box::new(shot)))),
	}
}

/// `stats`: clocks, frames, document size, viewport, pointer, cursor,
/// what keeps frames coming, the drag out of the window, the renderer's
/// GPU memory and what the extensions add (`stencil-webview`'s web
/// views, [`Extension::stats`](stencil_window::Extension::stats)).
fn stats(window: &mut dyn ChannelWindow) -> Value {
	let now = window.now();
	let clock = window.clock();
	let (doc_now, frozen) = (clock.at(now), clock.frozen());
	let frames = window.perf().frames();
	let (name, pointer) = (window.name(), live(window).pointer);
	let (gpu, renderer, pane) = window.gpu();
	let next = pane.next_timer_due();
	let doc = pane.doc();
	let mut stats = json!({
		"target": name,
		"now": now,
		"docNow": doc_now,
		"frozen": frozen,
		"frames": frames,
		"nodes": doc.nodes.len(),
		"images": doc.images.len(),
		"viewport": [doc.viewport.w, doc.viewport.h, doc.scale],
		"pointer": pointer.to_array(),
		"cursor": doc.input().cursor().to_string(),
		"animating": control::animating_json(doc, next, doc_now),
		"drag": control::drag_json(doc),
		"gpu": control::gpu_json(gpu, renderer, doc),
	});
	if let Value::Object(map) = &mut stats {
		window.stats(map);
	}
	stats
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Frame timing switched while the courier still has a frame waits for a
	/// wake instead of for the driver; other commands do not wait here.
	#[cfg(any(windows, target_os = "linux"))]
	#[test]
	fn frame_timing_waits_for_a_wake_while_the_courier_has_a_frame() {
		use std::time::Duration;

		use stencil_color::{Rgba, Rgba8};
		use stencil_ui::gfx::{GlyphImage, GlyphKey, GlyphSource, Gpu, Renderer, Scene, gpu::Api};

		struct NoGlyphs;
		impl GlyphSource for NoGlyphs {
			fn rasterize(&mut self, _: GlyphKey) -> Option<GlyphImage> {
				None
			}
		}

		const PATIENCE: Duration = Duration::from_secs(20);
		let gpu = Gpu::new().unwrap();
		if cfg!(target_os = "linux") && gpu.api() != Api::Vulkan {
			// OpenGL hands the courier no frames.
			return;
		}
		let scene = Scene::new(Rgba8::TRANSPARENT);
		let mut renderer = Renderer::new(&gpu);
		// A frame submitted on this thread ends the renderer's setup.
		renderer.render_offscreen(&gpu, &scene, &mut NoGlyphs, 32, 16, 1.0, Rgba::BLACK);
		// Declared after the renderer: dropped first, before it joins the
		// courier.
		let (gate, held_up) = flume::bounded::<()>(0);
		let (started, holding) = flume::unbounded();
		// Holds the courier in the wake of a frame it finished; one that
		// landed before it was asked has no wake to hold it in.
		loop {
			renderer.render_to_texture(&gpu, &scene, &mut NoGlyphs, 32, 16, 1.0, Rgba::BLACK);
			let (started, held_up) = (started.clone(), held_up.clone());
			if renderer.when_landed(move || {
				let _ = started.send(());
				let _ = held_up.recv();
			}) {
				break;
			}
		}
		holding.recv_timeout(PATIENCE).unwrap();
		renderer.render_to_texture(&gpu, &scene, &mut NoGlyphs, 32, 16, 1.0, Rgba::BLACK);

		let unasked = || panic!("nothing to wait for");
		for line in ["state", "click 1 2", "wait 10", "perf", "perf mark", "shot a"] {
			assert!(!landing(&renderer, line, unasked), "{line} settles no frame");
		}
		let (landed, woken) = flume::unbounded();
		for line in ["perf on", "perf off", "perf reset"] {
			let landed = landed.clone();
			assert!(landing(&renderer, line, move || landed.send(line).unwrap()), "{line} waits");
		}
		assert!(woken.is_empty());
		drop(gate);
		assert_eq!(woken.recv_timeout(PATIENCE), Ok("perf reset"), "the last to ask is woken");
		assert!(!landing(&renderer, "perf reset", unasked), "the switch runs now");
	}

	/// Queue a client's next line without a socket or event loop.
	fn enqueue(line: &str) -> flume::Receiver<String> {
		let (reply, answer) = flume::unbounded();
		HUB.with_borrow_mut(|hub| {
			hub.as_mut()
				.unwrap()
				.queue
				.push_back(Request { line: line.to_owned(), reply });
		});
		answer
	}

	#[test]
	fn commands_wait_for_the_child_reply_but_app_state_still_comes_from_main() {
		install_hub("test", Commands::runtime(), None, PathBuf::new());
		let (send, received) = flume::unbounded();
		let _target = remote_target("inspector", send).unwrap();
		let _switched = enqueue("target inspector");
		let child_stats = enqueue("stats");
		let _app_state = enqueue("state");
		assert!(next(MAIN).is_none());
		let request = received.try_recv().unwrap();
		assert_eq!(request.line, "stats");
		assert!(next(MAIN).is_none());
		let text = control::reply(Ok(Some(json!({ "target": "inspector" }))));
		request.reply.send(text.clone()).unwrap();
		assert_eq!(next(MAIN).unwrap().line, "state");
		assert_eq!(child_stats.try_recv().unwrap(), text);
		assert!(received.is_empty());
		HUB.with_borrow_mut(|hub| *hub = None);
	}

	#[test]
	fn closing_a_remote_target_answers_the_waiting_client_and_retargets_queued_input() {
		install_hub("test", Commands::runtime(), None, PathBuf::new());
		let (send, received) = flume::unbounded();
		let target = remote_target("inspector", send).unwrap();
		let switched = enqueue("target inspector");
		let child_wait = enqueue("wait 100");
		let later_input = enqueue("key Escape");
		assert!(next(MAIN).is_none());
		assert_eq!(switched.try_recv().unwrap(), control::reply(Ok(None)));
		let request = received.try_recv().unwrap();
		assert_eq!(request.line, "wait 100");
		assert!(next(MAIN).is_none());
		assert!(received.is_empty());

		drop(target);
		let result: Value = serde_json::from_str(&child_wait.try_recv().unwrap()).unwrap();
		assert_eq!(result["ok"], false);
		assert!(request.reply.send(String::new()).is_err());
		let resumed = next(MAIN).expect("input queued behind the wait now runs on main");
		assert_eq!(resumed.line, "key Escape");
		resumed.reply.send(control::reply(Ok(None))).unwrap();
		assert_eq!(later_input.try_recv().unwrap(), control::reply(Ok(None)));
		HUB.with_borrow_mut(|hub| *hub = None);
	}
}

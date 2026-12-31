//! Task-manager blocks: a pane listing the processes of the machine its host
//! runs on, as Activity Monitor or Task Manager does, among the terminals.
//!
//! One sampler per window and machine ([`Procs`]) runs while a task-manager
//! block of that machine shows in the current tab and the window is in sight:
//! on this machine a lease on the process's one sampler
//! (`stencil_procs::Hub::shared`, which the widget cards lease too), on a
//! remote host (or a browser tab's host) that host's session daemon
//! ([`crate::daemon::client::ProcsSession`]), which also signals the
//! processes there. Headless runs (shots, `serve`) sample
//! `stencil_procs`' synthetic table instead of this machine, once as a block
//! opens and again only when asked (`procs sample`), so shots never show the
//! machine they run on.
//!
//! Every block keeps a view of its machine's latest snapshot apart from any
//! mounted rows ([`model::View`]): a list or tree of the processes sorted by
//! any column (the block's [`ProcsBlock`](crate::session::procs::ProcsBlock),
//! which the session keeps and every window shares), the filter, the folds and
//! the selection. Its renderer is one Luau program for the desktop, a narrowing
//! pane and the phone (`ui.luau`, granted the block's `procs` capability,
//! [`cap`]): the machine's meters (CPU and GPU with their last minute, memory,
//! load), the table, which pages through the view one visible window at a time
//! however many processes run, the selected processes' details with Quit and
//! Force Quit, and on the phone meter cards that sort, chips, the action pill
//! and a pushed process page. Typing in the table filters it: a glass pill pops
//! up over its bottom-right corner with what was typed and goes once the filter
//! is cleared. A browser runs no Luau: the daemon of the block's host runs
//! the same program for its connection alone, granted a `procs` capability
//! over a lease on that daemon's one sampler ([`cap::Hosted`]), and the browser
//! keeps the keyed tree. Either way what only the window may do (the session's
//! arrangement, menus, ending processes, profiling, copying) comes back to
//! it as the renderer's sent actions, checked against its own sample.
//!
//! Ending a process asks first, here and never in the renderer (a native
//! message box, [`super::ask`]; the phone's quit sheet): Quit sends SIGTERM
//! (`TerminateProcess` on Windows), Force Quit SIGKILL. Profile (the row
//! menu, the foot, the palette's Profile process) samples the selected
//! process's call stacks into a profile block beside the table
//! ([`super::profiler`]).
//!
//! | keys (the table focused) | action |
//! |---|---|
//! | ↑↓ Home End ⇞⇟, ⇧ with them | move, extend the selection |
//! | ← → | fold, unfold (tree); ← on a child goes to its parent |
//! | ⌫ / ⌘⌫ | quit / force quit the selected processes (asks first) |
//! | any letter, ⌘F, `/` | the filter pill (a letter starts it); in it ↓ ↵ back to the table, Esc (or erasing the last letter) clears and closes it |
//! | ⌘C | copy the selected rows (id, name, command line) |
//! | Esc | clear the selection |
//!
//! Click selects (⌘ toggles, ⇧ extends), the chevron or a double click
//! folds, a header sorts (again: the other way), the secondary button opens
//! the row menu (quit, stop and continue, copy, reveal the executable, filter
//! to the name); off the rows it opens the pane menu. On the phone a tap pushes
//! the row's page and a row swiped left rests open on Quit and Force.

pub(crate) mod cap;
#[cfg(all(native, windows))]
mod icons;
pub(crate) mod table;
pub(crate) mod units;

#[cfg(all(native, windows))]
use std::collections::HashSet;
#[cfg(all(native, windows))]
use std::path::{Path, PathBuf};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc, time::Duration};

use serde_json::{Value as Json, json};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::{MenuItem, ToastLevel};
use stencil_os::process::Signal;
use stencil_procs::{Proc, Snapshot};
use stencil_ui::{Document, NodeId, css::Length};
use stencil_window::grammar::{Grammar, OnOff};
use tern_icons::Icon;

use self::cap::Shared;
use super::{
	Tern, menus,
	reactive::{self, Change, Phase, Reaction},
	services::{self, Capability},
};
use crate::{
	daemon::{
		client::{Client, ProcsSession},
		procs::ProcsReply,
	},
	session::{
		Pane,
		hosts::{self, HostId},
		procs::Column,
	},
};

pub(super) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.procs().is_some(),
	prepare: Some(|app, id| Box::new(prepare(app, id))),
	mount:   |mut cx| {
		cx.chrome(Icon::Activity, "procs");
		let prepared = cx.prepared::<Prepared>();
		let super::block::MountCx { ui, slots, session, pane, .. } = cx;
		Box::new(mount(ui, slots.body, session, pane.id, prepared))
	},
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, ProcsView::holds_focus, ProcsView::focus);
	}),
	fit:     None,
	head:    None,
	sync:    None,
	detach:  None,
	phone:   Some((phone_crumbs, phone_pop)),
};

/// The block's stylesheet, confined to its renderer host:
/// the desktop table, the narrowing pane's container queries and the phone's
/// chrome (`.tn-procs.ph`).
const SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../../styles/procs.css", effects);
/// The scope [`SHEET`] is confined to.
const SCOPE: &str = "procs";

/// Samples the meters' traces keep.
const HISTORY: usize = 60;
/// The update intervals offered (ms); [`Procs::default`] takes 2 s.
const INTERVALS: [u64; 4] = [500, 1000, 2000, 5000];
/// Rows ⇞⇟ move by when the table has no height yet.
const PAGE_ROWS: usize = 10;
/// A row's height on the desktop and on the phone (px).
const ROW: f32 = stencil_kit::TREE_ROW;
const PHONE_ROW: f32 = 50.0;
/// How long a machine's feed stays without a block of it after a plugin
/// or Carly last asked for its processes ([`request`]).
const KEEP: Duration = Duration::from_secs(30);

/// The window's samplers and what they last sampled, one per machine whose
/// processes its blocks show, shared by that machine's blocks.
pub struct Procs {
	/// The window's wake (`Doc::waker`), for this machine's sampler.
	wake:         stencil_thread::Wake,
	/// Each machine's sampler, by host.
	feeds:        HashMap<HostId, Feed>,
	/// The update interval ([`INTERVALS`] index).
	interval:     usize,
	/// Sampling paused by hand.
	paused:       bool,
	/// The window was out of sight at the last [`sync`].
	hidden:       bool,
	/// Explicit read leases, independent of pane visibility and close.
	kept:         HashMap<HostId, web_time::Instant>,
	/// Each task-manager block's model, while its pane lives ([`prepare`]).
	models:       cap::Models,
	/// Views of a machine's processes opened apart from any block, through
	/// the window's `procs` capability ([`cap::Registry`]).
	standalones:  cap::Standalones,
	/// Tells the window's `procs` capability a block or a standalone view
	/// changed.
	signal:       tern_plugins::replica::cap::Signal,
	expiry_armed: bool,
	/// The sample `procs sample` waits for the focused block to show.
	#[cfg(native)]
	awaited:      u64,
	/// Native application icons cached across mounts (`exe -> ImageKey`).
	#[cfg(all(native, windows))]
	icons:        icons::AppIcons,
}

impl Default for Procs {
	fn default() -> Self {
		Self {
			wake: stencil_thread::Wake::Noop,
			feeds: HashMap::new(),
			interval: 2,
			paused: false,
			hidden: false,
			kept: HashMap::new(),
			models: cap::Models::default(),
			standalones: cap::Standalones::default(),
			signal: tern_plugins::replica::cap::Signal::default(),
			expiry_armed: false,
			#[cfg(native)]
			awaited: 0,
			#[cfg(all(native, windows))]
			icons: icons::AppIcons::default(),
		}
	}
}

/// Hands the window's samplers its wake (`Doc::waker`) and grants the
/// window's `procs` capability ([`cap::Registry`]) to its plugins and the
/// pane UIs whose manifest names it: standalone views of a machine's
/// processes, fed by the window's one sampler of that machine.
pub fn set_wake(app: &mut Tern, wake: stencil_thread::Wake) {
	app.procs.set_wake(wake.clone());
	let registry = cap::Registry::new(
		app.procs.models.clone(),
		app.procs.standalones.clone(),
		app.procs.signal.clone(),
		wake,
	);
	app.capabilities.grant("procs", Rc::new(registry));
}

impl Procs {
	/// Hands the samplers the window's wake.
	fn set_wake(&mut self, wake: stencil_thread::Wake) {
		for feed in self.feeds.values_mut() {
			if let Source::Here(live) = &mut feed.source {
				live.set_wake(wake.clone());
			}
		}
		#[cfg(all(native, windows))]
		self.icons.set_wake(wake.clone());
		self.wake = wake;
	}

	/// Starts or refreshes this machine's sampler without blocking the
	/// window thread; the number of the sample that answers the request
	/// (`None`: this platform samples nothing).
	///
	/// A sampler that has yet to land its first sample is not refreshed: that
	/// sample answers. So every request adds one sample, and a caller that
	/// waits for its answer before asking again sees every sample (the
	/// meters' traces as well), however the sampler thread is scheduled.
	pub fn request_snapshot(app: &mut Tern) -> Option<u64> {
		if !stencil_procs::SUPPORTED {
			return None;
		}
		renew(app, hosts::LOCAL);
		let every = interval(app);
		let feed = app.procs.here();
		let newest = feed.latest().map(|s| s.seq);
		let answer = newest.map_or(1, |seq| seq + 1);
		feed.requested = Some(answer);
		feed.run(true, every);
		if newest.is_some() {
			feed.refresh();
		}
		Some(answer)
	}

	/// Shows host `host`'s blocks `snapshot`, as if its sampler had landed
	/// it.
	#[cfg(test)]
	pub(crate) fn land(&mut self, host: HostId, snapshot: stencil_procs::Snapshot) {
		self.feeds.entry(host).or_default().snapshot = Some(Arc::new(snapshot));
	}

	/// Host `host`'s latest process inventory (this machine's for a host on
	/// it), after adopting any newer background sample.
	pub fn latest_snapshot(&mut self, host: HostId) -> Option<&Snapshot> {
		let host = if hosts::on_this_machine(host) {
			hosts::LOCAL
		} else {
			host
		};
		let feed = self.feeds.get_mut(&host)?;
		feed.take();
		feed.snapshot.as_deref()
	}

	/// This machine's feed, its sampler thread made on first use.
	fn here(&mut self) -> &mut Feed {
		let wake = self.wake.clone();
		let feed = self.feeds.entry(hosts::LOCAL).or_default();
		if !matches!(feed.source, Source::Here(_)) {
			#[cfg_attr(
				not(desktop),
				expect(clippy::default_constructed_unit_structs, reason = "the stand-in sampler")
			)]
			let mut live = live::Live::default();
			live.set_wake(wake);
			feed.switch(Source::Here(live));
		}
		feed
	}
}

/// One machine's sampler and what it sampled.
#[derive(Default)]
struct Feed {
	/// Where its samples come from.
	source:    Source,
	/// A pull must receive its requested sample even if a pane closes meanwhile.
	requested: Option<u64>,
	/// The snapshot its blocks show.
	snapshot:  Option<Arc<Snapshot>>,
	/// Why its blocks show no processes (the host can't sample them, or
	/// can't be reached), in place of `tr!("widgets.procs.reading_processes`").
	note:      Option<String>,
}

/// Where a feed's samples come from.
#[derive(Default)]
enum Source {
	/// Nowhere (yet): the host is out of reach or cannot sample.
	#[default]
	None,
	/// This machine's sampler thread.
	Here(live::Live),
	/// The host's session daemon.
	Daemon(ProcsSession),
}

impl Feed {
	/// Takes samples from `source` from now on: what the last one sampled
	/// goes (a new source numbers its samples afresh).
	fn switch(&mut self, source: Source) {
		self.source = source;
		self.requested = None;
		self.snapshot = None;
	}

	/// Samples every `every` while `on`, else pauses.
	fn run(&mut self, on: bool, every: Duration) {
		if self
			.requested
			.is_some_and(|seq| self.latest().is_some_and(|s| s.seq >= seq))
		{
			self.requested = None;
		}
		let on = on || self.requested.is_some();
		match &mut self.source {
			Source::None => {},
			Source::Here(live) => live.run(on, every),
			Source::Daemon(session) => session.run(on, every),
		}
	}

	/// Samples at once.
	fn refresh(&self) {
		match &self.source {
			Source::None => {},
			Source::Here(live) => live.refresh(),
			Source::Daemon(session) => session.refresh(),
		}
	}

	/// Whether a sample or (from a host's daemon) news arrived since the
	/// last [`Self::take`].
	fn fresh(&self) -> bool {
		let newer = self
			.latest()
			.is_some_and(|l| self.snapshot.as_ref().is_none_or(|s| l.seq > s.seq));
		newer || matches!(&self.source, Source::Daemon(session) if session.has_news())
	}

	/// The source's newest sample.
	fn latest(&self) -> Option<Arc<Snapshot>> {
		match &self.source {
			Source::None => None,
			Source::Here(live) => live.latest(),
			Source::Daemon(session) => session.latest(),
		}
	}

	/// Takes the source's newest snapshot when it is newer than the one
	/// shown; whether it was.
	fn take(&mut self) -> bool {
		let Some(snap) = self.latest() else {
			return false;
		};
		if self.snapshot.as_ref().is_some_and(|s| s.seq >= snap.seq) {
			return false;
		}
		self.snapshot = Some(snap);
		true
	}
}

/// Where the sampler runs: desktop builds read processes, the web client
/// and iOS cannot (their blocks say so).
#[cfg(desktop)]
mod live {
	use std::{io, sync::Arc, time::Duration};

	use stencil_os::process::Signal;
	use stencil_procs::{Hub, Lease, Snapshot};

	/// The window's lease on this process's one sampler of this machine
	/// ([`Hub::shared`]): every window of the process shares it.
	#[derive(Default)]
	pub struct Live {
		/// The window's wake.
		wake:  stencil_thread::Wake,
		/// The lease, from the first run (once the window's wake exists).
		lease: Option<Lease>,
		/// What it was last told: sampling, every so often.
		told:  Option<(bool, Duration)>,
	}

	impl Live {
		/// Keeps the window's wake for the sampler.
		pub fn set_wake(&mut self, wake: stencil_thread::Wake) {
			self.wake = wake;
		}

		/// Samples every `interval` while `on`; takes the lease the first
		/// time samples are wanted.
		pub fn run(&mut self, on: bool, interval: Duration) {
			if self.told == Some((on, interval)) || (self.lease.is_none() && !on) {
				return;
			}
			let lease = self
				.lease
				.get_or_insert_with(|| Hub::shared().lease(self.wake.clone()));
			match lease.run(on, interval) {
				Ok(()) => self.told = Some((on, interval)),
				// Tried again on the next run.
				Err(error) => tracing::warn!(%error, "cannot start the process sampler"),
			}
		}

		/// The newest snapshot.
		pub fn latest(&self) -> Option<Arc<Snapshot>> {
			self.lease.as_ref()?.latest()
		}

		/// Samples at once (after a process was signaled).
		pub fn refresh(&self) {
			if let Some(lease) = &self.lease {
				lease.refresh();
			}
		}
	}

	/// Sends `signal` to `who` while its id still names it
	/// ([`stencil_procs::signal_exact`]).
	pub fn signal(who: stencil_procs::Identity, signal: Signal) -> io::Result<()> {
		stencil_procs::signal_exact(who, signal)
	}
}

/// Where the sampler runs: desktop builds read processes, the web client
/// and iOS cannot (their blocks say so).
#[cfg(not(desktop))]
mod live {
	use std::{io, sync::Arc, time::Duration};

	use stencil_os::process::Signal;
	use stencil_procs::Snapshot;

	/// No sampler here.
	#[derive(Default)]
	pub struct Live;

	#[expect(
		clippy::unused_self,
		clippy::needless_pass_by_ref_mut,
		reason = "the desktop sampler's signatures"
	)]
	impl Live {
		/// Nothing samples here.
		pub fn set_wake(&mut self, _wake: stencil_thread::Wake) {}

		/// Nothing samples here.
		pub const fn run(&mut self, _on: bool, _interval: Duration) {}

		/// Never a snapshot.
		pub const fn latest(&self) -> Option<Arc<Snapshot>> {
			None
		}

		/// Nothing samples here.
		pub const fn refresh(&self) {}
	}

	/// This platform signals nothing.
	pub fn signal(_who: stencil_procs::Identity, _signal: Signal) -> io::Result<()> {
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// One task-manager block's mounted view: its renderer and, in a native
/// window, the model it draws.
/// Totals mirrored from `ui.luau` (`sync`) for `read` (`procs` read cap).
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MirrorTotals {
	#[serde(default)]
	cpu:          f32,
	#[serde(default)]
	cores:        usize,
	#[serde(default)]
	memory_used:  u64,
	#[serde(default)]
	memory_total: u64,
	#[serde(default)]
	swap_used:    u64,
	#[serde(default)]
	swap_total:   u64,
	#[serde(default)]
	load:         Option<[f32; 3]>,
}

/// One row mirrored from `ui.luau` (`sync`) for `read` and host `select`.
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct MirrorRow {
	#[serde(default)]
	pid:     u32,
	#[serde(default)]
	parent:  Option<u32>,
	#[serde(default)]
	name:    String,
	#[serde(default)]
	user:    Option<String>,
	#[serde(default)]
	state:   String,
	#[serde(default)]
	cpu:     f32,
	#[serde(default)]
	memory:  u64,
	#[serde(default)]
	threads: Option<u32>,
	#[serde(default)]
	depth:   u16,
}

/// What the renderer (`ui.luau`) last synced to its host window: the current
/// arrangement, selection, totals, capped rows, and pushed phone page.
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct ProcsMirror {
	#[serde(default)]
	sampled:        bool,
	#[serde(default)]
	sort:           String,
	#[serde(default)]
	descending:     bool,
	#[serde(default)]
	tree:           bool,
	#[serde(default)]
	filter:         String,
	#[serde(default)]
	total:          usize,
	#[serde(default)]
	selected:       Vec<u32>,
	#[serde(default, rename = "selectedCount")]
	selected_count: usize,
	#[serde(default)]
	first:          Option<Target>,
	#[serde(default)]
	totals:         Option<MirrorTotals>,
	#[serde(default)]
	rows:           Vec<MirrorRow>,
	#[serde(default)]
	page:           Option<(u32, String)>,
}

/// A mounted task-manager block in one stage: its pane body, its renderer
/// (`ui.luau`), and what the renderer synced for reads, state and world
/// commands.
pub struct ProcsView {
	/// The block.
	id:            u64,
	/// The pane body the renderer fills.
	body:          NodeId,
	/// The raw snapshot and `ui.vlist` index a native renderer reads; a
	/// browser's renderer reads its daemon's ([`cap::Hosted`]).
	shared:        Rc<RefCell<Shared>>,
	/// The Luau renderer (`None` when it failed to mount): held for the
	/// mount's lifetime, dropping it ends its VM.
	renderer:      Option<super::bundled::BundledView>,
	/// Tells a native renderer the snapshot or settings changed.
	signal:        tern_plugins::replica::cap::Signal,
	/// What the renderer sent its window, waiting for the window's thread
	/// ([`effect`]).
	effects:       Rc<RefCell<Vec<(String, String)>>>,
	/// Latest state synced by `ui.luau` (`ui.publish.sync(...)`).
	mirror:        Rc<RefCell<ProcsMirror>>,
	/// The settings the renderer last had.
	settled:       Option<cap::Settings>,
	/// Backs pressed over its process page ([`cap::Settings::pops`]).
	pops:          u64,
	/// The filter the window set last, and how many it set
	/// ([`cap::Settings::filter`]).
	filter:        (u64, String),
	/// The process whose page the renderer pushed, and its name (the
	/// phone's top bar says "Processes" over it).
	page:          Option<(u32, String)>,
	/// The view's and the snapshot's revisions the renderer last heard of.
	published:     (u64, u64),
	/// The first of the renderer's label probes whose sizes are watched
	/// ([`watch_labels`]).
	probe:         Option<NodeId>,
	/// The renderer's `.pr-list` element whose measured height drives
	/// `page_rows` when resized while sampling is paused.
	list_probe:    Option<NodeId>,
	/// Extracted app icon tokens already granted to this renderer instance.
	#[cfg(all(native, windows))]
	granted_icons: HashMap<PathBuf, String>,
}

/// What [`FACTORY`]'s `prepare` hands a mount: the block's model, which
/// outlives its mounts, and the window's Procs wake.
struct Prepared {
	shared: Rc<RefCell<Shared>>,
	wake:   stencil_thread::Wake,
	/// The window's haptic feel for its renderers.
	feel:   Rc<std::cell::Cell<bool>>,
}

impl ProcsView {
	/// Whether keyboard focus is inside the block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.body || ui.ancestors(f).any(|a| a == self.body))
	}

	/// Gives the table keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		if let Some(list) = self.part(ui, ".pr-list") {
			ui.focus(list);
		}
	}

	/// The renderer's element matching `selector` (the table, the filter
	/// field).
	fn part(&self, ui: &Document, selector: &str) -> Option<NodeId> {
		ui.query_all_in(self.body, selector).ok()?.first().copied()
	}

	/// The single selected process synced by `ui.luau`, if exactly one is
	/// selected.
	fn picked_one(&self) -> Option<Target> {
		let m = self.mirror.borrow();
		(m.selected_count == 1).then(|| m.first.clone()).flatten()
	}
}

impl Reaction for ProcsView {
	type Props = u64;

	const PHASE: Phase = Phase::Blocks;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some((SCOPE, &SHEET));
	const SKINS: &'static [stencil_ui::Sheet] = &[super::block_pill::BLOCK_PILL];

	fn react(app: &mut Tern, owner: NodeId, &id: &u64, _: Change) {
		if app
			.stage
			.registered::<Self>(id)
			.and_then(|view| view.renderer.as_ref())
			.is_some_and(|renderer| renderer.root() == owner)
		{
			sync_view(app, id);
			if let Some(view) = app.stage.registered_mut::<Self>(id) {
				watch_labels(&mut app.ui, view);
			}
		}
	}
}

/// Mounts task-manager block `id`'s renderer into its pane body.
fn mount(
	ui: &mut Document,
	body: NodeId,
	session: &crate::session::Session,
	id: u64,
	prepared: Prepared,
) -> ProcsView {
	let Prepared { shared, wake, feel } = prepared;
	shared.borrow_mut().wake = wake.clone();
	#[cfg(all(native, windows))]
	shared.borrow_mut().clear_app_icons();
	let signal = tern_plugins::replica::cap::Signal::default();
	// This block's own `procs` alone, leased under an explicit `Access`: not
	// the window's registry, which would let it reach another block's processes.
	let caps = tern_plugins::replica::cap::Caps::default();
	caps.grant("procs", Rc::new(cap::ProcsCap::new(shared.clone(), signal.clone())));
	let access = tern_plugins::replica::cap::Access::new(
		"procs.ui",
		"ui.luau",
		u64::from(hosts::host_of(id)),
		Some(id),
		vec![String::from("procs")],
	);
	let grants = super::replica::host(
		tern_plugins::replica::NativeLeases::default(),
		caps.lease(access),
		&feel,
	);
	// What the renderer sends its window (here, or from a browser's VM on
	// the daemon) lands on the window's thread.
	let effects: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
	let inbox = effects.clone();
	let sink: tern_plugins::replica::ServiceSink = Rc::new(move |ev| {
		if ev.key == "procs" {
			inbox.borrow_mut().push((ev.name.clone(), ev.value.clone()));
			wake.wake();
		}
	});
	let renderer = super::bundled::BundledView::mount(
		ui,
		session,
		hosts::host_of(id),
		body,
		&UI,
		labels(),
		sink,
		grants,
	)
	.inspect_err(|error| tracing::warn!(%error, "process renderer failed to mount"))
	.ok();
	if let Some(renderer) = &renderer {
		let owner = renderer.root();
		reactive::install::<ProcsView>(ui, owner, id);
		services::subscribe(ui, owner, &[Capability::Procs], move |app| {
			if let Some(view) = app.stage.registered::<ProcsView>(id)
				&& view.renderer.as_ref().is_some_and(|r| r.root() == owner)
				&& !view.effects.borrow().is_empty()
			{
				land(app, id);
			}
		});
	}
	ProcsView {
		id,
		body,
		shared,
		renderer,
		signal,
		effects,
		mirror: Rc::default(),
		settled: None,
		pops: 0,
		filter: (0, String::new()),
		page: None,
		published: (0, 0),
		probe: None,
		list_probe: None,
		#[cfg(all(native, windows))]
		granted_icons: HashMap::new(),
	}
}

/// Keeps each column as wide as its header's label is drawn: a probe's width
/// (`.pr-w`, `ui.luau`) becomes the renderer's `--pr-w-<column>`, which the
/// sheet sizes the header and its cells by, in the frame it changed (a font,
/// the zoom). A browser's renderer draws after its mount and anew on a reload,
/// so this looks for probes until it watches ones still there.
fn watch_labels(ui: &mut Document, view: &mut ProcsView) {
	let Some(host) = view.renderer.as_ref().map(|r| r.root()) else {
		return;
	};
	if !view.probe.is_some_and(|probe| ui.contains(probe)) {
		view.probe = None;
		for column in Column::ALL {
			let code = column.code();
			let Some(probe) = view.part(ui, &format!(".pr-w.{code}")) else {
				continue;
			};
			view.probe.get_or_insert(probe);
			let var = format!("--pr-w-{code}");
			ui.observe_size(probe, move |doc, probe, size| {
				// Whole pixels, rounded up: a hair under its text would cut it.
				let width = doc.zoom_of(probe).local(size.w).ceil();
				doc.style(host).var(&var, Length::Px(width));
			});
		}
	}
	if !view.list_probe.is_some_and(|list| ui.contains(list))
		&& let Some(list) = view.part(ui, ".pr-list")
	{
		view.list_probe = Some(list);
		let id = view.id;
		ui.observe_size(list, move |doc, _, _| {
			super::defer(doc, move |app| resync(app, id));
		});
	}
}

/// Block `id`'s model, which outlives its mounts while the pane lives: a
/// block that leaves the stage and comes back keeps its snapshot and settings.
fn prepare(app: &mut Tern, id: u64) -> Prepared {
	let shared = app
		.procs
		.models
		.borrow_mut()
		.entry(id)
		.or_insert_with(|| Rc::new(RefCell::new(Shared::new(cap::Settings::default(), own(id)))))
		.clone();
	Prepared { shared, wake: app.procs.wake.clone(), feel: app.replica_feel.clone() }
}

/// The block's renderer: one bundle for every client (the daemon runs it for
/// a browser, [`super::bundled`]).
pub static UI: super::bundled::Bundle = super::bundled::Bundle {
	name: "procs.ui",
	source: include_str!("ui.luau"),
	#[cfg(native)]
	publications: &[("procs", "sync")],
	daemon: DAEMON,
};

/// What a daemon grants a browser's view of a block: the `procs` capability
/// over a lease on its one sampler ([`cap::daemon_grants`]).
#[cfg(desktop)]
const DAEMON: Option<super::bundled::DaemonGrants> = Some(cap::daemon_grants);
/// Process sampling belongs to the desktop daemon, never the client.
#[cfg(not(desktop))]
const DAEMON: Option<super::bundled::DaemonGrants> = None;

/// Host keycaps for a keybind spelling (e.g. `"cmd+backspace"` -> `["Ctrl",
/// "Backspace"]` on PCs, `["⌘", "⌫"]` on Macs).
fn shortcut_caps(spelled: &str) -> Vec<String> {
	spelled.parse::<stencil_ui::Shortcut>().map_or_else(
		|_| vec![spelled.to_owned()],
		|s| {
			crate::view::keymap::caps(&[s])
				.into_iter()
				.map(std::borrow::Cow::into_owned)
				.collect()
		},
	)
}

/// Translated column header label for `column`.
fn col_label(column: Column) -> std::borrow::Cow<'static, str> {
	match column {
		Column::Name => tr!("widgets.procs_table.name"),
		Column::Pid => tr!("widgets.procs_table.pid"),
		Column::User => tr!("widgets.procs_table.user"),
		Column::Cpu => tr!("widgets.procs_table.cpu"),
		Column::Memory => tr!("widgets.procs_table.memory"),
		Column::Gpu => tr!("widgets.procs_table.gpu"),
		Column::Threads => tr!("widgets.procs_table.threads"),
		Column::Disk => tr!("widgets.procs_table.disk"),
	}
}

/// What the renderer is told at mount: its labels, format templates and columns
/// (the window's settings follow with every sync).
fn labels() -> Json {
	let d = |s: &'static str| s;
	let columns: Vec<Json> = Column::ALL
		.into_iter()
		.map(|column| {
			let label = col_label(column);
			json!({
				"code": column.code(),
				"label": label,
				"title": tr!(
					"widgets.procs.sort_by",
					value = stencil_i18n::Arg::display(&(label.trim_start_matches("% "))),
				),
			})
		})
		.collect();
	json!({
		"columns": columns,
		"keys": {
			"quit": shortcut_caps("backspace"),
			"forceQuit": shortcut_caps("cmd+backspace"),
		},
		"labels": {
			"processes": tr!("widgets.procs.processes"),
			"cpu": tr!("widgets.procs.cpu_2"),
			"memory": tr!("widgets.procs.memory_2"),
			"gpu": tr!("widgets.procs.gpu_2"),
			"showAs": tr!("widgets.procs.show_as"),
			"list": tr!("widgets.procs.list"),
			"tree": tr!("widgets.procs.tree"),
			"interval": tr!("widgets.procs.update_interval"),
			"arrange": tr!("widgets.procs.arrange"),
			"filter": tr!("widgets.procs.filter"),
			"filterProcesses": tr!("widgets.procs.filter_processes"),
			"clearFilter": tr!("widgets.procs_phone.clear_the_filter"),
			"profile": tr!("widgets.procs.profile"),
			"profileTitle": tr!("widgets.procs.sample_its_call_stacks_into_a_flame_graph"),
			"quit": tr!("widgets.procs.quit_2"),
			"quitTitle": tr!(
				"widgets.procs.quit",
				shortcut = crate::view::keymap::chord_label("backspace"),
			),
			"forceQuit": tr!("widgets.procs.force_quit_2"),
			"forceQuitTitle": tr!(
				"widgets.procs.force_quit",
				shortcut = crate::view::keymap::chord_label("cmd+backspace"),
			),
			"stop": tr!("widgets.procs.stop"),
			"continue": tr!("widgets.procs.continue"),
			"stopTitle": tr!("widgets.procs.pause_the_processes_sigstop"),
			"continueTitle": tr!("widgets.procs.continue_the_stopped_processes_sigcont"),
			"actions": tr!("phone.block_pill.actions"),
			"pause": tr!("widgets.procs_phone.pause"),
			"resume": tr!("widgets.procs_phone.resume"),
			"paused": tr!("widgets.procs_phone.paused"),
			"live": tr!("widgets.procs_phone.updated_live"),
			"quitPage": tr!("widgets.procs_phone.quit_3"),
			"quitShort": tr!("widgets.procs_phone.quit"),
			"force": tr!("widgets.procs_phone.force"),
			"more": tr!("widgets.procs_phone.more"),
			"facts": tr!("widgets.procs_phone.facts"),
			"commandLine": tr!("widgets.procs_phone.command_line"),
			"copy": tr!("widgets.procs_phone.copy"),
			"pageFacts": [
				tr!("widgets.procs_phone.memory"),
				tr!("widgets.procs_phone.helpers"),
				tr!("widgets.procs_phone.user"),
				tr!("widgets.procs_phone.state"),
				tr!("widgets.procs_phone.started"),
				tr!("widgets.procs_phone.threads"),
			],
			"unitB": tr!("widgets.procs_units.b", bytes = stencil_i18n::Arg::display(&d("__VAL__"))),
			"unitRate": tr!("widgets.procs_units.s", value = stencil_i18n::Arg::display(&d("__VAL__"))),
			"stateRunning": tr!("widgets.procs.state_running"),
			"stateSleeping": tr!("widgets.procs.state_sleeping"),
			"stateIdle": tr!("widgets.procs.state_idle"),
			"stateStopped": tr!("widgets.procs.state_stopped"),
			"stateZombie": tr!("widgets.procs.state_zombie"),
			"stateOther": tr!("widgets.procs.state_other"),
			"everySec": tr!("widgets.procs.s", value = stencil_i18n::Arg::display(&d("__VAL__"))),
			"everyFrac": tr!("widgets.procs.s_2", s = stencil_i18n::Arg::display(&d("__VAL__"))),
			"oneHelper": tr!("widgets.procs_table.label_1_helper"),
			"nHelpers": tr!("widgets.procs_table.helpers", n = stencil_i18n::Arg::display(&d("__N__"))),
			"spanOneMin": tr!("widgets.procs_phone.cpu_last_minute"),
			"spanMin": tr!("widgets.procs_phone.cpu_last_minutes", value = stencil_i18n::Arg::display(&d("__N__"))),
			"spanSec": tr!("widgets.procs_phone.cpu_last_s", s = stencil_i18n::Arg::display(&d("__N__"))),
			"factPid": tr!("widgets.procs.pid", value = stencil_i18n::Arg::display(&d("__VAL__"))),
			"factParent": tr!(
				"widgets.procs.parent",
				parent = stencil_i18n::Arg::display(&d("__P__")),
				name = stencil_i18n::Arg::display(&d("__N__")),
			),
			"factStarted": tr!("widgets.procs.started", ago = stencil_i18n::Arg::display(&d("__AGO__"))),
			"factThreads": tr!("widgets.procs.threads", n = stencil_i18n::Arg::display(&d("__N__"))),
			"factGpuMem": tr!("widgets.procs.gpu_memory", value = stencil_i18n::Arg::display(&d("__VAL__"))),
			"factDisk": tr!(
				"widgets.procs.disk_read_s_write_s",
				value1 = stencil_i18n::Arg::display(&d("__R__")),
				value2 = stencil_i18n::Arg::display(&d("__W__")),
			),
			"sortByCard": tr!("widgets.procs_phone.sort_by_2", label = stencil_i18n::Arg::display(&d("__VAL__"))),
			"swapOf": tr!(
				"widgets.procs.swap_of",
				value1 = stencil_i18n::Arg::display(&d("__U__")),
				value2 = stencil_i18n::Arg::display(&d("__T__")),
			),
			"memTitle": tr!(
				"widgets.procs.memory",
				used = stencil_i18n::Arg::display(&d("__USED__")),
				swap = stencil_i18n::Arg::display(&d("__SWAP__")),
			),
			"procsCount": tr!("widgets.procs.processes_3", value = stencil_i18n::Arg::display(&d("__N__"))),
			"upTitle": tr!("widgets.procs.up", value = stencil_i18n::Arg::display(&d("__VAL__"))),
			"cpuTitle": tr!(
				"widgets.procs.cpu_of_cores",
				value1 = stencil_i18n::Arg::display(&d("__VAL__")),
				value2 = stencil_i18n::Arg::display(&d("__C__")),
			),
			"gpuTitle": tr!("widgets.procs.gpu", g = stencil_i18n::Arg::display(&d("__VAL__"))),
			"ofTotal": tr!("widgets.procs.of_2", total = stencil_i18n::Arg::display(&d("__VAL__"))),
			"selFacts": tr!(
				"widgets.procs.cpu",
				value1 = stencil_i18n::Arg::display(&d("__C__")),
				value2 = stencil_i18n::Arg::display(&d("__M__")),
			),
			"withHelpers": tr!(
				"widgets.procs_phone.with_helpers",
				memory = stencil_i18n::Arg::display(&d("__M__")),
				value = stencil_i18n::Arg::display(&d("__ALL__")),
			),
			"pagePid": tr!(
				"widgets.procs_phone.pid_2",
				value = stencil_i18n::Arg::display(&d("__PID__")),
				state = stencil_i18n::Arg::display(&d("__ST__")),
			),
			"filterOf": tr!("widgets.procs_phone.filter_2", label = stencil_i18n::Arg::display(&d("__VAL__"))),
			"noMatch": tr!("widgets.procs.no_process_matches_the_filter"),
			"reading": tr!("widgets.procs.reading_processes"),
			"pauseUpdates": tr!("widgets.procs.pause_updates"),
			"resumeUpdates": tr!("widgets.procs.resume_updates"),
			"sortByTitle": tr!(
				"widgets.procs_phone.sort_by",
				by = stencil_i18n::Arg::display(&d("__BY__")),
				order = stencil_i18n::Arg::display(&d("__ORD__")),
			),
			"biggestFirst": tr!("widgets.procs_phone.biggest_first"),
			"smallestFirst": tr!("widgets.procs_phone.smallest_first"),
		},
	})
}

/// What the window says about block `id` to its renderer (`shown`: it is in
/// sight).
fn settings(app: &Tern, view: &ProcsView, shown: bool) -> cap::Settings {
	let block = app
		.session
		.pane(view.id)
		.and_then(Pane::procs)
		.copied()
		.unwrap_or_default();
	cap::Settings {
		block,
		paused: app.procs.paused,
		interval: app.procs.interval,
		run: shown && !app.ui.occluded(),
		phone: super::phone::on(app),
		profile: profiles(view.id),
		stoppable: !cfg!(windows),
		page_rows: page_rows(app, view),
		pops: view.pops,
		filter: view.filter.clone(),
		window_copies: cfg!(native),
	}
}

/// Brings block `id`'s renderer up to date: a native one with the window's
/// sample in its model, a browser's with the window's settings (its daemon
/// samples).
fn sync_view(app: &mut Tern, id: u64) {
	let shown = app.session.tab().is_some_and(|t| t.visible().contains(&id));
	let Some(view) = app.stage.registered::<ProcsView>(id) else {
		return;
	};
	let settings = settings(app, view, shown);
	let Tern { ui, session, stage, procs, .. } = app;
	let Some(view) = stage.registered_mut::<ProcsView>(id) else {
		return;
	};
	if cfg!(wasm) {
		if view.settled.as_ref() != Some(&settings) {
			view.settled = Some(settings.clone());
			if let Some(renderer) = &mut view.renderer {
				// The whole model: a reload remounts from the last one.
				let mut data = labels();
				data["settings"] = json!(settings);
				renderer.update(ui, session, data);
			}
		}
		return;
	}
	let feed = procs.feeds.get(&hosts::host_of(id));
	#[cfg(all(native, windows))]
	if hosts::on_this_machine(hosts::host_of(id)) {
		if let Some(renderer) = &view.renderer {
			sync_view_app_icons(
				ui,
				&mut procs.icons,
				feed.and_then(|f| f.snapshot.as_deref()),
				&mut view.granted_icons,
				&view.shared,
				&mut |ui, token, key| renderer.grant_image(ui, token, key),
				&mut |ui, token| renderer.revoke_image(ui, token),
			);
		} else {
			procs.icons.poll(ui);
		}
	}
	let revisions = {
		let mut s = view.shared.borrow_mut();
		s.apply(settings.clone());
		s.note = feed.and_then(|f| f.note.clone()).or_else(|| {
			(hosts::on_this_machine(hosts::host_of(id)) && !stencil_procs::SUPPORTED).then(|| {
				tr!("widgets.procs.this_window_can_t_see_the_processes_of_the_machine_it_s")
					.into_owned()
			})
		});
		s.sample(feed.and_then(|f| f.snapshot.as_ref()));
		s.refresh();
		s.revisions()
	};
	view.settled = Some(settings);
	if view.published == revisions {
		return;
	}
	view.published = revisions;
	let signal = view.signal.clone();
	signal.publish(Some(ui));
	let window = procs.signal.clone();
	window.publish(Some(ui));
}

/// Tern's own process among block `id`'s, when they are this machine's.
fn own(id: u64) -> Option<u32> {
	hosts::on_this_machine(hosts::host_of(id)).then(std::process::id)
}

/// Whether block `id`'s processes can be profiled: another host's (its
/// daemon samples them), or this machine's where processes can be sampled.
fn profiles(id: u64) -> bool {
	!hosts::on_this_machine(hosts::host_of(id)) || crate::profiling::SUPPORTED
}

/// `ms` as the interval button says it (`0.5 s`, `2 s`).
fn every_label(ms: u64) -> String {
	if ms.is_multiple_of(1000) {
		tr!("widgets.procs.s", value = stencil_i18n::Arg::display(&(ms / 1000)))
	} else {
		#[expect(clippy::cast_precision_loss, reason = "a few seconds")]
		let s = ms as f64 / 1000.0;
		tr!("widgets.procs.s_2", s = stencil_i18n::Arg::display(&s))
	}
}

/// Re-syncs block `id`'s view after a change of its own.
fn resync(app: &mut Tern, id: u64) {
	sync_view(app, id);
	#[cfg(native)]
	crate::plugins::cx::cap::publish(app);
}

/// Rows a page of `view`'s table holds (⇞⇟).
fn page_rows(app: &Tern, view: &ProcsView) -> usize {
	let stride = if super::phone::on(app) {
		PHONE_ROW
	} else {
		ROW
	};
	let h = view
		.part(&app.ui, ".pr-list")
		.map_or(0.0, |list| app.ui.client_size(list).h / super::zoom::factor(app));
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "rows in view")]
	let rows = (h / stride) as usize;
	if rows > 1 { rows - 1 } else { PAGE_ROWS }
}

/// Lands what block `id`'s renderer did since the last poll (`ui.luau` calls
/// into `Table` and what it sent its window via `ui.send("procs", ...)`).
fn land(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered_mut::<ProcsView>(id) else {
		return;
	};
	watch_labels(&mut app.ui, view);
	let effects = std::mem::take(&mut *view.effects.borrow_mut());
	for (op, value) in effects {
		effect(app, id, &op, &value);
	}
}

/// Sends a synthetic host event into block `id`'s renderer (`ui.luau`) and
/// lands any immediate effects.
fn dispatch_event(app: &mut Tern, id: u64, key: &str, name: &str, value: Json) {
	let ev = tern_plugins::replica::UiEvent {
		key: key.to_owned(),
		name: name.to_owned(),
		value: value.to_string(),
		target: key.to_owned(),
		..Default::default()
	};
	let Tern { ui, session, stage, .. } = app;
	if let Some(view) = stage.registered_mut::<ProcsView>(id)
		&& let Some(renderer) = view.renderer.as_mut()
	{
		renderer.event(ui, session, &ev);
	}
	land(app, id);
}

fn parse_target(v: &Json) -> Option<Target> {
	let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
	let name = v.get("name")?.as_str()?.to_owned();
	let born = v.get("born").and_then(Json::as_u64).unwrap_or(0);
	Some(Target { pid, name, born })
}

fn parse_targets(v: &Json) -> Vec<Target> {
	v.get("targets")
		.and_then(Json::as_array)
		.map(|arr| arr.iter().filter_map(parse_target).collect())
		.unwrap_or_default()
}

fn parse_helpers(v: &Json) -> Vec<Target> {
	v.get("helpers")
		.and_then(Json::as_array)
		.map(|arr| {
			arr.iter()
				.filter_map(|item| {
					let tuple = item.as_array()?;
					let pid = u32::try_from(tuple.first()?.as_u64()?).ok()?;
					let name = tuple.get(1)?.as_str()?.to_owned();
					let born = tuple.get(2).and_then(Json::as_u64).unwrap_or(0);
					Some(Target { pid, name, born })
				})
				.collect()
		})
		.unwrap_or_default()
}

fn point(v: &Json) -> (f32, f32) {
	let at = |k: &str| {
		#[expect(clippy::cast_possible_truncation, reason = "viewport CSS coordinates")]
		let coord = v.get(k).and_then(Json::as_f64).unwrap_or_default() as f32;
		coord
	};
	(at("x"), at("y"))
}

/// Carries out a JSON action block `id`'s renderer sent its window: state sync
/// for reads/world commands, session arrangement, menus, ending processes after
/// confirmation, profiling, copying, and haptics.
fn effect(app: &mut Tern, id: u64, op: &str, value: &str) {
	if op == "sync" {
		match serde_json::from_str::<ProcsMirror>(value) {
			Ok(mirror) => {
				let mut page_changed = false;
				if let Some(view) = app.stage.registered_mut::<ProcsView>(id) {
					if view.page != mirror.page {
						view.page = mirror.page.clone();
						page_changed = true;
					}
					*view.mirror.borrow_mut() = mirror;
				}
				if page_changed {
					app.render();
				}
			},
			Err(error) => tracing::warn!(%error, "process mirror"),
		}
		return;
	}
	if op == "pause" {
		toggle_paused(app);
		return;
	}
	let v: Json = if value.is_empty() {
		Json::Null
	} else {
		match serde_json::from_str(value) {
			Ok(v) => v,
			Err(error) => {
				tracing::debug!(op, %error, "process renderer action invalid json");
				return;
			},
		}
	};
	match op {
		"sort" => {
			if let Some(column) = v
				.get("column")
				.and_then(Json::as_str)
				.and_then(|c| Column::ALL.into_iter().find(|k| k.code() == c))
			{
				sort(app, id, column);
			}
		},
		"tree" => set_tree(app, id, v.get("on").and_then(Json::as_bool).unwrap_or_default()),
		"interval" => {
			let (x, y) = point(&v);
			speed_menu(app, x, y);
		},
		"sortMenu" => {
			let (x, y) = point(&v);
			sort_menu(app, id, x, y);
		},
		"paneMenu" => {
			let (x, y) = point(&v);
			menus::pane_menu(app, id, stencil_termview::GridMenu { x, y, ..Default::default() });
		},
		"haptic" => {
			let feel = match v.get("kind").and_then(Json::as_str) {
				Some("light") => super::touch::Haptic::Light,
				Some("medium") => super::touch::Haptic::Medium,
				_ => super::touch::Haptic::Selection,
			};
			super::touch::haptic(app, feel);
		},
		"menu" => {
			super::touch::haptic(app, super::touch::Haptic::Medium);
			let (x, y) = point(&v);
			row_menu(app, id, &v, x, y);
		},
		"quit" => {
			let targets = parse_targets(&v);
			let helpers = parse_helpers(&v);
			let force = v.get("force").and_then(Json::as_bool).unwrap_or_default();
			ask_quit(app, id, targets, helpers, force);
		},
		"stop" => {
			let targets = parse_targets(&v);
			if !targets.is_empty() {
				let stopped = v.get("stopped").and_then(Json::as_bool).unwrap_or_default();
				let sig = if stopped {
					Signal::Continue
				} else {
					Signal::Stop
				};
				signal(app, hosts::host_of(id), targets, sig);
			}
		},
		"profile" => {
			if let (Some(pid), Some(name)) = (
				v.get("pid")
					.and_then(Json::as_u64)
					.and_then(|n| u32::try_from(n).ok()),
				v.get("name").and_then(Json::as_str),
			) {
				profile(app, id, pid, name);
			}
		},
		"copy" => {
			if let Some(text) = v.get("text").and_then(Json::as_str) {
				#[expect(clippy::cast_possible_truncation, reason = "copied row count")]
				let count = v.get("count").and_then(Json::as_u64).unwrap_or(1) as usize;
				copy_text(app, text, count);
			}
		},
		"copyLine" => {
			if let Some(text) = v.get("text").and_then(Json::as_str) {
				copy_line(app, text);
			}
		},
		_ => tracing::debug!(op, "unknown process renderer action"),
	}
}

/// Opens a task-manager block beside the focused pane; its table takes the
/// keys.
pub fn open(app: &mut Tern) {
	tracing::debug!("task-manager block opening");
	app.session.new_procs();
	app.render();
}

/// Whether the focused pane is a task-manager block.
pub fn focused(app: &Tern) -> bool {
	app.session.focused().is_some_and(|p| p.procs().is_some())
}

/// The update interval chosen.
const fn interval(app: &Tern) -> Duration {
	Duration::from_millis(INTERVALS[app.procs.interval])
}

/// Pauses or resumes the window's samplers as it goes out of sight or
/// shows again (an app-frame cause), sampling at once on return.
pub fn tick(app: &mut Tern) {
	if app.procs.hidden != app.ui.occluded() && !app.procs.feeds.is_empty() {
		sync(app);
	}
}

/// Stage changes affect sampler leases even when the last pane went away.
/// Mounted renderers read the resulting feeds in the following block phase.
pub(super) fn sync_provider(app: &mut Tern) {
	if !app.procs.feeds.is_empty()
		|| !app.procs.kept.is_empty()
		|| !app.procs.standalones.borrow().is_empty()
		|| app.stage.registered_views::<ProcsView>().next().is_some()
	{
		sync_feeds(app);
		sync_standalones(app);
	}
}

/// Sampler and control changes outside a stage render publish immediately.
fn sync(app: &mut Tern) {
	sync_feeds(app);
	for id in app.stage.registered_ids::<ProcsView>() {
		sync_view(app, id);
	}
	sync_standalones(app);
}

/// Runs each machine's sampler while a task-manager block of that machine
/// shows in the current tab, the window is in sight and sampling isn't paused
/// (a remote host's session ends once no block of it is left), and takes what
/// they sampled and how signals there went.
fn sync_feeds(app: &mut Tern) {
	let _span = tracing::trace_span!("procs_sync").entered();
	let visible = app.session.tab().map_or_default(|t| t.visible());
	let every = interval(app);
	let paused = app.procs.paused;
	// Nobody sees the window: this machine's sampler waits until it shows.
	let hidden = app.ui.occluded();
	app.procs.hidden = hidden;
	// The machines with blocks, and whether one of them shows.
	let mut machines: HashMap<HostId, bool> = HashMap::new();
	// A browser's blocks are sampled by their daemons (`cap::Hosted`, one
	// sampler shared with every lease there): the window streams no table.
	for view in app
		.stage
		.registered_views::<ProcsView>()
		.filter(|_| cfg!(native))
	{
		*machines.entry(hosts::host_of(view.id)).or_default() |= visible.contains(&view.id);
	}
	// A standalone view held through the window's capability samples its
	// machine as a shown block would; a dropped one lets it go.
	app.procs
		.standalones
		.borrow_mut()
		.retain(|s| s.model.strong_count() > 0);
	for s in app.procs.standalones.borrow().iter() {
		machines.insert(s.host, true);
	}
	// Only a mounted pane or a live pull lease keeps an OS worker.
	let now = web_time::Instant::now();
	app.procs.kept.retain(|_, until| *until > now);
	let Procs { feeds, kept, .. } = &mut app.procs;
	feeds.retain(|host, _| machines.contains_key(host) || kept.contains_key(host));
	let asked: Vec<HostId> = app
		.procs
		.kept
		.keys()
		.copied()
		.filter(|host| !machines.contains_key(host))
		.collect();
	for host in asked {
		connect(app, host);
		if let Some(feed) = app.procs.feeds.get_mut(&host) {
			feed.run(false, every);
		}
	}
	for (&host, &shown) in &machines {
		connect(app, host);
		if let Some(feed) = app.procs.feeds.get_mut(&host) {
			let seen = shown && !hidden;
			feed.run(seen && !paused, every);
		}
	}
	let mut signaled = Vec::new();
	for feed in app.procs.feeds.values_mut() {
		feed.take();
		let Source::Daemon(session) = &feed.source else {
			continue;
		};
		for news in session.take_news() {
			match news {
				ProcsReply::Signaled { signal, results } => signaled.push((signal, results)),
				ProcsReply::Failed(why) => feed.note = Some(why),
				ProcsReply::Sample(_) | ProcsReply::Vitals(_) | ProcsReply::Load(_) => {},
			}
		}
	}
	for (sig, results) in signaled {
		let results: Vec<_> = results
			.into_iter()
			.map(|(pid, name, refusal)| (pid, name, refusal.map(std::io::Error::from)))
			.collect();
		report(app, sig, &results);
	}
	// A closed block's model goes with its pane.
	let Tern { session, procs, .. } = app;
	procs
		.models
		.borrow_mut()
		.retain(|id, _| session.pane(*id).is_some());
}

/// Feeds the standalone views their machines' latest samples, and tells
/// the window's capability when one changed.
fn sync_standalones(app: &mut Tern) {
	let Tern { ui, procs, .. } = app;
	let paused = procs.paused;
	let interval = procs.interval;
	let mut changed = false;
	for s in procs.standalones.borrow().iter() {
		let Some(model) = s.model.upgrade() else {
			continue;
		};
		let feed = procs.feeds.get(&s.host);
		let mut m = model.borrow_mut();
		let before = m.revisions();
		let settings = cap::Settings { paused, interval, ..m.settings.clone() };
		m.apply(settings);
		m.note = feed.and_then(|f| f.note.clone());
		m.sample(feed.and_then(|f| f.snapshot.as_ref()));
		m.refresh();
		changed |= m.revisions() != before;
	}
	if changed {
		let window = procs.signal.clone();
		window.publish(Some(ui));
		#[cfg(native)]
		crate::plugins::cx::cap::publish(app);
	}
}

/// Moves host `host`'s feed's daemon session to its new connection
/// `client` ([`crate::view::reconnect`]).
pub(crate) fn reattach(app: &mut Tern, host: HostId, client: &Client) {
	if let Some(feed) = app.procs.feeds.get_mut(&host)
		&& let Source::Daemon(session) = &mut feed.source
	{
		session.reattach(client);
	}
}

/// Gives host `host`'s feed its source: this machine's sampler thread, else
/// a session with the host's daemon, or a note saying why there is none.
fn connect(app: &mut Tern, host: HostId) {
	if hosts::on_this_machine(host) {
		app.procs.here();
		return;
	}
	let Tern { session, procs, .. } = app;
	let feed = procs.feeds.entry(host).or_default();
	let name = || {
		session.host(host).map_or_else(
			|| tr!("widgets.procs.the_host_2"),
			|h| std::borrow::Cow::Borrowed(h.name.as_str()),
		)
	};
	match session.screen_client(host) {
		Some(client) if client.runs_procs() => {
			if !matches!(feed.source, Source::Daemon(_)) {
				tracing::debug!(host, "process session opening");
				feed.switch(Source::Daemon(client.procs_session()));
				feed.note = None;
			}
		},
		Some(_) => {
			if !matches!(feed.source, Source::None) {
				feed.switch(Source::None);
			}
			let old = super::hosts::too_old(&name(), &tr!("widgets.procs.see_its_processes_here"));
			feed.note = Some(format!("{}. {}", old.title, old.detail));
		},
		// Out of reach: a session keeps its last sample until the link is
		// back.
		None if matches!(feed.source, Source::None) => {
			let state = session.host(host).map_or_else(
				|| tr!("widgets.procs.not_connected").into_owned(),
				|h| h.link.state.describe(),
			);
			feed.note = Some(format!("{}: {state}", name()));
		},
		None => {},
	}
}

fn arm_expiry(app: &mut Tern) {
	if app.procs.expiry_armed {
		return;
	}
	let Some(next) = app.procs.kept.values().min() else {
		return;
	};
	let ms = next
		.saturating_duration_since(web_time::Instant::now())
		.as_secs_f64()
		* 1000.0;
	app.procs.expiry_armed = true;
	let owner = app.stage.root();
	app.ui.after_for(owner, ms + 1.0, |doc| {
		// `sync` publishes to the views it changes: no full presentation.
		super::defer_tracked(doc, |app| {
			app.procs.expiry_armed = false;
			sync(app);
			arm_expiry(app);
		});
	});
}

fn renew(app: &mut Tern, host: HostId) {
	app.procs.kept.insert(host, web_time::Instant::now() + KEEP);
	arm_expiry(app);
}

/// Starts or refreshes host `host`'s sampler for a plugin's or Carly's
/// reading, without blocking the window thread.
///
/// This machine's sampler for a host on it, else a session with the host's
/// daemon, kept 30 s past the last request when no block of the host shows.
///
/// # Errors
///
/// Why the host's processes can't be read here.
pub fn request(app: &mut Tern, host: HostId) -> Result<(), String> {
	if hosts::on_this_machine(host) {
		return Procs::request_snapshot(app).map(|_| ()).ok_or_else(|| {
			tr!("widgets.procs.process_sampling_is_unavailable_on_this_platform").into_owned()
		});
	}
	renew(app, host);
	connect(app, host);
	let every = interval(app);
	let feed = app.procs.feeds.entry(host).or_default();
	if matches!(feed.source, Source::None) {
		return Err(
			feed.note.clone().unwrap_or_else(|| {
				tr!("widgets.procs.the_host_s_processes_can_t_be_read").into_owned()
			}),
		);
	}
	feed.requested = Some(feed.latest().map_or(1, |s| s.seq + 1));
	feed.run(true, every);
	feed.refresh();
	Ok(())
}

/// How long a sampler's first sample may stand alone before [`Rated`] asks
/// for a second.
const RATED_WAIT: Duration = Duration::from_secs(1);

/// A plugin's or Carly's wait for a sample with per-process rates: a
/// sampler's first sample reads every process's CPU as 0, and one over the
/// synthetic table takes a second only when asked.
#[derive(Default)]
pub struct Rated {
	/// When the first sample was first seen alone, and whether a second has
	/// been asked for since.
	alone: Option<(web_time::Instant, bool)>,
}

impl Rated {
	/// Whether host `host`'s latest sample carries rates (`seq` past 1);
	/// asks for a second ([`request`]) once the first has stood alone for
	/// [`RATED_WAIT`].
	pub fn ready(&mut self, app: &mut Tern, host: HostId, now: web_time::Instant) -> bool {
		match app.procs.latest_snapshot(host).map(|s| s.seq) {
			Some(seq) if seq > 1 => true,
			Some(_) => {
				let (seen, asked) = self.alone.get_or_insert((now, false));
				if !*asked && now.duration_since(*seen) >= RATED_WAIT {
					*asked = true;
					// Its failure shows as the caller's timeout.
					let _ = request(app, host);
				}
				false
			},
			None => false,
		}
	}
}

/// Polls background icon extraction, observes active executables, revokes
/// evicted/stale grants first, and grants ready application icons to `shared`.
#[cfg(all(native, windows))]
pub(in crate::view::procs) fn sync_view_app_icons(
	ui: &mut Document,
	icons: &mut icons::AppIcons,
	snap: Option<&stencil_procs::Snapshot>,
	granted: &mut HashMap<PathBuf, String>,
	shared: &Rc<RefCell<Shared>>,
	grant: &mut dyn FnMut(&mut Document, String, stencil_ui::ImageKey) -> Result<(), String>,
	revoke: &mut dyn FnMut(&mut Document, &str),
) {
	icons.poll(ui);
	let Some(snap) = snap else {
		return;
	};
	// Catalogued programs show their own tile, so they take no cache slot.
	let active: HashSet<&Path> = snap
		.procs
		.iter()
		.filter(|p| {
			crate::program::Program::of_process(&p.name, &p.cmd) == crate::program::Program::Other
		})
		.filter_map(|p| p.exe.as_deref())
		.collect();
	icons.observe_and_request(ui, &active);

	let stale: Vec<PathBuf> = granted
		.iter()
		.filter(|(exe, tok)| {
			icons
				.get(exe)
				.is_none_or(|(cur_tok, _)| cur_tok != tok.as_str())
		})
		.map(|(exe, _)| exe.clone())
		.collect();
	let mut revoked = Vec::new();
	for exe in stale {
		if let Some(tok) = granted.remove(&exe) {
			revoke(ui, &tok);
			revoked.push(exe);
		}
	}

	let mut newly_granted = Vec::new();
	for &exe in &active {
		if granted.contains_key(exe) {
			continue;
		}
		if let Some((token, img_key)) = icons.get(exe)
			&& grant(ui, token.to_owned(), img_key).is_ok()
		{
			let owned = exe.to_path_buf();
			granted.insert(owned.clone(), token.to_owned());
			newly_granted.push((owned, token.to_owned()));
		}
	}

	if !revoked.is_empty() || !newly_granted.is_empty() {
		let mut s = shared.borrow_mut();
		for exe in revoked {
			s.remove_app_icon(&exe);
		}
		for (exe, token) in newly_granted {
			s.set_app_icon(exe, token);
		}
	}
}

/// A sample or signal result, or a standalone lease opening or closing.
pub(super) fn subscribe(app: &mut Tern, owner: NodeId) {
	app.subscribe(owner, &[Capability::Procs], |app| {
		#[cfg(all(native, windows))]
		let icons_fresh = app.procs.icons.poll(&mut app.ui);
		#[cfg(not(all(native, windows)))]
		let icons_fresh = false;
		let standalone = app
			.procs
			.standalones
			.borrow()
			.iter()
			.any(|s| s.model.strong_count() == 0 || !app.procs.feeds.contains_key(&s.host));
		if standalone || icons_fresh || app.procs.feeds.values().any(Feed::fresh) {
			sync(app);
		}
	});
}

/// Gives the focused task-manager block's filter keyboard focus (⌘F); whether
/// one was focused.
pub fn focus_filter(app: &mut Tern) -> bool {
	let Some(view) = app
		.session
		.focus_id()
		.and_then(|id| app.stage.registered::<ProcsView>(id))
	else {
		return false;
	};
	let Some(filter) = view.part(&app.ui, ".pr-find input") else {
		return false;
	};
	app.ui.focus(filter);
	true
}

/// Copies task-manager block `id`'s selected rows (id, name, command line, one
/// per line); false when it has none selected or its filter holds focus.
pub fn copy(app: &mut Tern, id: u64) -> bool {
	let Some(view) = app.stage.registered::<ProcsView>(id) else {
		return false;
	};
	let filter = view.part(&app.ui, ".pr-find input");
	if filter.is_some() && app.ui.focused() == filter {
		return false;
	}
	if view.mirror.borrow().selected_count == 0 {
		return false;
	}
	dispatch_event(app, id, "procs", "click", json!({ "cmd": "copy" }));
	true
}

/// Copies formatted process lines to the clipboard and toasts how many rows
/// were copied.
fn copy_text(app: &mut Tern, text: &str, count: usize) -> bool {
	if text.is_empty() || count == 0 {
		return false;
	}
	app.ui.copy(text.to_owned());
	let what =
		tr!("widgets.procs.count_plural_one_copied_process_other_copied_processes", count = count,);
	stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, &what, "");
	true
}

/// The process to profile: the one selected in the focused task-manager
/// block (its host, id and name), where processes can be sampled.
pub fn profile_target(app: &Tern) -> Option<(HostId, u32, String)> {
	let id = app.session.focus_id().filter(|_| focused(app))?;
	if !profiles(id) {
		return None;
	}
	let t = app.stage.registered::<ProcsView>(id)?.picked_one()?;
	Some((hosts::host_of(id), t.pid, t.name))
}

/// Profiles block `id`'s process (`pid`, `name`) in a profile block beside it.
fn profile(app: &mut Tern, id: u64, pid: u32, name: &str) {
	if profiles(id) {
		super::profiler::record(app, hosts::host_of(id), pid, name);
	}
}

/// A process an action signals: its identity (an id the system has since
/// given another process is not it) and its name, only said back.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Target {
	/// Process ID on the block's host.
	pub pid:  u32,
	/// Display name shown in the confirmation dialog.
	pub name: String,
	/// Its birth ([`Proc::born`]); 0: not known.
	#[serde(default)]
	pub born: u64,
}

impl Target {
	/// `p` as a target.
	pub fn of(p: &Proc) -> Self {
		Self { pid: p.pid, name: p.name.clone(), born: p.born }
	}
}

/// What a quit confirmation ends ([`super::ask::quit`]).
pub enum Targets {
	/// These processes.
	Known(Vec<Target>),
}

impl Targets {
	/// How many processes.
	pub fn count(&self) -> usize {
		match self {
			Self::Known(targets) => targets.len(),
		}
	}

	/// The one process's id and name.
	pub fn one(&self) -> Option<(u32, &str)> {
		match self {
			Self::Known(targets) => match targets.as_slice() {
				[t] => Some((t.pid, t.name.as_str())),
				_ => None,
			},
		}
	}

	/// Whether process `pid` (Tern's own) is among them.
	pub fn holds(&self, pid: u32) -> bool {
		match self {
			Self::Known(targets) => targets.iter().any(|t| t.pid == pid),
		}
	}
}

/// Ends confirmed `targets` on host `host` with `sig`.
pub fn confirmed(app: &mut Tern, host: HostId, targets: Targets, sig: Signal) {
	match targets {
		Targets::Known(targets) => signal(app, host, targets, sig),
	}
}

/// Asks whether to quit (`force`: force quit) `targets` in block `id`
/// ([`super::ask::quit`]; the phone's sheet for one, with its helpers).
fn ask_quit(app: &mut Tern, id: u64, targets: Vec<Target>, helpers: Vec<Target>, force: bool) {
	if targets.is_empty() {
		return;
	}
	if let [first] = targets.as_slice()
		&& super::phone::on(app)
	{
		confirm_quit(app, id, first, &helpers, force);
		return;
	}
	super::ask::quit(app, hosts::host_of(id), Targets::Known(targets), force);
}

/// Sends `sig` to each of `targets` on host `host`, each only while its id
/// still names it: here at once, on a remote host through its daemon, which
/// answers how it went ([`report`]). Its sampler samples again at once.
pub fn signal(app: &mut Tern, host: HostId, targets: Vec<Target>, sig: Signal) {
	let _span =
		tracing::debug_span!("process_signal", host, count = targets.len(), kind = ?sig).entered();
	if hosts::on_this_machine(host) {
		let results: Vec<_> = targets
			.into_iter()
			.map(|t| {
				let who = stencil_procs::Identity { pid: t.pid, born: t.born };
				(t.pid, t.name, live::signal(who, sig).err())
			})
			.collect();
		report(app, sig, &results);
		if let Some(feed) = app.procs.feeds.get(&host) {
			feed.refresh();
		}
		return;
	}
	// The same id here is another process: only the host may signal it,
	// through a session with its daemon (kept a while for the answer, which
	// samples nothing unless a block of it shows here).
	renew(app, host);
	connect(app, host);
	if let Some(Source::Daemon(session)) = app.procs.feeds.get(&host).map(|f| &f.source) {
		session.signal(
			sig,
			targets
				.into_iter()
				.map(|t| (t.pid, t.name, t.born))
				.collect(),
		);
		return;
	}
	let name = app
		.session
		.host(host)
		.map_or_else(|| tr!("widgets.procs.the_host").into_owned(), |h| h.name.clone());
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("widgets.procs.couldn_t_signal_the_processes"),
		&tr!("widgets.procs.can_t_be_reached", name = stencil_i18n::Arg::display(&name)),
	);
}

/// Says how signaling went (`results`: id, name and the error, if any):
/// one toast for what succeeded, one for each failure.
fn report(app: &mut Tern, sig: Signal, results: &[(u32, String, Option<std::io::Error>)]) {
	let mut done = Vec::new();
	let mut failed = Vec::new();
	for (pid, name, error) in results {
		match error {
			None => done.push(name.as_str()),
			Some(err) => failed.push((name.as_str(), *pid, err)),
		}
	}
	// The outcome, felt on the phone; a process page whose process was
	// ended goes back to the list.
	let ended: Vec<u32> = results
		.iter()
		.filter(|(_, _, error)| error.is_none())
		.map(|(pid, ..)| *pid)
		.collect();
	if matches!(sig, Signal::Terminate | Signal::Kill) {
		self::ended(app, &ended);
	}
	let feel = if failed.is_empty() {
		super::touch::Haptic::Success
	} else {
		super::touch::Haptic::Error
	};
	super::touch::haptic(app, feel);
	let verb = match sig {
		Signal::Terminate => tr!("widgets.procs.quit_3"),
		Signal::Kill => tr!("widgets.procs.force_quit_3"),
		Signal::Stop => tr!("widgets.procs.stopped"),
		Signal::Continue => tr!("widgets.procs.continued"),
		Signal::Interrupt => tr!("widgets.procs.interrupted"),
		Signal::Hangup => tr!("widgets.procs.hung_up"),
	};
	match done.as_slice() {
		[] => {},
		[one] => {
			stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, &format!("{verb} “{one}”"), "");
		},
		many => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Success,
			&tr!(
				"widgets.procs.processes_2",
				verb = stencil_i18n::Arg::display(&verb),
				value = stencil_i18n::Arg::display(&(many.len())),
			),
			&many.join(", "),
		),
	}
	for (name, pid, err) in failed {
		if err.kind() != std::io::ErrorKind::NotFound {
			tracing::warn!(pid, error = %err, "cannot signal process");
		}
		let why = match err.kind() {
			std::io::ErrorKind::NotFound => tr!("widgets.procs.it_already_exited").into_owned(),
			std::io::ErrorKind::PermissionDenied => {
				tr!("widgets.procs.it_belongs_to_another_user_ending_it_needs_administrato")
					.into_owned()
			},
			std::io::ErrorKind::Unsupported => {
				tr!("widgets.procs.this_system_can_t_send_that_signal").into_owned()
			},
			_ => err.to_string(),
		};
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!(
				"widgets.procs.couldn_t_signal",
				name = stencil_i18n::Arg::display(&name),
				pid = stencil_i18n::Arg::display(&pid),
			),
			&why,
		);
	}
}

/// The row menu at (`x`, `y`) over the targets `ui.luau` sent in `v`.
fn row_menu(app: &mut Tern, id: u64, v: &Json, x: f32, y: f32) {
	let Some(first) = v.get("first") else {
		return;
	};
	let Some(pid) = first
		.get("pid")
		.and_then(Json::as_u64)
		.and_then(|n| u32::try_from(n).ok())
	else {
		return;
	};
	let Some(name) = first.get("name").and_then(Json::as_str).map(str::to_owned) else {
		return;
	};
	let count = v.get("count").and_then(Json::as_u64).unwrap_or(0);
	if count == 0 {
		return;
	}
	let one = count == 1;
	let stopped = v.get("stopped").and_then(Json::as_bool).unwrap_or_default();
	// A remote host's executable is no path here.
	let exe = first
		.get("exe")
		.and_then(Json::as_str)
		.filter(|_| one && hosts::on_this_machine(hosts::host_of(id)))
		.map(std::path::PathBuf::from);
	let cmd = first
		.get("cmd")
		.and_then(Json::as_str)
		.unwrap_or_default()
		.to_owned();
	let targets = parse_targets(v);
	let helpers = parse_helpers(v);
	let mut items = Vec::new();
	if one && profiles(id) {
		let p_name = name.clone();
		items.push(
			MenuItem::new(tr!("widgets.procs.profile"))
				.lead(Icon::Flame)
				.sub(tr!(
					"widgets.procs.s",
					value = stencil_i18n::Arg::display(&(super::profiler::SECONDS))
				))
				.on_click(move |doc| {
					let p_name = p_name.clone();
					super::defer(doc, move |app| profile(app, id, pid, &p_name));
				}),
		);
	}
	if !cfg!(windows) {
		let sig = if stopped {
			Signal::Continue
		} else {
			Signal::Stop
		};
		let targets = targets.clone();
		items.push(
			MenuItem::new(if stopped {
				tr!("widgets.procs.continue")
			} else {
				tr!("widgets.procs.stop")
			})
			.lead(if stopped { Icon::Play } else { Icon::Pause })
			.on_click(move |doc| {
				let targets = targets.clone();
				super::defer(doc, move |app| {
					signal(app, hosts::host_of(id), targets, sig);
				});
			}),
		);
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	// Quit and Force Quit end the menu, as their own group.
	let quits = [
		MenuItem::new(if one {
			tr!("widgets.procs.quit_2")
		} else {
			tr!("widgets.procs.quit_processes")
		})
		.lead(Icon::X)
		.sub(menus::spelled("backspace"))
		.on_click({
			let targets = targets.clone();
			let helpers = helpers.clone();
			move |doc| {
				let targets = targets.clone();
				let helpers = helpers.clone();
				super::defer(doc, move |app| ask_quit(app, id, targets, helpers, false));
			}
		}),
		MenuItem::new(if one {
			tr!("widgets.procs.force_quit_2")
		} else {
			tr!("widgets.procs.force_quit_processes")
		})
		.lead(Icon::Bolt)
		.sub(menus::spelled("cmd+backspace"))
		.on_click({
			let targets = targets.clone();
			move |doc| {
				let targets = targets.clone();
				let helpers = helpers.clone();
				super::defer(doc, move |app| ask_quit(app, id, targets, helpers, true));
			}
		}),
	];
	items.push(
		MenuItem::new(if one {
			tr!("widgets.procs.copy_row")
		} else {
			tr!("widgets.procs.copy_rows")
		})
		.lead(Icon::Copy)
		.sub(if cfg!(native) {
			menus::keycaps(super::commands::Command::Copy)
		} else {
			menus::spelled("cmd+c")
		})
		.on_click(move |doc| {
			super::defer(doc, move |app| {
				dispatch_event(app, id, "procs", "click", json!({ "cmd": "copy" }));
			});
		}),
	);
	if one {
		items.push(
			MenuItem::new(tr!("widgets.procs.copy_pid"))
				.lead(Icon::Hash)
				.on_click(move |doc| {
					doc.copy(pid.to_string());
				}),
		);
		if !cmd.is_empty() {
			items.push(
				MenuItem::new(tr!("widgets.procs.copy_command_line"))
					.lead(Icon::Terminal)
					.on_click(move |doc| doc.copy(cmd.clone())),
			);
		}
	}
	if let Some(exe) = exe {
		items.push(
			MenuItem::new(stencil_platform::reveal_label())
				.lead(Icon::FolderGo)
				.on_click(move |doc| {
					let exe = exe.clone();
					super::defer(doc, move |app| app.system.reveal_path(exe));
				}),
		);
	}
	items.push(MenuItem::separator());
	let filter_to = tr!("widgets.procs.filter_to", name = stencil_i18n::Arg::display(&name));
	items.push(
		MenuItem::new(filter_to)
			.lead(Icon::Funnel)
			.on_click(move |doc| {
				let name = name.clone();
				super::defer(doc, move |app| set_query(app, id, &name));
			}),
	);
	items.push(MenuItem::separator());
	items.extend(quits);
	menus::open_at(app, x, y, items);
}

/// The update interval menu at (`x`, `y`): every interval offered, a check
/// on the one sampling.
fn speed_menu(app: &mut Tern, x: f32, y: f32) {
	let items = INTERVALS
		.iter()
		.enumerate()
		.map(|(i, &ms)| {
			let mut item = MenuItem::new(tr!(
				"widgets.procs.every",
				value = stencil_i18n::Arg::display(&(every_label(ms))),
			))
			.on_click(move |doc| {
				super::defer(doc, move |app| {
					app.procs.interval = i;
					super::touch::haptic(app, super::touch::Haptic::Selection);
					sync(app);
				});
			});
			if i == app.procs.interval {
				item = item.lead(Icon::Check);
			}
			item
		})
		.collect();
	menus::open_at(app, x, y, items);
}

/// The sort menu at (`x`, `y`) (the phone's sort chip): the columns, a
/// check on the sorted one with its order.
fn sort_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	let block = app
		.session
		.pane(id)
		.and_then(Pane::procs)
		.copied()
		.unwrap_or_default();
	let items = Column::ALL
		.into_iter()
		.map(|column| {
			let mut item = MenuItem::new(col_label(column).trim_start_matches("% "))
				.on_click(move |doc| super::defer(doc, move |app| sort(app, id, column)));
			if column == block.sort {
				item = item
					.lead(Icon::Check)
					.sub(if block.descending { "↓" } else { "↑" });
			}
			item
		})
		.collect();
	menus::open_at(app, x, y, items);
}

/// Sorts block `id` by `column` (again: the other way).
fn sort(app: &mut Tern, id: u64, column: Column) {
	app.session.sort_procs(id, column);
	super::touch::haptic(app, super::touch::Haptic::Selection);
	app.render();
}

/// Shows block `id` as a tree (`tree`) or a list.
fn set_tree(app: &mut Tern, id: u64, tree: bool) {
	if app
		.session
		.pane(id)
		.and_then(Pane::procs)
		.is_some_and(|b| b.tree == tree)
	{
		return;
	}
	app.session.set_procs_tree(id, tree);
	super::touch::haptic(app, super::touch::Haptic::Selection);
	app.render();
}

/// Filters block `id`'s rows by `text`; the renderer's field follows.
fn set_query(app: &mut Tern, id: u64, text: &str) {
	let Some(view) = app.stage.registered_mut::<ProcsView>(id) else {
		return;
	};
	view.filter = (view.filter.0 + 1, text.to_owned());
	resync(app, id);
	dispatch_event(app, id, "procs", "click", json!({ "cmd": "filter", "text": text }));
}

/// Pushes process `pid`'s page over block `id`'s list (`procs page`, as the
/// phone's tap on its row does); the phone's top bar goes back
/// ([`phone_pop`]).
#[cfg(native)]
fn open_page(app: &mut Tern, id: u64, pid: u32) {
	if !super::phone::on(app) {
		return;
	}
	dispatch_event(app, id, "procs", "click", json!({ "cmd": "page", "pid": pid }));
	app.render();
}

/// Closes block `id`'s process page: the list shows as it was.
fn close_page(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered_mut::<ProcsView>(id) else {
		return;
	};
	if view.page.take().is_some() {
		view.pops += 1;
		view.mirror.borrow_mut().page = None;
		resync(app, id);
		dispatch_event(app, id, "procs", "click", json!({ "cmd": "pop_page" }));
		app.render();
	}
}

/// Processes `pids` were ended: pages showing them go back to the list.
fn ended(app: &mut Tern, pids: &[u32]) {
	let ids: Vec<u64> = app
		.stage
		.registered_views::<ProcsView>()
		.filter(|v| v.page.as_ref().is_some_and(|(pid, _)| pids.contains(pid)))
		.map(|v| v.id)
		.collect();
	for id in ids {
		close_page(app, id);
	}
}

/// Copies a process page's command line.
fn copy_line(app: &mut Tern, line: &str) {
	if line.is_empty() {
		return;
	}
	app.ui.copy(line.to_owned());
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Success,
		&tr!("widgets.procs_phone.copied_the_command_line"),
		"",
	);
}

/// Asks whether to quit (`force`: force quit) process `first` of block `id`
/// and its `helpers` (nearest first), in the phone's sheet that says how many
/// go: Quit, and Force Quit in red.
fn confirm_quit(app: &mut Tern, id: u64, first: &Target, helpers: &[Target], force: bool) {
	use super::phone_sheet::{self, Row, Spec};

	let own = own(id);
	let pid = first.pid;
	let name = first.name.clone();
	let mut targets: Vec<Target> = helpers
		.iter()
		.filter(|h| Some(h.pid) != own)
		.cloned()
		.collect();
	let helpers = targets.len();
	// The helpers go first, the deepest first, so none is gone before its
	// signal arrives.
	targets.reverse();
	targets.push(first.clone());
	let host = hosts::host_of(id);
	let scope = match helpers {
		0 => tr!("widgets.procs_phone.pid", pid = stencil_i18n::Arg::display(&pid)),
		1 => tr!("widgets.procs_phone.pid_and_its_helper", pid = stencil_i18n::Arg::display(&pid)),
		n => tr!(
			"widgets.procs_phone.pid_and_its_helpers",
			pid = stencil_i18n::Arg::display(&pid),
			n = stencil_i18n::Arg::display(&n),
		),
	};
	let message = if own == Some(pid) {
		tr!("widgets.procs_phone.this_is_tern_itself_this_window_closes").into_owned()
	} else if force {
		tr!(
			"widgets.procs_phone.ends_at_once_sigkill_without_saving_anything",
			scope = stencil_i18n::Arg::display(&scope),
		)
	} else {
		tr!(
			"widgets.procs_phone.asks_to_exit_sigterm_unsaved_work_in_may_be_lost",
			scope = stencil_i18n::Arg::display(&scope),
			name = stencil_i18n::Arg::display(&name),
		)
	};
	let title = if force {
		tr!("widgets.procs_phone.force_quit", name = stencil_i18n::Arg::display(&name))
	} else {
		tr!("widgets.procs_phone.quit_2", name = stencil_i18n::Arg::display(&name))
	};
	let spec = Spec::new(title).confirm().class("pr-quit");
	phone_sheet::open(app, spec, move |app, parts| {
		let ui = &mut app.ui;
		stencil_ui::ui!(retain ui, parts.page => <p class="pr-qmsg">{message}</p>);
		let group = phone_sheet::group(ui, parts.foot, &tr!("widgets.procs_phone.quit"));
		let go = move |sig: Signal| {
			let targets = targets.clone();
			move |doc: &mut Document| {
				let targets = targets.clone();
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					signal(app, host, targets, sig);
				});
			}
		};
		if !force {
			Row::new(tr!("widgets.procs_phone.quit"))
				.icon(Icon::X)
				.key("quit")
				.on_click(go(Signal::Terminate))
				.mount(ui, group);
		}
		Row::new(tr!("widgets.procs_phone.force_quit_sigkill"))
			.icon(Icon::Bolt)
			.key("force")
			.destructive()
			.on_click(go(Signal::Kill))
			.mount(ui, group);
	});
}

/// Pauses or resumes sampling.
fn toggle_paused(app: &mut Tern) {
	app.procs.paused = !app.procs.paused;
	super::touch::haptic(app, super::touch::Haptic::Selection);
	if !app.procs.paused {
		for feed in app.procs.feeds.values() {
			feed.refresh();
		}
	}
	sync(app);
}

/// A `procs` world command: drives task-manager blocks.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Opens a task-manager block beside the focused pane.
	///
	/// Settles once its first sample shows.
	#[op("procs open")]
	Open,
	/// Sorts the focused task-manager block by a column.
	///
	/// The column it already sorts by sorts the other way.
	#[op("procs sort {column}")]
	Sort(Column),
	/// Shows the focused task-manager block's processes as a tree or a list.
	#[op("procs tree {on}")]
	Tree(OnOff),
	/// Filters the focused task-manager block's rows by text.
	///
	/// No text clears the filter.
	#[op("procs filter {text...}")]
	Filter(String),
	/// Selects the focused task-manager block's row of this process (Tern's
	/// own, whatever else of its name runs; the synthetic table's Tern in a
	/// headless run).
	#[op("procs select self")]
	SelectSelf,
	/// Selects the focused task-manager block's first row of a process name.
	#[op("procs select {name}")]
	Select(String),
	/// Opens the row menu over the focused task-manager block's selection.
	#[op("procs menu")]
	Menu,
	/// Asks to quit the focused task-manager block's selected processes.
	///
	/// `force` asks to force quit them.
	#[op("procs quit [force]")]
	Quit {
		/// Force quit (SIGKILL) rather than quit (SIGTERM).
		force: bool,
	},
	/// Pushes the process page of the focused task-manager block's
	/// selected process (the phone's tap on its row).
	#[op("procs page")]
	Page,
	/// Swipes the focused task-manager block's selected row left with a
	/// finger, from its center as laid out, past the reveal and short of the
	/// commit (the phone's native row swipe): it rests open on Quit and
	/// Force.
	#[op("procs swipe")]
	Swipe,
	/// Samples every so many milliseconds (500, 1000, 2000 or 5000).
	#[op("procs interval {ms}")]
	Interval(u64),
	/// Samples the focused task-manager block's machine now.
	///
	/// Settles once the block shows that sample. Headless runs show the
	/// synthetic process table, sampled only when a block opens and on this
	/// command, whatever the interval.
	#[op("procs sample")]
	Sample,
}

impl Script {
	/// Runs it on the focused task-manager block (`open`: a new one).
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		const SETTLED_MS: f64 = 450.0;
		if *self == Self::Open {
			open(app);
			return Ok(Settle::Until { done: sampled, then: SETTLED_MS });
		}
		let id = app
			.session
			.focus_id()
			.filter(|_| focused(app))
			.ok_or_else(|| {
				CommandError::Failed(tr!("widgets.procs.no_task_manager_block_has_focus").into_owned())
			})?;
		match self {
			Self::Open => {},
			Self::Sort(column) => app.session.sort_procs(id, *column),
			Self::Tree(on) => app.session.set_procs_tree(id, on.on()),
			Self::Filter(text) => set_query(app, id, text),
			Self::Select(_) | Self::SelectSelf => {
				let own = stencil_procs::own_pid();
				let Some(view) = app.stage.registered::<ProcsView>(id) else {
					return Err(CommandError::Failed(tr!("widgets.procs.no_sample_yet").into_owned()));
				};
				let mirror = view.mirror.borrow();
				if !mirror.sampled {
					return Err(CommandError::Failed(tr!("widgets.procs.no_sample_yet").into_owned()));
				}
				let pid = mirror
					.rows
					.iter()
					.find(|r| match self {
						Self::Select(name) => r.name == *name,
						_ => r.pid == own,
					})
					.map(|r| r.pid)
					.ok_or_else(|| {
						CommandError::Failed(match self {
							Self::Select(name) => {
								tr!("widgets.procs.unknown_row", name = format!("{name:?}"))
							},
							_ => tr!("widgets.procs.no_row_is_this_process").into_owned(),
						})
					})?;
				drop(mirror);
				dispatch_event(app, id, "procs", "click", json!({ "cmd": "select", "pid": pid }));
			},
			Self::Menu => {
				app.render();
				let list = app
					.stage
					.registered::<ProcsView>(id)
					.and_then(|v| v.part(&app.ui, ".pr-list"));
				let r = list.map_or_default(|l| app.ui.rect(l).raw());
				dispatch_event(
					app,
					id,
					"procs",
					"click",
					json!({ "cmd": "menu", "x": r.x + r.w * 0.4, "y": r.y + 40.0 }),
				);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Quit { force } => {
				dispatch_event(app, id, "procs", "click", json!({ "cmd": "quit", "force": *force }));
			},
			Self::Swipe => {
				let pid = app
					.stage
					.registered::<ProcsView>(id)
					.and_then(ProcsView::picked_one)
					.map(|t| t.pid)
					.ok_or_else(|| {
						CommandError::Failed(tr!("widgets.procs.select_one_process_first").into_owned())
					})?;
				swipe_row(app, id, pid)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Page => {
				let pid = app
					.stage
					.registered::<ProcsView>(id)
					.and_then(ProcsView::picked_one)
					.map(|t| t.pid)
					.ok_or_else(|| {
						CommandError::Failed(tr!("widgets.procs.select_one_process_first").into_owned())
					})?;
				open_page(app, id, pid);
			},
			Self::Interval(ms) => {
				app.procs.interval = INTERVALS.iter().position(|i| i == ms).ok_or_else(|| {
					CommandError::Failed(tr!(
						"widgets.procs.no_interval_of_ms",
						ms = stencil_i18n::Arg::display(&ms),
					))
				})?;
				sync(app);
			},
			Self::Sample => {
				let feed = app.procs.feeds.get(&hosts::host_of(id)).ok_or_else(|| {
					CommandError::Failed(tr!("widgets.procs.no_sample_yet").into_owned())
				})?;
				let awaited = feed.latest().map_or(1, |s| s.seq + 1);
				feed.refresh();
				app.procs.awaited = awaited;
				return Ok(Settle::Until { done: resampled, then: SETTLED_MS });
			},
		}
		app.render();
		Ok(Settle::After(SETTLED_MS))
	}
}

/// Whether the focused task-manager block shows the sample `procs sample`
/// asked for.
#[cfg(native)]
fn resampled(app: &Tern) -> bool {
	app.session
		.focus_id()
		.and_then(|id| app.stage.registered::<ProcsView>(id))
		.is_some_and(|v| {
			v.shared
				.borrow()
				.snap
				.as_ref()
				.is_some_and(|s| s.seq >= app.procs.awaited)
		})
}

/// Whether the focused task-manager block shows a sample.
#[cfg(native)]
fn sampled(app: &Tern) -> bool {
	app.session
		.focus_id()
		.and_then(|id| app.stage.registered::<ProcsView>(id))
		.is_some_and(|v| v.mirror.borrow().sampled)
}

/// Swipes block `id`'s row of process `pid` left with a finger, from the
/// center of the row as laid out: far enough to rest open (past the 160px
/// reveal), short of the commit (60% of its width).
#[cfg(native)]
fn swipe_row(app: &mut Tern, id: u64, pid: u32) -> Result<(), CommandError> {
	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton, PointerType};

	let row = app
		.stage
		.registered::<ProcsView>(id)
		.and_then(|v| v.part(&app.ui, &format!(".pr-row[data-pid=\"{pid}\"]")))
		.ok_or_else(|| {
			CommandError::Failed(tr!("widgets.procs.no_row_is_this_process").into_owned())
		})?;
	let r = app.ui.rect(row).raw();
	let start = r.center();
	let dx = -(r.w * 0.45).max(170.0).min(r.w * 0.58);
	let pointer = Pointer { kind: PointerType::Touch, id: 7, pressure: 1.0, ..Pointer::MOUSE };
	let (mods, button) = (Modifiers::default(), PointerButton::Primary);
	app.ui.handle_input(InputEvent::PointerDown {
		x: start.x,
		y: start.y,
		button,
		clicks: 1,
		pointer,
		mods,
	});
	const STEPS: u8 = 8;
	for step in 1..=STEPS {
		let t = f32::from(step) / f32::from(STEPS);
		app.ui.handle_input(InputEvent::PointerMove {
			x: start.x + dx * t,
			y: start.y,
			pointer,
			mods,
		});
	}
	app.ui.handle_input(InputEvent::PointerUp {
		x: start.x + dx,
		y: start.y,
		button,
		pointer,
		mods,
	});
	Ok(())
}

/// Reads a capped process inventory of host `host` from its background
/// sampler ([`request`]).
pub fn inspect(app: &mut Tern, host: HostId, caps: &super::read::Caps) -> serde_json::Value {
	use serde_json::json;

	let machine = if hosts::on_this_machine(host) {
		app.session.hosts().iter().find(|h| h.is_local())
	} else {
		app.session.host(host)
	}
	.map(|h| h.name.as_str());
	let Some(snapshot) = app.procs.latest_snapshot(host) else {
		return json!({
			"supported": stencil_procs::SUPPORTED,
			"sampled": false,
			"processes": [],
		});
	};
	let totals = json!({
		"cpu": snapshot.totals.cpu,
		"cores": snapshot.totals.cores,
		"memory_used": snapshot.totals.memory_used,
		"memory_total": snapshot.totals.memory_total,
		"swap_used": snapshot.totals.swap_used,
		"swap_total": snapshot.totals.swap_total,
		"gpu": snapshot.totals.gpu,
		"load": snapshot.totals.load,
		"uptime": snapshot.totals.uptime,
	});
	let mut processes: Vec<_> = snapshot.procs.iter().collect();
	processes.sort_by(|a, b| {
		b.cpu
			.total_cmp(&a.cpu)
			.then_with(|| b.memory.cmp(&a.memory))
			.then_with(|| a.pid.cmp(&b.pid))
	});
	let total = processes.len();
	let from = caps.from.unwrap_or(1).saturating_sub(1).min(total);
	fn clip(text: &str, remaining: &mut usize) -> String {
		let text = super::read::prefix(text, *remaining).to_owned();
		*remaining = remaining.saturating_sub(text.chars().count());
		text
	}
	let mut text_remaining = caps.chars;
	let rows: Vec<_> = processes
		.into_iter()
		.skip(from)
		.take(caps.rows)
		.map(|process| {
			let name = clip(&process.name, &mut text_remaining);
			let executable = process
				.exe
				.as_ref()
				.map(|path| clip(&path.to_string_lossy(), &mut text_remaining));
			let user = process
				.user
				.as_deref()
				.map(|user| clip(user, &mut text_remaining));
			let mut command = Vec::new();
			for arg in process.cmd.iter().take(caps.nodes) {
				if text_remaining == 0 {
					break;
				}
				command.push(clip(arg, &mut text_remaining));
			}
			json!({
				"pid": process.pid,
				"parent": process.parent,
				"name": name,
				"executable": executable,
				"command": command,
				"user": user,
				"state": format!("{:?}", process.state).to_lowercase(),
				"cpu": process.cpu,
				"memory": process.memory,
				"gpu": process.gpu,
				"gpu_memory": process.gpu_memory,
				"threads": process.threads,
				"started": process.started,
			})
		})
		.collect();
	json!({
		"supported": true,
		"sampled": true,
		"machine": machine,
		"totals": totals,
		"first": from + 1,
		"total": total,
		"more": total.saturating_sub(from + rows.len()),
		"processes": rows,
	})
}

/// Reads the displayed process arrangement and the latest machine sample
/// mirrored from `ui.luau`.
pub fn read(app: &Tern, id: u64, caps: &super::read::Caps) -> serde_json::Value {
	let Some(view) = app.stage.registered::<ProcsView>(id) else {
		return json!({ "sampled": false, "rows": [] });
	};
	read_mirror(&view.mirror.borrow(), caps)
}

/// Formats `m` (synced by `ui.luau`) for the `procs` read capability, capped
/// by `caps`.
fn read_mirror(m: &ProcsMirror, caps: &super::read::Caps) -> Json {
	if !m.sampled {
		return json!({ "sampled": false, "rows": [] });
	}
	let from = caps.from.unwrap_or(1).saturating_sub(1).min(m.rows.len());
	let rows: Vec<Json> = m
		.rows
		.iter()
		.skip(from)
		.take(caps.rows)
		.map(|r| {
			json!({
				"pid": r.pid, "parent": r.parent, "name": super::read::prefix(&r.name, caps.chars),
				"user": r.user.as_deref().map(|s| super::read::prefix(s, caps.chars)),
				"state": r.state,
				"cpu": r.cpu, "memory": r.memory, "threads": r.threads, "depth": r.depth,
			})
		})
		.collect();
	let mut value = json!({
		"sampled": m.sampled,
		"sort": m.sort, "descending": m.descending,
		"tree": m.tree, "filter": super::read::prefix(&m.filter, caps.chars),
		"selected": m.selected,
		"selected_count": m.selected_count,
		"first": from + 1,
		"total": m.total,
		"more": m.total.saturating_sub(from + rows.len()),
		"rows": rows,
	});
	if let Some(t) = &m.totals {
		value["totals"] = json!({
			"cpu": t.cpu, "cores": t.cores,
			"memory_used": t.memory_used, "memory_total": t.memory_total,
			"swap_used": t.swap_used, "swap_total": t.swap_total, "load": t.load,
		});
	}
	value
}

/// Every task-manager block's view for `state.task_manager_blocks[]`:
/// arrangement, filter, rows shown, the selection and the pushed page.
pub fn state(app: &Tern) -> Json {
	let blocks: Vec<Json> = app
		.stage
		.registered_views::<ProcsView>()
		.map(|view| {
			let m = view.mirror.borrow();
			json!({
				"id": view.id,
				"sort": m.sort,
				"descending": m.descending,
				"tree": m.tree,
				"filter": m.filter,
				"rows": m.total,
				"selected": m.selected,
				"selected_count": m.selected_count,
				"sampled": m.sampled,
				"page": view.page.as_ref().map(|(pid, _)| *pid),
			})
		})
		.collect();
	json!({
		"blocks": blocks,
		"paused": app.procs.paused,
		"interval_ms": INTERVALS[app.procs.interval],
		"seq": app.procs.feeds.get(&hosts::LOCAL).and_then(|f| f.snapshot.as_ref()).map(|s| s.seq),
	})
}

/// The phone's levels above where block `id` is
/// ([`super::phone_nav`]), root first: "Processes" under a process page.
pub fn phone_crumbs(app: &Tern, id: u64) -> Vec<super::phone_nav::Crumb> {
	match phone_page(app, id) {
		Some(_) => {
			vec![super::phone_nav::Crumb { label: String::from(crate::session::procs::TITLE) }]
		},
		None => Vec::new(),
	}
}

/// The name of the process whose page block `id` shows on the phone.
pub fn phone_page(app: &Tern, id: u64) -> Option<String> {
	let view = app.stage.registered::<ProcsView>(id)?;
	view.page.as_ref().map(|(_, name)| name.clone())
}

/// Goes up `levels` of block `id`'s [`phone_crumbs`].
pub fn phone_pop(app: &mut Tern, id: u64, levels: usize) {
	if levels > 0 {
		close_page(app, id);
	}
}

#[cfg(test)]
mod tests {
	use super::{MirrorRow, ProcsMirror, SCOPE, SHEET, Script, read_mirror};

	#[cfg(hosts)]
	#[test]
	fn a_browser_read_returns_as_many_rows_as_a_read_may_without_the_table() {
		let rows = (1..=500)
			.map(|pid| MirrorRow {
				pid,
				name: String::from("p"),
				state: String::from("running"),
				..MirrorRow::default()
			})
			.collect();
		let mirror = ProcsMirror {
			sampled: true,
			sort: String::from("cpu"),
			descending: true,
			total: 700,
			rows,
			..ProcsMirror::default()
		};
		let caps = crate::view::read::Caps::clamp(&serde_json::json!({ "rows": 9999 }));
		assert_eq!(caps.rows, 500, "the most a read may ask");
		let read = read_mirror(&mirror, &caps);
		assert_eq!(read["rows"].as_array().map(Vec::len), Some(500));
		assert_eq!(read["total"], 700);
		assert_eq!(read["more"], 200, "the rest is said, not sent");
	}

	#[test]
	fn the_scoped_sheet_parses_whole() {
		let mut doc = stencil_ui::Document::new();
		let errors = doc.add_component_sheet(SCOPE, &SHEET);
		assert!(errors.is_empty(), "{errors:?}");
	}

	#[test]
	fn world_commands_print_back_as_they_parse() {
		for text in [
			"procs open",
			"procs sort memory",
			"procs tree on",
			"procs filter node",
			"procs filter",
			"procs select self",
			"procs select zsh",
			"procs select \"Google Chrome\"",
			"procs menu",
			"procs quit",
			"procs quit force",
			"procs page",
			"procs swipe",
			"procs interval 500",
		] {
			let script: Script = text.parse().expect(text);
			assert_eq!(script.to_string(), text);
		}
		let quoted = "procs filter \"node\"".parse::<Script>();
		assert_eq!(quoted, Ok(Script::Filter(String::from("node"))));
		assert!("procs sort size".parse::<Script>().is_err(), "only the columns it names");
	}

	#[test]
	fn labels_provide_platform_shortcut_keycaps() {
		let v = super::labels();
		let title = |key: &str| v["labels"][key].as_str().expect("a title").to_owned();
		if cfg!(any(target_os = "windows", target_os = "linux", target_os = "android")) {
			assert_eq!(v["keys"]["quit"], serde_json::json!(["Backspace"]));
			assert_eq!(v["keys"]["forceQuit"], serde_json::json!(["Ctrl", "Backspace"]));
			assert!(title("quitTitle").ends_with("  Backspace"));
			assert!(title("forceQuitTitle").ends_with("  Ctrl+Backspace"));
		} else {
			assert_eq!(v["keys"]["quit"], serde_json::json!(["⌫"]));
			assert_eq!(v["keys"]["forceQuit"], serde_json::json!(["⌘", "⌫"]));
			assert!(title("quitTitle").ends_with("  ⌫"));
			assert!(title("forceQuitTitle").ends_with("  ⌘⌫"));
		}
	}
}

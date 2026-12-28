//! `ABHost` as the app's web engine (macOS and Windows,
//! `STENCIL_WEBKIT=agent`): the headless browser host of the installed WPE
//! WebKit (`~/.o2/lib/abkit`, [`wpe::host`]) runs as a child process, started
//! shortly after the app's launch ([`start_ahead`]) or else with the first web
//! view, and each web view is one of its blocks. The engine,
//! its helper processes and its GLib loop are the host's; this process holds no
//! part of them.
//!
//! The host is driven over its standard streams ([`wire`]): requests go to
//! its input through a writer thread, a reader thread hands its answers to
//! the main thread ([`drain`]), and what it writes to its standard error is
//! logged. Closing its input tells it to exit, which the system does when
//! the app ends. A host that exits (it crashed, or something ended it to
//! update ABKit) fails every page
//! ([`WebViewEvent::Failed`](crate::WebViewEvent::Failed)); the next page
//! opened starts another ([`Host::get`]). ABKit that proves unable to serve
//! (no host starts, one ends before it comes up, one is older than the app
//! needs ([`wire::REVISION`]) or cannot present the app's pages, or
//! [`ENDS`] hosts ended) starts no more hosts ([`verdict`]):
//! the app's pages are another engine's from then on.
//!
//! A shown page is presented ([`Channel`]). macOS: the host's web processes
//! draw its frames into `IOSurface`s, which arrive over a Mach channel
//! (`mach`, a service per host, read by a thread of its own), which shows
//! each on its page's screen as it comes (`frames`), without copies and
//! without waiting for the main thread (frames the main thread grabs or holds
//! go to the page's presenter as
//! [`Frame::IoSurface`](super::engine::Frame::IoSurface)); the buffers a
//! frame replaces go back the same way, and so do
//! the display's refreshes while a presented page is visible, which pace
//! the host's pages ([`Clock`]). Windows: the page's web process draws
//! straight into the page's window ([`Page::present_into`]), pacing itself;
//! nothing comes back, so a still of the page is the host's capture
//! ([`Page::still`]). A host that cannot present that way gives ABKit up.
//!
//! A [`Page`] is to its host what the in-process engines' pages are: it
//! reports through the same events, takes the same input (as the host's
//! `input` steps) and, driven, answers the same calls ([`calls`]) with the
//! host's ops instead of scripts of the app's. A new page takes up a block
//! opened ahead of it, or the parked page of a web view that went showing
//! its address ([`pool`]).

#[cfg(feature = "webview-drive")]
mod calls;
#[cfg(target_os = "macos")]
mod frames;
#[cfg(target_os = "macos")]
mod mach;
mod page;
mod pool;
mod shm;
mod warm;
mod wire;

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicU32, Ordering};
use std::{
	cell::{Cell, RefCell},
	collections::{HashMap, VecDeque},
	io::{BufRead, BufReader, Write},
	path::{Path, PathBuf},
	process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
	rc::{Rc, Weak},
	sync::Arc,
};

#[cfg(target_os = "macos")]
pub use page::Inspected;
pub use page::Page;
use parking_lot::Mutex;
use serde_json::{Value as Json, json};
use stencil_thread::{Builder, Qos, Wake};
#[cfg(target_os = "macos")]
pub use wire::MenuEntry;
use wire::{Answer, Fault, Message};

#[cfg(not(target_os = "linux"))]
use super::engine::Clock;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::engine::Sink;
#[cfg(target_os = "macos")]
use super::engine::Tick;
use super::{engine::Caps, webkit::Report, wpe};
#[cfg(feature = "webview-drive")]
use crate::WebEdit;
use crate::{Cursor, WebInspector};

/// What hears a request's answer, on the main thread.
type Answered = Box<dyn FnOnce(Answer)>;

/// What the host's threads hand the main thread.
enum Incoming {
	/// A message of the host's standard output.
	Message(Message),
	/// The host exited (or its output broke): why.
	Exited(String),
	/// A deadline of the host's pool passed ([`Host::tend`]).
	Due,
	/// What the presentation channel's thread left to the main thread.
	#[cfg(target_os = "macos")]
	Present(frames::Left),
	/// An update from a block's optional shared-memory arena.
	Shm {
		/// The block id.
		block: u64,
		/// The arena's id ([`shm::ShmArena::id`]): a block gets one per
		/// presentation.
		arena: u64,
		/// The event.
		event: shm::ShmEvent,
	},
}

/// The main thread's hosts, and how ABKit fared with them.
struct Hosts {
	/// Oldest first: the last serves new pages while it runs; the ones
	/// before it ended and stay while their pages hold them, for the
	/// answers still on their way to those pages.
	all:    Vec<Rc<Host>>,
	/// How many ended.
	ended:  usize,
	/// Why ABKit serves no more pages, once it proved unable to.
	broken: Option<(Verdict, String)>,
}

thread_local! {
	/// The main thread's hosts.
	static HOSTS: RefCell<Hosts> =
		const { RefCell::new(Hosts { all: Vec::new(), ended: 0, broken: None }) };
}

/// Why ABKit was given up ([`verdict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
	/// Its host does not start, ends before it comes up, or keeps ending.
	Broken,
	/// Its host is older than the app needs (an older ABKit: below
	/// [`wire::REVISION`], or without this system's presentation): the
	/// engine itself may well work in the app's process.
	Outdated,
}

/// How many hosts may end before ABKit is given up: one ending now and
/// then (killed to update ABKit) starts again, one that keeps ending does
/// not.
const ENDS: usize = 3;

/// How many hosts this process started: each presents to a Mach service of
/// its own.
#[cfg(target_os = "macos")]
static STARTS: AtomicU32 = AtomicU32::new(0);

/// Where a host's pages present ([`Page::present_into`] on Windows).
#[cfg(target_os = "macos")]
struct Channel {
	/// The Mach service the host presents every page to.
	service: String,
	/// The service's receive right, closed once the host is gone.
	port:    mach::Port,
	/// The pages presented through it, by block, as its thread finds them.
	blocks:  frames::Blocks,
}

/// Where a host's pages present: their own windows on Windows, or per-block
/// shared-memory arenas on Linux.
#[cfg(not(target_os = "macos"))]
struct Channel;

impl Channel {
	/// A channel for a new host.
	///
	/// # Errors
	/// macOS: the service cannot be checked in.
	#[cfg(target_os = "macos")]
	fn open() -> Result<Self, String> {
		let service = format!(
			"{}.webhost.{}.{}",
			crate::app_identity().id,
			std::process::id(),
			STARTS.fetch_add(1, Ordering::Relaxed)
		);
		let port = mach::check_in(&service)?;
		Ok(Self { service, port, blocks: frames::Blocks::default() })
	}

	/// A channel for a new host.
	#[cfg(not(target_os = "macos"))]
	#[expect(clippy::unnecessary_wraps, reason = "macOS's can fail")]
	const fn open() -> Result<Self, String> {
		Ok(Self)
	}

	/// Starts the thread that hands what arrives to `heard`, calling `wake`
	/// (macOS; nothing arrives on Windows).
	#[cfg(target_os = "macos")]
	fn listen(&self, heard: flume::Sender<Incoming>, wake: Wake) -> std::io::Result<()> {
		let (port, blocks) = (self.port, std::sync::Arc::clone(&self.blocks));
		Builder::new("web-host-frames", Qos::Interactive)
			.spawn(move || {
				mach::receive(port, |event| {
					let at = std::time::Instant::now();
					if let Some(left) = frames::arrived(&blocks, event, at)
						&& heard.send(Incoming::Present(left)).is_ok()
					{
						wake.wake();
					}
				});
			})
			.map(drop)
	}

	/// Nothing arrives on the host-wide channel outside macOS (each block's
	/// shared-memory arena has its own consumer thread).
	#[cfg(not(target_os = "macos"))]
	#[expect(clippy::unnecessary_wraps, clippy::unused_self, reason = "macOS's listens")]
	fn listen(&self, _: flume::Sender<Incoming>, _: Wake) -> std::io::Result<()> {
		Ok(())
	}

	/// Stops the channel: nothing more goes or comes (the thread of
	/// [`listen`](Self::listen) returns).
	#[cfg(target_os = "macos")]
	fn close(&self) {
		mach::disconnect();
		mach::close(self.port);
	}

	/// Nothing to stop outside macOS.
	#[cfg(not(target_os = "macos"))]
	#[expect(clippy::unused_self, reason = "macOS's closes its service")]
	const fn close(&self) {}
}

/// The app's host process, as the main thread drives it.
pub struct Host {
	/// Frames for the host's standard input, which the writer thread
	/// writes; `None` once the host is gone (dropping it closes the input).
	requests:         RefCell<Option<flume::Sender<Vec<u8>>>>,
	/// What the host's threads heard.
	incoming:         flume::Receiver<Incoming>,
	/// Where they say it, for the answers the app gives itself
	/// ([`refuse`](Self::refuse)).
	heard:            flume::Sender<Incoming>,
	/// Has the app run [`drain`].
	wake:             Wake,
	/// The last request's id.
	last:             Cell<u64>,
	/// What the unanswered requests' answers go to.
	waiting:          RefCell<HashMap<u64, Answered>>,
	/// The pages, while they live.
	pages:            RefCell<Vec<Weak<page::Inner>>>,
	/// Where its pages present.
	channel:          Channel,
	/// The host's process id.
	pid:              u32,
	/// The display's clock, which ticks the host while it presents a
	/// visible page.
	#[cfg(not(target_os = "linux"))]
	clock:            Option<Clock>,
	/// The pages presented and visible.
	shown:            Cell<usize>,
	/// Why the host is gone, once it is.
	gone:             RefCell<Option<String>>,
	/// It came up: it welcomed the app, and presents.
	welcomed:         Cell<bool>,
	/// Its welcome listed `"shm"` (optional shared-memory arena upgrade).
	shm:              Cell<bool>,
	/// Its pages' clipboard is the system's ([`wire::hello`]): their Edit
	/// commands and keys need no carrying to and from it.
	system_clipboard: Cell<bool>,
	/// It opens a page's Web Inspector in a block of its own
	/// ([`Page::inspect`]).
	inspects:         Cell<bool>,
	/// It connects to servers ahead of pages ([`Host::warm`]); `None`
	/// until its welcome says.
	preconnects:      Cell<Option<bool>>,
	/// Its blocks ahead of their pages and its parked pages.
	pool:             pool::Pool,
}

impl Host {
	/// The app's running host (main thread), started on first use and
	/// again once the last one ended, or why none starts (ABKit was given
	/// up, [`verdict`]). Its threads call `wake` when they heard something:
	/// the app answers by running [`drain`] on the main thread.
	pub fn get(caps: Caps, wake: Wake) -> Result<Rc<Self>, String> {
		if let Some(host) = Self::running() {
			return Ok(host);
		}
		if let Some((_, why)) = HOSTS.with_borrow(|hosts| hosts.broken.clone()) {
			return Err(why);
		}
		let host = Rc::new(Self::start(caps, wake).inspect_err(|why| give_up(Verdict::Broken, why))?);
		tracing::debug!(pid = host.pid, "web host started");
		HOSTS.with_borrow_mut(|hosts| hosts.all.push(Rc::clone(&host)));
		Ok(host)
	}

	/// The host [`get`](Self::get) started last, while it runs.
	pub fn running() -> Option<Rc<Self>> {
		HOSTS.with_borrow(|hosts| hosts.all.last().filter(|host| !host.ended()).cloned())
	}

	/// Whether its pages' clipboard is the system's, as its welcome said
	/// ([`wire::hello`]).
	const fn system_clipboard(&self) -> bool {
		self.system_clipboard.get()
	}

	/// Whether the host supports the optional shared-memory arena upgrade
	/// (`"shm"`).
	pub(super) const fn has_shm(&self) -> bool {
		self.shm.get()
	}

	/// Target presentation FPS for shared-memory arenas.
	pub(super) fn target_fps(&self) -> u32 {
		#[cfg(not(target_os = "linux"))]
		{
			self
				.clock
				.map_or(60, |clock| clock.hz.round().clamp(1.0, 240.0) as u32)
		}
		#[cfg(target_os = "linux")]
		{
			60
		}
	}

	/// Sender and wake handle for a block's shared-memory consumer thread.
	fn shm_waker(&self) -> (flume::Sender<Incoming>, Wake) {
		(self.heard.clone(), self.wake.clone())
	}

	/// Whether it opens a page's Web Inspector in a block of its own, as
	/// its welcome said.
	#[cfg(target_os = "macos")]
	const fn inspects(&self) -> bool {
		self.inspects.get()
	}

	/// Whether the host is gone: it exited, or cannot serve this app.
	fn ended(&self) -> bool {
		self.gone.borrow().is_some()
	}

	/// Starts the host process from the engine installed now (an update
	/// since the last host started included) and its threads, and greets
	/// it.
	fn start(caps: Caps, wake: Wake) -> Result<Self, String> {
		#[cfg(target_os = "linux")]
		let _ = caps;
		let executable = wpe::host().ok_or(
			"no ABHost is installed (~/.o2/lib/abkit; STENCIL_WEBKIT_DIR names the directory of a \
			 build)",
		)?;
		let channel = Channel::open()?;
		let launched = match launch(&executable, &wake, &channel) {
			Ok(launched) => launched,
			Err(why) => {
				channel.close();
				return Err(why);
			},
		};
		let host = Self {
			requests: RefCell::new(Some(launched.requests)),
			incoming: launched.incoming,
			heard: launched.heard,
			wake,
			last: Cell::new(0),
			waiting: RefCell::default(),
			pages: RefCell::default(),
			channel,
			pid: launched.pid,
			#[cfg(not(target_os = "linux"))]
			clock: caps.clock,
			shown: Cell::new(0),
			gone: RefCell::new(None),
			welcomed: Cell::new(false),
			shm: Cell::new(false),
			system_clipboard: Cell::new(false),
			inspects: Cell::new(false),
			preconnects: Cell::new(None),
			pool: pool::Pool::default(),
		};
		host
			.write(&wire::hello())
			.inspect_err(|_| host.channel.close())?;
		Ok(host)
	}

	/// The `present` target of the host's pages: the app's Mach service.
	#[cfg(target_os = "macos")]
	fn target(&self) -> Json {
		json!({ "mach": self.channel.service })
	}

	/// The host is older than the app needs (`why`): ABKit is given up as
	/// [`Verdict::Outdated`], and the host goes as if it had exited.
	fn outdated(&self, why: &str) {
		give_up(Verdict::Outdated, why);
		self.lost(why);
	}

	/// Queues `message` for the host's standard input.
	///
	/// # Errors
	/// A message too long for a frame. One the writer thread no longer
	/// takes is no error: the host is ending, which the reader thread says.
	fn write(&self, message: &Json) -> Result<(), String> {
		let frame = wire::frame(message).map_err(|e| e.to_string())?;
		if let Some(requests) = self.requests.borrow().as_ref()
			&& requests.send(frame).is_err()
		{
			tracing::debug!("a request for a web host that takes no more");
		}
		Ok(())
	}

	/// A new request's id, with `then` waiting for its answer.
	fn expect(&self, then: Option<Answered>) -> u64 {
		let id = self.last.get() + 1;
		self.last.set(id);
		if let Some(then) = then {
			self.waiting.borrow_mut().insert(id, then);
		}
		id
	}

	/// Answers request `id` with `fault` on the app's own account, as the
	/// host's answers come: with the next [`drain`], never inside the call
	/// that asked.
	fn fail(&self, id: u64, fault: Fault) {
		let answer = Message::Answer { id, answer: Err(fault) };
		if self.heard.send(Incoming::Message(answer)).is_ok() {
			self.wake.wake();
		}
	}

	/// Asks the host for `op` ([`wire::op`]); `then` hears its answer, on
	/// a later turn of the main thread (also when the host is gone).
	fn request(&self, op: Json, then: Option<Answered>) {
		let id = self.expect(then);
		let gone = self.gone.borrow().clone();
		let refused = gone.or_else(|| self.write(&wire::request(id, op)).err());
		if let Some(why) = refused {
			self.fail(id, Fault::failed(why));
		}
	}

	/// Has `then` hear `fault`, as [`request`](Self::request) would have
	/// it hear an answer.
	fn refuse(&self, then: Answered, fault: Fault) {
		let id = self.expect(Some(then));
		self.fail(id, fault);
	}

	/// A page of a web view made for `url`, keeping its data in profile
	/// `profile` (`None`: a store of its own), reporting through `report`
	/// and handing its cursor to `cursor`; its frames go to `sink` (macOS)
	/// or into its window (Windows, [`Page::present_into`]). It is the
	/// parked page of the profile that shows `url` when there is one
	/// ([`Page::resumed`]: it is not to load `url` again), else a block
	/// opened ahead or now ([`pool`]).
	///
	/// # Errors
	/// The host is gone.
	pub fn page(
		self: &Rc<Self>,
		profile: Option<&str>,
		url: &str,
		report: Report,
		#[cfg(any(target_os = "macos", target_os = "linux"))] sink: Sink,
		cursor: impl Fn(Cursor) + 'static,
	) -> Result<Page, String> {
		if let Some(why) = self.gone.borrow().clone() {
			return Err(why);
		}
		#[cfg(any(target_os = "macos", target_os = "linux"))]
		let view = page::View::new(report, sink, cursor);
		#[cfg(windows)]
		let view = page::View::new(report, cursor);
		Ok(self.take(profile, url, view))
	}

	/// Erases every cookie, storage and cache entry of profile `profile`,
	/// then runs `then` (also when it failed, which is logged). Its parked
	/// pages close first.
	pub fn clear(&self, profile: &str, then: impl FnOnce() + 'static) {
		self.unpark(profile);
		let erased: Answered = Box::new(move |answer: Answer| {
			if let Err(fault) = answer {
				tracing::warn!(error = %fault.message, "website data was not erased");
			}
			then();
		});
		self.request(wire::op("clear", None, json!({ "profile": profile })), Some(erased));
	}

	/// Keeps `page` among the host's pages.
	fn adopt(&self, page: &Rc<page::Inner>) {
		let mut pages = self.pages.borrow_mut();
		pages.retain(|page| page.strong_count() > 0);
		pages.push(Rc::downgrade(page));
	}

	/// The page of block `block`, while it is open.
	fn page_of_block(&self, block: u64) -> Option<Rc<page::Inner>> {
		self
			.pages
			.borrow()
			.iter()
			.filter_map(Weak::upgrade)
			.find(|page| page.block() == Some(block))
	}

	/// The page of block `block`, while it is open.
	#[cfg(target_os = "macos")]
	fn page_of(&self, block: u32) -> Option<Rc<page::Inner>> {
		self.page_of_block(u64::from(block))
	}

	/// A page is now presented and visible (`true`), or no longer: the
	/// display's clock ticks the host while any is.
	fn showing(&self, shown: bool) {
		let before = self.shown.get();
		let now = if shown {
			before + 1
		} else {
			before.saturating_sub(1)
		};
		self.shown.set(now);
		// Windows: the pages' web processes pace themselves.
		#[cfg(target_os = "macos")]
		if (before == 0) != (now == 0)
			&& let Some(clock) = self.clock
		{
			let tick = Tick { observer: 0, sync: mach::refreshed };
			(clock.run)((now > 0).then_some(tick));
		}
	}

	/// Handles what the host's threads heard since the last call.
	fn drain(self: &Rc<Self>) {
		while let Ok(incoming) = self.incoming.try_recv() {
			match incoming {
				Incoming::Message(Message::Welcome(welcome)) => {
					tracing::info!(
						revision = welcome.revision,
						commit = welcome.commit.as_deref(),
						built = welcome.built.as_deref(),
						ops = ?welcome.ops,
						"web host welcomed the app"
					);
					self.system_clipboard.set(welcome.has("systemClipboard"));
					self.inspects.set(welcome.has("inspect"));
					self.shm.set(welcome.has("shm"));
					self.preconnects.set(Some(welcome.has("preconnect")));
					if welcome.revision < wire::REVISION {
						let build = match (&welcome.commit, &welcome.built) {
							(Some(commit), Some(built)) => format!("{commit}, built {built}"),
							_ => "a build that does not say which".to_owned(),
						};
						self.outdated(&format!(
							"This ABHost is protocol revision {} ({build}); the app needs revision {} or \
							 later",
							welcome.revision,
							wire::REVISION,
						));
					} else {
						#[cfg(target_os = "linux")]
						let can_present = welcome.has("present") && welcome.has("shm");
						#[cfg(not(target_os = "linux"))]
						let can_present = welcome.has("present");
						if can_present {
							self.welcomed.set(true);
						} else {
							self.outdated("This ABHost cannot present its pages (an older build)");
						}
					}
					self.warm_welcomed();
				},
				Incoming::Message(Message::Answer { id, answer }) => {
					let then = self.waiting.borrow_mut().remove(&id);
					if let Some(then) = then {
						then(answer);
					}
				},
				Incoming::Exited(why) => self.lost(&why),
				Incoming::Due => self.tend(),
				#[cfg(target_os = "macos")]
				Incoming::Present(event) => self.presented(event),
				Incoming::Shm { block, arena, event } => {
					if let Some(page) = self.page_of_block(block) {
						page.shm_event(arena, event);
					}
				},
			}
		}
	}

	/// What the presentation channel's thread left to the main thread.
	#[cfg(target_os = "macos")]
	fn presented(&self, left: frames::Left) {
		match left {
			frames::Left::Hello { version, pid, port } => {
				if version == mach::VERSION && pid == self.pid && self.gone.borrow().is_none() {
					tracing::debug!("web host reached the app's frame channel");
					mach::connect(port);
				} else {
					tracing::warn!(version, pid, "a stranger greeted the web host's frame channel");
					mach::discard(port);
				}
			},
			frames::Left::Frame { block, buffer, at } => match self.page_of(block) {
				Some(page) => page.frame(buffer, at),
				// The host has it back, should it still present the block.
				None => {
					mach::released(block, buffer);
				},
			},
			frames::Left::Ended { block } => {
				if let Some(page) = self.page_of(block) {
					page.ended();
				}
			},
		}
	}

	/// Has the frame thread hear of stop `stop` of block `block` once it
	/// received all the host sent so far ([`mach::fence`]); for a host that
	/// is not gone, whose channel is open. Whether it will.
	#[cfg(target_os = "macos")]
	fn fence(&self, block: u32, stop: u32) -> bool {
		mach::fence(self.channel.port, block, stop)
	}

	/// The pages presented through the host's channel, by block, as its
	/// frame thread finds them.
	#[cfg(target_os = "macos")]
	const fn frames(&self) -> &frames::Blocks {
		&self.channel.blocks
	}

	/// The host is gone (it exited, or cannot serve this app): every
	/// request fails and every page reports `why`.
	fn lost(&self, why: &str) {
		if self.gone.borrow().is_some() {
			return;
		}
		tracing::error!(reason = why, "the web host is gone");
		self.gone.replace(Some(why.to_owned()));
		let ends = HOSTS.with_borrow_mut(|hosts| {
			hosts.ended += 1;
			hosts.ended
		});
		// Before the pages hear it: what they do next depends on it.
		if !self.welcomed.get() || ends >= ENDS {
			give_up(Verdict::Broken, why);
		}
		self.requests.take();
		self.channel.close();
		#[cfg(not(target_os = "linux"))]
		if self.shown.replace(0) > 0
			&& let Some(clock) = self.clock
		{
			(clock.run)(None);
		}
		#[cfg(target_os = "linux")]
		self.shown.set(0);
		let mut waiting: Vec<_> = self.waiting.take().into_iter().collect();
		waiting.sort_unstable_by_key(|(id, _)| *id);
		for (_, then) in waiting {
			then(Err(Fault::failed(why)));
		}
		let pages: Vec<_> = self
			.pages
			.borrow()
			.iter()
			.filter_map(Weak::upgrade)
			.collect();
		for page in pages {
			page.lost(why);
		}
		self.empty();
	}
}

/// Starts the app's host ahead of its first page (main thread), with
/// blocks ready for the pages to come ([`pool`]), unless one runs already
/// (it gets its ready blocks) or ABKit was given up ([`verdict`]); `caps`
/// and `wake` as for [`Host::get`].
#[cfg(not(target_os = "linux"))]
pub fn start_ahead(caps: Caps, wake: Wake) {
	match Host::get(caps, wake) {
		Ok(host) => host.fill(),
		Err(why) => tracing::debug!(reason = why, "no web host started ahead of the pages"),
	}
}

/// Handles what the hosts' threads heard: for the main thread, after a
/// thread called the `wake` of [`Host::get`]. A host that ended is let go
/// once no page holds it.
pub fn drain() {
	let hosts = HOSTS.with_borrow(|hosts| hosts.all.clone());
	for host in &hosts {
		host.drain();
	}
	drop(hosts);
	HOSTS.with_borrow_mut(|hosts| {
		hosts
			.all
			.retain(|host| !host.ended() || Rc::strong_count(host) > 1);
	});
}

/// Why ABKit was given up, once it was (main thread): what serves the
/// app's pages instead is the app's to choose.
pub fn verdict() -> Option<Verdict> {
	HOSTS.with_borrow(|hosts| hosts.broken.as_ref().map(|(verdict, _)| *verdict))
}

/// Gives ABKit up as `verdict` for `why`: no more hosts start; the first
/// verdict stands.
fn give_up(verdict: Verdict, why: &str) {
	HOSTS.with_borrow_mut(|hosts| {
		if hosts.broken.is_none() {
			tracing::warn!(?verdict, reason = why, "ABKit was given up");
			hosts.broken = Some((verdict, why.to_owned()));
		}
	});
}

/// Where the host keeps its profiles' website data: `WebKitHost` under the
/// app's state directory, a directory per profile.
fn data_dir() -> Option<PathBuf> {
	let env = stencil_os::user::Env::current();
	Some(env.state_dir(&crate::app_identity().id)?.join("WebKitHost"))
}

/// Removes profile `profile`'s website data on a background thread: how a
/// store is erased while no host runs to hold it.
pub fn remove_profile(profile: &str) {
	let Some(dir) = data_dir().map(|dir| dir.join(profile)) else {
		return;
	};
	tracing::debug!("removing an unused web profile's directory");
	stencil_thread::pool(Qos::Background).spawn(move || {
		if let Err(e) = std::fs::remove_dir_all(&dir)
			&& e.kind() != std::io::ErrorKind::NotFound
		{
			tracing::warn!(error = %e, "cannot remove website data");
		}
	});
}

/// Where a host page's Web Inspector is: nowhere, the host starts no
/// inspector server.
pub fn inspector() -> WebInspector {
	WebInspector::Unavailable(stencil_i18n::tr!("webview.inspector.abhost").into_owned())
}

/// The cursor CSS keyword `name` names (`auto`, or a name unknown here: the
/// arrow).
fn cursor(name: &str) -> Cursor {
	Cursor::ALL
		.iter()
		.copied()
		.find(|cursor| cursor.name() == name)
		.unwrap_or_default()
}

/// An editing command of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
	/// Copies the selection to the system clipboard.
	Copy,
	/// Cuts the selection to the system clipboard.
	Cut,
	/// Pastes the system clipboard at the selection.
	Paste,
	/// Selects everything in the focused field or document.
	SelectAll,
	/// Undoes the last edit.
	Undo,
	/// Redoes the last undone edit.
	Redo,
}

impl Edit {
	/// The host's name for it (its `edit` op's `action`).
	const fn action(self) -> &'static str {
		match self {
			Self::Copy => "copy",
			Self::Cut => "cut",
			Self::Paste => "paste",
			Self::SelectAll => "selectAll",
			Self::Undo => "undo",
			Self::Redo => "redo",
		}
	}
}

#[cfg(feature = "webview-drive")]
impl From<WebEdit> for Edit {
	fn from(edit: WebEdit) -> Self {
		match edit {
			WebEdit::Copy => Self::Copy,
			WebEdit::Cut => Self::Cut,
			WebEdit::Paste => Self::Paste,
			WebEdit::SelectAll => Self::SelectAll,
			WebEdit::Undo => Self::Undo,
			WebEdit::Redo => Self::Redo,
		}
	}
}

/// A host process just launched ([`launch`]): its streams' ends and its id.
struct Launched {
	/// Frames for its standard input.
	requests: flume::Sender<Vec<u8>>,
	/// What its threads hear.
	incoming: flume::Receiver<Incoming>,
	/// Where they say it.
	heard:    flume::Sender<Incoming>,
	/// Its process id.
	pid:      u32,
}

/// Runs `executable` as a host presenting through `channel`, with its
/// threads and the channel's; they call `wake` when they heard something.
///
/// # Errors
/// The process or a thread does not start.
fn launch(executable: &Path, wake: &Wake, channel: &Channel) -> Result<Launched, String> {
	let mut command = Command::new(executable);
	if let Some(data) = data_dir() {
		command.arg("--data-dir").arg(data);
	}
	// No console window of its own.
	#[cfg(windows)]
	command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
	let mut child = command
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.map_err(|e| format!("ABHost does not start: {e}"))?;
	let (Some(input), Some(output), Some(errors)) =
		(child.stdin.take(), child.stdout.take(), child.stderr.take())
	else {
		return Err(String::from("ABHost started without its streams"));
	};
	let pid = child.id();
	let (requests, frames) = flume::unbounded();
	let (heard, incoming) = flume::unbounded();
	let last = LastWords::default();
	let threads = [
		Builder::new("web-host-write", Qos::User).spawn(move || write(input, &frames)),
		Builder::new("web-host-log", Qos::Utility).spawn({
			let last = Arc::clone(&last);
			move || log(errors, &last)
		}),
		Builder::new("web-host-read", Qos::User).spawn({
			let (heard, wake) = (heard.clone(), wake.clone());
			move || read(child, output, &heard, &wake, &last)
		}),
	];
	// A thread that did not start leaves the host's input closed, so it
	// exits.
	for thread in threads {
		thread.map_err(|e| format!("ABHost's threads do not start: {e}"))?;
	}
	channel
		.listen(heard.clone(), wake.clone())
		.map_err(|e| format!("ABHost's threads do not start: {e}"))?;
	Ok(Launched { requests, incoming, heard, pid })
}

/// The writer thread: writes the frames queued for the host's standard
/// input, then closes it (the queue's sender is gone: the host is to exit).
fn write(mut input: ChildStdin, frames: &flume::Receiver<Vec<u8>>) {
	for frame in frames {
		if let Err(error) = input.write_all(&frame).and_then(|()| input.flush()) {
			tracing::warn!(%error, "the web host takes no more requests");
			return;
		}
	}
}

/// How many lines of its standard error a host that ended badly leaves in
/// the log ([`read`]): what it said as it aborted.
const LAST_WORDS: usize = 16;

/// The host's last lines of standard error ([`log`]), oldest first.
type LastWords = Arc<Mutex<VecDeque<String>>>;

/// The reader thread: hands the messages of the host's standard output to
/// the main thread until the output ends, then says how the host exited,
/// logging its last words when it did not exit cleanly.
fn read(
	mut child: Child,
	output: ChildStdout,
	heard: &flume::Sender<Incoming>,
	wake: &Wake,
	last: &LastWords,
) {
	let mut output = BufReader::new(output);
	let broke = loop {
		let payload = match wire::read(&mut output) {
			Ok(Some(payload)) => payload,
			Ok(None) => break None,
			Err(error) => break Some(error),
		};
		match wire::decode(&payload) {
			Ok(Some(message)) => {
				if heard.send(Incoming::Message(message)).is_err() {
					return;
				}
				wake.wake();
			},
			Ok(None) => {},
			Err(error) => tracing::warn!(%error, "the web host sent what is no message"),
		}
	};
	if broke.is_some() {
		// Its answers cannot be read any more: it is of no use.
		if let Err(error) = child.kill() {
			tracing::debug!(%error, "the web host was not killed");
		}
	}
	let status = child.wait();
	if !matches!((&broke, &status), (None, Ok(status)) if status.success()) {
		let words = std::mem::take(&mut *last.lock());
		if !words.is_empty() {
			let words = Vec::from(words).join("\n");
			tracing::warn!(%words, "the web host's last words");
		}
	}
	let why = match (broke, status) {
		(Some(broke), _) => format!("The web engine's host process broke off ({broke})"),
		(None, Ok(status)) => format!("The web engine's host process ended ({status})"),
		(None, Err(error)) => format!("The web engine's host process ended ({error})"),
	};
	if heard.send(Incoming::Exited(why)).is_ok() {
		wake.wake();
	}
}

/// The log thread: the host's standard error, a line at a time. GLib's
/// warnings and worse are warnings here; the rest is for debugging. The
/// last [`LAST_WORDS`] lines stay in `last` for [`read`].
fn log(errors: ChildStderr, last: &LastWords) {
	for line in BufReader::new(errors).split(b'\n') {
		let Ok(line) = line else {
			return;
		};
		let line = String::from_utf8_lossy(&line);
		let line = line.trim_end();
		if line.is_empty() {
			continue;
		}
		if ["WARNING", "CRITICAL", "ERROR"]
			.iter()
			.any(|level| line.contains(level))
		{
			tracing::warn!(line, "web host");
		} else {
			tracing::debug!(line, "web host");
		}
		let mut last = last.lock();
		if last.len() == LAST_WORDS {
			last.pop_front();
		}
		last.push_back(line.to_owned());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn css_keywords_name_cursors() {
		assert_eq!(cursor("pointer"), Cursor::Pointer);
		assert_eq!(cursor("text"), Cursor::Text);
		assert_eq!(cursor("ew-resize"), Cursor::EwResize);
		assert_eq!(cursor("default"), Cursor::Default);
		assert_eq!(cursor("auto"), Cursor::Default);
		assert_eq!(cursor("-webkit-grab"), Cursor::Default);
	}

	/// A running host whose process is the test: it reads what the app asks
	/// and answers when it likes.
	#[cfg(target_os = "macos")]
	struct Fake {
		host:     Rc<Host>,
		asked:    flume::Receiver<Vec<u8>>,
		/// What its pages reported.
		reported: Rc<RefCell<Vec<crate::WebViewEvent>>>,
		/// The widths of the whole frames its pages handed on from memory.
		drawn:    Rc<RefCell<Vec<u32>>>,
	}

	#[cfg(target_os = "macos")]
	impl Fake {
		/// The block [`page`](Self::page) opens.
		const BLOCK: u32 = 3;

		/// A host presenting to the service with receive right `port` (0: a
		/// channel that takes nothing).
		fn new(port: mach::Port) -> Self {
			let (requests, asked) = flume::unbounded();
			let (heard, incoming) = flume::unbounded();
			let host = Host {
				requests: RefCell::new(Some(requests)),
				incoming,
				heard,
				wake: Wake::Noop,
				last: Cell::new(0),
				waiting: RefCell::default(),
				pages: RefCell::default(),
				channel: Channel {
					service: String::from("test"),
					port,
					blocks: frames::Blocks::default(),
				},
				pid: 0,
				clock: None,
				shown: Cell::new(0),
				gone: RefCell::new(None),
				welcomed: Cell::new(true),
				shm: Cell::new(false),
				system_clipboard: Cell::new(false),
				inspects: Cell::new(false),
				preconnects: Cell::new(None),
				pool: pool::Pool::default(),
			};
			Self { host: Rc::new(host), asked, reported: Rc::default(), drawn: Rc::default() }
		}

		/// A shown page in block [`Self::BLOCK`], presented.
		fn page(&self) -> Page {
			self.page_in(Self::BLOCK)
		}

		/// A shown page in block `block`, presented.
		fn page_in(&self, block: u32) -> Page {
			let drawn = Rc::clone(&self.drawn);
			let sink = Sink {
				frame:  Box::new(move |frame| {
					if let super::super::engine::Frame::Shm(frame) = frame {
						drawn.borrow_mut().push(frame.width);
					}
				}),
				gone:   Box::new(|_| {}),
				screen: Arc::default(),
			};
			let reported = Rc::clone(&self.reported);
			let report = Box::new(move |event| reported.borrow_mut().push(event));
			let view = page::View::new(report, sink, |_| {});
			let page = Page::open(&self.host, None, 1.0, view);
			let (id, _) = self.asked("open").remove(0);
			self.answer(id, json!({ "block": block }));
			let (ids, targets) = self.presented();
			assert_eq!(targets.len(), 1);
			assert_eq!(targets[0]["mach"], self.host.target()["mach"]);
			self.answer(ids[0], json!({}));
			page
		}

		/// The arena of the page of block [`Self::BLOCK`], while it has one.
		fn arena(&self) -> Option<u64> {
			self.host.page_of(Self::BLOCK).and_then(|page| page.arena())
		}

		/// Has `event` come from arena `arena` of block [`Self::BLOCK`].
		fn shm(&self, arena: u64, event: shm::ShmEvent) {
			let block = u64::from(Self::BLOCK);
			self
				.host
				.heard
				.send(Incoming::Shm { block, arena, event })
				.expect("the host listens");
			self.host.drain();
		}

		/// Refuses request `id`.
		fn refuse(&self, id: u64, why: &str) {
			let answer = Message::Answer { id, answer: Err(Fault::failed(why)) };
			self
				.host
				.heard
				.send(Incoming::Message(answer))
				.expect("the host listens");
			self.host.drain();
		}

		/// The ids and fields of the ops asked for since the last look, in
		/// order.
		fn ops(&self) -> Vec<(u64, Json)> {
			self
				.asked
				.try_iter()
				.map(|frame| serde_json::from_slice::<Json>(&frame[4..]).expect("a request"))
				.map(|request| (request["id"].as_u64().expect("an id"), request["browser"].clone()))
				.collect()
		}

		/// The [`ops`](Self::ops) named `name`; the others go unanswered.
		fn asked(&self, name: &str) -> Vec<(u64, Json)> {
			let mut ops = self.ops();
			ops.retain(|(_, op)| op["op"] == name);
			ops
		}

		/// The ids and targets of the `present`s asked for since the last
		/// look.
		fn presented(&self) -> (Vec<u64>, Vec<Json>) {
			self
				.asked("present")
				.into_iter()
				.map(|(id, op)| (id, op["to"].clone()))
				.unzip()
		}

		/// Answers request `id`.
		fn answer(&self, id: u64, answer: Json) {
			let answer = Message::Answer { id, answer: Ok(answer) };
			self
				.host
				.heard
				.send(Incoming::Message(answer))
				.expect("the host listens");
			self.host.drain();
		}

		/// Has `event` arrive on the frame channel.
		fn sends(&self, event: mach::Event) {
			let now = std::time::Instant::now();
			if let Some(left) = frames::arrived(self.host.frames(), event, now) {
				self.host.presented(left);
			}
		}
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_page_shown_again_is_presented_once_its_last_presentation_ended() {
		let fake = Fake::new(0);
		let page = fake.page();
		page.set_visible(false);
		page.set_visible(true);
		page.set_visible(false);
		page.set_visible(true);
		let (ids, targets) = fake.presented();
		assert_eq!(targets, [Json::Null], "one stop, and nothing more until it took effect");

		fake.sends(mach::Event::Bye { block: Fake::BLOCK });
		assert_eq!(fake.presented().1, [fake.host.target()]);
		fake.answer(ids[0], json!({}));
		assert!(fake.presented().1.is_empty(), "the answer behind the bye changes nothing");
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_page_hidden_again_before_its_last_presentation_ended_stays_unpresented() {
		let fake = Fake::new(0);
		let page = fake.page();
		page.set_visible(false);
		page.set_visible(true);
		page.set_visible(false);
		assert_eq!(fake.presented().1, [Json::Null]);
		fake.sends(mach::Event::Bye { block: Fake::BLOCK });
		assert!(fake.presented().1.is_empty());
		page.set_visible(true);
		assert_eq!(fake.presented().1, [fake.host.target()]);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_page_parked_restored_and_parked_again_is_presented_only_when_it_is_back() {
		let fake = Fake::new(0);
		let page = fake.page();
		let bye = mach::Event::Bye { block: Fake::BLOCK };
		// The GPU still draws its last frame: the host hears of nothing yet.
		page.offstage(true, true, false);
		page.offstage(false, true, false);
		page.offstage(true, true, false);
		assert!(fake.presented().1.is_empty());
		page.drained();
		assert_eq!(fake.presented().1, [Json::Null]);

		// Back and gone again before the host heard of the stop.
		page.offstage(false, true, true);
		page.offstage(true, true, true);
		page.load("https://example.com/");
		assert!(fake.presented().1.is_empty());
		fake.sends(bye);
		assert!(fake.presented().1.is_empty(), "parked, whatever it loads");

		page.offstage(false, true, true);
		assert_eq!(fake.presented().1, [fake.host.target()]);

		// Restored while the GPU holds its last frame: a presentation of its
		// own, once that frame is back and the one before ended.
		page.offstage(true, true, false);
		page.offstage(false, true, false);
		page.drained();
		assert_eq!(fake.presented().1, [Json::Null]);
		fake.sends(bye);
		assert_eq!(fake.presented().1, [fake.host.target()]);
	}

	/// A whole frame `width` px wide, as an arena's consumer thread reads it.
	#[cfg(target_os = "macos")]
	fn whole(width: u32) -> shm::ShmEvent {
		let data = vec![0; width as usize * 4];
		shm::ShmEvent::Frame(shm::ShmFrame::Full {
			width,
			height: 1,
			stride: width * 4,
			rgba: true,
			data,
		})
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn what_is_left_of_a_closed_arena_never_reaches_the_next_presentation() {
		let fake = Fake::new(0);
		fake.host.shm.set(true);
		let page = fake.page();
		let first = fake.arena().expect("presented through an arena");
		fake.shm(first, whole(8));
		assert_eq!(*fake.drawn.borrow(), [8]);

		// Its screen is retired while the GPU still draws the last frame.
		page.offstage(true, true, false);
		fake.shm(first, whole(8));
		assert_eq!(*fake.drawn.borrow(), [8]);
		page.drained();
		assert_eq!(fake.arena(), None, "a parked page keeps no arena");

		page.offstage(false, true, true);
		fake.ops();
		fake.sends(mach::Event::Bye { block: Fake::BLOCK });
		let (_, targets) = fake.presented();
		let second = fake.arena().expect("presented through an arena again");
		assert_ne!(second, first);
		assert!(targets[0]["shm"]["ctl"].is_string(), "the host is told of the new one");

		fake.shm(first, whole(8));
		fake.shm(first, shm::ShmEvent::Closed);
		assert_eq!(*fake.drawn.borrow(), [8], "queued before the page parked");
		assert_eq!(fake.arena(), Some(second), "the end of the arena before is not this one's");
		fake.shm(second, whole(4));
		assert_eq!(*fake.drawn.borrow(), [8, 4]);
		fake.shm(second, shm::ShmEvent::Closed);
		assert_eq!(fake.arena(), None);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_page_parks_muted_and_laid_out_as_last_set_through_its_arena() {
		let fake = Fake::new(0);
		fake.host.shm.set(true);
		let page = fake.page();
		page.set_focused(true);
		page.resize(640, 480, 2.0);
		page.set_muted(true);
		assert!(fake.ops().is_empty(), "the arena carries it");
		page.offstage(true, true, true);
		let ops: Vec<Json> = fake.ops().into_iter().map(|(_, op)| op).collect();
		let block = Fake::BLOCK;
		assert_eq!(ops, [
			json!({ "op": "viewport", "block": block, "width": 640, "height": 480, "scale": 2.0 }),
			json!({ "op": "focus", "block": block, "value": true }),
			json!({ "op": "muted", "block": block, "value": true }),
			json!({ "op": "present", "block": block, "to": null }),
		]);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_presentation_refused_after_the_page_left_it_does_not_fail_the_next() {
		let fake = Fake::new(0);
		fake.host.shm.set(true);
		let page = fake.page();
		page.offstage(true, true, true);
		page.offstage(false, true, true);
		fake.ops();
		fake.sends(mach::Event::Bye { block: Fake::BLOCK });
		let (presents, _) = fake.presented();

		// Gone and back before the host got to it: it finds the arena closed.
		page.offstage(true, true, true);
		page.offstage(false, true, true);
		let (stops, _) = fake.presented();
		fake.refuse(presents[0], "cannot open control arena");
		assert!(fake.reported.borrow().is_empty());
		fake.answer(stops[0], json!({}));
		let (presents, _) = fake.presented();
		assert_eq!(presents.len(), 1, "no bye comes for a presentation that never was");
		assert!(fake.arena().is_some());

		fake.refuse(presents[0], "no memory");
		assert_eq!(*fake.reported.borrow(), [crate::WebViewEvent::Failed(String::from("no memory"))]);
		assert_eq!(fake.arena(), None);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_still_of_a_page_parked_from_an_arena_is_the_hosts_capture() {
		let fake = Fake::new(0);
		fake.host.shm.set(true);
		let page = fake.page();
		page.offstage(true, true, true);
		assert!(page.snapshot_offstage());
		let (capture, _) = fake.asked("capture").remove(0);
		fake.refuse(capture, "timed out");
		assert_eq!(*fake.reported.borrow(), [crate::WebViewEvent::SnapshotFailed]);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_page_closed_in_any_state_is_not_presented_again() {
		let states: [fn(&Page); 5] = [
			|_| {},
			|page| {
				page.offstage(true, true, false);
			},
			|page| {
				page.offstage(true, true, false);
				page.offstage(false, true, false);
			},
			|page| {
				page.offstage(true, true, true);
			},
			|page| {
				page.offstage(true, true, true);
				page.offstage(false, true, true);
			},
		];
		for (state, reach) in states.into_iter().enumerate() {
			let fake = Fake::new(0);
			let page = fake.page();
			reach(&page);
			let (stops, _) = fake.presented();
			drop(page);
			assert_eq!(fake.asked("close").len(), 1, "state {state}");
			assert_eq!(fake.host.shown.get(), 0, "state {state}: nothing to tick for");
			for id in stops {
				fake.answer(id, json!({}));
			}
			fake.sends(mach::Event::Bye { block: Fake::BLOCK });
			assert!(fake.presented().1.is_empty(), "state {state}");
		}
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn one_page_parking_leaves_the_other_of_its_host_alone() {
		let fake = Fake::new(0);
		let (parked, other) = (fake.page_in(3), fake.page_in(4));
		parked.offstage(true, true, true);
		assert_eq!(fake.presented().1, [Json::Null]);
		assert_eq!(fake.host.shown.get(), 1, "the display still paces the other one");

		other.set_visible(false);
		other.set_visible(true);
		assert_eq!(fake.presented().1, [Json::Null]);
		fake.sends(mach::Event::Bye { block: 3 });
		assert!(fake.presented().1.is_empty(), "the bye was the parked page's");
		fake.sends(mach::Event::Bye { block: 4 });
		assert_eq!(fake.presented().1, [fake.host.target()]);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_still_asked_of_a_parked_page_is_answered_when_it_comes_back_first() {
		let fake = Fake::new(0);
		let page = fake.page();
		page.offstage(true, true, true);
		assert!(page.snapshot_offstage());
		let (capture, _) = fake.asked("capture").remove(0);
		assert!(page.offstage(false, true, true), "its waiter is to hear that none comes");
		fake.answer(capture, json!({}));
		assert!(fake.reported.borrow().is_empty(), "the late answer says it no second time");
		page.offstage(true, true, true);
		assert!(!page.offstage(false, true, true), "none was asked for since");
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_host_lost_while_a_page_parks_answers_its_still_and_ends_the_page() {
		let port = mach::check_in(&format!("so.stencil.test.weblost.{}", std::process::id()))
			.expect("the service checks in");
		let fake = Fake::new(port);
		let page = fake.page();
		page.offstage(true, true, false);
		assert!(page.snapshot_offstage());
		fake.host.lost("it crashed");
		assert_eq!(*fake.reported.borrow(), [
			crate::WebViewEvent::SnapshotFailed,
			crate::WebViewEvent::Failed(String::from("it crashed")),
		]);
		assert!(page.ended());
		page.drained();
		page.offstage(false, true, true);
		assert!(fake.presented().1.is_empty());
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_presentation_that_ends_without_a_bye_does_not_hold_back_the_next() {
		let port = mach::check_in(&format!("so.stencil.test.webbye.{}", std::process::id()))
			.expect("the service checks in");
		let fake = Fake::new(port);
		let page = fake.page();
		page.set_visible(false);
		page.set_visible(true);
		let (ids, _) = fake.presented();
		fake.answer(ids[0], json!({}));
		assert!(fake.presented().1.is_empty(), "what the host sent before is still to be read");

		let (heard, events) = flume::unbounded();
		Builder::new("test-web-bye", Qos::Utility)
			.spawn(move || {
				mach::receive(port, |event| {
					let _ = heard.send(event);
				});
			})
			.expect("the thread starts");
		let fence = events
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("the fence arrives");
		fake.sends(fence);
		assert_eq!(fake.presented().1, [fake.host.target()]);
		mach::close(port);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_channel_that_takes_no_fence_does_not_hold_back_the_next_presentation() {
		let fake = Fake::new(0);
		let page = fake.page();
		page.set_visible(false);
		page.set_visible(true);
		let (ids, _) = fake.presented();
		fake.answer(ids[0], json!({}));
		assert_eq!(fake.presented().1, [fake.host.target()]);
	}
}

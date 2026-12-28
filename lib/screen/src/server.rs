//! The host's side of one session ([`Server`]).
//!
//! A session thread owns the [`Source`] and everything that encodes frames.
//! The backend's [`Sink`] copies what changed into a capture buffer under a
//! short lock and nudges the thread; when the viewer's credit and the frame
//! interval allow, the thread exchanges that buffer for its own (the
//! capture's buffer then lags by exactly what the thread took, which the
//! next captured frame fills in) and turns the change into tiles. Sinks may
//! call in from any thread, the session's own included (a source that
//! redraws as it injects input): nothing the session holds while calling a
//! source is something a sink waits for.

use std::{
	num::NonZeroU32,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread::JoinHandle,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_thread::{Builder, Qos, Wake};

use crate::{
	Button, Buttons, Display, Failure, FailureKind, Mods, Rect, audio,
	keys::Code,
	proto::{self, Codec, Cursor, Event, Open, Quality, Request, SessionEnv, Tile, TileData},
	source::{self, Frame, Sink, Source},
	stream::{Grid, Stream},
};

/// Shortest time between two frames, and between two pointer positions.
const INTERVAL: Duration = Duration::from_millis(16);

/// Bytes a tile costs on the wire besides its data (its rectangle and
/// framing), for the bitrate cap.
const TILE_OVERHEAD: usize = 12;

/// Minimum bitrate left for frames when sound takes most of the cap.
const MIN_VIDEO_KBPS: u32 = 128;

/// How often the host's clipboard is polled while sharing.
const CLIPBOARD_POLL: Duration = Duration::from_millis(500);

/// Messages handled in a row before the session looks at its capture.
const BATCH: usize = 256;

/// Opens a display of a graphical session for a session: [`source::open`],
/// or a stand-in in tests.
pub type Opener =
	Box<dyn FnMut(&Display, Option<&SessionEnv>, Sink) -> Result<Box<dyn Source>, Failure> + Send>;

/// One viewer's screen sharing session on the host.
///
/// The session runs on a thread that opens the
/// [`crate::source::Source`], turns captured frames into
/// [`Event::Frame`]s under the viewer's credit and injects its input.
/// Sound, when requested, is captured and encoded on its own thread.
///
/// Nothing is captured before [`Request::Open`]. Dropping it ends the
/// session: capture stops and every key and button it pressed is released.
pub struct Server {
	/// The session thread's inbox.
	inbox:  flume::Sender<Msg>,
	/// What the session says.
	events: flume::Receiver<Event>,
	/// The session thread, joined on drop.
	thread: Option<JoinHandle<()>>,
}

/// What the session thread and the backend's [`crate::source::Sink`] share.
pub struct Shared {
	/// The newest captured frame.
	capture: Mutex<Capture>,
	/// Everything else the backend reports.
	notes:   Mutex<Notes>,
	/// A [`Msg::Nudge`] is on its way.
	nudged:  AtomicBool,
	/// The session thread's inbox.
	inbox:   flume::Sender<Msg>,
}

/// The capture buffer.
#[derive(Default)]
struct Capture {
	/// Frame width.
	width:  u32,
	/// Frame height.
	height: u32,
	/// BGRX rows, `width × 4` bytes apart.
	pixels: Vec<u8>,
	/// What changed since the session last took the pixels.
	damage: Grid,
	/// Where `pixels` lags the newest frame: the session took the newer
	/// pixels in exchange for these.
	stale:  Grid,
}

/// What the backend reported besides pixels, until the session looks.
#[derive(Default)]
struct Notes {
	/// The pointer shape changed (to `cursor`).
	shaped:   bool,
	/// The newest pointer shape.
	cursor:   Option<Cursor>,
	/// The pointer's newest position.
	at:       Option<stencil_math::Vec2>,
	/// Capture stopped for good.
	failed:   Option<Failure>,
	/// The host's displays changed.
	displays: bool,
}

/// What the session thread receives.
enum Msg {
	/// From the viewer.
	Request(Request),
	/// The backend reported something.
	Nudge,
	/// Sharing sound failed; the frame bitrate no longer reserves room for it.
	AudioStopped,
	/// The [`Server`] is gone.
	Stop,
}

impl Server {
	/// Starts the session's thread; `wake` runs whenever events wait in
	/// [`Server::try_recv`]. It can run on the session or audio thread and
	/// must not block on whoever drops the server.
	///
	/// # Errors
	///
	/// When the thread cannot start.
	pub fn start(wake: Wake) -> std::io::Result<Self> {
		Self::start_with(wake, Box::new(source::open))
	}

	/// [`Server::start`] with `open` opening the displays.
	pub(crate) fn start_with(wake: Wake, open: Opener) -> std::io::Result<Self> {
		let (inbox, messages) = flume::unbounded();
		let (events_tx, events) = flume::unbounded();
		let session = Session {
			messages,
			inbox: inbox.clone(),
			out: Out { events: events_tx, wake, pending: false },
			open,
			env: None,
			live: None,
			sound: audio::Stream::default(),
			fit: None,
			quality: Quality::LOSSLESS,
			seq: 0,
			acked: 0,
			last_frame: None,
			last_bytes: 0,
			gap: INTERVAL,
			held: Held::default(),
			stream: Stream::new(),
		};
		let thread = Builder::new("stencil-screen", Qos::User).spawn(move || session.run())?;
		Ok(Self { inbox, events, thread: Some(thread) })
	}

	/// Hands the session `request`.
	pub fn send(&self, request: Request) {
		let _ = self.inbox.send(Msg::Request(request));
	}

	/// The next event waiting, if any.
	pub fn try_recv(&self) -> Option<Event> {
		self.events.try_recv().ok()
	}
}

impl Drop for Server {
	fn drop(&mut self) {
		let _ = self.inbox.send(Msg::Stop);
		if let Some(thread) = self.thread.take()
			&& thread.join().is_err()
		{
			tracing::error!("the screen session thread panicked");
		}
	}
}

impl Shared {
	/// Shares for a source about to open.
	fn new(inbox: flume::Sender<Msg>) -> Self {
		Self {
			capture: Mutex::new(Capture::default()),
			notes: Mutex::new(Notes::default()),
			nudged: AtomicBool::new(false),
			inbox,
		}
	}

	/// Shares no session looks at, for tests of a backend alone.
	#[cfg(test)]
	pub fn detached() -> Self {
		Self::new(flume::unbounded().0)
	}

	/// Copies what changed in `frame` ([`Sink::frame`]).
	pub fn frame(&self, frame: &Frame<'_>) {
		let (w, h) = (frame.width, frame.height);
		let row = w as usize * 4;
		let valid = w > 0
			&& h > 0
			&& frame.stride >= row
			&& frame.pixels.len() >= frame.stride * (h as usize - 1) + row;
		if !valid {
			tracing::warn!(
				width = w,
				height = h,
				stride = frame.stride,
				"captured frame without its pixels"
			);
			return;
		}
		{
			let mut capture = self.capture.lock();
			let c = &mut *capture;
			let whole = Rect { x: 0, y: 0, width: w, height: h };
			if c.width != w || c.height != h || c.pixels.len() != row * h as usize {
				// A new size, or a buffer the session handed back from
				// before one: copy it all.
				c.width = w;
				c.height = h;
				c.pixels.resize(row * h as usize, 0);
				c.damage.reset(w, h);
				c.stale.reset(w, h);
				copy(&mut c.pixels, frame, whole);
				c.damage.mark_all();
			} else {
				let pixels = &mut c.pixels;
				c.stale.runs(|r| copy(pixels, frame, r));
				c.stale.clear();
				if frame.dirty.is_empty() {
					copy(&mut c.pixels, frame, whole);
					c.damage.mark_all();
				}
				for r in frame.dirty {
					let x1 = r.x.saturating_add(r.width).min(w);
					let y1 = r.y.saturating_add(r.height).min(h);
					if r.x < x1 && r.y < y1 {
						let r = Rect { x: r.x, y: r.y, width: x1 - r.x, height: y1 - r.y };
						copy(&mut c.pixels, frame, r);
						c.damage.mark(r);
					}
				}
			}
		}
		self.nudge();
	}

	/// The pointer's shape changed ([`Sink::cursor`]).
	pub fn cursor(&self, cursor: Option<Cursor>) {
		{
			let mut notes = self.notes.lock();
			notes.shaped = true;
			notes.cursor = cursor;
		}
		self.nudge();
	}

	/// The pointer moved ([`Sink::cursor_at`]).
	pub fn cursor_at(&self, x: f32, y: f32) {
		self.notes.lock().at = Some(stencil_math::Vec2::new(x, y));
		self.nudge();
	}

	/// Capture stopped ([`Sink::fail`]).
	pub fn fail(&self, failure: Failure) {
		self.notes.lock().failed.get_or_insert(failure);
		self.nudge();
	}

	/// The displays changed ([`Sink::displays_changed`]).
	pub fn displays_changed(&self) {
		self.notes.lock().displays = true;
		self.nudge();
	}

	/// Tells the session to look, unless a nudge is already on its way.
	fn nudge(&self) {
		if !self.nudged.swap(true, Ordering::AcqRel) {
			let _ = self.inbox.send(Msg::Nudge);
		}
	}

	/// Whether a captured frame waits.
	fn changed(&self) -> bool {
		self.capture.lock().damage.any()
	}

	/// Takes the newest frame, when one changed: exchanges `pixels` (the
	/// session's previous frame) for the capture's and hands over its damage
	/// in `damage` (empty before). Returns the frame's size.
	fn take(&self, pixels: &mut Vec<u8>, damage: &mut Grid) -> Option<[u32; 2]> {
		let mut capture = self.capture.lock();
		let c = &mut *capture;
		if !c.damage.any() {
			return None;
		}
		std::mem::swap(&mut c.pixels, pixels);
		std::mem::swap(&mut c.damage, damage);
		// The buffer the capture holds now lags by exactly what was taken.
		c.damage.reset(c.width, c.height);
		c.stale.reset(c.width, c.height);
		c.stale.union(damage);
		Some([c.width, c.height])
	}
}

/// Copies rect `r` of `frame` into `pixels` (rows `frame.width × 4` apart).
fn copy(pixels: &mut [u8], frame: &Frame<'_>, r: Rect) {
	let row = frame.width as usize * 4;
	let (x, n) = (r.x as usize * 4, r.width as usize * 4);
	for y in r.y as usize..(r.y + r.height) as usize {
		let from = y * frame.stride + x;
		pixels[y * row + x..y * row + x + n].copy_from_slice(&frame.pixels[from..from + n]);
	}
}

/// The session thread's state.
struct Session {
	/// Its inbox.
	messages:   flume::Receiver<Msg>,
	/// Its inbox again, for the sinks of sources it opens.
	inbox:      flume::Sender<Msg>,
	/// Where events go.
	out:        Out,
	/// Opens displays.
	open:       Opener,
	/// The graphical session the viewer named ([`Open::session`]); `None`:
	/// this process's own.
	env:        Option<SessionEnv>,
	/// The display being shared.
	live:       Option<Live>,
	/// The host's independent sound stream, running only on request.
	sound:      audio::Stream,
	/// What frames fit within.
	fit:        Option<[u32; 2]>,
	/// How frames encode and how fast they may go.
	quality:    Quality,
	/// The last frame sent.
	seq:        u64,
	/// The newest frame the viewer acknowledged.
	acked:      u64,
	/// When the last frame went out.
	last_frame: Option<Instant>,
	/// Wire size of the last frame, to update its pace if sound changes.
	last_bytes: usize,
	/// How long after it the next may go ([`pace`]).
	gap:        Duration,
	/// What the session pressed.
	held:       Held,
	/// Frames.
	stream:     Stream,
}

/// The display a session shares.
struct Live {
	/// Its capture and input.
	source:        Box<dyn Source>,
	/// What its sink fills.
	shared:        Arc<Shared>,
	/// Which (sized as captured).
	display:       Display,
	/// When to poll the clipboard next.
	clipboard_at:  Instant,
	/// Whether a pointer shape went out yet.
	shaped:        bool,
	/// The pointer shape last sent.
	cursor:        Option<Cursor>,
	/// The newest pointer position, not sent yet.
	at:            Option<stencil_math::Vec2>,
	/// The pointer position last sent.
	at_sent:       Option<stencil_math::Vec2>,
	/// When it went out.
	at_sent_since: Option<Instant>,
}

/// Where a session's events go.
struct Out {
	/// The [`Server`]'s queue.
	events:  flume::Sender<Event>,
	/// Says events wait.
	wake:    Wake,
	/// Events went out since the last wake.
	pending: bool,
}

impl Out {
	/// A producer with its own wake batching for the same event queue.
	fn fork(&self) -> Self {
		Self { events: self.events.clone(), wake: self.wake.clone(), pending: false }
	}

	fn emit(&mut self, event: Event) {
		let _ = self.events.send(event);
		self.pending = true;
	}

	/// Wakes the viewer's side once for the events batched since the last wake.
	fn wake(&mut self) {
		if std::mem::take(&mut self.pending) {
			self.wake.wake();
		}
	}
}

/// Input state: what the session pressed and where it put the pointer.
#[derive(Default)]
struct Held {
	/// Keys down, in the order they went down.
	keys:    Vec<Code>,
	/// Buttons down.
	buttons: Buttons,
	/// Where the pointer was put last.
	pointer: Option<stencil_math::Vec2>,
	/// The host refused the last input.
	refused: bool,
}

/// Each modifier with its left and right keys.
const MODIFIERS: [(Mods, Code, Code); 4] = [
	(Mods::SHIFT, Code::LEFT_SHIFT, Code::RIGHT_SHIFT),
	(Mods::CONTROL, Code::LEFT_CONTROL, Code::RIGHT_CONTROL),
	(Mods::ALT, Code::LEFT_ALT, Code::RIGHT_ALT),
	(Mods::META, Code::LEFT_META, Code::RIGHT_META),
];

impl Session {
	fn run(mut self) {
		loop {
			let first = match self.deadline() {
				Some(at) => {
					match self
						.messages
						.recv_timeout(at.saturating_duration_since(Instant::now()))
					{
						Ok(msg) => Some(msg),
						Err(flume::RecvTimeoutError::Timeout) => None,
						Err(_) => break,
					}
				},
				None => match self.messages.recv() {
					Ok(msg) => Some(msg),
					Err(_) => break,
				},
			};
			let mut stop = first.is_some_and(|msg| self.handle(msg));
			for _ in 0..BATCH {
				if stop {
					break;
				}
				match self.messages.try_recv() {
					Ok(msg) => stop = self.handle(msg),
					Err(_) => break,
				}
			}
			if stop {
				break;
			}
			self.service();
			self.out.wake();
		}
		self.close();
		self.out.wake();
	}

	/// When the session must look again without a message: the next frame,
	/// pointer position or clipboard poll due.
	fn deadline(&self) -> Option<Instant> {
		let live = self.live.as_ref()?;
		let mut at = live.clipboard_at;
		let credit = self.seq - self.acked < proto::WINDOW;
		if credit && (self.stream.ready() || live.shared.changed()) {
			at = at.min(self.last_frame.map_or_else(Instant::now, |t| t + self.gap));
		}
		if live.at.is_some() {
			at = at.min(
				live
					.at_sent_since
					.map_or_else(Instant::now, |t| t + INTERVAL),
			);
		}
		Some(at)
	}

	/// Handles one message; whether the session ends.
	fn handle(&mut self, msg: Msg) -> bool {
		match msg {
			Msg::Stop => return true,
			Msg::Nudge => {
				if let Some(live) = &self.live {
					live.shared.nudged.store(false, Ordering::Release);
				}
			},
			Msg::AudioStopped => {
				if self.sound.bitrate() == 0 {
					self.gap = pace(self.last_bytes, self.quality, 0);
				}
			},
			Msg::Request(request) => self.request(request),
		}
		false
	}

	fn request(&mut self, request: Request) {
		match request {
			Request::Open(open) => self.start(open),
			Request::Fit(fit) => {
				self.fit = fit;
				if let Some(live) = &self.live {
					let [width, height] =
						self
							.stream
							.start(live.display.width, live.display.height, fit);
					self
						.out
						.emit(Event::Started { display: live.display.clone(), width, height });
				}
			},
			Request::Ack(seq) => self.acked = self.acked.max(seq.min(self.seq)),
			Request::Quality(quality) => {
				tracing::debug!(?quality, "screen quality changed");
				if quality.looks_unlike(self.quality) && self.live.is_some() {
					// What the viewer has was encoded the old way.
					self.stream.refresh();
				}
				self.quality = quality;
				// A cap lifted or raised: the next frame need not wait out
				// the old one's pace.
				self.gap = INTERVAL;
			},
			Request::Audio(bitrate) => {
				if self.live.is_some() {
					self.set_sound(bitrate);
				}
			},
			Request::Close => {
				tracing::debug!("screen session closed by the viewer");
				self.close();
			},
			input => {
				if let Some(live) = &mut self.live {
					let mut inject = Inject {
						source: &mut *live.source,
						held:   &mut self.held,
						out:    &mut self.out,
					};
					inject.request(input);
				}
			},
		}
	}

	/// Starts (or restarts) sharing.
	fn start(&mut self, open: Open) {
		let _span = tracing::debug_span!("screen_open").entered();
		self.close_display();
		if open.audio.is_none() || open.session != self.env {
			self.set_sound(None);
		}
		self.fit = open.fit;
		self.quality = open.quality;
		self.env = open.session;
		// Frames still in flight belong to what was shared before: a viewer
		// starting over need not acknowledge them.
		self.acked = self.seq;
		self.open_display(open.display.as_deref());
		if self.live.is_some() {
			if let Some(bitrate) = open.audio {
				self.set_sound(Some(bitrate));
			}
		} else {
			self.set_sound(None);
		}
	}

	/// Opens the named display (or the main display) of the graphical session.
	fn open_display(&mut self, id: Option<&str>) {
		let displays = match source::displays(self.env.as_ref()) {
			Ok(displays) => displays,
			Err(failure) => {
				tracing::debug!(kind = ?failure.kind, "no displays to share");
				self.out.emit(Event::Failed(failure));
				return;
			},
		};
		self.out.emit(host(displays.clone()));
		let chosen = id
			.and_then(|id| displays.iter().find(|d| d.id == id))
			.or_else(|| displays.iter().find(|d| d.primary))
			.or_else(|| displays.first());
		let Some(display) = chosen.cloned() else {
			self.out.emit(Event::Failed(Failure::new(
				FailureKind::DisplayGone,
				stencil_i18n::tr!("session.no_display"),
			)));
			return;
		};
		let shared = Arc::new(Shared::new(self.inbox.clone()));
		let mut source = match (self.open)(&display, self.env.as_ref(), Sink(shared.clone())) {
			Ok(source) => source,
			Err(failure) => {
				tracing::debug!(kind = ?failure.kind, "cannot share the display");
				self.out.emit(Event::Failed(failure));
				return;
			},
		};
		let (width, height) = (display.width, display.height);
		tracing::debug!(width, height, "sharing a display");
		// What the clipboard holds already is not news.
		let _ = source.clipboard();
		self.stream.forget();
		let [width, height] = self.stream.start(display.width, display.height, self.fit);
		self
			.out
			.emit(Event::Started { display: display.clone(), width, height });
		self.live = Some(Live {
			source,
			shared,
			display,
			clipboard_at: Instant::now() + CLIPBOARD_POLL,
			shaped: false,
			cursor: None,
			at: None,
			at_sent: None,
			at_sent_since: None,
		});
	}

	/// Changes sound independently of the display and its frame credit.
	fn set_sound(&mut self, bitrate: Option<NonZeroU32>) {
		let before = self.sound.bitrate();
		if let Some(bitrate) = bitrate {
			let mut out = self.out.fork();
			let inbox = self.inbox.clone();
			if let Err(failure) = self.sound.start(self.env.as_ref(), bitrate, move |event| {
				let stopped = matches!(event, Event::AudioStatus(Some(_)));
				out.emit(event);
				out.wake();
				if stopped {
					let _ = inbox.send(Msg::AudioStopped);
				}
			}) {
				self.out.emit(Event::AudioStatus(Some(failure)));
			}
		} else {
			self.sound.stop();
		}
		let after = self.sound.bitrate();
		if after != before {
			self.gap = pace(self.last_bytes, self.quality, after);
		}
	}

	/// Stops sharing both the display and any sound.
	fn close(&mut self) {
		self.set_sound(None);
		self.close_display();
	}

	/// Releases everything held, then drops the display's source.
	fn close_display(&mut self) {
		if let Some(mut live) = self.live.take() {
			Inject { source: &mut *live.source, held: &mut self.held, out: &mut self.out }.release();
			self.held.pointer = None;
			self.stream.forget();
			drop(live);
		}
	}

	/// Acts on what the backend reported, then sends what is due.
	fn service(&mut self) {
		let Some(live) = &mut self.live else { return };
		let notes = std::mem::take(&mut *live.shared.notes.lock());
		if let Some(failure) = notes.failed {
			tracing::debug!(kind = ?failure.kind, "sharing stopped");
			self.close();
			self.out.emit(Event::Failed(failure));
			return;
		}
		if notes.displays && !self.relist() {
			return;
		}
		let Some(live) = &mut self.live else { return };
		if notes.shaped && !(live.shaped && live.cursor == notes.cursor) {
			live.shaped = true;
			live.cursor.clone_from(&notes.cursor);
			self.out.emit(Event::Cursor(notes.cursor));
		}
		if let Some(at) = notes.at {
			live.at = (live.at_sent != Some(at)).then_some(at);
		}
		let now = Instant::now();
		let due = |since: Option<Instant>| since.is_none_or(|t| now >= t + INTERVAL);
		if let Some(at) = live.at
			&& due(live.at_sent_since)
		{
			live.at = None;
			live.at_sent = Some(at);
			live.at_sent_since = Some(now);
			self.out.emit(Event::CursorAt { x: at.x, y: at.y });
		}
		if now >= live.clipboard_at {
			live.clipboard_at = now + CLIPBOARD_POLL;
			if let Some(text) = live.source.clipboard() {
				self.out.emit(Event::Clipboard(text));
			}
		}
		if self.seq - self.acked < proto::WINDOW
			&& self.last_frame.is_none_or(|t| now >= t + self.gap)
		{
			self.frame(now);
		}
	}

	/// Lists the displays again after a change; whether sharing goes on.
	fn relist(&mut self) -> bool {
		let Some(live) = &mut self.live else {
			return false;
		};
		let displays = match source::displays(self.env.as_ref()) {
			Ok(displays) => displays,
			Err(failure) => {
				tracing::debug!(kind = ?failure.kind, "cannot list displays after a change");
				return true;
			},
		};
		self.out.emit(host(displays.clone()));
		if let Some(display) = displays.into_iter().find(|d| d.id == live.display.id) {
			// Its size is what frames say.
			live.display =
				Display { width: live.display.width, height: live.display.height, ..display };
			return true;
		}
		tracing::debug!("the shared display went away");
		self.close();
		self.out.emit(Event::Failed(Failure::new(
			FailureKind::DisplayGone,
			stencil_i18n::tr!("session.display_gone"),
		)));
		false
	}

	/// Sends what changed as a frame.
	fn frame(&mut self, now: Instant) {
		let Some(live) = &mut self.live else { return };
		if let Some([width, height]) = live
			.shared
			.take(&mut self.stream.src, &mut self.stream.damage)
		{
			if !self.stream.fits(width, height) {
				tracing::debug!(width, height, "the shared display changed size");
				live.display.width = width;
				live.display.height = height;
				let [w, h] = self.stream.start(width, height, self.fit);
				self
					.out
					.emit(Event::Started { display: live.display.clone(), width: w, height: h });
			}
			self.stream.took();
		}
		if !self.stream.ready() {
			return;
		}
		let _span = tracing::trace_span!("screen_frame").entered();
		let tiles = self.stream.frame(self.quality);
		if tiles.is_empty() {
			return;
		}
		self.seq += 1;
		self.last_frame = Some(now);
		self.last_bytes = bytes(&tiles);
		self.gap = pace(self.last_bytes, self.quality, self.sound.bitrate());
		self.out.emit(Event::Frame { seq: self.seq, tiles });
	}
}

/// The host's displays, codecs and ability to share sound.
fn host(displays: Vec<Display>) -> Event {
	Event::Host {
		os: source::os(),
		displays,
		codecs: Codec::ALL.to_vec(),
		audio: audio::available(),
	}
}

/// Bytes `tiles` take on the wire, near enough for the bitrate cap.
fn bytes(tiles: &[Tile]) -> usize {
	tiles
		.iter()
		.map(|t| {
			TILE_OVERHEAD
				+ match &t.data {
					TileData::Solid(_) => 4,
					TileData::Lz4(data) | TileData::Jpeg(data) => data.len(),
				}
		})
		.sum()
}

/// How long after a frame of `bytes` the next may go: at least the frame
/// interval, or as long as sending it takes in the bandwidth sound leaves.
fn pace(bytes: usize, quality: Quality, audio_kbps: u32) -> Duration {
	let Some(kbps) = quality.bitrate else {
		return INTERVAL;
	};
	let cap = kbps.get();
	let video = cap.saturating_sub(audio_kbps).max(cap.min(MIN_VIDEO_KBPS));
	#[expect(clippy::cast_precision_loss, reason = "a frame's bytes are far below 2^52")]
	let seconds = bytes as f64 * 8.0 / (f64::from(video) * 1000.0);
	INTERVAL.max(Duration::from_secs_f64(seconds))
}

/// Injects a viewer's input into a source, keeping [`Held`] and reporting
/// whether the host takes it.
struct Inject<'a> {
	source: &'a mut dyn Source,
	held:   &'a mut Held,
	out:    &'a mut Out,
}

impl Inject<'_> {
	fn request(&mut self, request: Request) {
		match request {
			Request::Pointer { x, y, buttons, mods } => {
				if !(x.is_finite() && y.is_finite()) {
					return;
				}
				self.mods(mods);
				self.motion(x, y);
				for button in Button::ALL {
					if buttons.has(button) != self.held.buttons.has(button) {
						self.button(button, buttons.has(button));
					}
				}
			},
			Request::Wheel { x, y, dx, dy, lines, mods } => {
				if !(x.is_finite() && y.is_finite() && dx.is_finite() && dy.is_finite()) {
					return;
				}
				self.mods(mods);
				self.motion(x, y);
				let result = self.source.wheel(dx, dy, lines);
				self.report(result);
			},
			Request::Key { code, down, mods } => {
				// A modifier key's own event goes first, so matching the
				// modifiers does not press it twice.
				if MODIFIERS
					.iter()
					.any(|&(_, left, right)| code == left || code == right)
				{
					self.key(code, down);
					self.mods(mods);
				} else {
					self.mods(mods);
					self.key(code, down);
				}
			},
			Request::Text(text) => {
				let result = self.source.text(&text);
				self.report(result);
			},
			Request::Clipboard(text) => {
				let result = self.source.set_clipboard(&text);
				self.report(result);
			},
			Request::Release => self.release(),
			Request::Open(_)
			| Request::Fit(_)
			| Request::Ack(_)
			| Request::Quality(_)
			| Request::Audio(_)
			| Request::Close => {},
		}
	}

	/// Reports `result` when it changes whether the host takes input;
	/// whether it did.
	fn report(&mut self, result: Result<(), Failure>) -> bool {
		match result {
			Ok(()) => {
				if std::mem::take(&mut self.held.refused) {
					tracing::debug!("the host takes input again");
					self.out.emit(Event::Input(None));
				}
				true
			},
			Err(failure) => {
				if !std::mem::replace(&mut self.held.refused, true) {
					tracing::debug!(kind = ?failure.kind, "the host refuses input");
					self.out.emit(Event::Input(Some(failure)));
				}
				false
			},
		}
	}

	fn key(&mut self, code: Code, down: bool) {
		let result = self.source.key(code, down);
		let ok = self.report(result);
		if !down {
			self.held.keys.retain(|&held| held != code);
		} else if ok && !self.held.keys.contains(&code) {
			self.held.keys.push(code);
		}
	}

	fn button(&mut self, button: Button, down: bool) {
		let result = self.source.button(button, down);
		if self.report(result) || !down {
			let bit = button.bit().0;
			self.held.buttons.0 = if down {
				self.held.buttons.0 | bit
			} else {
				self.held.buttons.0 & !bit
			};
		}
	}

	fn motion(&mut self, x: f32, y: f32) {
		if self.held.pointer != Some(stencil_math::Vec2::new(x, y)) {
			let result = self.source.motion(x, y);
			if self.report(result) {
				self.held.pointer = Some(stencil_math::Vec2::new(x, y));
			}
		}
	}

	/// Holds exactly the modifiers of `mods`, pressing new ones before
	/// releasing old ones so a shortcut swap never taps Alt or Win alone.
	fn mods(&mut self, mods: Mods) {
		for (modifier, left, right) in MODIFIERS {
			if mods.contains(modifier)
				&& !self.held.keys.contains(&left)
				&& !self.held.keys.contains(&right)
			{
				self.key(left, true);
			}
		}
		for (modifier, left, right) in MODIFIERS {
			if !mods.contains(modifier) {
				if self.held.keys.contains(&left) {
					self.key(left, false);
				}
				if self.held.keys.contains(&right) {
					self.key(right, false);
				}
			}
		}
	}

	/// Lets go of all held keys and buttons.
	fn release(&mut self) {
		while let Some(&code) = self.held.keys.last() {
			self.key(code, false);
		}
		for button in Button::ALL {
			if self.held.buttons.has(button) {
				self.button(button, false);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{thread::sleep, time::Duration};

	use super::*;
	use crate::{Mirror, proto::TileData, scale::Scaler, synthetic};

	/// Longest a test waits for something that must happen.
	const PATIENCE: Duration = Duration::from_secs(10);

	/// How long a test waits for something that must not happen.
	const QUIET: Duration = Duration::from_millis(300);

	/// A call a source received.
	#[derive(Clone, Debug, PartialEq)]
	enum Call {
		Motion(stencil_math::Vec2),
		Button(Button, bool),
		Wheel(stencil_math::Vec2, bool),
		Key(Code, bool),
		Text(String),
		Clipboard(String),
	}

	type Log = Arc<Mutex<Vec<Call>>>;

	/// The synthetic source, logging each call; it refuses pointer motion to
	/// negative x.
	struct Logged {
		inner: Box<dyn Source>,
		log:   Log,
	}

	impl Source for Logged {
		fn motion(&mut self, x: f32, y: f32) -> Result<(), Failure> {
			if x < 0.0 {
				return Err(Failure::new(FailureKind::InputPermission, "refused"));
			}
			self
				.log
				.lock()
				.push(Call::Motion(stencil_math::Vec2::new(x, y)));
			self.inner.motion(x, y)
		}

		fn button(&mut self, button: Button, down: bool) -> Result<(), Failure> {
			self.log.lock().push(Call::Button(button, down));
			self.inner.button(button, down)
		}

		fn wheel(&mut self, dx: f32, dy: f32, lines: bool) -> Result<(), Failure> {
			self
				.log
				.lock()
				.push(Call::Wheel(stencil_math::Vec2::new(dx, dy), lines));
			self.inner.wheel(dx, dy, lines)
		}

		fn key(&mut self, code: Code, down: bool) -> Result<(), Failure> {
			self.log.lock().push(Call::Key(code, down));
			self.inner.key(code, down)
		}

		fn text(&mut self, text: &str) -> Result<(), Failure> {
			self.log.lock().push(Call::Text(text.into()));
			self.inner.text(text)
		}

		fn clipboard(&mut self) -> Option<String> {
			self.inner.clipboard()
		}

		fn set_clipboard(&mut self, text: &str) -> Result<(), Failure> {
			self.log.lock().push(Call::Clipboard(text.into()));
			self.inner.set_clipboard(text)
		}
	}

	/// A session over the logged synthetic source.
	struct Harness {
		server: Option<Server>,
		woke:   flume::Receiver<()>,
		log:    Log,
		sink:   Arc<Mutex<Option<Sink>>>,
		mirror: Mirror,
		canvas: Vec<u8>,
	}

	impl Harness {
		fn new() -> Self {
			source::force_synthetic();
			let (wake, woke) = flume::unbounded();
			let log = Log::default();
			let sink = Arc::new(Mutex::new(None));
			let (log2, sink2) = (log.clone(), sink.clone());
			let server = Server::start_with(
				Wake::Channel(wake),
				Box::new(move |display: &Display, session: Option<&SessionEnv>, sink: Sink| {
					*sink2.lock() = Some(sink.clone());
					let inner = source::open(display, session, sink)?;
					Ok(Box::new(Logged { inner, log: log2.clone() }) as Box<dyn Source>)
				}),
			)
			.expect("session thread");
			Self { server: Some(server), woke, log, sink, mirror: Mirror::new(), canvas: vec![] }
		}

		fn server(&self) -> &Server {
			self.server.as_ref().expect("server")
		}

		fn send(&self, request: Request) {
			self.server().send(request);
		}

		/// The next event within `wait`.
		fn within(&self, wait: Duration) -> Option<Event> {
			let until = Instant::now() + wait;
			loop {
				if let Some(event) = self.server().try_recv() {
					return Some(event);
				}
				let left = until.checked_duration_since(Instant::now())?;
				let _ = self.woke.recv_timeout(left);
			}
		}

		fn next(&self) -> Event {
			self.within(PATIENCE).expect("an event")
		}

		/// Takes events until `done` identifies the one the test is waiting for.
		fn wait_for(&self, mut done: impl FnMut(&Event) -> bool) -> Event {
			let until = Instant::now() + PATIENCE;
			loop {
				let wait = until
					.checked_duration_since(Instant::now())
					.expect("wait for event");
				let event = self.within(wait).expect("an event");
				if done(&event) {
					return event;
				}
			}
		}

		/// Other events may arrive, but no sound packet may go out.
		fn expect_no_audio(&self) {
			let until = Instant::now() + QUIET;
			while let Some(wait) = until.checked_duration_since(Instant::now()) {
				match self.within(wait) {
					Some(Event::Audio { seq, .. }) => panic!("unexpected audio packet {seq}"),
					Some(_) => {},
					None => break,
				}
			}
		}

		/// Opens `open`: checks the host's answer and returns the frame size.
		fn open(&self, open: Open) -> [u32; 2] {
			self.send(Request::Open(open));
			assert_eq!(self.next(), Event::Host {
				os:       source::os(),
				displays: synthetic::displays(),
				codecs:   Codec::ALL.to_vec(),
				audio:    true,
			});
			self.started()
		}

		/// Expects [`Event::Started`] for the synthetic display.
		fn started(&self) -> [u32; 2] {
			let event = self.next();
			let Event::Started { display, width, height } = &event else {
				panic!("expected a start, got {event:?}");
			};
			assert_eq!(display, &synthetic::displays()[0]);
			let size = [*width, *height];
			self.mirror.apply(event);
			size
		}

		/// Takes events until `done` holds for the mirror's pixels and the
		/// frames and other events so far: frames into the mirror
		/// (acknowledged when `ack`), the rest returned.
		fn settle(
			&mut self,
			ack: bool,
			done: impl Fn(&[u8], &[u64], &[Event]) -> bool,
		) -> (Vec<u64>, Vec<Event>) {
			let until = Instant::now() + PATIENCE;
			let (mut frames, mut others): (Vec<u64>, Vec<Event>) = (vec![], vec![]);
			while !done(self.pixels(), &frames, &others) {
				let event = until
					.checked_duration_since(Instant::now())
					.and_then(|left| self.within(left));
				let Some(event) = event else {
					panic!("never settled: frames {frames:?}, others {others:?}");
				};
				if let Event::Frame { seq, .. } = &event {
					frames.push(*seq);
				}
				if let Some(other) = self.mirror.apply(event) {
					others.push(other);
				} else if ack {
					self.send(Request::Ack(*frames.last().expect("a frame")));
				}
			}
			(frames, others)
		}

		/// The mirror's pixels (RGBA), after draining what changed.
		fn pixels(&mut self) -> &[u8] {
			let canvas = &mut self.canvas;
			self.mirror.drain(|[w, h], region| {
				canvas.resize(w as usize * h as usize * 4, 0);
				let r = region.rect;
				for row in 0..r.height as usize {
					let src = &region.pixels[row * region.stride..][..r.width as usize * 4];
					let at = ((r.y as usize + row) * w as usize + r.x as usize) * 4;
					canvas[at..at + src.len()].copy_from_slice(src);
				}
			});
			&self.canvas
		}

		/// Waits until the log has `n` calls; returns them.
		fn calls(&self, n: usize) -> Vec<Call> {
			let until = Instant::now() + PATIENCE;
			loop {
				let log = self.log.lock().clone();
				if log.len() >= n {
					return log;
				}
				assert!(Instant::now() < until, "only {} of {n} calls: {log:?}", log.len());
				sleep(Duration::from_millis(5));
			}
		}

		/// The log's calls from `from` on, once it has `n` in all.
		fn calls_after(&self, from: usize, n: usize) -> Vec<Call> {
			self.calls(from + n)[from..].to_vec()
		}
	}

	/// BGRX → opaque RGBA.
	fn rgba(bgrx: &[u8]) -> Vec<u8> {
		bgrx
			.as_chunks::<4>()
			.0
			.iter()
			.flat_map(|&[b, g, r, _]| [r, g, b, 0xff])
			.collect()
	}

	/// The scene scaled to `size`, as RGBA.
	fn scaled(scene: &synthetic::Scene, size: [u32; 2]) -> Vec<u8> {
		let src = [synthetic::WIDTH, synthetic::HEIGHT];
		let mut out = vec![0; size[0] as usize * size[1] as usize * 4];
		let [width, height] = size;
		Scaler::new(src, size).scale(
			scene.pixels(),
			&mut out,
			Rect { x: 0, y: 0, width, height },
			&mut vec![],
		);
		rgba(&out)
	}

	/// Keys and buttons held after the calls in `log`.
	fn held(log: &[Call]) -> (Vec<Code>, Vec<Button>) {
		let (mut keys, mut buttons) = (vec![], vec![]);
		for call in log {
			match *call {
				Call::Key(code, down) => {
					keys.retain(|&k| k != code);
					if down {
						keys.push(code);
					}
				},
				Call::Button(button, down) => {
					buttons.retain(|&b| b != button);
					if down {
						buttons.push(button);
					}
				},
				_ => {},
			}
		}
		(keys, buttons)
	}

	#[test]
	fn open_shares_the_display_exactly() {
		let mut h = Harness::new();
		assert_eq!(h.open(Open::default()), [synthetic::WIDTH, synthetic::HEIGHT]);
		let expected = rgba(synthetic::Scene::new().pixels());
		let (frames, others) = h.settle(true, |pixels, _, _| pixels == &expected[..]);
		assert_eq!(frames.first(), Some(&1));
		assert!(
			others
				.iter()
				.any(|e| matches!(e, Event::Cursor(Some(c)) if c.width > 0)),
			"the arrow's shape: {others:?}"
		);
	}

	#[test]
	fn credit_holds_frames_back_until_acknowledged() {
		let mut h = Harness::new();
		h.open(Open::default());
		// The first frame, not acknowledged.
		let first = h.next();
		let first = match first {
			Event::Frame { seq, .. } => {
				h.mirror.apply(first);
				seq
			},
			other => {
				h.mirror.apply(other);
				let next = h.next();
				let Event::Frame { seq, .. } = next else {
					panic!("expected a frame, got {next:?}")
				};
				h.mirror.apply(next);
				seq
			},
		};
		assert_eq!(first, 1);
		// Changes, a frame each, until the window is full.
		let mut expected = synthetic::Scene::new();
		let mut in_flight = vec![first];
		while (in_flight.len() as u64) < proto::WINDOW {
			h.send(Request::Text("x".into()));
			expected.text("x");
			let (frames, _) = h.settle(false, |_, frames, _| !frames.is_empty());
			in_flight.extend(frames);
		}
		// One more change waits for an Ack.
		h.send(Request::Text("x".into()));
		expected.text("x");
		let early = h.within(QUIET);
		assert!(!matches!(early, Some(Event::Frame { .. })), "a frame beyond the window: {early:?}");
		h.send(Request::Ack(*in_flight.last().expect("a frame")));
		let newest = rgba(expected.pixels());
		let (after, _) = h.settle(true, |pixels, _, _| pixels == &newest[..]);
		assert!(!after.is_empty(), "frames resume after an Ack");
	}

	#[test]
	fn sound_flows_without_frame_credit_and_can_stop_and_resume() {
		let h = Harness::new();
		let bitrate = NonZeroU32::new(96);
		h.open(Open { audio: bitrate, ..Open::default() });

		let mut decoder =
			etude::Decoder::new(proto::AUDIO_RATE, etude::Channels::Stereo).expect("Opus decoder");
		let mut pcm = [0.0; proto::AUDIO_FRAME * proto::AUDIO_CHANNELS as usize];
		let (mut frames, mut seq, mut packets, mut peak) = (0, 0, 0, 0.0_f32);
		h.wait_for(|event| {
			match event {
				Event::Frame { .. } => {
					frames += 1;
					assert!(frames <= proto::WINDOW, "frame went out without credit");
					h.send(Request::Text("x".into()));
				},
				Event::Audio { seq: next, data } => {
					assert_eq!(*next, seq + 1);
					seq = *next;
					let n = decoder
						.decode_float(data, &mut pcm, false)
						.expect("Opus packet");
					assert_eq!(n, proto::AUDIO_FRAME);
					for sample in &pcm {
						peak = peak.max(sample.abs());
					}
					if frames == proto::WINDOW {
						packets += 1;
					}
				},
				Event::AudioStatus(Some(failure)) => panic!("sound failed: {failure}"),
				_ => {},
			}
			packets == 3
		});
		assert!(peak > 0.01, "the synthetic tone decoded as silence");

		h.send(Request::Audio(None));
		// Its response follows the stop. Drain any audio already in flight.
		h.send(Request::Fit(None));
		h.wait_for(|event| {
			if let Event::Audio { seq: next, .. } = event {
				seq = *next;
			}
			matches!(event, Event::Started { .. })
		});
		h.expect_no_audio();

		h.send(Request::Audio(bitrate));
		let next = h.wait_for(|event| matches!(event, Event::Audio { .. }));
		assert!(matches!(next, Event::Audio { seq: next, .. } if next == seq + 1), "{next:?}");
	}

	#[test]
	fn sound_does_not_flow_until_requested() {
		let h = Harness::new();
		h.open(Open::default());
		h.expect_no_audio();
	}

	#[test]
	fn frames_fit_the_viewer() {
		let mut h = Harness::new();
		let scene = synthetic::Scene::new();
		assert_eq!(h.open(Open { fit: Some([640, 640]), ..Open::default() }), [640, 400]);
		let expected = scaled(&scene, [640, 400]);
		h.settle(true, |pixels, _, _| pixels == &expected[..]);
		assert_eq!(h.mirror.size(), Some([640, 400]));

		// A non-integer ratio, and a full frame after the start.
		h.send(Request::Fit(Some([300, 300])));
		assert_eq!(h.started(), [300, 188]);
		let next = h.next();
		let Event::Frame { tiles, .. } = &next else {
			panic!("expected a frame, got {next:?}")
		};
		let area: u32 = tiles.iter().map(|t| t.rect.width * t.rect.height).sum();
		assert_eq!(area, 300 * 188, "the frame after a start covers all of it");
		h.mirror.apply(next);
		let expected = scaled(&scene, [300, 188]);
		h.settle(true, |pixels, _, _| pixels == &expected[..]);

		h.send(Request::Fit(None));
		assert_eq!(h.started(), [synthetic::WIDTH, synthetic::HEIGHT]);
		let expected = rgba(scene.pixels());
		h.settle(true, |pixels, _, _| pixels == &expected[..]);
	}

	#[test]
	fn lossy_sessions_send_photographic_tiles_as_jpeg() {
		let mut h = Harness::new();
		h.open(Open { quality: Quality::LOSSY, ..Open::default() });
		// The first frame after a start carries every tile.
		let mut jpeg = vec![];
		loop {
			let event = h.next();
			let framed = if let Event::Frame { seq, tiles } = &event {
				jpeg.extend(
					tiles
						.iter()
						.filter(|t| matches!(t.data, TileData::Jpeg(_)))
						.map(|t| t.rect),
				);
				h.send(Request::Ack(*seq));
				true
			} else {
				false
			};
			h.mirror.apply(event);
			if framed {
				break;
			}
		}
		assert!(!jpeg.is_empty(), "the gradient goes as JPEG");
		let expected = rgba(synthetic::Scene::new().pixels());
		let width = synthetic::WIDTH as usize;
		let pixels = h.pixels().to_vec();
		// Lossless tiles are exact; JPEG ones close on average (sharp edges
		// inside them blur).
		let (mut lossy_px, mut lossy_error) = (0u64, 0u64);
		let pairs = pixels
			.as_chunks::<4>()
			.0
			.iter()
			.zip(expected.as_chunks::<4>().0);
		for (i, (got, want)) in pairs.enumerate() {
			let (x, y) = ((i % width) as u32, (i / width) as u32);
			let lossy = jpeg
				.iter()
				.any(|r| (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y));
			let error: u64 = got
				.iter()
				.zip(want)
				.map(|(a, b)| u64::from(a.abs_diff(*b)))
				.sum();
			if lossy {
				lossy_px += 1;
				lossy_error += error;
			} else {
				assert_eq!(error, 0, "({x}, {y}): {got:?} for {want:?}");
			}
		}
		assert!(lossy_error <= lossy_px * 3 * 3, "{lossy_error} off over {lossy_px} px");
	}

	#[test]
	fn a_quality_change_reencodes_the_whole_frame_without_starting_over() {
		let mut h = Harness::new();
		h.open(Open::default());
		let expected = rgba(synthetic::Scene::new().pixels());
		h.settle(true, |pixels, _, _| pixels == &expected[..]);
		h.send(Request::Quality(Quality::LOSSY));
		// No start: the whole frame again, its photographic tiles as JPEG.
		let next = loop {
			match h.next() {
				frame @ Event::Frame { .. } => break frame,
				started @ Event::Started { .. } => panic!("started over: {started:?}"),
				_ => {},
			}
		};
		let Event::Frame { seq, tiles } = &next else {
			unreachable!("a frame")
		};
		let area: u32 = tiles.iter().map(|t| t.rect.width * t.rect.height).sum();
		assert_eq!(area, synthetic::WIDTH * synthetic::HEIGHT, "every tile again");
		assert!(tiles.iter().any(|t| matches!(t.data, TileData::Jpeg(_))));
		h.send(Request::Ack(*seq));
		// A cap alone changes when frames go, not what they show.
		h.send(Request::Quality(Quality {
			bitrate: std::num::NonZeroU32::new(50_000),
			..Quality::LOSSY
		}));
		let quiet = h.within(QUIET);
		assert!(!matches!(quiet, Some(Event::Frame { .. })), "nothing changed: {quiet:?}");
	}

	#[test]
	fn a_bitrate_cap_spaces_frames_by_their_size() {
		let capped = |kbps| Quality { bitrate: std::num::NonZeroU32::new(kbps), ..Quality::LOSSY };
		assert_eq!(pace(10_000_000, Quality::LOSSY, 128), INTERVAL, "no cap: the frame interval");
		// 250 kB at 1 Mbit/s takes two seconds.
		assert_eq!(pace(250_000, capped(1_000), 0), Duration::from_secs(2));
		// A small frame still waits the frame interval.
		assert_eq!(pace(100, capped(1_000), 0), INTERVAL);
		assert_eq!(pace(0, capped(1), 0), INTERVAL);
		// Sound leaves 800 kbps in the first case, the minimum in the second.
		assert_eq!(pace(100_000, capped(896), 96), Duration::from_secs(1));
		assert_eq!(pace(16_000, capped(128), 256), Duration::from_secs(1));
	}

	#[test]
	fn a_new_capture_size_restarts_the_frame() {
		let mut h = Harness::new();
		let size = h.open(Open { fit: Some([320, 320]), ..Open::default() });
		let shown = scaled(&synthetic::Scene::new(), size);
		h.settle(true, |pixels, _, _| pixels == &shown[..]);
		let pixels: Vec<u8> = (0..640 * 480)
			.flat_map(|i: u32| [(i % 251) as u8, 9, 99, 0])
			.collect();
		let sink = h.sink.lock().clone().expect("a sink");
		sink.frame(&Frame {
			width:  640,
			height: 480,
			stride: 640 * 4,
			pixels: &pixels,
			dirty:  &[],
		});
		let event = h.next();
		let Event::Started { display, width, height } = &event else {
			panic!("expected a start, got {event:?}");
		};
		assert_eq!((display.width, display.height), (640, 480));
		assert_eq!([*width, *height], [320, 240]);
		h.mirror.apply(event);
		let mut expected = vec![0; 320 * 240 * 4];
		Scaler::new([640, 480], [320, 240]).scale(
			&pixels,
			&mut expected,
			Rect { x: 0, y: 0, width: 320, height: 240 },
			&mut vec![],
		);
		let expected = rgba(&expected);
		h.settle(true, |pixels, _, _| pixels == &expected[..]);
	}

	#[test]
	fn modifiers_follow_the_viewer() {
		let h = Harness::new();
		h.open(Open::default());
		let a = Code(0x04);
		h.send(Request::Key { code: a, down: true, mods: Mods::SHIFT | Mods::CONTROL });
		assert_eq!(h.calls(3), [
			Call::Key(Code::LEFT_SHIFT, true),
			Call::Key(Code::LEFT_CONTROL, true),
			Call::Key(a, true),
		]);
		h.send(Request::Key { code: a, down: false, mods: Mods::SHIFT });
		assert_eq!(h.calls_after(3, 2), [Call::Key(Code::LEFT_CONTROL, false), Call::Key(a, false)]);
		// A modifier's own key is not pressed twice.
		h.send(Request::Key { code: Code::RIGHT_ALT, down: true, mods: Mods::SHIFT | Mods::ALT });
		h.send(Request::Key { code: Code::RIGHT_ALT, down: false, mods: Mods::SHIFT });
		assert_eq!(h.calls_after(5, 2), [
			Call::Key(Code::RIGHT_ALT, true),
			Call::Key(Code::RIGHT_ALT, false)
		]);
		// A right modifier satisfies the viewer's modifier.
		h.send(Request::Key { code: Code::RIGHT_SHIFT, down: true, mods: Mods::SHIFT });
		h.send(Request::Key { code: Code::LEFT_SHIFT, down: false, mods: Mods::SHIFT });
		h.send(Request::Pointer {
			x:       1.0,
			y:       2.0,
			buttons: Buttons(0),
			mods:    Mods::SHIFT | Mods::META,
		});
		assert_eq!(h.calls_after(7, 4), [
			Call::Key(Code::RIGHT_SHIFT, true),
			Call::Key(Code::LEFT_SHIFT, false),
			Call::Key(Code::LEFT_META, true),
			Call::Motion(stencil_math::Vec2::new(1.0, 2.0)),
		]);
		h.send(Request::Wheel {
			x:     1.0,
			y:     2.0,
			dx:    0.0,
			dy:    3.0,
			lines: true,
			mods:  Mods::NONE,
		});
		assert_eq!(h.calls_after(11, 3), [
			Call::Key(Code::RIGHT_SHIFT, false),
			Call::Key(Code::LEFT_META, false),
			Call::Wheel(stencil_math::Vec2::new(0.0, 3.0), true),
		]);
		// Swapping Alt for Meta must press Meta before releasing Alt.
		let q = Code(0x14);
		h.send(Request::Key { code: Code::RIGHT_ALT, down: true, mods: Mods::ALT });
		h.send(Request::Key { code: q, down: true, mods: Mods::META });
		h.send(Request::Key { code: q, down: false, mods: Mods::NONE });
		assert_eq!(h.calls_after(14, 6), [
			Call::Key(Code::RIGHT_ALT, true),
			Call::Key(Code::LEFT_META, true),
			Call::Key(Code::RIGHT_ALT, false),
			Call::Key(q, true),
			Call::Key(Code::LEFT_META, false),
			Call::Key(q, false),
		]);
		assert_eq!(held(&h.calls(20)), (vec![], vec![]));
	}

	#[test]
	fn release_close_and_drop_let_go() {
		let mut h = Harness::new();
		h.open(Open::default());
		let press = |h: &Harness, key: u16, buttons: Buttons| {
			let n = h.log.lock().len();
			h.send(Request::Pointer { x: 100.0, y: 100.0, buttons, mods: Mods::META });
			h.send(Request::Key { code: Code(key), down: true, mods: Mods::META });
			let log = h.calls(n + 1);
			let until = Instant::now() + PATIENCE;
			while !h.log.lock().contains(&Call::Key(Code(key), true)) {
				assert!(Instant::now() < until, "the key never went down: {log:?}");
				sleep(Duration::from_millis(5));
			}
			let (keys, held_buttons) = held(&h.log.lock());
			assert_eq!(keys, [Code::LEFT_META, Code(key)]);
			assert_eq!(held_buttons.len(), buttons.0.count_ones() as usize);
		};
		let released = |h: &Harness| {
			let until = Instant::now() + PATIENCE;
			loop {
				let log = h.log.lock().clone();
				if held(&log) == (vec![], vec![]) {
					return log;
				}
				assert!(Instant::now() < until, "still held: {:?}", held(&log));
				sleep(Duration::from_millis(5));
			}
		};

		press(&h, 0x05, Buttons(Button::Left.bit().0 | Button::Right.bit().0));
		let n = h.log.lock().len();
		h.send(Request::Release);
		// Keys last pressed first, then buttons.
		assert_eq!(released(&h)[n..], [
			Call::Key(Code(0x05), false),
			Call::Key(Code::LEFT_META, false),
			Call::Button(Button::Left, false),
			Call::Button(Button::Right, false),
		]);

		press(&h, 0x06, Buttons(Button::Back.bit().0));
		h.send(Request::Close);
		released(&h);
		// Closed: input goes nowhere.
		let n = h.log.lock().len();
		h.send(Request::Key { code: Code(0x07), down: true, mods: Mods::NONE });
		sleep(QUIET);
		assert_eq!(h.log.lock().len(), n);

		// The closed session's frames and cursor, sent before it closed.
		while h.server().try_recv().is_some() {}
		h.open(Open::default());
		press(&h, 0x08, Buttons(Button::Middle.bit().0));
		drop(h.server.take());
		assert_eq!(held(&h.log.lock()), (vec![], vec![]), "dropping the server releases all");
	}

	#[test]
	fn pointer_positions_and_clipboard_come_back() {
		let h = Harness::new();
		h.open(Open::default());
		for i in 0..50 {
			h.send(Request::Pointer {
				x:       i as f32,
				y:       7.0,
				buttons: Buttons(0),
				mods:    Mods::NONE,
			});
		}
		h.send(Request::Clipboard("copied".into()));
		let until = Instant::now() + PATIENCE;
		let (mut at, mut clipboard) = (vec![], None);
		while clipboard.is_none() || at.last() != Some(&stencil_math::Vec2::new(49.0, 7.0)) {
			assert!(Instant::now() < until, "positions {at:?}, clipboard {clipboard:?}");
			match h.within(PATIENCE) {
				Some(Event::CursorAt { x, y }) => at.push(stencil_math::Vec2::new(x, y)),
				Some(Event::Clipboard(text)) => clipboard = Some(text),
				Some(Event::Frame { seq, .. }) => h.send(Request::Ack(seq)),
				_ => {},
			}
		}
		assert_eq!(clipboard.as_deref(), Some("copied"));
		assert!(h.log.lock().contains(&Call::Clipboard("copied".into())));
	}

	#[test]
	fn refused_input_is_reported_once() {
		let h = Harness::new();
		h.open(Open::default());
		let pointer = |x: f32| Request::Pointer { x, y: 1.0, buttons: Buttons(0), mods: Mods::NONE };
		h.send(pointer(-1.0));
		h.send(pointer(-2.0));
		h.send(pointer(3.0));
		// Both reports, then a quiet spell for a repeat.
		let mut reports = vec![];
		let until = Instant::now() + PATIENCE;
		while reports.len() < 2 {
			assert!(Instant::now() < until, "reports {reports:?}");
			if let Some(Event::Input(report)) = h.within(PATIENCE) {
				reports.push(report.map(|f| f.kind));
			}
		}
		while let Some(event) = h.within(QUIET) {
			if let Event::Input(report) = event {
				reports.push(report.map(|f| f.kind));
			}
		}
		assert_eq!(reports, [Some(FailureKind::InputPermission), None]);
	}

	#[test]
	fn capture_failures_and_display_changes_reach_the_viewer() {
		let mut h = Harness::new();
		h.open(Open::default());
		let shown = rgba(synthetic::Scene::new().pixels());
		h.settle(true, |pixels, _, _| pixels == &shown[..]);
		let sink = h.sink.lock().clone().expect("a sink");
		sink.displays_changed();
		assert_eq!(h.next(), Event::Host {
			os:       source::os(),
			displays: synthetic::displays(),
			codecs:   Codec::ALL.to_vec(),
			audio:    true,
		});

		h.send(Request::Key { code: Code(0x09), down: true, mods: Mods::NONE });
		h.calls(1);
		let failure = Failure::new(FailureKind::DisplayGone, "unplugged");
		sink.fail(failure.clone());
		let (_, others) = h.settle(true, |_, _, others| !others.is_empty());
		assert_eq!(others, [Event::Failed(failure)]);
		assert_eq!(held(&h.log.lock()), (vec![], vec![]), "a failed source lets go first");
	}
}

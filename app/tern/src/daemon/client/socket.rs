//! How requests reach the daemon ([`Transport`]): this machine's socket,
//! written by a thread of its own within a byte budget ([`Socket`],
//! [`BoundedQueue`]), or nowhere ([`Silent`]).

use super::*;

/// How requests reach the daemon: its local socket, or a network link.
pub(in crate::daemon) trait Transport: Send + Sync {
	/// Sends a request; a broken connection shows up as an [`Update`].
	fn send(&self, request: &Request);
	/// Sends git `request` ([`Request::Git`]), made while the link was in
	/// git epoch `_epoch` ([`Shared::git_current`]). A link that queues
	/// requests across an outage drops the ones it has not written once
	/// the epoch moves on: their engines and finds ended with the
	/// connection, and [`Shared::reconnected`] asks again what still
	/// matters.
	fn send_git(&self, request: &Request, _epoch: u64) {
		self.send(request);
	}
	/// Sends sync `request` ([`Request::Sync`], [`Request::HistoryPage`],
	/// [`Request::Shown`]), made for connection `_generation`
	/// ([`Shared::pull_current`]). A link that queues requests across an
	/// outage drops the ones it has not written once the link dropped: the
	/// next connection syncs every pane afresh, and one asked twice would
	/// get its output twice.
	fn send_pull(&self, request: &Request, _generation: u64) {
		self.send(request);
	}
	/// Ends the connection; the daemon keeps every program running.
	fn close(&self);
	/// Whether a daemon answers what it sends: not a replayed recording's
	/// ([`Silent`]), whose questions fail at once.
	fn answers(&self) -> bool {
		true
	}
	/// The smoothed round-trip time to the daemon, over a network.
	fn rtt(&self) -> Option<Duration>;
	/// Has a network link that is [`LinkState::Stalled`] or
	/// [`LinkState::Reconnecting`] try a fresh connection now; nothing for a
	/// local socket.
	fn reconnect(&self) {}
	/// The app came back to the front: a network link makes sure its
	/// connection still answers, connecting afresh soon when it does not,
	/// and its pages' loopback servers listen again; nothing for a local
	/// socket.
	fn check(&self) {}
	/// The mobile app entered the background (`true`) or came back to the
	/// front (`false`): in the background, a reconnecting network link pauses
	/// retries instead of waking the radio every 2 s, and active connections
	/// relax keep-alives; nothing for a local socket.
	fn set_background(&self, _background: bool) {}
	/// The proxy that loads pages through a network link's host, started
	/// the first time, connecting loopback names and addresses on the
	/// machine `localhost` says ([`Client::page_proxy`]); `None` for a local
	/// socket, or when it cannot start.
	#[cfg(native)]
	fn page_proxy(&self, _localhost: RemoteLocalhost) -> Option<crate::daemon::remote::PageProxy> {
		None
	}
	/// The route through which pages load a network link's host's files,
	/// and its `localhost` when `forward` ([`Client::page_addresses`]);
	/// `wake` wakes the window when a page asks for a file. `None` for a
	/// local socket.
	#[cfg(native)]
	fn page_addresses(
		&self,
		_forward: bool,
		_wake: &dyn Fn() -> stencil_thread::Wake,
	) -> Option<stencil_webview::WebAddresses> {
		None
	}
	/// Readies page `url` of a network link's host's `localhost` for this
	/// machine's default browser ([`Client::forward_page`]); `wake` as for
	/// [`Self::page_addresses`].
	///
	/// # Errors
	/// It is a local socket, or the page cannot be forwarded.
	#[cfg(desktop)]
	fn forward_page(
		&self,
		_url: &str,
		_wake: &dyn Fn() -> stencil_thread::Wake,
	) -> io::Result<crate::daemon::remote::LocalPage> {
		Err(io::ErrorKind::Unsupported.into())
	}
	/// The ports of a network link's host forwarded for the default browser
	/// ([`Client::forwarded_ports`]); none for a local socket.
	#[cfg(desktop)]
	fn forwarded_ports(&self) -> Vec<crate::daemon::remote::ForwardedPort> {
		Vec::new()
	}
	/// Stops forwarding `_port` ([`Client::stop_forward`]).
	#[cfg(desktop)]
	fn stop_forward(&self, _port: &crate::daemon::remote::ForwardedPort) {}
	/// The files the link's pages asked for since the last call
	/// ([`Client::page_asks`]).
	#[cfg(native)]
	fn page_asks(&self) -> Vec<crate::daemon::remote::FileAsk> {
		Vec::new()
	}
}

/// No daemon: a replayed recording's client ([`Client::replaying`]), whose
/// requests go nowhere.
pub(in crate::daemon) struct Silent;

impl Transport for Silent {
	fn send(&self, _: &Request) {}

	fn close(&self) {}

	fn answers(&self) -> bool {
		false
	}

	fn rtt(&self) -> Option<Duration> {
		None
	}
}

/// Maximum bytes of requests held queued behind the frame currently being
/// written before the transport drops/closes the stalled connection instead of
/// blocking the sending thread (UI thread). A single frame sent into an empty
/// queue always fits (so a paste of any size goes at once).
#[cfg(native)]
pub(in crate::daemon) const SEND_BUDGET: usize = 64 << 20;

/// Result of attempting a non-blocking budgeted enqueue on [`BoundedQueue`].
#[cfg(native)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon) enum PushOutcome {
	/// The frame was accepted and enqueued within the byte budget.
	Queued,
	/// Enqueueing this frame would exceed the budget while frames are already
	/// waiting; the queue has transitioned to closed so the transport can tear
	/// down or reset the connection without blocking the caller.
	Overflow {
		/// Bytes already waiting before this frame.
		waiting: usize,
	},
	/// The queue was already closed or its receiver ended.
	Closed,
}

/// Non-blocking byte-budgeted queue accounting shared by local ([`Socket`])
/// and remote (`crate::daemon::remote::client::Remote`) transports.
#[cfg(native)]
pub(in crate::daemon) struct BoundedQueue {
	/// Bytes sent and not yet taken by the writer; `None` once closed.
	bytes:  Mutex<Option<usize>>,
	/// Maximum waiting bytes allowed when frames are already queued.
	budget: usize,
}

#[cfg(native)]
impl BoundedQueue {
	/// Creates an open queue enforcing `budget` queued bytes.
	pub(in crate::daemon) const fn new(budget: usize) -> Self {
		Self { bytes: Mutex::new(Some(0)), budget }
	}

	/// The configured byte budget.
	pub(in crate::daemon) const fn budget(&self) -> usize {
		self.budget
	}

	/// Attempts to reserve `len` bytes and invoke `send` under the queue lock so
	/// frames stay ordered with byte accounting. Never blocks waiting for room:
	/// if `waiting > 0 && waiting + len > budget`, closes the queue (`None`) and
	/// returns [`PushOutcome::Overflow`].
	pub(in crate::daemon) fn push(&self, len: usize, send: impl FnOnce() -> bool) -> PushOutcome {
		let mut bytes = self.bytes.lock();
		let Some(waiting) = *bytes else {
			return PushOutcome::Closed;
		};
		if waiting == 0 || waiting.saturating_add(len) <= self.budget {
			if send() {
				*bytes = Some(waiting.saturating_add(len));
				PushOutcome::Queued
			} else {
				*bytes = None;
				PushOutcome::Closed
			}
		} else {
			*bytes = None;
			PushOutcome::Overflow { waiting }
		}
	}

	/// The writer took a frame of `len` bytes from the queue.
	pub(in crate::daemon) fn took(&self, len: usize) {
		if let Some(waiting) = self.bytes.lock().as_mut() {
			*waiting = waiting.saturating_sub(len);
		}
	}

	/// Marks the queue closed; subsequent pushes drop immediately.
	pub(in crate::daemon) fn close(&self) {
		*self.bytes.lock() = None;
	}

	/// Whether the queue has been closed (ended or overflowed).
	pub(in crate::daemon) fn is_closed(&self) -> bool {
		self.bytes.lock().is_none()
	}

	/// Reopens a closed queue after draining stale frames (remote reconnect).
	pub(in crate::daemon) fn reopen(&self) {
		*self.bytes.lock() = Some(0);
	}

	/// Current waiting bytes, or `None` when closed.
	#[cfg(all(test, desktop))]
	pub(in crate::daemon) fn waiting(&self) -> Option<usize> {
		*self.bytes.lock()
	}
}

/// The local daemon's socket (a named pipe on Windows), written by a thread of
/// its own in the order requests were sent ([`Socket::open`]), so sending
/// threads (the window's UI thread: every key, paste and resize) never block
/// on a stalled daemon. Exceeding [`SEND_BUDGET`] while frames wait closes the
/// connection immediately so normal link-lost / reconnect handling takes over.
#[cfg(native)]
pub(in crate::daemon) struct Socket {
	/// Frames for the writer thread, oldest first; `None` ends the connection
	/// once the frames before it went out.
	frames:            Sender<Option<Bytes>>,
	/// Non-blocking byte budget for `frames`.
	pub(super) queued: Arc<BoundedQueue>,
	/// Handle cloned from the stream to shut it down immediately on overflow,
	/// waking both a writer blocked in `write_frame` and the reader thread.
	abort:             Stream,
}

#[cfg(native)]
impl Socket {
	/// Starts the thread writing what is sent to `stream`, the clone of the
	/// connection the reader thread does not read, holding at most `budget`
	/// bytes ([`SEND_BUDGET`]) behind the frame it writes.
	///
	/// # Errors
	/// When the stream cannot be cloned or the writer thread cannot start.
	pub(super) fn open(mut stream: Stream, budget: usize) -> io::Result<Self> {
		let abort = stream.try_clone()?;
		let (frames, queue) = flume::unbounded::<Option<Bytes>>();
		let queued = Arc::new(BoundedQueue::new(budget));
		let writer = Arc::clone(&queued);
		stencil_thread::Builder::new("tern-daemon-writer", stencil_thread::Qos::User).spawn(
			move || {
				// Every key typed into a pane crosses this thread.
				while let Ok(frame) = queue.recv() {
					let Some(frame) = frame else {
						let _ = stream.shutdown(std::net::Shutdown::Both);
						break;
					};
					writer.took(frame.len());
					if let Err(error) = wire::write_frame(&mut stream, &frame) {
						tracing::debug!(error = %error, "daemon connection writer ended");
						break;
					}
				}
				writer.close();
			},
		)?;
		Ok(Self { frames, queued, abort })
	}
}

#[cfg(native)]
impl Transport for Socket {
	fn send(&self, request: &Request) {
		// Encoded on the sending thread: the writer only writes.
		if let Ok(frame) = request.frame() {
			let len = frame.len();
			if let PushOutcome::Overflow { waiting } = self
				.queued
				.push(len, || self.frames.send(Some(frame)).is_ok())
			{
				tracing::warn!(
					waiting,
					frame = len,
					budget = self.queued.budget(),
					"the session daemon is not reading; closing stalled connection"
				);
				let _ = self.frames.send(None);
				let _ = self.abort.shutdown(std::net::Shutdown::Both);
			}
		}
	}

	fn close(&self) {
		// After every request sent before it: a window closing for good says
		// so ([`Client::close_window`]) before it detaches.
		let _ = self.frames.send(None);
	}

	fn rtt(&self) -> Option<Duration> {
		None
	}
}

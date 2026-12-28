//! A local terminal's output queue and the thread filling it: it drains the
//! pseudoterminal into the queue, so reading overlaps parsing.
//!
//! macOS hands the master at most 1 KiB per read however much the program
//! wrote, so a thread that woke its consumer per read would wake it per KiB,
//! and every syscall per KiB caps the stream. The master is non-blocking
//! (input that finds no room waits in `port::Port`): after `poll` reports
//! output the thread reads until the pseudoterminal runs dry, up to
//! [`BATCH`], one syscall per KiB. An interactive trickle is queued at once.
//! A stream that filled the kernel queue ([`SATURATED`]) gets
//! [`REFILL_RETRIES`] immediate reads to ride out short refill gaps. Before
//! sleeping for a refill it publishes even a partial batch: an idle parser
//! gets the tail now, and a busy one finds it with the bytes already queued.
//! Thus no poll timeout lies on the path to answering the last query in a
//! burst. A full batch needs neither a refill poll nor a copy into an empty
//! queue; its allocation passes from reader to queue to consumer and back.
//!
//! The queue is bounded: while it holds [`QUEUE_CAP`] bytes the thread reads
//! nothing until the consumer takes them ([`Shared::take`]), so a program
//! that writes faster than its terminal parses (`yes`) blocks on the kernel
//! queue instead of growing memory.
//!
//! On Unix a thread reads only while output flows ([`read_loop`]): it polls
//! the pseudoterminal together with a stop pipe, so a stop ends it between
//! batches with everything it read queued, and after [`IDLE`] without output
//! it hands the pseudoterminal back to the shared poller (`poller`) and ends,
//! so a quiet terminal holds no thread. A `ConPTY` pipe cannot be polled;
//! there the thread ([`Reader`]) blocks in its reads for the terminal's life.

#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::{
	fs::File,
	io::PipeReader,
	mem::MaybeUninit,
	os::fd::{AsRawFd as _, RawFd},
	time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};
use stencil_thread::Wake;
#[cfg(windows)]
use stencil_thread::{Builder, Qos};

/// Most bytes gathered into one batch.
pub(super) const BATCH: usize = 64 * 1024;
/// Bytes gathered that mark the program as streaming: a full kernel queue
/// on macOS, so the writer is waiting for room.
#[cfg(unix)]
const SATURATED: usize = 1024;
/// Immediate reads a streaming batch gets each time the pseudoterminal
/// runs dry, before it waits in `poll`: the writer refills the kernel queue
/// within microseconds, and a failed read is cheaper than a sleep and a
/// wakeup, which on a busy machine may come late enough to stall the
/// writer. Measured with a window drawing the stream: 64 drains `cat`
/// steadiest (median 222 MB/s, worst 210), against 8 (135, worst 58), 16
/// and 32.
#[cfg(unix)]
const REFILL_RETRIES: usize = 64;
/// The longest a streaming batch gathers: well under a frame, so batching
/// never shows.
#[cfg(unix)]
const BATCH_BUDGET: Duration = Duration::from_millis(3);
/// How long a reader thread waits for more output before it parks the
/// pseudoterminal with the poller and ends: a program that prints every few
/// seconds costs one thread start per burst, a quiet one no thread at all.
#[cfg(unix)]
pub(super) const IDLE: Duration = Duration::from_secs(2);
/// The most a terminal's queue holds before its reader stops reading.
///
/// 1 MiB is 16 batches. A consumer parsing faster than the program writes
/// never reaches it, and one that takes the queue once per frame still
/// passes over 100 MB/s at 120 Hz, about what the parser does; beyond that
/// the program is held back by the kernel queue. At most one final read
/// of up to `BATCH` crosses this watermark. The consumer can be parsing
/// the preceding queue while the reader fills the next. A consumer here
/// may be a UI or daemon loop busy elsewhere for a few milliseconds.
pub(super) const QUEUE_CAP: usize = 1 << 20;

/// A terminal's output queue as the thread filling it and the consumer
/// taking it share it.
pub(super) struct Shared {
	/// The bytes queued by the PTY reader.
	queue:     Mutex<Vec<u8>>,
	/// Wakes the consumer.
	wake:      Wake,
	/// Signaled when the consumer takes the queue, or the thread must stop.
	taken:     Condvar,
	/// The thread must stop (set under the queue's lock).
	stopping:  AtomicBool,
	/// The thread holds bytes of a batch it has yet to queue (cleared under
	/// the queue's lock as it queues them, so a consumer that sees it set
	/// under that lock is sure to be woken for them).
	gathering: AtomicBool,
	/// The pseudoterminal reached its end: nothing more will be read.
	closed:    AtomicBool,
}

impl Shared {
	/// A queue that runs `wake` for its consumer.
	pub(super) const fn new(wake: Wake) -> Self {
		Self {
			queue: Mutex::new(Vec::new()),
			wake,
			taken: Condvar::new(),
			stopping: AtomicBool::new(false),
			gathering: AtomicBool::new(false),
			closed: AtomicBool::new(false),
		}
	}

	/// Waits while the queue is full; false when the thread must stop.
	fn room(&self) -> bool {
		let mut queue = self.queue.lock();
		while queue.len() >= QUEUE_CAP && !self.stopping.load(Ordering::Relaxed) {
			self.taken.wait(&mut queue);
		}
		!self.stopping.load(Ordering::Relaxed)
	}

	/// Publishes the reader's first `n` bytes, ending its gather. The first
	/// publication after each take wakes the consumer; the queue lock orders
	/// that decision with both the take and any injected output.
	fn push(&self, buf: &mut Vec<u8>, n: usize) {
		let _span = tracing::trace_span!("pty_read", bytes = n).entered();
		let wake = {
			let mut queue = self.queue.lock();
			let empty = queue.is_empty();
			// Don't trade a tiny echo for a 64 KiB allocation that a quiet
			// terminal then holds onto. Backlogged batches append in order.
			if empty && n >= BATCH / 4 {
				buf.truncate(n);
				std::mem::swap(&mut *queue, buf);
			} else {
				queue.extend_from_slice(&buf[..n]);
			}
			self.gathering.store(false, Ordering::Relaxed);
			empty
		};
		if wake {
			self.wake.wake();
		}
	}

	/// The pseudoterminal ended: says so and wakes the consumer, which
	/// learns it from [`Shared::closed`].
	pub(super) fn close(&self) {
		self.closed.store(true, Ordering::Release);
		self.wake.wake();
	}

	/// Wakes the consumer when a closed Unix PTY's child becomes reapable.
	#[cfg(unix)]
	pub(super) fn child_exited(&self) {
		self.wake.wake();
	}

	/// Tells the thread to stop: at once while it waits for room, after the
	/// batch it is gathering otherwise.
	pub(super) fn halt(&self) {
		{
			let _queue = self.queue.lock();
			self.stopping.store(true, Ordering::Relaxed);
		}
		self.taken.notify_all();
	}

	/// Lets a thread read again after [`Shared::halt`].
	#[cfg(unix)]
	pub(super) fn go(&self) {
		self.stopping.store(false, Ordering::Relaxed);
	}

	/// Whether a thread must stop.
	#[cfg(unix)]
	pub(super) fn stopping(&self) -> bool {
		self.stopping.load(Ordering::Relaxed)
	}

	/// Takes the queue into the consumer's empty `buf`, leaving its previous
	/// allocation for the next read. A thread waiting for room goes on.
	pub(super) fn take(&self, buf: &mut Vec<u8>) {
		debug_assert!(buf.is_empty());
		let mut queue = self.queue.lock();
		if !queue.is_empty() {
			std::mem::swap(&mut *queue, buf);
			if buf.len() >= QUEUE_CAP {
				self.taken.notify_one();
			}
		}
	}

	/// What wakes the consumer.
	pub(super) const fn waker(&self) -> &Wake {
		&self.wake
	}

	/// Whether the queue or the reader's current batch holds more output.
	pub(super) fn pending(&self) -> bool {
		let queue = self.queue.lock();
		!queue.is_empty() || self.gathering.load(Ordering::Relaxed)
	}

	/// Bytes waiting in the local reader's queue.
	#[cfg(all(test, unix))]
	pub(super) fn queued(&self) -> usize {
		self.queue.lock().len()
	}

	/// Queues `bytes` as if the program had written them, waking the
	/// consumer: what the terminal itself shows in the program's place (a
	/// question it asks for `kitten ssh`) reaches the screen and its mirrors
	/// in order with the program's output.
	pub(super) fn inject(&self, bytes: &[u8]) {
		if bytes.is_empty() {
			return;
		}
		let wake = {
			let mut queue = self.queue.lock();
			let empty = queue.is_empty();
			queue.extend_from_slice(bytes);
			empty
		};
		if wake {
			self.wake.wake();
		}
	}

	/// The pseudoterminal reached its end (every process holding its
	/// other side closed it): nothing more will be read. Never on Windows,
	/// where the pseudoconsole stays open until the terminal drops.
	pub(super) fn closed(&self) -> bool {
		self.closed.load(Ordering::Acquire)
	}
}

/// A `ConPTY` terminal's reader thread (see the [module docs](self)).
#[cfg(windows)]
pub(super) struct Reader {
	/// What it shares with the thread.
	shared: Arc<Shared>,
}

#[cfg(windows)]
impl Reader {
	/// Starts reading `source`, running `wake` when output arrives or the pipe
	/// closes.
	pub(super) fn start(source: impl Read + Send + 'static, wake: Wake) -> std::io::Result<Self> {
		let shared = Arc::new(Shared::new(wake));
		let thread_shared = Arc::clone(&shared);
		Builder::new("term-pty-reader", Qos::User)
			.spawn(move || {
				let mut source = source;
				tracing::debug!("pty reader started");
				read_pipe(&mut source, &thread_shared);
			})
			.inspect_err(|e| tracing::warn!(error = %e, "cannot start pty reader"))?;
		Ok(Self { shared })
	}

	/// The queue the thread fills.
	pub(super) fn shared(&self) -> &Shared {
		&self.shared
	}
}

#[cfg(windows)]
impl Drop for Reader {
	/// Ends the thread without waiting for it (the terminal is gone, its
	/// output with it).
	fn drop(&mut self) {
		self.shared.halt();
	}
}

/// A Unix reader thread (see the [module docs](self)): waits for room in
/// the queue and for output (or the stop pipe), gathers a batch and queues
/// it, until the pseudoterminal closes, it is told to stop, or [`IDLE`]
/// passes without output and `park` hands the pseudoterminal on (true; false
/// when it must read on, or stop).
#[cfg(unix)]
pub(super) fn read_loop(
	source: &File,
	stopped: &PipeReader,
	shared: &Shared,
	mut park: impl FnMut() -> bool,
) {
	tracing::debug!("pty reader started");
	let mut buf = Vec::<u8>::new();
	let fd = source.as_raw_fd();
	let stop = stopped.as_raw_fd();
	let mut last = Instant::now();
	loop {
		if !shared.room() {
			break;
		}
		buf.clear();
		buf.reserve_exact(BATCH);
		let (n, ended) = gather(fd, &mut buf.spare_capacity_mut()[..BATCH], &shared.gathering);
		if n > 0 {
			// SAFETY: `gather` initialized the first `n` spare bytes.
			unsafe { buf.set_len(n) };
			shared.push(&mut buf, n);
			last = Instant::now();
		}
		if ended {
			shared.close();
			break;
		}
		if n == BATCH {
			// Still streaming. Check for stop and queue room, then drain on.
			continue;
		}
		// The PTY ran dry. Everything read is visible to the consumer before
		// we sleep, even if it takes the queue just after this point.
		let left = IDLE.saturating_sub(last.elapsed());
		// Rounded up, so a wait never ends just short of `IDLE`.
		let timeout =
			libc::c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
		let mut fds = [pollfd(fd), pollfd(stop)];
		// SAFETY: `fds` is a valid array of two pollfd structs that
		// outlives the call.
		let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
		if ready < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			tracing::warn!(error = %error, "pty reader cannot poll");
			shared.close();
			break;
		}
		if fds[1].revents != 0 {
			break;
		}
		if ready == 0 && last.elapsed() >= IDLE {
			if park() {
				tracing::trace!("pty reader parked");
				return;
			}
			// Reads on (or finds it must stop): another full wait first.
			last = Instant::now();
		}
	}
	tracing::debug!("pty reader stopped");
}

/// Reads one batch from the non-blocking master `fd` until it runs dry
/// (see the [module docs](self)), setting `gathering` once it holds bytes.
/// Returns the length of the initialized prefix of `buf` and whether the
/// pseudoterminal ended.
#[cfg(unix)]
fn gather(fd: RawFd, buf: &mut [MaybeUninit<u8>], gathering: &AtomicBool) -> (usize, bool) {
	let started = Instant::now();
	let mut gathered = 0;
	let mut retries = 0;
	loop {
		let tail = &mut buf[gathered..];
		// SAFETY: `tail` is writable for its entire length and `read`
		// initializes exactly the returned prefix on success.
		let read = unsafe { libc::read(fd, tail.as_mut_ptr().cast(), tail.len()) };
		match usize::try_from(read).map_err(|_| std::io::Error::last_os_error()) {
			Ok(0) => {
				tracing::debug!("pty reader reached end of output");
				return (gathered, true);
			},
			Ok(n) => {
				if gathered == 0 {
					gathering.store(true, Ordering::Relaxed);
				}
				gathered += n;
				retries = 0;
				if gathered == buf.len() {
					return (gathered, false);
				}
			},
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
				if gathered < SATURATED
					|| retries == REFILL_RETRIES
					|| (retries == 0 && started.elapsed() >= BATCH_BUDGET)
				{
					return (gathered, false);
				}
				retries += 1;
			},
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {},
			Err(e) => {
				// macOS reports a closed pseudoterminal as EIO.
				if e.raw_os_error() == Some(libc::EIO) {
					tracing::debug!(error = %e, "pty reader reached end of output");
				} else {
					tracing::warn!(error = %e, "pty reader exited after a read failure");
				}
				return (gathered, true);
			},
		}
	}
}

/// A poll entry waiting for input on `fd`.
#[cfg(unix)]
pub(super) const fn pollfd(fd: RawFd) -> libc::pollfd {
	libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

/// The Windows thread: waits for room in the queue, reads and queues what
/// the pipe has, until it closes or the terminal drops.
#[cfg(windows)]
fn read_pipe(source: &mut (impl Read + Send), shared: &Shared) {
	let mut buf = Vec::new();
	while shared.room() {
		// `Read` needs initialized storage. Small and backlogged batches
		// keep this allocation and its initialized tail for the next read.
		buf.resize(BATCH, 0);
		match source.read(&mut buf) {
			Ok(0) => {
				tracing::debug!("pty reader reached end of output");
				shared.close();
				break;
			},
			Ok(n) => shared.push(&mut buf, n),
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {},
			Err(e) => {
				tracing::warn!(error = %e, "pty reader exited after a read failure");
				shared.close();
				break;
			},
		}
	}
	tracing::debug!("pty reader stopped");
}

#[cfg(test)]
mod tests {
	use super::{BATCH, Shared, Wake};

	#[test]
	fn taking_output_recycles_storage_and_rearms_one_wake_for_ordered_appends() {
		let (wake, wakes) = flume::unbounded();
		let shared = Shared::new(Wake::Channel(wake));
		let mut reader = vec![b'a'; BATCH];
		let mut consumer = Vec::with_capacity(BATCH);
		let (first, spare) = (reader.as_ptr(), consumer.as_ptr());

		// The suffix of the read buffer didn't come from this read.
		shared.push(&mut reader, BATCH / 2);
		shared.take(&mut consumer);
		assert_eq!(consumer.as_ptr(), first);
		assert_eq!(consumer.len(), BATCH / 2);
		assert!(consumer.iter().all(|&b| b == b'a'));
		assert_eq!(wakes.try_iter().count(), 1);
		consumer.clear();

		reader.resize(BATCH, b'b');
		shared.push(&mut reader, BATCH / 2);
		assert_eq!(reader.as_ptr(), spare);
		shared.inject(b"!");
		reader.extend_from_slice(b"end");
		shared.push(&mut reader, 3);
		shared.take(&mut consumer);
		assert_eq!(consumer.len(), BATCH / 2 + 4);
		assert!(consumer[..BATCH / 2].iter().all(|&b| b == b'b'));
		assert_eq!(&consumer[BATCH / 2..], b"!end");
		assert_eq!(wakes.try_iter().count(), 1);
	}
}

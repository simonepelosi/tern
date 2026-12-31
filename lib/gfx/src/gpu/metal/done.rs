//! Committing a command buffer ([`commit`]) and what its completion
//! settles ([`Done`]): failures, the buffers it held, its timestamps.

use std::{
	fmt,
	ptr::NonNull,
	sync::{
		Arc, Once,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::{rc::autoreleasepool, runtime::ProtocolObject};
use objc2_foundation::{NSError, NSUnderlyingErrorKey};
use objc2_metal::{MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus};
use parking_lot::{Condvar, Mutex};

use super::{Obj, device::Shared, stopwatch::Stamped, surface::PendingPresent};

/// Command buffers this process committed, on any device.
static COMMITTED: AtomicU64 = AtomicU64::new(0);

/// How many Metal command buffers this process committed so far, on every
/// device.
///
/// A window frame's cost in command buffers is the difference over the
/// frame. A deferred frame with one recorder uses one buffer for uploads,
/// drawing and present. Cheap enough to poll every frame.
pub fn committed_command_buffers() -> u64 {
	COMMITTED.load(Ordering::Relaxed)
}

/// Command buffers committed and not completed, on every device of the
/// process, which its exit waits out ([`settle_at_exit`]).
static IN_FLIGHT: Mutex<u64> = Mutex::new(0);
/// Notified as [`IN_FLIGHT`] drops to none.
static SETTLED: Condvar = Condvar::new();

/// Longest a process's exit waits for its GPU work and any in-flight Metal
/// binary archive write: past it, the work is hung and the exit cleans up and
/// goes ahead.
const EXIT_WAIT: Duration = Duration::from_secs(2);

/// Registers [`settle_at_exit`] with `atexit` once per process.
pub(super) fn ensure_exit_hook() {
	static AT_EXIT: Once = Once::new();
	AT_EXIT.call_once(|| {
		// SAFETY: `settle_at_exit` is an `extern "C" fn()` that never
		// unwinds (it only locks, waits, and performs best-effort cleanup).
		unsafe { libc::atexit(settle_at_exit) };
	});
}

/// Counts a command buffer about to be committed, the first time making
/// the process's exit wait for those in flight.
fn enter_flight() {
	ensure_exit_hook();
	*IN_FLIGHT.lock() += 1;
}

/// A counted command buffer completed.
fn leave_flight() {
	let mut in_flight = IN_FLIGHT.lock();
	*in_flight -= 1;
	if *in_flight == 0 {
		SETTLED.notify_all();
	}
}

/// Blocks new Metal binary archive writes ([`super::archive::begin_exit`]),
/// waits up to [`EXIT_WAIT`] for the command buffers in flight as the process
/// exits, then settles any in-flight Metal binary archive write
/// ([`super::archive::settle_at_exit`]). On a macOS guest's paravirtual GPU,
/// a process ending with work still running fails the command buffers other
/// processes run meanwhile ("Caused GPU Hang") and then ignores their
/// submissions ("Ignored (for causing prior/excessive GPU errors)"): their
/// frames come back blank. Metal completes buffers on its own threads, which
/// run on through the exit.
extern "C" fn settle_at_exit() {
	super::archive::begin_exit();
	let deadline = Instant::now() + EXIT_WAIT;
	let mut in_flight = IN_FLIGHT.lock();
	while *in_flight > 0 && !SETTLED.wait_until(&mut in_flight, deadline).timed_out() {}
	drop(in_flight);
	super::archive::settle_at_exit(deadline);
}

/// What a committed command buffer settles once it completed.
#[derive(Default)]
pub(super) struct Done {
	/// Stream buffers it bound, which cannot be reused while held.
	pub(super) held:    Vec<Arc<Obj<ProtocolObject<dyn MTLBuffer>>>>,
	/// Staging chunks read by the upload blit, if attached to this buffer.
	pub(super) staged:  Vec<Arc<Obj<ProtocolObject<dyn MTLBuffer>>>>,
	/// Timestamps its passes write.
	pub(super) stamps:  Vec<Stamped>,
	/// A scheduled drawable present the layer must drain before it enables
	/// transactions.
	pub(super) present: Option<PendingPresent>,
}

impl Done {
	/// Keeps a stream slab out of its ring through encoding and GPU completion.
	pub(super) fn hold(&mut self, slab: &Arc<Obj<ProtocolObject<dyn MTLBuffer>>>) -> usize {
		if let Some(at) = self.held.iter().position(|held| Arc::ptr_eq(held, slab)) {
			return at;
		}
		let at = self.held.len();
		self.held.push(Arc::clone(slab));
		at
	}
}

/// Commits `buffer`, settling `done` when it completed: counts and raises
/// its failure, answers its timestamps and lets go of what it held.
pub(super) fn commit(
	shared: &Arc<Shared>,
	buffer: &ProtocolObject<dyn MTLCommandBuffer>,
	done: Done,
) {
	for stamp in &done.stamps {
		stamp.submitted();
	}
	// Called once; the lock only lets the handler take what it settles.
	let flight = Arc::clone(&shared.flight);
	// Counted before it is committed, until it completed: no write in place
	// while it may run.
	let busy = shared.quiet.busy();
	let serial = flight.enter();
	enter_flight();
	let pending = Mutex::new(Some((Arc::clone(shared), done, busy)));
	let handler = RcBlock::new(move |buffer: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
		let Some((shared, done, busy)) = pending.lock().take() else {
			return;
		};
		// SAFETY: Metal passes the completed command buffer, alive for the
		// call.
		let buffer = unsafe { buffer.as_ref() };
		let ran = buffer.status() != MTLCommandBufferStatus::Error;
		if !ran {
			autoreleasepool(|_| shared.failed(buffer));
		}
		for stamp in done.stamps {
			stamp.ran(ran);
		}
		drop(done.held);
		drop(done.staged);
		drop(done.present);
		drop(busy);
		shared.release_command_buffer();
		drop(shared);
		flight.leave(serial);
		leave_flight();
	});
	// SAFETY: the buffer is not committed yet, and Metal copies the block
	// (retaining it) and calls it once, with the buffer.
	unsafe { buffer.addCompletedHandler(RcBlock::as_ptr(&handler)) };
	COMMITTED.fetch_add(1, Ordering::Relaxed);
	buffer.commit();
}

/// A command buffer's error as `domain code: description`, followed by the
/// domain and code of the error under it (IOGPU's, whose own description
/// only repeats them) when it has one.
pub(super) struct Described<'a>(pub(super) Option<&'a NSError>);

impl fmt::Display for Described<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let Some(error) = self.0 else {
			return f.write_str("no error");
		};
		write!(f, "{} {}: {}", error.domain(), error.code(), error.localizedDescription())?;
		// SAFETY: `NSUnderlyingErrorKey` is an immutable string Foundation
		// exports.
		let key = unsafe { NSUnderlyingErrorKey };
		let underlying = error
			.userInfo()
			.objectForKey(key)
			.and_then(|underlying| underlying.downcast::<NSError>().ok());
		match underlying {
			Some(underlying) => {
				write!(f, " (underlying {} {})", underlying.domain(), underlying.code())
			},
			None => Ok(()),
		}
	}
}

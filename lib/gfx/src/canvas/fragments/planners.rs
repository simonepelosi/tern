//! Planning threads and the courier handing finished frames to the GPU.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// A contiguous batch of canvases from one dependency level, sharing the
/// read-only state they plan against.
#[cfg(native)]
pub(in crate::canvas) struct Job {
	/// The batch's position in submission order.
	pub(in crate::canvas) slot:     usize,
	/// The canvases in submission order.
	pub(in crate::canvas) tasks:    Vec<Task>,
	/// Shared resources placed by the serial prepass.
	pub(in crate::canvas) sh:       Arc<Shared>,
	/// The views published before the level began.
	pub(in crate::canvas) views:    FragViews,
	/// The device the batch records for.
	pub(in crate::canvas) device:   gpu::Device,
	/// Where the batch's recorders encode their passes: matching the frame's
	/// encoding lets Metal fuse worker passes into the frame's one command
	/// buffer.
	pub(in crate::canvas) encoding: Encoding,
}

/// One canvas in a planning batch and the space for its result.
#[cfg(native)]
pub(in crate::canvas) struct Task {
	/// The fragment canvas's key.
	pub(in crate::canvas) id:        FragmentId,
	/// Taken from the caller's map and reinserted on success.
	pub(in crate::canvas) frag:      Box<FragCanvas>,
	/// The recording scheduled this frame.
	pub(in crate::canvas) recording: Arc<Fragment>,
	/// The recorder and counts; `None` if the canvas panicked.
	pub(in crate::canvas) encoded:   Option<Encoded>,
}

/// The renderer's dedicated planning threads, up to [`lanes`] of them, which
/// render the canvases a parallel level hands over
/// ([`Fragments::render_parallel`]): grown lazily on demand up to the peak
/// concurrent jobs dispatched (`Batch::send`), parked on [`Batch::ready`]
/// while no job is queued (never spinning or yielding) and joined on drop.
#[cfg(native)]
pub(in crate::canvas) struct Planners {
	/// The jobs, results and lazily spawned worker threads.
	pub(in crate::canvas) batch: Arc<Batch>,
	/// Whether a parallel level has started dispatching (`set_max` stays
	/// open until then).
	started: bool,
	/// Maximum threads [`offload`] plans a level's handed-over canvases on
	/// and [`Batch::send`] grows up to ([`lanes`]); fixed once started.
	pub(in crate::canvas) lanes: usize,
	/// Empty batch storage, exclusively the caller's.
	pub(in crate::canvas) spare: Vec<Vec<Task>>,
	/// Jobs built without the queue lock, swapped into the inbox at once.
	pub(in crate::canvas) queued: Vec<Job>,
	/// Results swapped out of the inbox to merge without its lock.
	pub(in crate::canvas) done: Vec<Done>,
	/// Frame and cost (ms) of the last observed handoff delay.
	late: (u64, f64),
}

#[cfg(native)]
impl Default for Planners {
	/// Not started, sized by [`RenderOptions::default`].
	fn default() -> Self {
		Self {
			batch:   Arc::default(),
			started: false,
			lanes:   lanes(RenderOptions::default().planner_lanes),
			spare:   Vec::new(),
			queued:  Vec::new(),
			done:    Vec::new(),
			late:    (0, 0.0),
		}
	}
}

#[cfg(native)]
impl Planners {
	/// Wake budget in ms. A late claim or a wait on a descheduled worker
	/// raises the bar immediately; after 32 frames try the normal floor again.
	pub(in crate::canvas) const fn wake_ms(&self, frame: u64) -> f64 {
		if frame.saturating_sub(self.late.0) < 32 {
			self.late.1.max(HANDOFF_MS)
		} else {
			HANDOFF_MS
		}
	}

	/// Remembers unhidden handoff delay. A successful handoff lets older
	/// measurements recede; quick levels of the same frame don't mask a stall.
	pub(in crate::canvas) fn observed(&mut self, frame: u64, delay: f64) {
		let prior = self.wake_ms(frame);
		self.late = (
			frame,
			delay.max(if frame == self.late.0 {
				prior
			} else {
				prior * 0.5
			}),
		);
	}

	/// Sizes the threads by [`RenderOptions::planner_lanes`] `max` while
	/// they have not started; started ones stay as they are.
	pub(in crate::canvas) fn set_max(&mut self, max: usize) {
		if !self.started {
			self.lanes = lanes(max);
		}
	}

	/// The queue the threads serve; actual worker threads are spawned lazily
	/// on demand in [`Batch::send`] up to `jobs.min(self.lanes)`.
	pub(in crate::canvas) fn start(&mut self) -> Option<Arc<Batch>> {
		if self.lanes == 0 {
			return None;
		}
		self.started = true;
		Some(Arc::clone(&self.batch))
	}
}

#[cfg(native)]
impl Drop for Planners {
	fn drop(&mut self) {
		let threads = std::mem::take(&mut *self.batch.threads.lock());
		if threads.is_empty() {
			return;
		}
		self.batch.pending.lock().stop = true;
		self.batch.ready.notify_all();
		for thread in threads {
			if thread.join().is_err() {
				tracing::error!("a fragment planning thread panicked");
			}
		}
	}
}

#[cfg(native)]
impl std::fmt::Debug for Planners {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let threads = self
			.started
			.then(|| self.batch.spawned.load(Ordering::Relaxed));
		f.debug_struct("Planners")
			.field("threads", &threads)
			.finish_non_exhaustive()
	}
}

/// The level's job queue, shared by the [`Planners`] and the caller, which
/// renders the tail of the level then claims any jobs still queued.
#[cfg(native)]
#[derive(Default)]
pub(in crate::canvas) struct Batch {
	/// Queued or executing jobs. The caller can briefly spin on completion
	/// without taking the queue lock; results themselves are mutex-protected.
	remaining: AtomicUsize,
	/// Number of worker threads already spawned in [`Self::threads`].
	spawned: AtomicUsize,
	/// Protects job ownership, completed results, and the parking predicates.
	pending: Mutex<Pending>,
	/// Signalled once per queued job (to all on stop): wakes a parked
	/// planner.
	ready: Condvar,
	/// Signalled when the last running job reports to a parked caller.
	idle: Condvar,
	/// Lazily spawned planning threads, grown up to `lanes` on demand and
	/// joined in [`Planners::drop`].
	pub(in crate::canvas) threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

/// What a [`Batch`] has left and what came back; the lock is only held to
/// move a job or result in or out (or while the caller queues a level).
#[cfg(native)]
#[derive(Default)]
struct Pending {
	/// Jobs no thread started yet, the next one last.
	queued: Vec<Job>,
	/// The caller is parked for a job already claimed by a worker.
	parked: bool,
	/// Results of the claimed jobs, including those the caller took back.
	done:   Vec<Done>,
	/// The planners return ([`Planners`] dropped).
	stop:   bool,
}

#[cfg(native)]
impl Batch {
	/// Grows [`Self::threads`] lazily up to `want` workers. Returns `Some(n)`
	/// with the live worker count when spawning a worker fails so the caller
	/// can clamp `lanes` and stop retrying every frame.
	fn ensure_threads(self: &Arc<Self>, want: usize) -> Option<usize> {
		let mut threads = self.threads.lock();
		let mut failed = false;
		while threads.len() < want {
			let i = threads.len();
			let batch = Arc::clone(self);
			match stencil_thread::Builder::new(format!("frag-planner-{i}"), Qos::Interactive)
				.spawn(move || batch.work())
			{
				Ok(handle) => threads.push(handle),
				Err(err) => {
					tracing::warn!(%err, "cannot start a planner");
					failed = true;
					break;
				},
			}
		}
		let count = threads.len();
		self.spawned.store(count, Ordering::Release);
		failed.then_some(count)
	}

	/// Publishes a nonempty level in one locked swap, wakes already-spawned
	/// lanes immediately, and lazily spawns additional lanes only up to
	/// `jobs.min(lanes)`. Returns `Some(cap)` if spawning failed so the caller
	/// can clamp `lanes` to the live worker count.
	pub(in crate::canvas) fn send(
		self: &Arc<Self>,
		queued: &mut Vec<Job>,
		lanes: usize,
	) -> Option<usize> {
		let jobs = queued.len();
		{
			let mut pending = self.pending.lock();
			self.remaining.store(jobs, Ordering::Relaxed);
			std::mem::swap(&mut pending.queued, queued);
		}
		let active = self.spawned.load(Ordering::Acquire);
		if active > 0 {
			if jobs >= active {
				self.ready.notify_all();
			} else {
				for _ in 0..jobs {
					self.ready.notify_one();
				}
			}
		}
		let want = jobs.min(lanes);
		if active < want {
			return self.ensure_threads(want);
		}
		None
	}

	/// Completes one claimed job under the queue lock. Only the last
	/// completion, and only an actually parked caller, needs a signal.
	fn finish(&self, pending: &mut Pending, done: Done) {
		pending.done.push(done);
		if self.remaining.fetch_sub(1, Ordering::Relaxed) == 1 && pending.parked {
			self.idle.notify_one();
		}
	}

	/// A planner's loop: runs the jobs no thread started, parked on
	/// [`Self::ready`] while none is queued, until stopped.
	pub(in crate::canvas) fn work(&self) {
		let mut pending = self.pending.lock();
		while !pending.stop {
			let Some(job) = pending.queued.pop() else {
				self.ready.wait(&mut pending);
				continue;
			};
			let done = MutexGuard::unlocked(&mut pending, || {
				let encoding = job.encoding;
				job.run(encoding)
			});
			self.finish(&mut pending, done);
		}
	}

	/// Helps first: drain jobs no worker claimed, then spin briefly for
	/// already-running jobs before parking. Returns the exposed handoff delay
	/// in ms (only unclaimed queue latency, not worker execution imbalance).
	pub(in crate::canvas) fn collect(
		&self,
		done: &mut Vec<Done>,
		sent: Instant,
		encoding: Encoding,
	) -> f64 {
		let _span = tracing::trace_span!("batch_collect").entered();
		let mut pending = self.pending.lock();
		let delay: f64 = if pending.queued.is_empty() {
			0.0
		} else {
			ms_since(sent)
		};
		while let Some(job) = pending.queued.pop() {
			let result = MutexGuard::unlocked(&mut pending, || job.run(encoding));
			self.finish(&mut pending, result);
		}
		if self.remaining.load(Ordering::Relaxed) != 0 {
			MutexGuard::unlocked(&mut pending, || {
				for _ in 0..32 {
					if self.remaining.load(Ordering::Relaxed) == 0 {
						break;
					}
					std::hint::spin_loop();
				}
			});
			pending.parked = true;
			while self.remaining.load(Ordering::Relaxed) != 0 {
				self.idle.wait(&mut pending);
			}
			pending.parked = false;
		}
		std::mem::swap(done, &mut pending.done);
		delay
	}
}

/// A completed batch, ready to merge back in submission order.
#[cfg(native)]
pub(in crate::canvas) struct Done {
	/// The job's [`Job::slot`].
	pub(in crate::canvas) slot:  usize,
	/// Canvases with their individual results, in order.
	pub(in crate::canvas) tasks: Vec<Task>,
}

#[cfg(native)]
impl Job {
	/// Renders a batch with read-only access. Each canvas has its own
	/// recorder so a panicking canvas can be dropped on its own. The
	/// shared state and published views are dropped before this returns.
	fn run(self, encoding: Encoding) -> Done {
		let Self { slot, mut tasks, sh, views, device, .. } = self;
		let none = FragViews::default();
		let mut access = Access::Read(&sh);
		for Task { id, frag, recording, encoded } in &mut tasks {
			let views = if frag.hoists { &none } else { &views };
			let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				frag.render_alone(&mut access, &device, views, *id, recording, encoding)
			}));
			if let Ok(result) = result {
				*encoded = Some(result);
			}
		}
		Done { slot, tasks }
	}
}

/// Work the courier thread does for the caller ([`Flight`]).
#[cfg(native)]
pub(in crate::canvas) trait Cargo: Send + 'static {
	/// What the work yields.
	type Out: Send + 'static;

	/// Does the work, on whichever thread got to it.
	fn run(self) -> Self::Out;
}

/// A frame's passes to submit ([`Fragments::submit_ahead`]) and, for a frame
/// whose last pass copied into a drawable, that drawable to present with
/// them ([`Fragments::show_ahead`]), or for a side render whose pixels are
/// wanted, the read that follows them ([`Fragments::read_ahead`]).
#[cfg(native)]
pub(in crate::canvas) struct Outgoing {
	pub(in crate::canvas) device:   gpu::Device,
	pub(in crate::canvas) rendered: Rendered,
	pub(in crate::canvas) commands: gpu::Commands,
	pub(in crate::canvas) show:     Option<gpu::Drawable>,
	pub(in crate::canvas) read:     Option<Readback>,
}

#[cfg(native)]
impl Cargo for Outgoing {
	type Out = ();

	fn run(self) {
		let Self { device, rendered, commands, show, read } = self;
		// The system may hold this thread until the GPU finished the frame
		// before (Android's buffer queue does).
		rendered.submit(&device, commands, show);
		if let Some(read) = read {
			read.run(&device);
		}
	}
}

/// Pixels to read back from a rendered texture, and who waits for them.
#[cfg(native)]
pub struct Readback {
	/// What to read.
	pub(crate) texture: gpu::Texture,
	/// Its texels wanted, from its top left corner.
	pub(crate) size:    [u32; 2],
	/// Takes the texels; `None` when the GPU could not render or read them.
	pub(crate) into:    flume::Sender<Option<Vec<u8>>>,
}

#[cfg(native)]
impl Readback {
	/// Reads the texels once the GPU ran everything submitted, which it waits
	/// for.
	pub(crate) fn run(self, device: &gpu::Device) {
		let Self { texture, size: [w, h], into } = self;
		let _span = tracing::trace_span!("readback").entered();
		// The asker may have given up on them.
		let _ = into.send(device.try_read_texture(&texture, [0, 0, w, h]));
	}
}

/// A window frame the courier is submitting and presenting
/// ([`Fragments::show_ahead`]), for the surface it presents into: nothing
/// may reconfigure or drop the surface before [`Self::wait`].
#[cfg(native)]
#[derive(Debug)]
pub struct Showing(pub(super) Arc<Flight<Outgoing>>);

#[cfg(native)]
impl Showing {
	/// Returns once the frame was presented (or dropped by a panic),
	/// presenting it here when the courier has not started on it.
	pub(crate) fn wait(&self) {
		self.0.wait();
	}

	/// Whether the courier has not finished submitting and presenting this
	/// frame yet (never blocks).
	#[cfg(any(windows, target_os = "linux"))]
	pub(crate) fn busy(&self) -> bool {
		!self.0.is_done()
	}

	/// Whether the courier finished presenting this frame, giving it up to
	/// `patience`. Unlike [`Self::wait`], never presents it here.
	#[cfg(any(windows, target_os = "linux"))]
	pub(crate) fn presented_within(&self, patience: Duration) -> bool {
		self.0.done_within(patience)
	}

	/// A frame the courier is presenting, and what ends that present.
	#[cfg(all(test, any(windows, target_os = "linux")))]
	pub(crate) fn flying() -> (Self, impl FnOnce() + Send) {
		let flight = Arc::new(Flight {
			state:  Mutex::new(FlightState::Flying),
			landed: Condvar::new(),
			done:   Mutex::new(None),
		});
		let shown = Self(Arc::clone(&flight));
		(shown, move || {
			*flight.state.lock() = FlightState::Landed(Some(()));
			flight.landed.notify_all();
		})
	}
}

/// A [`Flight`] as the courier thread sees it.
#[cfg(native)]
pub(in crate::canvas) trait Fly: Send + Sync {
	/// Runs the cargo on this thread, unless the caller took it back.
	fn fly(&self);
}

/// One piece of work handed to the [`Courier`], shared with the caller:
/// whoever gets to it first runs it, exactly once, and the caller collects
/// what it yields ([`Self::land`]).
#[cfg(native)]
pub(in crate::canvas) struct Flight<C: Cargo> {
	pub(in crate::canvas) state: Mutex<FlightState<C>>,
	/// Signalled when the courier is done with it.
	pub(in crate::canvas) landed: Condvar,
	/// Runs once the cargo ran ([`Self::when_done`]).
	done: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Where a [`Flight`]'s cargo is.
#[cfg(native)]
pub(in crate::canvas) enum FlightState<C: Cargo> {
	/// With no thread yet.
	Queued(C),
	/// The courier runs it.
	Flying,
	/// The courier ran it: what it yielded, `None` when it panicked.
	Landed(Option<C::Out>),
	/// The caller took the cargo or what it yielded.
	Taken,
}

#[cfg(native)]
impl<C: Cargo> Flight<C> {
	pub(in crate::canvas) fn new(cargo: C) -> Arc<Self> {
		Arc::new(Self {
			state:  Mutex::new(FlightState::Queued(cargo)),
			landed: Condvar::new(),
			done:   Mutex::new(None),
		})
	}

	/// What the cargo yields, once: runs it here when the courier has not
	/// started it, else waits (parked) for the courier to finish it. `None`
	/// when it panicked on the courier, or was collected before.
	pub(in crate::canvas) fn land(&self) -> Option<C::Out> {
		let mut state = self.state.lock();
		loop {
			match std::mem::replace(&mut *state, FlightState::Taken) {
				FlightState::Queued(cargo) => {
					drop(state);
					let out = cargo.run();
					self.tell_done();
					return Some(out);
				},
				FlightState::Flying => {
					*state = FlightState::Flying;
					self.landed.wait(&mut state);
				},
				FlightState::Landed(out) => return out,
				FlightState::Taken => return None,
			}
		}
	}

	/// Returns once the cargo ran, leaving what it yielded for
	/// [`Self::land`]: runs it here when no thread started it, else waits
	/// (parked) for the courier to finish it.
	pub(in crate::canvas) fn wait(&self) {
		self.fly();
		let mut state = self.state.lock();
		while matches!(*state, FlightState::Flying) {
			self.landed.wait(&mut state);
		}
	}

	/// Has `wake` run once the cargo ran, on the thread that ran it, in
	/// place of the one asked for before. False, dropping `wake`, when it
	/// already ran. Never blocks on the cargo.
	pub(in crate::canvas) fn when_done(&self, wake: impl FnOnce() + Send + 'static) -> bool {
		let state = self.state.lock();
		let pending = matches!(*state, FlightState::Queued(_) | FlightState::Flying);
		if pending {
			// Under the state's lock: the cargo cannot be done in between and
			// miss it.
			*self.done.lock() = Some(Box::new(wake));
		}
		pending
	}

	/// Runs what [`Self::when_done`] was given.
	fn tell_done(&self) {
		let wake = self.done.lock().take();
		if let Some(wake) = wake {
			wake();
		}
	}

	/// Whether the cargo already ran (`Landed` or `Taken`), without blocking.
	#[cfg(any(windows, target_os = "linux", test))]
	pub(in crate::canvas) fn is_done(&self) -> bool {
		matches!(*self.state.lock(), FlightState::Landed(_) | FlightState::Taken)
	}

	/// Whether the cargo ran by the end of `patience`, parked until then.
	/// Never runs it here.
	#[cfg(any(windows, target_os = "linux"))]
	fn done_within(&self, patience: Duration) -> bool {
		let mut state = self.state.lock();
		!self
			.landed
			.wait_while_for(
				&mut state,
				|state| matches!(state, FlightState::Queued(_) | FlightState::Flying),
				patience,
			)
			.timed_out()
	}
}

#[cfg(native)]
impl<C: Cargo> Fly for Flight<C> {
	fn fly(&self) {
		let cargo = {
			let mut state = self.state.lock();
			match std::mem::replace(&mut *state, FlightState::Flying) {
				FlightState::Queued(cargo) => cargo,
				other => {
					*state = other;
					return;
				},
			}
		};
		let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || cargo.run()));
		*self.state.lock() = FlightState::Landed(out.ok());
		self.landed.notify_all();
		self.tell_done();
	}
}

#[cfg(native)]
impl<C: Cargo> std::fmt::Debug for Flight<C> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Flight").finish_non_exhaustive()
	}
}

/// The renderer's courier thread: submits frames for the caller, one
/// [`Flight`] at a time in the order sent, so a present that waits for the
/// GPU, and what an API that replays a recorder at submission then does,
/// runs beside the caller instead of in its frame. Started on the first flight,
/// parked on [`Desk::ready`] between flights and joined on drop; flights still
/// queued then are dropped.
#[cfg(native)]
#[derive(Default)]
pub(in crate::canvas) struct Courier {
	/// The flights shared with the thread.
	pub(in crate::canvas) desk:   Arc<Desk>,
	/// The thread (`None`: not started, or the OS refused it).
	pub(in crate::canvas) thread: Option<std::thread::JoinHandle<()>>,
	/// A start was tried: a refused thread is not asked for again.
	pub(in crate::canvas) tried:  bool,
}

#[cfg(native)]
impl Courier {
	/// Queues `flight` for the thread, starting it on the first. False,
	/// with nothing queued, when the OS refuses the thread: the caller runs
	/// the cargo itself ([`Flight::land`]).
	pub(in crate::canvas) fn send(&mut self, flight: Arc<dyn Fly>) -> bool {
		if !std::mem::replace(&mut self.tried, true) {
			let desk = Arc::clone(&self.desk);
			self.thread = stencil_thread::Builder::new("gfx-courier", Qos::Interactive)
				.spawn(move || desk.work())
				.inspect_err(|err| tracing::warn!(%err, "cannot start the courier"))
				.ok();
		}
		if self.thread.is_none() {
			return false;
		}
		self.desk.outbox.lock().flights.push_back(flight);
		self.desk.ready.notify_one();
		true
	}
}

#[cfg(native)]
impl Drop for Courier {
	fn drop(&mut self) {
		let Some(thread) = self.thread.take() else {
			return;
		};
		self.desk.outbox.lock().stop = true;
		self.desk.ready.notify_all();
		if thread.join().is_err() {
			tracing::error!("the courier thread panicked");
		}
	}
}

#[cfg(native)]
impl std::fmt::Debug for Courier {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Courier")
			.field("started", &self.thread.is_some())
			.finish_non_exhaustive()
	}
}

/// What the [`Courier`] shares with its thread.
#[cfg(native)]
#[derive(Default)]
pub(in crate::canvas) struct Desk {
	pub(in crate::canvas) outbox: Mutex<Outbox>,
	/// Signalled once per flight sent (and on stop): wakes the thread.
	pub(in crate::canvas) ready:  Condvar,
}

/// The flights sent to the [`Courier`]'s thread; the lock is held only to
/// move one in or out.
#[cfg(native)]
#[derive(Default)]
pub(in crate::canvas) struct Outbox {
	/// Flights the thread has not looked at, the next one first.
	pub(in crate::canvas) flights: VecDeque<Arc<dyn Fly>>,
	/// The thread returns ([`Courier`] dropped).
	pub(in crate::canvas) stop:    bool,
}

#[cfg(native)]
impl Desk {
	/// The thread's loop: flies the flights in the order sent, parked on
	/// [`Self::ready`] while none is queued, until stopped.
	pub(in crate::canvas) fn work(&self) {
		let mut outbox = self.outbox.lock();
		while !outbox.stop {
			let Some(flight) = outbox.flights.pop_front() else {
				self.ready.wait(&mut outbox);
				continue;
			};
			MutexGuard::unlocked(&mut outbox, || flight.fly());
		}
	}
}

// What crosses to the planning threads and the courier must be `Send` (and
// what they share `Sync`), without unsafe impls.
#[cfg(native)]
const _: fn() = || {
	const fn send<T: Send>() {}
	const fn sync<T: Sync>() {}
	send::<Outgoing>();
	sync::<Flight<Outgoing>>();
	sync::<Desk>();
	send::<Job>();
	send::<Done>();
	sync::<Batch>();
	send::<FragCanvas>();
	send::<Canvas>();
	sync::<Shared>();
	sync::<FragViews>();
	sync::<Fragment>();
	send::<Arc<Shared>>();
	send::<Arc<Fragment>>();
	send::<gpu::Commands>();
};

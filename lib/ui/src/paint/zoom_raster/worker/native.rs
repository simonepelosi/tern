use std::{
	panic::{AssertUnwindSafe, catch_unwind},
	sync::Once,
	thread::{self, ThreadId},
	time::Duration,
};

use stencil_thread::{Builder, Qos};

use super::{Attempt, Baker, Lane, Mutex, Shared, WeakLane, gfx};
use crate::headless::{self, Phase};

static LANES: Mutex<Vec<WeakLane<Lane>>> = Mutex::new(Vec::new());

pub(super) fn register_settler() {
	static INSTALL: Once = Once::new();
	INSTALL.call_once(|| {
		headless::register(Phase::Frame, settle);
		headless::register(Phase::Scene, settle);
	});
}

fn settle() -> bool {
	let lanes: Vec<_> = LANES.lock().iter().filter_map(WeakLane::upgrade).collect();
	let owner = thread::current().id();
	lanes
		.iter()
		.fold(false, |again, lane| lane.settle(owner) | again)
}

impl Lane {
	pub(super) fn get(gpu: &gfx::Gpu) -> Shared<Self> {
		Self::lookup(&mut LANES.lock(), gpu)
	}

	pub(super) fn start(lane: Shared<Self>) {
		let runner = lane.clone();
		let device_use = gfx::DeviceUse::begin();
		let run = move || {
			runner.run();
			// With its viewers gone, this can be the device's last handle.
			drop(runner);
			drop(device_use);
		};
		if let Err(error) = Builder::new("svg-raster", Qos::Background).spawn(run) {
			tracing::warn!(%error, "could not start SVG tile worker");
			lane.fail_pending();
		}
	}

	fn run(&self) {
		let mut baker = None;
		if catch_unwind(AssertUnwindSafe(|| self.pump(&mut baker))).is_err() {
			// A terminal encoder/driver panic must not strand the lane (or a
			// headless settler). Drain anything submitted before unwinding.
			tracing::error!("SVG tile worker stopped unexpectedly");
			if let Some(baker) = baker {
				let _ = catch_unwind(AssertUnwindSafe(|| baker.gpu.device.finish_background()));
			}
			self.fail_pending();
		}
	}

	fn pump(&self, baker: &mut Option<Baker>) {
		loop {
			let job = {
				let mut state = self.state.lock();
				let mut expired = false;
				loop {
					if let Some(job) = state.next() {
						break job;
					}
					if expired || state.queue.viewers.is_empty() {
						state.running = false;
						return;
					}
					// Amortize renderer setup across nearby gestures, but shed a
					// large filtered SVG's scratch targets once the camera settles.
					expired = self
						.changed
						.wait_for(&mut state, Duration::from_secs(2))
						.timed_out();
				}
			};
			let result = match job.prepare(self, baker) {
				Attempt::Immediate(result) => result,
				Attempt::Fence(result) => {
					let _span = job.fence_span().entered();
					baker.as_ref().unwrap().gpu.device.finish_background();
					Baker::checked(baker, result, true)
				},
			};
			self.finish(&job, result);
		}
	}

	fn settle(&self, owner: ThreadId) -> bool {
		let mut state = self.state.lock();
		while state.failing != 0
			|| state.queue.viewers.iter().any(|v| {
				v.source.owner == owner
					&& (!v.missing.is_empty() || state.queue.flight.is_some_and(|r| r.id == v.id))
			}) {
			self.changed.wait(&mut state);
		}
		// Never keep asking for paints just because a *different* document
		// on this thread hasn't consumed its results. Each batch signals once.
		state
			.queue
			.viewers
			.iter_mut()
			.filter(|v| v.source.owner == owner)
			.fold(false, |again, v| std::mem::take(&mut v.fresh) | again)
	}
}

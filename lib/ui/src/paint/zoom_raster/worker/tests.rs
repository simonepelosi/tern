#[cfg(native)]
use super::{Lane, Shared, gfx};
use super::{
	Tile,
	queue::{Queue, Request},
};

type TestQueue = Queue<(), u32>;

fn tile(x: u32) -> Tile {
	Tile { level: 1, x, y: 0 }
}

fn want(q: &mut TestQueue, id: usize, tiles: &[(Tile, f32)]) {
	drop(q.viewer(id).replace(&mut tiles.iter().copied().collect()));
}

fn next(q: &mut TestQueue) -> Request {
	q.next().unwrap().0
}

fn complete(q: &mut TestQueue, r: Request) {
	q.publish(r, || r.tile.x);
	q.completed(r);
}

#[test]
fn camera_replaces_pending_priority_and_supersedes_stale_flight() {
	let mut q = TestQueue::new();
	let id = q.add(());
	want(&mut q, id, &[(tile(0), 0.0), (tile(1), 1.0), (tile(2), 4.0)]);
	let flying = next(&mut q);
	assert_eq!(flying.tile, tile(0));
	want(&mut q, id, &[(tile(1), 9.0), (tile(2), 4.0), (tile(3), 0.0)]);
	assert!(q.next().is_none());
	assert!(
		q.publish(flying, || panic!("offscreen result retained"))
			.is_none()
	);
	q.completed(flying);
	for x in [3, 2, 1] {
		let r = next(&mut q);
		assert_eq!(r.tile, tile(x));
		complete(&mut q, r);
	}
	assert_eq!(q.viewer(id).take(), [(tile(3), 3), (tile(2), 2), (tile(1), 1)]);
	assert!(q.next().is_none());
}

#[test]
fn repeated_demand_reuses_flying_and_unconsumed_tiles() {
	let mut q = TestQueue::new();
	let id = q.add(());
	let tiles = [(tile(1), 1.0), (Tile::BASE, 500.0), (tile(1), 1.0)];
	want(&mut q, id, &tiles);
	let base = next(&mut q);
	assert_eq!(base.tile, Tile::BASE);
	want(&mut q, id, &tiles);
	assert!(q.next().is_none());
	complete(&mut q, base);
	want(&mut q, id, &tiles);
	let detail = next(&mut q);
	assert_eq!(detail.tile, tile(1));
	assert!(
		q.publish(detail, || detail.tile.x).is_none(),
		"coalesce with the unconsumed overview wake"
	);
	q.completed(detail);
	want(&mut q, id, &tiles);
	assert!(q.next().is_none());
	// The pending result from a tile the camera left must not evict an
	// actually visible tile on adoption.
	want(&mut q, id, &[(Tile::BASE, 0.0)]);
	assert_eq!(q.viewer(id).take(), [(Tile::BASE, 0)]);
}

#[test]
fn cancellation_preserves_already_published_pixels_but_not_an_obsolete_flight() {
	let mut q = TestQueue::new();
	let id = q.add(());
	want(&mut q, id, &[(Tile::BASE, 0.0), (tile(1), 0.0)]);
	let base = next(&mut q);
	complete(&mut q, base);
	let detail = next(&mut q);
	q.viewer(id).cancel();
	assert!(
		q.publish(detail, || panic!("published after cancellation"))
			.is_none()
	);
	q.completed(detail);
	assert_eq!(q.viewer(id).take(), [(Tile::BASE, 0)]);
	assert!(q.next().is_none());
}

#[test]
fn reopening_cannot_acquire_a_second_flight_before_the_gpu_finishes() {
	let mut q = TestQueue::new();
	let old = q.add(());
	want(&mut q, old, &[(Tile::BASE, 0.0)]);
	let first = next(&mut q);
	q.remove(old);
	let new = q.add(());
	want(&mut q, new, &[(Tile::BASE, 0.0)]);
	assert!(q.next().is_none());
	assert!(
		q.publish(first, || panic!("result delivered to reopened viewer"))
			.is_none()
	);
	assert!(q.next().is_none());
	q.completed(first);
	assert_eq!(next(&mut q), Request { id: new, tile: Tile::BASE });
}

#[test]
fn new_overviews_preempt_but_cannot_starve_a_visible_viewer() {
	let mut q = TestQueue::new();
	let a = q.add(());
	let b = q.add(());
	let c = q.add(());
	want(&mut q, a, &[(tile(1), 0.0), (tile(2), 4.0)]);
	want(&mut q, b, &[(Tile::BASE, 0.0)]);
	want(&mut q, c, &[(Tile::BASE, 0.0)]);
	let first = next(&mut q);
	assert_eq!(first, Request { id: b, tile: Tile::BASE });
	// One more new viewer arrives during the overview wave.
	let d = q.add(());
	want(&mut q, d, &[(Tile::BASE, 0.0)]);
	complete(&mut q, first);
	for (id, tile) in [(c, Tile::BASE), (a, tile(1)), (d, Tile::BASE), (a, tile(2))] {
		let r = next(&mut q);
		assert_eq!(r, Request { id, tile });
		complete(&mut q, r);
	}
}

/// The exit waits until the worker let go of the lane, and so of a device no
/// one else holds.
#[cfg(native)]
#[test]
fn an_exit_waits_for_the_worker_to_let_go_of_the_device() {
	let gpu = gfx::Gpu::new().expect("GPU");
	let lane = Lane::get(&gpu);
	drop(gpu);
	let held = Shared::downgrade(&lane);
	// The worker blocks on the state until the last handle but its own drops.
	let mut state = lane.state.lock();
	state.running = true;
	Lane::start(lane.clone());
	drop(state);
	drop(lane);
	gfx::finish_device_uses();
	assert_eq!(held.strong_count(), 0);
}

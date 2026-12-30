//! Checks shared by the players' tests.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use stencil_thread::{Builder, Qos, Wake};

const TIMEOUT: Duration = Duration::from_secs(3);

/// Holds a player's worker inside its wake callback while the player is
/// dropped: the drop must return meanwhile, and the worker must then exit
/// without running the commands still queued behind it.
///
/// `queue` sends at least one command that wakes, then more that would wake
/// again.
pub fn assert_closes_without_worker<P: Send + 'static>(
	open: impl FnOnce(Wake) -> P,
	queue: impl FnOnce(&P),
) {
	let armed = Arc::new(AtomicBool::new(false));
	let (entered, wakes) = flume::unbounded();
	let (release, gate) = flume::bounded::<()>(0);
	let player = open(Wake::new({
		let armed = Arc::clone(&armed);
		move || {
			if armed.load(Ordering::SeqCst) {
				let _ = entered.send(());
				let _ = gate.recv_timeout(Duration::from_secs(10));
			}
		}
	}));
	armed.store(true, Ordering::SeqCst);
	queue(&player);
	wakes
		.recv_timeout(TIMEOUT)
		.expect("the worker ran no command");

	let (closed, done) = flume::bounded(1);
	let closer = Builder::new("av-test-close", Qos::User)
		.spawn(move || {
			drop(player);
			let _ = closed.send(());
		})
		.unwrap();
	let result = done.recv_timeout(TIMEOUT);
	drop(release);
	closer.join().unwrap();
	result.expect("closing waited for the worker");
	assert_eq!(
		wakes.recv_timeout(TIMEOUT),
		Err(flume::RecvTimeoutError::Disconnected),
		"the worker ran commands queued before the close"
	);
}

//! Cursor theme images, read off the window thread: a theme's files may sit
//! on a disk that takes seconds to answer. Both display servers' cursors
//! load through [`ThemeCursors`], each with its own loader.

use std::{cell::RefCell, collections::hash_map::Entry, hash::Hash, sync::Arc};

use stencil_hash::HashMap;
use stencil_thread::{Qos, blocking};

use super::shared::{Message, Waker};

/// Theme cursors by `K`, each loaded once on a worker.
pub struct ThemeCursors<K, V> {
	/// Reads one from the theme; blocks on the disk.
	load:     Arc<dyn Fn(K) -> V + Send + Sync>,
	/// The cursors asked for (`None`: still loading).
	cursors:  RefCell<HashMap<K, Option<V>>>,
	/// Where workers leave what they loaded.
	sender:   flume::Sender<(K, V)>,
	/// What they left since the last [`get`](Self::get).
	receiver: flume::Receiver<(K, V)>,
}

impl<K, V> ThemeCursors<K, V>
where
	K: Copy + Eq + Hash + Send + 'static,
	V: Clone + Send + 'static,
{
	/// Nothing loaded yet; `load` runs on workers, several at once.
	pub fn new(load: impl Fn(K) -> V + Send + Sync + 'static) -> Self {
		let (sender, receiver) = flume::unbounded();
		Self { load: Arc::new(load), cursors: RefCell::default(), sender, receiver }
	}

	/// The cursor of `key`; `None` while it loads. The first call starts the
	/// load, and [`Message::CursorLoaded`] through `waker` tells when to ask
	/// again.
	pub fn get(&self, key: K, waker: &Arc<Waker>) -> Option<V> {
		let mut cursors = self.cursors.borrow_mut();
		cursors.extend(
			self
				.receiver
				.try_iter()
				.map(|(key, cursor)| (key, Some(cursor))),
		);
		match cursors.entry(key) {
			Entry::Occupied(entry) => entry.get().clone(),
			Entry::Vacant(entry) => {
				let load = Arc::clone(&self.load);
				let sender = self.sender.clone();
				let waker = Arc::clone(waker);
				let queued = blocking::run(Qos::User, move || {
					// Fails only once the cursors are gone, with the loop.
					let _ = sender.send((key, load(key)));
					waker.send(Message::CursorLoaded);
				});
				match queued {
					Ok(()) => {
						entry.insert(None);
					},
					// Not recorded: the next call tries again.
					Err(error) => tracing::debug!(%error, "cannot load a theme cursor"),
				}
				None
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{
		sync::Arc,
		time::{Duration, Instant},
	};

	use super::{Message, ThemeCursors, Waker};

	/// Longer than any load here takes once its disk answers.
	const WAIT: Duration = Duration::from_secs(10);

	/// Waits for the loop's next messages.
	fn messages(waker: &Waker) -> Vec<Message> {
		let deadline = Instant::now() + WAIT;
		loop {
			let messages = waker.take();
			if !messages.is_empty() {
				return messages;
			}
			assert!(Instant::now() < deadline, "the loop was never woken");
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	#[test]
	fn a_stalled_theme_never_blocks_the_window_thread() {
		let waker = Arc::new(Waker::new().unwrap());
		let (disk, stalled) = flume::unbounded::<()>();
		let (started, reads) = flume::unbounded();
		let cursors = ThemeCursors::new(move |shape: u32| {
			started.send(shape).unwrap();
			stalled
				.recv_timeout(WAIT)
				.expect("the window thread waited for the disk");
			shape * 10
		});

		// Asked again while the disk stalls (a pointer moving in and out).
		assert_eq!(cursors.get(7, &waker), None);
		assert_eq!(cursors.get(7, &waker), None);
		assert_eq!(reads.recv_timeout(WAIT), Ok(7));
		assert!(waker.take().is_empty(), "woken before the cursor was there");

		disk.send(()).unwrap();
		assert!(matches!(messages(&waker)[..], [Message::CursorLoaded]));
		assert_eq!(cursors.get(7, &waker), Some(70));
		assert_eq!(cursors.get(7, &waker), Some(70));
		assert!(reads.is_empty(), "read the same cursor twice");
	}
}

//! Directory listings on the daemon's machine ([`Client::list_dir`]).

use parking_lot::Condvar;

use super::*;

/// What a [`Listing`] received so far.
#[derive(Debug, Default)]
pub(super) struct Listed {
	batches:  Mutex<Batches>,
	finished: Condvar,
}

#[derive(Debug, Default)]
struct Batches {
	/// Entries not drained yet.
	entries: Vec<Entry>,
	/// The last batch came.
	done:    bool,
	/// The absolute directory the daemon listed.
	root:    Option<String>,
	/// Why it failed.
	error:   Option<String>,
}

impl Listed {
	/// Files a batch the daemon sent.
	pub(super) fn receive(
		&self,
		entries: Vec<Entry>,
		root: String,
		done: bool,
		error: Option<String>,
	) {
		let mut batches = self.batches.lock();
		batches.entries.extend(entries);
		batches.root = Some(root);
		batches.done = done;
		batches.error = error;
		if done {
			self.finished.notify_all();
		}
	}

	/// Ends the listing with `error` (the connection dropped).
	pub(super) fn fail(&self, error: &str) {
		let mut batches = self.batches.lock();
		batches.done = true;
		batches.error = Some(error.to_owned());
		self.finished.notify_all();
	}
}

/// A directory listing in progress ([`Client::list_dir`]); dropping it
/// before it is done cancels it.
#[derive(Debug)]
pub struct Listing {
	/// Its id on the connection.
	id:     u64,
	/// What arrived.
	listed: Arc<Listed>,
	/// The connection, to cancel.
	shared: Arc<Shared>,
}

impl Listing {
	/// Takes the entries that arrived since the last call, and whether the
	/// listing is complete (as `browse::Walk::drain`).
	pub fn drain(&self) -> (Vec<Entry>, bool) {
		let mut listed = self.listed.batches.lock();
		(std::mem::take(&mut listed.entries), listed.done)
	}

	/// Waits on a transfer worker for the last batch or a disconnection,
	/// taking all remaining entries. `None` if the timeout elapsed first.
	#[cfg(native)]
	pub(crate) fn wait(&self, timeout: Duration) -> Option<Vec<Entry>> {
		let deadline = Instant::now() + timeout;
		let mut batches = self.listed.batches.lock();
		while !batches.done {
			if self
				.listed
				.finished
				.wait_until(&mut batches, deadline)
				.timed_out()
			{
				break;
			}
		}
		batches.done.then(|| std::mem::take(&mut batches.entries))
	}

	/// The absolute directory listed, once the daemon answered.
	pub fn root(&self) -> Option<String> {
		self.listed.batches.lock().root.clone()
	}

	/// Why the listing failed (not a directory, unreadable, the connection
	/// dropped).
	pub fn error(&self) -> Option<String> {
		self.listed.batches.lock().error.clone()
	}
}

impl Drop for Listing {
	fn drop(&mut self) {
		if self.listed.batches.lock().done {
			return;
		}
		let removed = self.shared.subsystems().listings.remove(self.id).is_some();
		if removed {
			self.shared.send(&Request::CancelList { id: self.id });
		}
	}
}

impl Client {
	/// Starts listing `path` on the daemon's machine (`~` is its user's
	/// home): its children or the tree below it, directories only with
	/// `dirs_only`. Batches arrive in the background and wake the window;
	/// dropping the [`Listing`] cancels it.
	pub fn list_dir(&self, path: &str, depth: Depth, dirs_only: bool) -> Listing {
		let listed = Arc::new(Listed::default());
		let id = self
			.shared
			.subsystems()
			.listings
			.insert(Arc::clone(&listed));
		self
			.shared
			.send(&Request::ListDir { id, path: path.to_owned(), depth, dirs_only });
		Listing { id, listed, shared: Arc::clone(&self.shared) }
	}
}

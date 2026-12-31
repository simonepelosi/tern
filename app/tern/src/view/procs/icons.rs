//! Window-wide background cache of native Windows executable icons.
//!
//! Icons are extracted off the UI thread (`stencil_thread::Qos::Background`),
//! uploaded once into `Document` as `Rgba8Premul` images owned by `ui.body()`,
//! and granted per `BundledView` instance by opaque token (`app-N`).

use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
	sync::Arc,
};

use parking_lot::Mutex;
use stencil_thread::Wake;
use stencil_ui::{Document, ImageKey};

/// Upper bound on cached executable icon entries per window (aligned with
/// `tern_plugins::replica::NativeLeases`'s per-instance grant limit).
pub(super) const MAX_CACHED_ICONS: usize = 64;

type Extractor = Arc<dyn Fn(&Path) -> Option<stencil_procs::AppIcon> + Send + Sync>;

enum Entry {
	Pending { last_seen: u64, seq: u64 },
	Missing { last_seen: u64 },
	Ready { token: String, image: ImageKey, last_seen: u64 },
}

impl Entry {
	const fn last_seen(&self) -> u64 {
		match self {
			Self::Pending { last_seen, .. }
			| Self::Missing { last_seen }
			| Self::Ready { last_seen, .. } => *last_seen,
		}
	}

	const fn set_last_seen(&mut self, seen: u64) {
		match self {
			Self::Pending { last_seen, .. }
			| Self::Missing { last_seen }
			| Self::Ready { last_seen, .. } => *last_seen = seen,
		}
	}

	const fn evict_rank(&self) -> u8 {
		match self {
			Self::Missing { .. } => 0,
			Self::Pending { .. } => 1,
			Self::Ready { .. } => 2,
		}
	}
}

/// Lazily spawned background extractor and document-image cache for process
/// icons.
pub(super) struct AppIcons {
	wake:      Arc<Mutex<Wake>>,
	extractor: Extractor,
	tx:        Option<flume::Sender<(PathBuf, u64)>>,
	rx:        Option<flume::Receiver<(PathBuf, u64, Option<stencil_procs::AppIcon>)>>,
	entries:   HashMap<PathBuf, Entry>,
	next_id:   u64,
	next_seq:  u64,
	touch_gen: u64,
}

impl Default for AppIcons {
	fn default() -> Self {
		Self {
			wake:      Arc::new(Mutex::new(Wake::Noop)),
			extractor: Arc::new(stencil_procs::executable_icon),
			tx:        None,
			rx:        None,
			entries:   HashMap::new(),
			next_id:   1,
			next_seq:  1,
			touch_gen: 0,
		}
	}
}

impl AppIcons {
	/// Builds a cache driven by a custom icon extractor (used by lifecycle
	/// tests).
	#[cfg(test)]
	pub(super) fn with_extractor(extractor: Extractor) -> Self {
		Self { extractor, ..Self::default() }
	}

	/// Updates the waker pinged when background icon extraction produces an
	/// image.
	pub(super) fn set_wake(&self, wake: Wake) {
		*self.wake.lock() = wake;
	}

	/// Refreshes liveness for `active` executables, reclaims inactive entries
	/// when at capacity, and queues extraction for uncached `.exe` paths.
	pub(super) fn observe_and_request(&mut self, ui: &mut Document, active: &HashSet<&Path>) {
		self.touch_gen = self.touch_gen.wrapping_add(1);
		let seen = self.touch_gen;
		let mut to_request = Vec::new();
		for &path in active {
			if path.as_os_str().is_empty()
				|| !path.is_absolute()
				|| !path
					.extension()
					.is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
			{
				continue;
			}
			if let Some(entry) = self.entries.get_mut(path) {
				entry.set_last_seen(seen);
			} else {
				to_request.push(path);
			}
		}
		to_request.sort_unstable();
		for path in to_request {
			if self.entries.len() >= MAX_CACHED_ICONS && !self.evict_one(ui, active) {
				break;
			}
			self.request(path, seen);
		}
	}

	fn evict_one(&mut self, ui: &mut Document, active: &HashSet<&Path>) -> bool {
		let victim = self
			.entries
			.iter()
			.filter(|(path, _)| !active.contains(path.as_path()))
			.min_by_key(|(_, entry)| (entry.evict_rank(), entry.last_seen()))
			.map(|(path, _)| path.clone());
		let Some(victim) = victim else {
			return false;
		};
		if let Some(Entry::Ready { image, .. }) = self.entries.remove(&victim) {
			ui.release_image_for(ui.body(), image);
		}
		true
	}

	fn request(&mut self, path: &Path, seen: u64) {
		let key = path.to_path_buf();
		if self.tx.is_none() {
			let (req_tx, req_rx) = flume::unbounded::<(PathBuf, u64)>();
			let (res_tx, res_rx) =
				flume::unbounded::<(PathBuf, u64, Option<stencil_procs::AppIcon>)>();
			let wake = Arc::clone(&self.wake);
			let extractor = Arc::clone(&self.extractor);
			if stencil_thread::Builder::new("procs-icons", stencil_thread::Qos::Background)
				.spawn(move || {
					while let Ok((exe, seq)) = req_rx.recv() {
						let icon = extractor(&exe);
						let wake_now = icon.is_some();
						if res_tx.send((exe, seq, icon)).is_err() {
							break;
						}
						if wake_now {
							wake.lock().wake();
						}
					}
				})
				.is_ok()
			{
				self.tx = Some(req_tx);
				self.rx = Some(res_rx);
			} else {
				self.entries.insert(key, Entry::Missing { last_seen: seen });
				return;
			}
		}
		let seq = self.next_seq;
		self.next_seq = self.next_seq.wrapping_add(1);
		if let Some(tx) = &self.tx
			&& tx.send((key.clone(), seq)).is_ok()
		{
			self
				.entries
				.insert(key, Entry::Pending { last_seen: seen, seq });
		} else {
			self.entries.insert(key, Entry::Missing { last_seen: seen });
		}
	}

	/// Registers completed icon bitmaps in `ui`; returns `true` when any new
	/// application icon became ready.
	pub(super) fn poll(&mut self, ui: &mut Document) -> bool {
		let Some(rx) = &self.rx else {
			return false;
		};
		let mut added = false;
		while let Ok((key, seq, result)) = rx.try_recv() {
			let Some(Entry::Pending { last_seen, seq: current }) = self.entries.get(&key) else {
				continue;
			};
			if *current != seq {
				continue;
			}
			let last_seen = *last_seen;
			if let Some(icon) = result {
				let token = format!("app-{}", self.next_id);
				self.next_id = self.next_id.wrapping_add(1);
				let image = ui.add_mipmapped_image_for(ui.body(), stencil_ui::gfx::ImageData {
					width:  icon.width,
					height: icon.height,
					format: stencil_ui::gfx::ImageFormat::Rgba8Premul,
					bytes:  icon.rgba_premul,
				});
				self
					.entries
					.insert(key, Entry::Ready { token, image, last_seen });
				added = true;
			} else {
				self.entries.insert(key, Entry::Missing { last_seen });
			}
		}
		added
	}

	/// Returns `(token, image_key)` when `path` has a ready extracted icon.
	pub(super) fn get(&self, path: &Path) -> Option<(&str, ImageKey)> {
		match self.entries.get(path) {
			Some(Entry::Ready { token, image, .. }) => Some((token.as_str(), *image)),
			_ => None,
		}
	}

	/// Number of currently cached entries (used by lifecycle tests).
	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.entries.len()
	}

	/// Whether any extraction request is still in flight.
	#[cfg(test)]
	pub(super) fn has_pending(&self) -> bool {
		self
			.entries
			.values()
			.any(|e| matches!(e, Entry::Pending { .. }))
	}
}

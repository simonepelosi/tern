//! Window-local textures for media tiles. Local files go to the thumbnail
//! provider; a remote host returns only its generated picture. Virtual tiles
//! lease their file version, so scrolling never queues up abandoned movies.

use std::{
	cell::Cell,
	collections::VecDeque,
	rc::{Rc, Weak},
	sync::Arc,
};

use stencil_av::thumbnail;
use stencil_hash::HashMap;
use stencil_image::{Format, Limits, PremulBitmap};
use stencil_thread::Wake;
use stencil_ui::{
	Document, ImageKey, NodeId, PaintCx, Painted, RetainedComponent, Signal,
	gfx::{self, ImageData, ImageFormat},
	ui,
};

use super::model::EntryItem;
use crate::{
	session::file::FileRef,
	view::{Tern, defer_tracked, file, services::Capability},
};

const MAX_INFLIGHT: usize = 4;
const CACHE_BYTES: usize = 32 << 20;
const CACHE_ENTRIES: usize = 384;

/// A tile's request lives exactly as long as that file version occupies the
/// retained slot. A virtual row may be rebound before its host effect runs.
pub(super) struct ThumbSlot;

impl RetainedComponent for ThumbSlot {
	type Action = std::convert::Infallible;
	type Props<'a> = (&'a EntryItem, bool);
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, ()) {
		let root = ui!(retain doc, parent => <div class="ex-thumb"/>);
		Self::patch(doc, root, &mut (), props);
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), (entry, cover): Self::Props<'_>) {
		let meta = entry.has_meta.then_some((entry.mtime, entry.size));
		doc.hold_keyed(root, (entry.host, entry.path.clone(), meta, cover), |doc| {
			let file = FileRef { host: entry.host, path: entry.path.clone() };
			lease_thumbnail(doc, root, file, meta, cover)
		});
	}
}

/// Share the window's decode queue and textures with the local path picker.
/// A hidden row drops both its demand and its subscription immediately.
#[cfg(desktop)]
pub(in crate::view) fn local_thumbnail(
	doc: &mut Document,
	node: NodeId,
	path: Option<&std::path::Path>,
	meta: Option<(i64, u64)>,
) {
	doc.hold_keyed(node, (path.map(std::path::Path::to_owned), meta), |doc| {
		// Disconnect the old signal before a queued answer can reach the
		// new draft, including when it is empty or the row is offscreen.
		Signal::<Option<Uploaded>>::new(None).bind_site::<ThumbSlot>(doc, node, |doc, node, _| {
			doc.remove_class(node, "has-thumb");
			doc.clear_painted(node);
		});
		path.map(|path| lease_thumbnail(doc, node, FileRef::local(path), meta, false))
	});
}

fn lease_thumbnail(
	doc: &mut Document,
	root: NodeId,
	file: FileRef,
	meta: Option<(i64, u64)>,
	cover: bool,
) -> Rc<Cell<Option<Rc<Demand>>>> {
	let lease = Rc::new(Cell::new(None));
	let active = Rc::downgrade(&lease);
	defer_tracked(doc, move |app| {
		let Some(slot) = active.upgrade() else { return };
		let (ready, demand) = ThumbCache::request(app, file, meta);
		slot.set(Some(demand));
		ready.bind_site::<ThumbSlot>(&mut app.ui, root, move |doc, node, uploaded| {
			doc.toggle_class(node, "has-thumb", uploaded.is_some());
			if let Some(image) = *uploaded {
				doc.set_painted(node, ThumbBox { image, cover });
			} else {
				doc.clear_painted(node);
			}
		});
	});
	lease
}

/// The last unmount releases the texture to the LRU, even if the whole pane
/// closed.
struct Demand(Wake);

impl Drop for Demand {
	fn drop(&mut self) {
		self.0.wake();
	}
}

#[derive(Clone, Copy, PartialEq)]
struct Uploaded {
	image:  ImageKey,
	width:  u32,
	height: u32,
}

impl Uploaded {
	fn bytes(self) -> usize {
		self.width as usize * self.height as usize * 4
	}
}

#[derive(Clone, Copy)]
enum State {
	Waiting,
	Loading,
	Ready(Uploaded),
	Missing,
}

struct Thumbnail {
	meta:   Option<(i64, u64)>,
	ready:  Signal<Option<Uploaded>>,
	demand: Weak<Demand>,
	state:  State,
}

type Decoded = (Arc<FileRef>, Option<PremulBitmap>);

/// Shared by Grid and Gallery across a window. A retained tile pins its
/// texture; inactive textures are evicted oldest first under the byte budget.
#[derive(Default)]
pub struct ThumbCache {
	files:    HashMap<Arc<FileRef>, Thumbnail>,
	order:    VecDeque<Arc<FileRef>>,
	bytes:    usize,
	inflight: usize,
	decoded:  Option<(flume::Sender<Decoded>, flume::Receiver<Decoded>)>,
}

impl ThumbCache {
	fn request(
		app: &mut Tern,
		file: FileRef,
		meta: Option<(i64, u64)>,
	) -> (Signal<Option<Uploaded>>, Rc<Demand>) {
		let wake = app.service_wake(Capability::Explorer);
		let owner = app.stage.root();
		let cache = &mut app.explorer.thumbs;
		if let Some((key, entry)) = cache.files.get_key_value(&file) {
			let observed = entry.demand.upgrade();
			cache.order.retain(|f| f.as_ref() != &file);
			// A typed path has no stat of its own. It can share a live tile
			// or its pending read, but cannot validate an idle texture.
			let live = observed.is_some() || matches!(entry.state, State::Loading);
			if (meta.is_some() && entry.meta == meta) || (meta.is_none() && live) {
				let key = Arc::clone(key);
				let entry = cache.files.get_mut(&file).expect("current thumbnail");
				let demand = observed.unwrap_or_else(|| {
					let demand = Rc::new(Demand(wake));
					entry.demand = Rc::downgrade(&demand);
					if matches!(entry.state, State::Missing) {
						entry.state = State::Waiting;
					}
					demand
				});
				cache.order.push_back(key);
				let ready = entry.ready.clone();
				Self::start(app);
				return (ready, demand);
			}
			cache.retire(&mut app.ui, owner, &file);
		}
		let key = Arc::new(file);
		let ready = Signal::new(None);
		let demand = Rc::new(Demand(wake));
		cache.order.push_back(Arc::clone(&key));
		cache.files.insert(key, Thumbnail {
			meta,
			ready: ready.clone(),
			demand: Rc::downgrade(&demand),
			state: State::Waiting,
		});
		cache.trim(&mut app.ui, owner);
		Self::start(app);
		(ready, demand)
	}

	fn retire(&mut self, doc: &mut Document, owner: NodeId, file: &FileRef) {
		if let Some(entry) = self.files.remove(file)
			&& let State::Ready(upload) = entry.state
		{
			entry.ready.set(doc, None);
			doc.release_image_for(owner, upload.image);
			self.bytes -= upload.bytes();
		}
	}

	fn trim(&mut self, doc: &mut Document, owner: NodeId) {
		while self.bytes > CACHE_BYTES || self.order.len() > CACHE_ENTRIES {
			let Some(at) = self
				.order
				.iter()
				.position(|f| self.files[f].demand.strong_count() == 0)
			else {
				break;
			};
			let file = self.order.remove(at).expect("LRU position");
			self.retire(doc, owner, &file);
		}
	}

	fn current(&self, file: &Arc<FileRef>) -> Option<&Thumbnail> {
		let (key, entry) = self.files.get_key_value(file)?;
		Arc::ptr_eq(key, file).then_some(entry)
	}

	fn start(app: &mut Tern) {
		while app.explorer.thumbs.inflight < MAX_INFLIGHT {
			let cache = &mut app.explorer.thumbs;
			let Some(key) = cache
				.order
				.iter()
				.find(|f| {
					let entry = &cache.files[*f];
					matches!(entry.state, State::Waiting) && entry.demand.strong_count() != 0
				})
				.cloned()
			else {
				break;
			};
			cache.files.get_mut(&key).expect("queued thumbnail").state = State::Loading;
			cache.inflight += 1;
			#[cfg(native)]
			if crate::session::hosts::on_this_machine(key.host) {
				let file = Arc::clone(&key);
				Self::decode(app, key, move || {
					#[cfg(desktop)]
					if !stencil_filetype::FileType::from_path(&file.path)
						.is_some_and(thumbnail::supports)
					{
						return crate::view::background::image_thumbnail(&file.path);
					}
					thumbnail::file(&file.path)
				});
				continue;
			}
			let file = Arc::clone(&key);
			file::fetch_thumbnail(app, &file, move |app, png| {
				if let Some(bytes) = png
					&& app
						.explorer
						.thumbs
						.current(&key)
						.is_some_and(|e| e.demand.strong_count() != 0)
				{
					Self::decode(app, key, move || {
						let side = thumbnail::MAX_SIDE;
						let limits = Limits { side, pixels: u64::from(side).pow(2) };
						Some(
							stencil_image::decode(Format::Png, &bytes, limits)
								.ok()?
								.premultiply(),
						)
					});
				} else {
					Self::finish(app, &key, None);
				}
				Self::start(app);
			});
		}
	}

	fn decode(
		app: &mut Tern,
		file: Arc<FileRef>,
		work: impl FnOnce() -> Option<PremulBitmap> + Send + 'static,
	) {
		let wake = app.service_wake(Capability::Explorer);
		let (tx, _) = app
			.explorer
			.thumbs
			.decoded
			.get_or_insert_with(flume::unbounded);
		let tx = tx.clone();
		let key = Arc::clone(&file);
		let job = move || {
			if tx.send((key, work())).is_ok() {
				wake.wake();
			}
		};
		#[cfg(native)]
		if stencil_thread::blocking::run(stencil_thread::Qos::Utility, job).is_err() {
			Self::finish(app, &file, None);
		}
		#[cfg(wasm)]
		job();
	}

	fn finish(app: &mut Tern, file: &Arc<FileRef>, bitmap: Option<PremulBitmap>) {
		let cache = &mut app.explorer.thumbs;
		cache.inflight -= 1;
		// File versions carry unique allocations, even across an A → B → A
		// change. An old answer must not paint or release the replacement.
		let Some(entry) = cache.current(file) else {
			return;
		};
		let visible = entry.demand.strong_count() != 0;
		let entry = cache.files.get_mut(file).expect("current thumbnail");
		let Some(bm) = bitmap.filter(|_| visible) else {
			entry.state = if visible {
				State::Missing
			} else {
				State::Waiting
			};
			return;
		};
		let upload = Uploaded {
			width:  bm.width,
			height: bm.height,
			image:  app.ui.add_image_for(app.stage.root(), ImageData {
				width:  bm.width,
				height: bm.height,
				format: ImageFormat::Rgba8Premul,
				bytes:  bm.into_bytes(),
			}),
		};
		cache.bytes += upload.bytes();
		entry.state = State::Ready(upload);
		entry.ready.set(&mut app.ui, Some(upload));
	}

	/// Whether this listing's mounted tiles are still waiting for pixels.
	#[cfg(native)]
	pub(super) fn pending(&self, listing: &super::backend::ExplorerBackend) -> bool {
		self.files.iter().any(|(file, entry)| {
			file.host == listing.host
				&& file.path.parent() == Some(listing.current.as_path())
				&& matches!(entry.state, State::Waiting | State::Loading)
				&& entry.demand.strong_count() != 0
		})
	}

	/// Publishes finished pictures, trims unpinned textures, and admits the
	/// next still-visible requests. Signal bindings redraw only their own tiles.
	pub(super) fn poll(app: &mut Tern) {
		while let Some((file, bitmap)) = app
			.explorer
			.thumbs
			.decoded
			.as_ref()
			.and_then(|(_, rx)| rx.try_recv().ok())
		{
			Self::finish(app, &file, bitmap);
		}
		app.explorer.thumbs.trim(&mut app.ui, app.stage.root());
		Self::start(app);
	}
}

/// Painter for one thumbnail slot.
struct ThumbBox {
	image: Uploaded,
	cover: bool,
}

impl Painted for ThumbBox {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let uploaded = self.image;
		let Some(image) = cx.image(uploaded.image) else {
			return;
		};
		let box_rect = cx.content.raw();
		if box_rect.w <= 0.0 || box_rect.h <= 0.0 || uploaded.width == 0 || uploaded.height == 0 {
			return;
		}
		let iw = uploaded.width as f32;
		let ih = uploaded.height as f32;
		let sx = box_rect.w / iw;
		let sy = box_rect.h / ih;
		let scale = if self.cover { sx.max(sy) } else { sx.min(sy) };
		let w = iw * scale;
		let h = ih * scale;
		let x = box_rect.x + (box_rect.w - w) * 0.5;
		let y = box_rect.y + (box_rect.h - h) * 0.5;
		let draw_rect = gfx::Rect::new(x, y, w, h);
		let radii = gfx::Radii::all(6.0);
		if self.cover {
			cx.scene.push_clip(box_rect, radii);
			cx.scene
				.image(draw_rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
			cx.scene.pop_clip();
		} else {
			cx.scene
				.image(draw_rect, radii, image, 1.0, gfx::Sampling::Linear);
		}
	}
}

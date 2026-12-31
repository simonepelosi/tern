//! The notebook blocks' image cache: output images (base64 PNG, JPEG, GIF,
//! WebP, BMP and SVG markup) and the pictures markdown cells name
//! (`attachment:NAME`, `data:` URIs, local files, `http(s)` addresses),
//! decoded in the shared user-class thread pool and downloaded on a thread
//! each (in a browser tab,
//! decoded in the editor's cooperative work queue and fetched by the
//! browser). Files on another host come through its file hub
//! ([`Images::wanted`], [`Images::arrived`]). Rasters upload on the UI
//! thread the first time they are asked for after landing; SVGs retain
//! parsed vector commands, independent of device scale.
//!
//! Entries are keyed by content: a base64 payload's hash and length, a
//! file's path and modification time, an address. Each keeps the bytes it
//! decoded from, which the lightbox shows when a drawn markdown image is
//! clicked ([`Images::wire`], [`Images::shot`]). Every element showing or
//! waiting for an image holds its entry: an output keeps the [`Hold`]
//! [`Images::picture`] returns, a markdown view the one its [`Answer`]
//! carries. Past [`SPARE`] unheld entries or [`SPARE_BYTES`] of them, the
//! least recently used are released ([`Images::sweep`]), dropping retained
//! SVGs or releasing raster uploads.

#[cfg(native)]
use std::time::Duration;
use std::{
	cell::RefCell,
	hash::Hasher as _,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
	time::SystemTime,
};

use indexmap::IndexSet;
use stencil_encoding::{
	base64::{decode_forgiving, decode_head},
	data_url::{DataUrl, strip_scheme},
	percent,
};
use stencil_filetype::FileType;
use stencil_hash::{FixedState, HashMap};
use stencil_i18n::tr;
use stencil_image::{Format, Limits, PremulBitmap};
use stencil_markdown_view::{Answer, Hold, MarkdownView, OnImage, Picture};
use stencil_media::{Svg, SvgFonts};
use stencil_notebook::MimeBundle;
#[cfg(native)]
use stencil_thread::{Builder, Qos};
use stencil_ui::{
	Document, ImageKey, NodeId,
	gfx::{self, ImageData, ImageFormat},
};

use crate::{
	session::{
		file::FileRef,
		hosts::{self, HostId},
	},
	view::lightbox::{self, Shot},
};

#[derive(Clone)]
struct ZoomShot(Shot);

/// Unheld entries kept for a quick re-show, at most this many…
const SPARE: usize = 48;

/// …taking at most this many bytes (sources and pixels).
const SPARE_BYTES: u64 = 128 * 1024 * 1024;

/// The largest image side uploaded; bigger rasters are halved until they
/// fit (they still show at their natural CSS size).
const MAX_SIDE: u32 = 8192;

/// What raster decoders accept.
pub(super) const LIMITS: Limits = Limits { side: 32_768, pixels: 128 * 1024 * 1024 };

/// The largest file or download read.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// How long a download may take, headers and body.
#[cfg(native)]
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// What an image is: its cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
	/// Inline data: its hash and length.
	Data(u64, usize),
	/// A file and its modification time.
	File(PathBuf, Option<SystemTime>),
	/// A file on another host and the generation of its host slot.
	Host(FileRef, u64),
	/// A web address.
	Url(String),
}

/// Where an image's bytes come from.
#[derive(Clone, Copy, Debug)]
pub enum Src<'s> {
	/// A base64 payload (an output's `image/*` data, a `data:…;base64,`
	/// URI).
	Base64(&'s str),
	/// Bytes as they are (SVG markup, a percent-decoded `data:` URI).
	Bytes(&'s [u8]),
	/// A local file.
	Path(&'s Path),
	/// A file on block `.0`'s host (another machine's).
	Host(u64, &'s Path),
	/// An `http(s)` address.
	Url(&'s str),
}

/// An owned [`Src`], for the workers.
#[derive(Clone, Debug)]
enum Source {
	/// A base64 payload.
	Base64(Arc<str>),
	/// Bytes as they are.
	Bytes(Arc<[u8]>),
	/// A local file.
	Path(PathBuf),
	/// A web address.
	#[cfg(native)]
	Url(String),
}

/// What a worker is asked.
struct Job {
	/// The entry.
	key:    Key,
	/// Its bytes.
	source: Source,
	/// The fonts an SVG's `<text>` draws with (none: its text is not drawn).
	fonts:  Option<SvgFonts>,
}

/// What a worker made of a [`Job`].
struct Done {
	/// The entry.
	key:    Key,
	/// The decoded image and the bytes it decoded from, or why there is
	/// none.
	result: Result<(Decoded, Arc<[u8]>), String>,
}

/// A worker's decoded image, ready for upload or retained painting.
enum Decoded {
	/// Raster pixels with their natural CSS size.
	Raster(Raster),
	/// Parsed SVG document, independent of the device scale.
	Vector(Svg),
}

/// A decoded raster image, ready to upload.
struct Raster {
	/// Width in px.
	width:  u32,
	/// Height in px.
	height: u32,
	/// Premultiplied RGBA bytes.
	bytes:  Vec<u8>,
	/// Natural size in CSS px.
	size:   gfx::Size,
}

/// Where an entry stands.
enum Slot {
	/// Out at a worker; its size when the header told.
	Loading(Option<gfx::Size>),
	/// Landed raster, not uploaded yet.
	Landed(Raster),
	/// Uploaded raster: its natural size and the bytes of its mipmapped
	/// texture.
	Ready(ImageKey, gfx::Size, u64),
	/// Retained SVG document.
	Vector(Svg),
	/// Unreadable.
	Missing,
}

/// The original bytes, shared with the frames keeping this entry alive.
#[derive(Default)]
struct Encoded(RefCell<Option<Arc<[u8]>>>);

/// One cache entry.
struct Entry {
	/// Where it stands.
	slot:    Slot,
	/// Counted by every [`Hold`] on it, including while loading.
	encoded: Rc<Encoded>,
	/// When it was last asked for (a counter).
	used:    u64,
}

impl Entry {
	fn release(self, doc: &mut Document) {
		if let Slot::Ready(image, ..) = self.slot {
			doc.release_image_for(cache_owner(doc), image);
		}
	}

	/// The bytes it keeps: what it decoded from, and its pixels, landed or
	/// uploaded.
	fn bytes(&self) -> u64 {
		let pixels = match &self.slot {
			Slot::Landed(raster) => raster.bytes.len() as u64,
			Slot::Ready(_, _, bytes) => *bytes,
			Slot::Loading(_) | Slot::Vector(_) | Slot::Missing => 0,
		};
		self
			.encoded
			.0
			.borrow()
			.as_ref()
			.map_or(0, |bytes| bytes.len() as u64)
			+ pixels
	}
}

/// The channel decodes report on.
#[cfg(native)]
struct Results {
	/// Handed to each job.
	tx: flume::Sender<Done>,
	/// Results in.
	rx: flume::Receiver<Done>,
}

/// The cache's state.
#[derive(Default)]
struct State {
	/// Entries by key.
	entries:     HashMap<Key, Entry>,
	/// Where decodes report, once one job was asked for.
	#[cfg(native)]
	results:     Option<Results>,
	/// The decodes queued in the cooperative work queue.
	#[cfg(wasm)]
	tasks:       Vec<stencil_code::work::Handle<Done>>,
	/// Wakes the window when a job is done.
	wake:        stencil_thread::Wake,
	/// Use counter.
	tick:        u64,
	/// Other hosts' files in request order, oldest first.
	wanted:      IndexSet<FileRef, FixedState>,
	/// A decode may finish after another host took the same slot.
	generations: HashMap<HostId, u64>,
	/// An entry changed outside the decodes (bytes that never came).
	changed:     bool,
	/// What [`Images::revision`] counts up on: bumped whenever an entry
	/// changes, so a view showing these images knows to ask for them again.
	revision:    u64,
	/// The document's SVG fonts, as of the last [`Images::start`] (for bytes
	/// that arrive later from another host).
	fonts:       Option<SvgFonts>,
}

/// The notebook blocks' image cache (clones share it).
#[derive(Clone, Default)]
pub struct Images(Rc<RefCell<State>>);

impl Images {
	/// Sets what wakes the window when an image lands.
	pub fn set_wake(&self, wake: stencil_thread::Wake) {
		self.0.borrow_mut().wake = wake;
	}

	/// A version of what the cache has drawn from: bumped whenever an entry
	/// changes (a decode lands, bytes never came). A view showing these
	/// images outside the notebook compares it to know when to ask its own
	/// views for them again (a surface pane's Markdown,
	/// [`crate::view::surface::Cx::images`]).
	pub fn revision(&self) -> u64 {
		self.0.borrow().revision
	}

	/// A reachable read counts even before dispatch; an offline queue cannot
	/// progress.
	pub fn loading(&self, reaches: impl Fn(HostId) -> bool) -> bool {
		let state = self.0.borrow();
		state.wanted.iter().any(|file| reaches(file.host))
			|| state
				.entries
				.iter()
				.any(|(key, e)| matches!(e.slot, Slot::Loading(_)) && !state.queued(key))
	}

	/// Takes the images that landed since the last call; true when any did
	/// (then [`super::OutputArea::refresh_images`] and the markdown views'
	/// `refresh_images` show them).
	pub fn poll(&self) -> bool {
		let mut state = self.0.borrow_mut();
		let mut done = Vec::new();
		#[cfg(native)]
		if let Some(results) = &state.results {
			while let Ok(d) = results.rx.try_recv() {
				done.push(d);
			}
		}
		#[cfg(wasm)]
		state.tasks.retain(|task| !task.drain(|d| done.push(d)));
		let changed = std::mem::take(&mut state.changed);
		if done.is_empty() {
			if changed {
				state.revision += 1;
			}
			return changed;
		}
		state.revision += 1;
		for Done { key, result } in done {
			let Some(entry) = state.entries.get_mut(&key) else {
				continue;
			};
			(entry.slot, *entry.encoded.0.borrow_mut()) = match result {
				Ok((Decoded::Raster(raster), bytes)) => (Slot::Landed(raster), Some(bytes)),
				Ok((Decoded::Vector(svg), bytes)) => (Slot::Vector(svg), Some(bytes)),
				Err(e) => {
					tracing::debug!(error = %e, "notebook image unreadable");
					(Slot::Missing, None)
				},
			};
		}
		true
	}

	/// Retires a removed host's reads and cached pictures before slot reuse.
	pub(crate) fn forget_host(&self, doc: &mut Document, host: HostId) {
		let mut state = self.0.borrow_mut();
		*state.generations.entry(host).or_default() += 1;
		state.wanted.retain(|file| file.host != host);
		for (_, entry) in state
			.entries
			.extract_if(|key, _| matches!(key, Key::Host(file, _) if file.host == host))
		{
			entry.release(doc);
		}
	}

	/// Takes the reads that can go out now, leaving offline hosts' files queued.
	pub fn wanted(&self, reaches: impl Fn(HostId) -> bool) -> Vec<FileRef> {
		let mut state = self.0.borrow_mut();
		let reads: Vec<_> = state
			.wanted
			.extract_if(.., |file| reaches(file.host))
			.collect();
		state.changed |= !reads.is_empty();
		reads
	}

	/// The link dropped this read before its host answered.
	pub fn want(&self, file: FileRef) {
		let mut state = self.0.borrow_mut();
		state.changed |= state.wanted.insert(file);
	}

	/// The host's answer for a file from [`Self::wanted`].
	pub fn arrived(&self, file: FileRef, bytes: Result<Arc<[u8]>, String>) {
		let mut state = self.0.borrow_mut();
		let key = state.host_key(file);
		state.landed(key, bytes);
	}

	/// The key `src` is cached under; `None` for a file that is not there.
	fn key(&self, src: Src<'_>) -> Option<Key> {
		match src {
			Src::Base64(data) => Some(Key::Data(hash(data.as_bytes()), data.len())),
			Src::Bytes(bytes) => Some(Key::Data(hash(bytes), bytes.len())),
			Src::Path(path) => {
				let meta = std::fs::metadata(path).ok()?;
				meta
					.is_file()
					.then(|| Key::File(path.to_owned(), meta.modified().ok()))
			},
			Src::Url(url) => Some(Key::Url(url.to_owned())),
			Src::Host(block, path) => Some(
				self
					.0
					.borrow()
					.host_key(FileRef { host: hosts::host_of(block), path: path.to_owned() }),
			),
		}
	}

	/// What output images show for `src`, and the hold keeping it cached
	/// while shown; a miss starts the work. `hint`: the size the header
	/// promises, for the placeholder.
	pub fn picture(
		&self,
		doc: &mut Document,
		src: Src<'_>,
		hint: Option<gfx::Size>,
	) -> (Option<Key>, Picture, Option<Hold>) {
		let Some(key) = self.key(src) else {
			return (None, Picture::Missing, None);
		};
		self.start(doc, &key, src, hint);
		let (picture, hold) = self.show(doc, &key);
		(Some(key), picture, hold)
	}

	/// Releases the least recently used entries no element holds past
	/// [`SPARE`] or [`SPARE_BYTES`]. The window calls it as it syncs, so the
	/// images of a notebook or chat that closed go then.
	pub fn sweep(&self, doc: &mut Document) {
		self.0.borrow_mut().sweep(doc);
	}

	/// What the image under `key` shows now (after [`Self::picture`]
	/// started it). SVGs share the same retained commands at every scale.
	pub fn show(&self, doc: &mut Document, key: &Key) -> (Picture, Option<Hold>) {
		let mut state = self.0.borrow_mut();
		state.tick += 1;
		let tick = state.tick;
		let queued = state.queued(key);
		let Some(entry) = state.entries.get_mut(key) else {
			return (Picture::Missing, None);
		};
		entry.used = tick;
		upload(doc, entry);
		let picture = match &entry.slot {
			Slot::Ready(image, size, _) => Picture::Ready { key: *image, size: *size },
			Slot::Vector(svg) => Picture::Vector { svg: svg.clone() },
			Slot::Loading(_) if queued => Picture::Queued,
			Slot::Loading(size) => Picture::Loading { size: *size },
			Slot::Landed(..) | Slot::Missing => Picture::Missing,
		};
		let hold = Hold::new(Rc::clone(&entry.encoded));
		state.sweep(doc);
		(picture, Some(hold))
	}

	/// Starts the work for `key` unless it is cached.
	fn start(&self, doc: &mut Document, key: &Key, src: Src<'_>, hint: Option<gfx::Size>) {
		let mut state = self.0.borrow_mut();
		if state.entries.contains_key(key) {
			return;
		}
		let fonts = SvgFonts::of(&mut doc.fonts);
		state.fonts = Some(fonts.clone());
		state.entries.insert(key.clone(), Entry {
			slot:    Slot::Loading(hint),
			encoded: Rc::default(),
			used:    0,
		});
		let source = match src {
			Src::Base64(data) => Source::Base64(Arc::from(data)),
			Src::Bytes(bytes) => Source::Bytes(Arc::from(bytes)),
			Src::Path(path) => Source::Path(path.to_owned()),
			Src::Host(block, path) => {
				state
					.wanted
					.insert(FileRef { host: hosts::host_of(block), path: path.to_owned() });
				// Nothing else is sure to make the window read it
				// ([`Self::wanted`]): a chat may be all that runs.
				let wake = state.wake.clone();
				drop(state);
				wake.wake();
				return;
			},
			#[cfg(wasm)]
			Src::Url(url) => {
				drop(state);
				browser_fetch(Rc::downgrade(&self.0), key.clone(), url.to_owned());
				return;
			},
			#[cfg(native)]
			Src::Url(url) => Source::Url(url.to_owned()),
		};
		state.send(Job { key: key.clone(), source, fonts: Some(fonts) });
	}

	/// A markdown view's image resolver for notebook block `block`:
	/// `attachment:NAME` (from `attachments`), `data:` URIs, `http(s)`
	/// addresses and files on the block's host (absolute, `file://`, or
	/// relative to `dir`).
	pub fn resolver(
		&self,
		block: u64,
		dir: PathBuf,
		attachments: Option<std::collections::BTreeMap<String, MimeBundle>>,
	) -> OnImage {
		let images = self.clone();
		Rc::new(move |doc: &mut Document, src: &str| {
			let (_, picture, hold) = images.lookup(doc, block, &dir, attachments.as_ref(), src);
			Answer { picture, hold }
		})
	}

	/// `view` drawing its images from this cache as block `block` names
	/// them (see [`Self::resolver`]), a click on a drawn one showing it in
	/// the [`lightbox`].
	pub fn wire(
		&self,
		view: MarkdownView,
		block: u64,
		dir: PathBuf,
		attachments: Option<std::collections::BTreeMap<String, MimeBundle>>,
	) -> MarkdownView {
		let place = Rc::new((dir, attachments));
		let (images, at) = (self.clone(), Rc::clone(&place));
		let resolve = move |doc: &mut Document, src: &str| {
			let (_, picture, hold) = images.lookup(doc, block, &at.0, at.1.as_ref(), src);
			Answer { picture, hold }
		};
		let images = self.clone();
		view
			.on_image(resolve)
			.on_image_zoom(move |doc: &mut Document, image| {
				let (dir, attachments) = &*place;
				if let Some(shot) = images.shot(block, dir, attachments.as_ref(), image.src, image.name)
				{
					// After the click finishes bubbling, as `lightbox::hooked`'s
					// diagrams open.
					let owner = doc.body();
					doc.on_action(owner, |doc, ZoomShot(shot): &ZoomShot| {
						let shot = shot.clone();
						crate::view::defer(doc, move |app| {
							lightbox::open(app, vec![shot], 0);
						});
						true
					});
					doc.after_for(owner, 0.0, move |doc| {
						doc.emit(owner, ZoomShot(shot));
					});
				}
			})
	}

	/// What image source `src` (as an `img` or markdown image in block
	/// `block` names it) shows, its key and the hold its element keeps while
	/// showing or waiting for it.
	pub fn lookup(
		&self,
		doc: &mut Document,
		block: u64,
		dir: &Path,
		attachments: Option<&std::collections::BTreeMap<String, MimeBundle>>,
		src: &str,
	) -> (Option<Key>, Picture, Option<Hold>) {
		read_from(block, dir, attachments, src, |from| {
			let key = self.key(from)?;
			self.start(doc, &key, from, header_size(from));
			let (picture, hold) = self.show(doc, &key);
			Some((Some(key), picture, hold))
		})
		.flatten()
		.unwrap_or((None, Picture::Missing, None))
	}

	/// Image source `src` (as block `block` names it, see [`Self::lookup`])
	/// for the lightbox, named `name`: the bytes it was drawn from and, for
	/// a file on this machine or an address, what Open hands the system.
	/// `None` until it has drawn, or when it could not.
	pub fn shot(
		&self,
		block: u64,
		dir: &Path,
		attachments: Option<&std::collections::BTreeMap<String, MimeBundle>>,
		src: &str,
		name: &str,
	) -> Option<Shot> {
		read_from(block, dir, attachments, src, |from| {
			let key = self.key(from)?;
			let bytes = self
				.0
				.borrow()
				.entries
				.get(&key)?
				.encoded
				.0
				.borrow()
				.clone()?;
			let href = match from {
				Src::Path(path) => stencil_os::path::file_url(path),
				Src::Url(url) => Some(url.to_owned()),
				Src::Base64(_) | Src::Bytes(_) | Src::Host(..) => None,
			};
			Some(Shot { bytes, name: name.to_owned(), href, source: None })
		})
		.flatten()
	}
}

/// The loaded picture under a markdown context-menu press.
pub(in crate::view) fn image_at(doc: &Document, hit: stencil_ui::NodeId) -> Option<Arc<[u8]>> {
	Hold::owner_at::<Encoded>(doc, hit)?.0.borrow().clone()
}

/// Calls `f` with where image source `src` (as an `img` or markdown image
/// in block `block` names it) reads from: `attachment:NAME` (from
/// `attachments`), a `data:` URI, an `http(s)` address, or a file on the
/// block's host (absolute, `file://`, or relative to `dir`). `None` when it
/// names none of them: an attachment the cell lacks, a `data:` URI without
/// a payload, a scheme of another kind.
fn read_from<R>(
	block: u64,
	dir: &Path,
	attachments: Option<&std::collections::BTreeMap<String, MimeBundle>>,
	src: &str,
	f: impl FnOnce(Src<'_>) -> R,
) -> Option<R> {
	let src = src.trim();
	let decoded;
	let path;
	let from = if let Some(name) = src.strip_prefix("attachment:") {
		let attachments = attachments?;
		let bundle = attachments
			.get(name)
			.or_else(|| attachments.get(percent::decode_str_lossy(name).as_ref()))?;
		let (key, file) = bundle.image_attachment()?;
		let data = bundle.0[key].as_str()?;
		if file == Some(FileType::Svg) {
			Src::Bytes(data.as_bytes())
		} else {
			Src::Base64(data)
		}
	} else if strip_scheme(src).is_some() {
		let data = DataUrl::parse_with_legacy_base64(src)?;
		decoded = data.encoded_payload();
		if data.is_base64() {
			Src::Base64(std::str::from_utf8(&decoded).ok()?)
		} else {
			Src::Bytes(&decoded)
		}
	} else if src.starts_with("http://") || src.starts_with("https://") {
		Src::Url(src)
	} else {
		let here = hosts::on_this_machine(hosts::host_of(block));
		path = local_path(dir, src, here)?;
		if here {
			Src::Path(&path)
		} else {
			Src::Host(block, &path)
		}
	};
	Some(f(from))
}

impl State {
	fn host_key(&self, file: FileRef) -> Key {
		let generation = self
			.generations
			.get(&file.host)
			.copied()
			.unwrap_or_default();
		Key::Host(file, generation)
	}

	fn queued(&self, key: &Key) -> bool {
		matches!(key, Key::Host(file, _) if self.wanted.contains(file))
	}

	/// Decodes `job` off the UI thread: in the shared user pool, or on a
	/// thread of its own when it downloads (the network blocks).
	#[cfg(native)]
	fn send(&mut self, job: Job) {
		let results = self.results.get_or_insert_with(|| {
			let (tx, rx) = flume::unbounded();
			Results { tx, rx }
		});
		let (outbox, wake) = (results.tx.clone(), self.wake.clone());
		let fetch = matches!(job.source, Source::Url(_));
		let work = move || {
			let _span = tracing::debug_span!("notebook_image").entered();
			let result = run(&job.source, job.fonts.as_ref());
			if outbox.send(Done { key: job.key, result }).is_ok() {
				wake.wake();
			}
		};
		if fetch {
			let spawned = Builder::new("notebook-image-fetch", Qos::User).spawn(work);
			if let Err(e) = spawned {
				tracing::error!(error = %e, "cannot start a notebook image download");
			}
		} else {
			stencil_thread::pool(Qos::User).spawn(work);
		}
	}

	/// Queues `job` in the cooperative work queue (one decode per slice).
	#[cfg(wasm)]
	fn send(&mut self, job: Job) {
		let wake = self.wake.clone();
		self
			.tasks
			.push(stencil_code::work::spawn(Decode(Some(job)), wake));
	}

	/// The bytes for `key` came (decoded next), or why they didn't.
	fn landed(&mut self, key: Key, bytes: Result<Arc<[u8]>, String>) {
		match bytes {
			// Released while the bytes came: nothing waits for it.
			Ok(_) if !self.entries.contains_key(&key) => {},
			Ok(bytes) => {
				let fonts = self.fonts.clone();
				self.send(Job { key, source: Source::Bytes(bytes), fonts });
			},
			Err(e) => {
				tracing::debug!(error = %e, "notebook image unreadable");
				if let Some(entry) = self.entries.get_mut(&key) {
					entry.slot = Slot::Missing;
					self.changed = true;
				}
			},
		}
	}

	/// Releases the least recently used entries no [`Hold`] is on past
	/// [`SPARE`] of them or [`SPARE_BYTES`].
	fn sweep(&mut self, doc: &mut Document) {
		let unheld = |e: &Entry| Rc::strong_count(&e.encoded) == 1;
		let (mut count, mut bytes) = (0, 0);
		for entry in self.entries.values().filter(|e| unheld(e)) {
			count += 1;
			bytes += entry.bytes();
		}
		if count <= SPARE && bytes <= SPARE_BYTES {
			return;
		}
		let mut old: Vec<(u64, Key)> = self
			.entries
			.iter()
			.filter(|(_, e)| unheld(e))
			.map(|(k, e)| (e.used, k.clone()))
			.collect();
		old.sort_unstable_by_key(|(used, _)| *used);
		for (_, key) in old {
			if count <= SPARE && bytes <= SPARE_BYTES {
				break;
			}
			let Some(entry) = self.entries.remove(&key) else {
				continue;
			};
			count -= 1;
			bytes -= entry.bytes();
			entry.release(doc);
		}
	}
}

/// The node every cached upload belongs to: the window's root, so a whole
/// document's decoded images are released with it
/// ([`stencil_ui::Document::add_mipmapped_image_for`]).
fn cache_owner(doc: &Document) -> NodeId {
	doc.body()
}

/// Uploads `entry`'s landed raster, once per content key, owned by the
/// document ([`cache_owner`]). Retained SVGs need no upload.
fn upload(doc: &mut Document, entry: &mut Entry) {
	if !matches!(entry.slot, Slot::Landed(..)) {
		return;
	}
	let Slot::Landed(raster) = std::mem::replace(&mut entry.slot, Slot::Missing) else {
		return;
	};
	// A full mip chain adds a third to the base level.
	let bytes = raster.bytes.len() as u64 * 4 / 3;
	let owner = cache_owner(doc);
	// Mipmapped and node-owned, so minified rasters keep their chain and the
	// upload goes with the document.
	let image = doc.add_mipmapped_image_for(owner, ImageData {
		width:  raster.width,
		height: raster.height,
		format: ImageFormat::Rgba8Premul,
		bytes:  raster.bytes,
	});
	entry.slot = Slot::Ready(image, raster.size, bytes);
}

/// Reads and decodes one raster or retains one SVG (on a worker), its
/// `<text>` drawn with `fonts`; with the bytes it read.
fn run(source: &Source, fonts: Option<&SvgFonts>) -> Result<(Decoded, Arc<[u8]>), String> {
	let bytes: Arc<[u8]> = match source {
		Source::Base64(data) => decode_forgiving(data.as_bytes())
			.map_err(|e| e.to_string())?
			.into(),
		Source::Bytes(bytes) => Arc::clone(bytes),
		Source::Path(path) => read_file(path)?.into(),
		#[cfg(native)]
		Source::Url(url) => fetch(url)?.into(),
	};
	if let Some(format) = Format::sniff(&bytes) {
		let bitmap = stencil_image::decode(format, &bytes, LIMITS).map_err(|e| e.to_string())?;
		let size = gfx::Size::new(bitmap.width as f32, bitmap.height as f32);
		return Ok((Decoded::Raster(raster(bitmap.premultiply(), size)), bytes));
	}
	let svg = Svg::parse(&bytes, fonts).map_err(|e| e.to_string())?;
	Ok((Decoded::Vector(svg), bytes))
}

/// A raster from `bitmap`, halved until it fits [`MAX_SIDE`].
fn raster(mut bitmap: PremulBitmap, size: gfx::Size) -> Raster {
	while bitmap.width.max(bitmap.height) > MAX_SIDE {
		bitmap = stencil_image::halve(&bitmap);
	}
	Raster {
		width: bitmap.width,
		height: bitmap.height,
		bytes: bitmap.pixels.iter().flat_map(|p| p.0).collect(),
		size,
	}
}

/// Reads `path`, at most [`MAX_BYTES`].
fn read_file(path: &Path) -> Result<Vec<u8>, String> {
	use std::io::Read as _;
	let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
	let mut bytes = Vec::new();
	file
		.take(MAX_BYTES + 1)
		.read_to_end(&mut bytes)
		.map_err(|e| e.to_string())?;
	if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_BYTES {
		return Err(tr!("blocks.notebook.file_too_large").into_owned());
	}
	Ok(bytes)
}

/// One image decode in the cooperative work queue (a browser tab).
#[cfg(wasm)]
struct Decode(Option<Job>);

#[cfg(wasm)]
impl stencil_code::work::Task for Decode {
	type Out = Done;

	fn run(&mut self, _budget: &stencil_code::work::Budget, out: &mut Vec<Done>) -> bool {
		if let Some(job) = self.0.take() {
			let _span = tracing::debug_span!("notebook_image").entered();
			let result = run(&job.source, job.fonts.as_ref());
			out.push(Done { key: job.key, result });
		}
		true
	}
}

/// Has the browser fetch `url` (CORS applies: a refusal shows the image's
/// link) and lands its bytes under `key` in the cache `images` (still
/// there). The fetch is a local future on the single wasm thread, so it
/// needs no `Send`.
#[cfg(wasm)]
fn browser_fetch(images: std::rc::Weak<RefCell<State>>, key: Key, url: String) {
	wasm_bindgen_futures::spawn_local(async move {
		let bytes = browser_get(&url).await;
		let Some(images) = images.upgrade() else {
			return;
		};
		let mut state = images.borrow_mut();
		state.landed(key, bytes.map(Arc::from));
		let wake = state.wake.clone();
		drop(state);
		wake.wake();
	});
}

/// The body of `url` as the browser's `fetch` gets it, at most
/// [`MAX_BYTES`] (CORS applies).
#[cfg(wasm)]
#[expect(
	clippy::future_not_send,
	reason = "the fetch's promises are JS objects of the page's thread"
)]
pub async fn browser_get(url: &str) -> Result<Vec<u8>, String> {
	use wasm_bindgen::{JsCast as _, JsValue};
	use wasm_bindgen_futures::JsFuture;
	let why = |e: JsValue| {
		e.as_string()
			.unwrap_or_else(|| tr!("blocks.notebook.e", e = format!("{e:?}")))
	};
	let window = web_sys::window().ok_or_else(|| tr!("blocks.notebook.no_window").into_owned())?;
	let response = JsFuture::from(window.fetch_with_str(url))
		.await
		.map_err(why)?;
	let ok = js_sys::Reflect::get(&response, &JsValue::from_str("ok"))
		.map_err(why)?
		.as_bool()
		.unwrap_or(false);
	if !ok {
		return Err(tr!("blocks.notebook.url_wasn_t_served", url = stencil_i18n::Arg::display(&url)));
	}
	let read: js_sys::Function = js_sys::Reflect::get(&response, &JsValue::from_str("arrayBuffer"))
		.map_err(why)?
		.dyn_into()
		.map_err(why)?;
	let body: js_sys::Promise = read
		.call0(&response)
		.map_err(why)?
		.dyn_into()
		.map_err(why)?;
	let buffer = JsFuture::from(body).await.map_err(why)?;
	let bytes = js_sys::Uint8Array::new(&buffer);
	if u64::from(bytes.length()) > MAX_BYTES {
		return Err(tr!("blocks.notebook.image_too_large").into_owned());
	}
	Ok(bytes.to_vec())
}

/// Downloads `url` within [`FETCH_TIMEOUT`], at most [`MAX_BYTES`].
#[cfg(native)]
pub fn fetch(url: &str) -> Result<Vec<u8>, String> {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(FETCH_TIMEOUT))
		.max_redirects(5)
		.user_agent(format!("Tern/{}", crate::VERSION))
		.build();
	let agent = stencil_thread::ureq::agent(config);
	let mut response = agent.get(url).call().map_err(|e| e.to_string())?;
	response
		.body_mut()
		.with_config()
		.limit(MAX_BYTES)
		.read_to_vec()
		.map_err(|e| e.to_string())
}

/// A 64-bit hash of `bytes`.
fn hash(bytes: &[u8]) -> u64 {
	let mut h = stencil_hash::hasher();
	h.write(bytes);
	h.finish()
}

/// The file image source `src` names: `file://`, absolute, `~/`, or
/// relative to `dir`; query and fragment dropped. `~/` is this machine's
/// home `here`, else left for the host's hub to expand.
pub fn local_path(dir: &Path, src: &str, here: bool) -> Option<PathBuf> {
	let src = src.split(['?', '#']).next().unwrap_or(src);
	if src.is_empty() || src.contains("://") && !src.starts_with("file://") {
		return None;
	}
	let src = percent::decode_str_lossy(src.strip_prefix("file://").unwrap_or(src));
	let path = if let Some(rest) = src.strip_prefix("~/").filter(|_| here) {
		std::env::home_dir()?.join(rest)
	} else if src.starts_with("~/") {
		PathBuf::from(src.as_ref())
	} else {
		let p = PathBuf::from(src.as_ref());
		if p.is_absolute() { p } else { dir.join(p) }
	};
	Some(path)
}

/// The size a PNG or GIF header (inside the first bytes of `src`)
/// promises, in px: the placeholder holds it until the image lands.
pub fn header_size(src: Src<'_>) -> Option<gfx::Size> {
	let [w, h] = match src {
		Src::Base64(data) => dimensions(&decode_head(data.as_bytes(), 24)?),
		Src::Bytes(bytes) => dimensions(bytes),
		Src::Path(_) | Src::Host(..) | Src::Url(_) => return None,
	}?;
	Some(gfx::Size::new(w as f32, h as f32))
}

/// Width and height from a PNG (`IHDR`) or GIF (logical screen) header.
fn dimensions(head: &[u8]) -> Option<[u32; 2]> {
	if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.get(12..16) == Some(b"IHDR") {
		let be = |at: usize| Some(u32::from_be_bytes(*head.get(at..)?.first_chunk()?));
		return Some([be(16)?, be(20)?]).filter(|[w, h]| *w > 0 && *h > 0);
	}
	if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
		let le = |at: usize| Some(u32::from(u16::from_le_bytes(*head.get(at..)?.first_chunk()?)));
		return Some([le(6)?, le(8)?]).filter(|[w, h]| *w > 0 && *h > 0);
	}
	None
}

#[cfg(test)]
mod tests {
	use stencil_encoding::base64::{Engine as _, STANDARD};
	use stencil_math::Size;

	use super::*;

	/// A chat may be all that runs in the window: no other news would have
	/// it look for the files its images wait for.
	#[test]
	fn an_image_on_another_host_wakes_the_window_to_read_it() {
		let (tx, rx) = flume::unbounded();
		let images = Images::default();
		images.set_wake(stencil_thread::Wake::Channel(tx));
		let mut doc = Document::new();
		let block = hosts::tagged(1, 2);
		let mut ask = || {
			images
				.lookup(&mut doc, block, Path::new("/srv"), None, "/srv/.shots/a.png")
				.1
		};
		assert_eq!(ask(), Picture::Queued);
		assert!(rx.try_recv().is_ok(), "the window hears of the file to read");
		assert!(images.wanted(|_| false).is_empty());
		assert!(!images.loading(|_| false));
		assert!(images.loading(|host| host == 1));
		assert_eq!(ask(), Picture::Queued);
		assert_eq!(images.wanted(|_| true), [FileRef { host: 1, path: "/srv/.shots/a.png".into() }]);
		// Asked for already: drawing it again is no news.
		assert!(matches!(ask(), Picture::Loading { .. }));
		assert!(rx.try_recv().is_err());
	}

	#[cfg(native)]
	#[test]
	fn an_old_decode_cannot_fill_a_reused_host_slot() {
		let images = Images::default();
		let mut doc = Document::new();
		let block = hosts::tagged(1, 2);
		let ask = |doc: &mut Document| {
			images
				.lookup(doc, block, Path::new("/srv"), None, "a.png")
				.1
		};
		assert_eq!(ask(&mut doc), Picture::Queued);
		let file = images.wanted(|_| true).pop().unwrap();
		let (tx, rx) = flume::unbounded();
		images.set_wake(stencil_thread::Wake::Channel(tx));
		images.arrived(file, Ok(Arc::from(&b"invalid image"[..])));
		images.set_wake(stencil_thread::Wake::Noop);
		rx.recv().unwrap();
		images.forget_host(&mut doc, 1);
		assert_eq!(ask(&mut doc), Picture::Queued);
		images.wanted(|_| true);
		images.poll();
		assert!(matches!(ask(&mut doc), Picture::Loading { .. }));
	}

	#[test]
	fn svg_jobs_retain_vectors_larger_than_raster_limits() {
		let source = Source::Bytes(Arc::from(
			&br#"<svg xmlns="http://www.w3.org/2000/svg" width="40000" height="100"><path d="M0 0H40000V100Z"/></svg>"#[..],
		));
		let (Decoded::Vector(svg), _) = run(&source, None).unwrap() else {
			panic!("SVG jobs must retain vector commands");
		};
		assert_eq!(svg.size(), Size::new(40000.0, 100.0));
	}

	#[test]
	fn svg_text_draws_with_the_documents_fonts() {
		let markup = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="16"><text y="12" font-family="Excalifont" font-size="12">vB</text></svg>"#;
		let mut fonts = stencil_ui::text::FontSystem::new();
		fonts
			.add_face_data(
				"Excalifont",
				include_bytes!("../../../../../../lib/theme-geist/fonts/Excalifont-Regular.ttf")
					.as_slice(),
				(400.0, 400.0),
				false,
			)
			.unwrap();
		let source = Source::Bytes(Arc::from(&markup[..]));
		let (Decoded::Vector(svg), _) = run(&source, Some(&SvgFonts::of(&mut fonts))).unwrap() else {
			panic!("SVG jobs must retain vector commands");
		};
		assert!(svg.drawing().shapes() > 0, "the text is drawn: its glyphs are shapes");
		let (Decoded::Vector(system), _) = run(&source, None).unwrap() else {
			panic!("SVG jobs must retain vector commands");
		};
		assert!(system.drawing().shapes() > 0, "system fonts supply glyphs without a host registry");
	}

	#[test]
	fn raster_jobs_keep_source_dimensions_and_premultiplied_pixels() {
		let mut bytes = Vec::new();
		let pixel = stencil_color::Rgba8::new(255, 0, 0, 128);
		stencil_image::encode_png(2, 1, &[pixel; 2], &mut bytes).unwrap();
		let (Decoded::Raster(raster), _) = run(&Source::Bytes(bytes.into()), None).unwrap() else {
			panic!("PNG jobs must upload raster pixels");
		};
		assert_eq!(raster.size, gfx::Size::new(2.0, 1.0));
		assert_eq!([raster.width, raster.height], [2, 1]);
		assert_eq!(raster.bytes, [128, 0, 0, 128, 128, 0, 0, 128]);
	}

	#[test]
	fn headers_promise_sizes() {
		let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
		png.extend_from_slice(&640u32.to_be_bytes());
		png.extend_from_slice(&480u32.to_be_bytes());
		assert_eq!(dimensions(&png), Some([640, 480]));
		let b64 = STANDARD.encode(&png);
		assert_eq!(header_size(Src::Base64(&b64)), Some(gfx::Size::new(640.0, 480.0)));
		assert_eq!(dimensions(b"GIF89a\x10\x00\x20\x00"), Some([16, 32]));
		assert_eq!(dimensions(b"<svg"), None);
	}

	#[test]
	fn sources_resolve_against_the_notebook() {
		let dir = Path::new("/nb");
		assert_eq!(
			local_path(dir, "img/a%20b.png?x=1", true),
			Some(PathBuf::from("/nb/img/a b.png"))
		);
		assert_eq!(local_path(dir, "file:///tmp/x.png", true), Some(PathBuf::from("/tmp/x.png")));
		assert_eq!(local_path(dir, "/abs.png#frag", true), Some(PathBuf::from("/abs.png")));
		assert_eq!(local_path(dir, "ftp://x/y.png", true), None);
		assert_eq!(local_path(dir, "~/a.png", false), Some(PathBuf::from("~/a.png")));
	}

	#[test]
	fn notebook_data_urls_provide_binary_image_headers() {
		let dir = Path::new("/nb");
		let gif = b"GIF89a\x80\x00\x20\x00\x00\x00\x00";
		let payload = STANDARD.encode(gif).replacen('R', "%52", 1);
		let base64 = format!("DaTa:IMAGE/GIF;BaSe64,{payload}");
		let legacy = format!("data:image/gif;BaSe64;name=plot.gif,{payload}");
		for url in [base64.as_str(), legacy.as_str(), "data:image/gif,GIF89a%80%00%20%00%00%00%00"] {
			assert_eq!(
				read_from(0, dir, None, url, header_size).flatten(),
				Some(gfx::Size::new(128.0, 32.0)),
			);
		}
		assert!(read_from(0, dir, None, "DATA:image/gif;base64", |_| ()).is_none());
	}
}

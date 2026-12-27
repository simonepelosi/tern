//! Desktop duplication: one capture thread per output, shared by every
//! session sharing that output (a process may duplicate an output only
//! once).
//!
//! The thread is per-monitor DPI aware and attached to the input desktop.
//! It holds a Direct3D 11 device on the output's adapter and the output's
//! duplication, copies each new desktop image's changed rectangles into a
//! reused staging texture, maps it and hands the rows to every viewer's
//! sink (turned upright through a scratch buffer on rotated outputs, and
//! converted to sRGB first where Windows hands out scRGB). Lost access (a
//! mode change, the secure desktop, the lock screen) re-attaches to the
//! input desktop and duplicates again with backoff; the output leaving
//! fails the sessions.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	thread::{self, JoinHandle},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_thread::{Builder, Qos};
use windows::{
	Win32::{
		Foundation::{E_ACCESSDENIED, E_INVALIDARG, GENERIC_ALL, HMODULE, POINT, RECT},
		Graphics::{
			Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
			Direct3D11::{
				D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
				D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
				D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
			},
			Dxgi::{
				Common::{
					DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
					DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
				},
				CreateDXGIFactory1, DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST,
				DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
				DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED,
				DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
				DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIFactory1, IDXGIOutput,
				IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
			},
		},
		System::{
			StationsAndDesktops::{
				CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, HDESK,
				OpenInputDesktop, SetThreadDesktop,
			},
			Threading::GetCurrentThreadId,
		},
	},
	core::{Error, Interface},
};

use super::{
	output::{self, DpiAware, Output},
	pure::{self, Area, Rotation, ScRgb, ShapeKind},
};
use crate::{
	Display, Failure, FailureKind, Rect,
	proto::Cursor,
	source::{Frame, Sink},
};

/// How long one wait for a new desktop image lasts: what stopping and a new
/// viewer's first frame wait for at most.
const ACQUIRE_TIMEOUT_MS: u32 = 100;
/// The first wait before duplicating again after a failure.
const BACKOFF_START: Duration = Duration::from_millis(50);
/// The longest wait between attempts.
const BACKOFF_MAX: Duration = Duration::from_secs(1);
/// How long the output may be missing (mid mode change) before it counts
/// as gone.
const GONE_GRACE: Duration = Duration::from_secs(3);
/// How long errors that should pass (a mode change, a reset device) may
/// last before sharing fails.
const RETRY_LIMIT: Duration = Duration::from_secs(10);
/// How often the thread checks whether the desktop's outputs changed.
const DISPLAYS_POLL: Duration = Duration::from_millis(500);

/// Every running capture, by output.
static CAPTURES: Mutex<Vec<Arc<Capture>>> = parking_lot::const_mutex(Vec::new());
/// Numbers viewers so they can leave.
static NEXT_VIEWER: AtomicU64 = AtomicU64::new(1);

/// One output's capture thread and who watches it.
struct Capture {
	/// The output's device name.
	id:       String,
	/// Asks the thread to stop.
	stop:     AtomicBool,
	/// The thread ended (stopped, failed): the next session starts anew.
	finished: AtomicBool,
	/// The sessions sharing it.
	viewers:  Mutex<Vec<Viewer>>,
	/// The output's rectangle of the desktop now (input maps onto it).
	area:     Mutex<Area>,
	/// The thread, until joined.
	thread:   Mutex<Option<JoinHandle<()>>>,
}

/// A session sharing a capture.
struct Viewer {
	/// Its number.
	key:   u64,
	/// Where its frames go.
	sink:  Sink,
	/// It has had no frame yet: the next delivery is whole, with the
	/// pointer's state.
	fresh: bool,
}

impl Capture {
	/// Every viewer's sink.
	fn sinks(&self) -> Vec<Sink> {
		self.viewers.lock().iter().map(|v| v.sink.clone()).collect()
	}

	/// Every viewer's sink and whether it is fresh, which it no longer is.
	fn take_viewers(&self) -> Vec<(Sink, bool)> {
		self
			.viewers
			.lock()
			.iter_mut()
			.map(|v| (v.sink.clone(), std::mem::take(&mut v.fresh)))
			.collect()
	}

	/// Whether a viewer waits for its first frame.
	fn has_fresh(&self) -> bool {
		self.viewers.lock().iter().any(|v| v.fresh)
	}

	/// Stops the thread and waits for it (unless this is that thread, which
	/// returns on its own).
	fn join(&self) {
		self.stop.store(true, Ordering::Release);
		let Some(handle) = self.thread.lock().take() else {
			return;
		};
		if handle.thread().id() != thread::current().id() {
			handle.thread().unpark();
			if handle.join().is_err() {
				tracing::warn!("the screen capture thread panicked");
			}
		}
	}
}

/// A session's place at a capture: dropping it leaves, and the last one
/// out stops the thread.
pub struct Subscription {
	/// The capture.
	capture: Arc<Capture>,
	/// This viewer's number.
	key:     u64,
}

impl Subscription {
	/// The shared output's rectangle of the desktop now.
	pub fn area(&self) -> Area {
		*self.capture.area.lock()
	}
}

impl Drop for Subscription {
	fn drop(&mut self) {
		let mut captures = CAPTURES.lock();
		let empty = {
			let mut viewers = self.capture.viewers.lock();
			viewers.retain(|v| v.key != self.key);
			viewers.is_empty()
		};
		if empty {
			captures.retain(|c| !Arc::ptr_eq(c, &self.capture));
			self.capture.join();
		}
	}
}

/// Starts sharing output `id` into `sink`, joining its capture when one
/// runs.
///
/// # Errors
///
/// [`FailureKind::DisplayGone`] when the desktop has no such output;
/// [`FailureKind::Other`] when Direct3D or the thread cannot start, or too
/// many apps duplicate the output. The secure desktop or a lock screen in
/// the way is no error (frames come once it leaves), and what may pass (a
/// mode change, a desktop mode duplication does not support) fails through
/// the sink only when it lasts.
pub fn subscribe(id: &str, sink: Sink) -> Result<Subscription, Failure> {
	let _span = tracing::debug_span!("screen_subscribe").entered();
	let mut captures = CAPTURES.lock();
	let key = NEXT_VIEWER.fetch_add(1, Ordering::Relaxed);
	if let Some(capture) = captures
		.iter()
		.find(|c| c.id == id && !c.finished.load(Ordering::Acquire))
	{
		capture
			.viewers
			.lock()
			.push(Viewer { key, sink, fresh: true });
		return Ok(Subscription { capture: capture.clone(), key });
	}
	// A capture of this output that ended leaves now; its sessions keep their
	// handles until they drop them.
	captures.retain(|c| {
		if c.id == id {
			c.join();
		}
		c.id != id
	});
	let area = {
		let _dpi = DpiAware::enter();
		// SAFETY: plain factory creation.
		let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| {
			Failure::new(
				FailureKind::Other,
				stencil_i18n::tr!("windows.list_failed", error = stencil_i18n::Arg::display(&e)),
			)
		})?;
		output::find(&factory, id)
			.map_err(|e| {
				Failure::new(
					FailureKind::Other,
					stencil_i18n::tr!("windows.list_failed", error = stencil_i18n::Arg::display(&e)),
				)
			})?
			.ok_or_else(gone)?
			.area()
	};
	let capture = Arc::new(Capture {
		id:       id.to_owned(),
		stop:     AtomicBool::new(false),
		finished: AtomicBool::new(false),
		viewers:  Mutex::new(vec![Viewer { key, sink, fresh: true }]),
		area:     Mutex::new(area),
		thread:   Mutex::new(None),
	});
	let (ready, started) = flume::bounded(1);
	let thread = Builder::new("stencil-screen-dxgi", Qos::User)
		.spawn({
			let capture = capture.clone();
			move || {
				Loop::new(capture.clone(), ready).run();
				capture.finished.store(true, Ordering::Release);
			}
		})
		.map_err(|e| {
			Failure::new(
				FailureKind::Other,
				stencil_i18n::tr!("windows.start_failed", error = stencil_i18n::Arg::display(&e)),
			)
		})?;
	*capture.thread.lock() = Some(thread);
	let started = started.recv().unwrap_or_else(|_| {
		Err(Failure::new(FailureKind::Other, stencil_i18n::tr!("windows.stopped_while_starting")))
	});
	if let Err(failure) = started {
		capture.join();
		return Err(failure);
	}
	captures.push(capture.clone());
	Ok(Subscription { capture, key })
}

/// The display went away.
fn gone() -> Failure {
	Failure::new(FailureKind::DisplayGone, stencil_i18n::tr!("capture.disconnected"))
}

/// Why duplicating failed.
enum Setup {
	/// The output is not attached to the desktop.
	Gone,
	/// Something that passes; `forever`: may last as long as it likes (the
	/// secure desktop, a lock screen, a disconnected session).
	Retry {
		/// What happened.
		error:   Error,
		/// It may last.
		forever: bool,
	},
	/// Sharing cannot go on.
	Fatal(Failure),
}

impl From<Error> for Setup {
	fn from(error: Error) -> Self {
		let code = error.code();
		if [
			E_ACCESSDENIED,
			DXGI_ERROR_ACCESS_DENIED,
			DXGI_ERROR_ACCESS_LOST,
			DXGI_ERROR_SESSION_DISCONNECTED,
		]
		.contains(&code)
		{
			Self::Retry { error, forever: true }
		} else if [
			DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
			DXGI_ERROR_DEVICE_REMOVED,
			DXGI_ERROR_DEVICE_RESET,
			DXGI_ERROR_WAIT_TIMEOUT,
			// Also what the previous duplication of the output answers while it
			// is still being released.
			E_INVALIDARG,
			// Also what a desktop switch or mode change answers until it is over
			// (Microsoft's duplication sample retries it).
			DXGI_ERROR_UNSUPPORTED,
		]
		.contains(&code)
		{
			Self::Retry { error, forever: false }
		} else {
			Self::Fatal(failure(&error))
		}
	}
}

/// What a duplication error means for people.
fn failure(error: &Error) -> Failure {
	let code = error.code();
	if code == DXGI_ERROR_UNSUPPORTED {
		Failure::new(
			FailureKind::Unsupported,
			stencil_i18n::tr!("windows.unsupported_mode", error = stencil_i18n::Arg::display(&error)),
		)
	} else if code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE {
		Failure::new(FailureKind::Other, stencil_i18n::tr!("windows.too_many_apps"))
	} else {
		Failure::new(
			FailureKind::Other,
			stencil_i18n::tr!("windows.capture_failed", error = stencil_i18n::Arg::display(error)),
		)
	}
}

/// Why a frame could not be read.
enum Lost {
	/// The device or duplication went bad: duplicate again.
	Device(Error),
	/// Sharing cannot go on.
	Fatal(Failure),
}

impl From<Error> for Lost {
	fn from(error: Error) -> Self {
		Self::Device(error)
	}
}

/// What the latest staging copy took.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
	/// Nothing: the staging texture still holds the image viewers have.
	None,
	/// The whole image.
	Full,
	/// The rectangles in [`Duplication::dirty`].
	Rects,
}

/// The capture thread's state.
struct Loop {
	/// What it captures for.
	capture:    Arc<Capture>,
	/// Answers [`subscribe`] once the first duplication worked or failed.
	ready:      Option<flume::Sender<Result<(), Failure>>>,
	/// The input desktop the thread is attached to.
	desktop:    InputDesktop,
	/// The output's duplication, while it works.
	dup:        Option<Duplication>,
	/// The pointer's shape and position.
	pointer:    Pointer,
	/// The wait before the next attempt.
	backoff:    Duration,
	/// Since when the output has been missing.
	gone_since: Option<Instant>,
	/// Since when passing errors have kept duplication from working.
	retrying:   Option<Instant>,
	/// The factory whose staleness says the outputs changed.
	factory:    Option<IDXGIFactory1>,
	/// The displays as last listed.
	displays:   Vec<Display>,
	/// When the outputs were last checked.
	checked:    Instant,
}

impl Loop {
	/// The state of a new thread for `capture`.
	fn new(capture: Arc<Capture>, ready: flume::Sender<Result<(), Failure>>) -> Self {
		Self {
			capture,
			ready: Some(ready),
			desktop: InputDesktop::new(),
			dup: None,
			pointer: Pointer::default(),
			backoff: BACKOFF_START,
			gone_since: None,
			retrying: None,
			factory: None,
			displays: Vec::new(),
			checked: Instant::now(),
		}
	}

	/// Captures until stopped or failed.
	fn run(mut self) {
		let _dpi = DpiAware::enter();
		self.desktop.attach();
		self.list_displays(false);
		while !self.capture.stop.load(Ordering::Acquire) {
			self.watch_displays();
			if self.dup.is_none() {
				if !self.setup() {
					break;
				}
			} else if let Err(lost) = self.next_frame() {
				match lost {
					Lost::Device(error) => {
						tracing::debug!(error = %error, "desktop duplication lost");
						self.dup = None;
						self.desktop.attach();
						if error.code() != DXGI_ERROR_ACCESS_LOST {
							self.wait();
						}
					},
					Lost::Fatal(failure) => {
						self.fail(failure);
						break;
					},
				}
			}
		}
	}

	/// Duplicates the output; whether to go on.
	fn setup(&mut self) -> bool {
		let _span = tracing::debug_span!("duplicate_output").entered();
		match Duplication::new(&self.capture.id) {
			Ok(dup) => {
				let changed = {
					let mut area = self.capture.area.lock();
					let now = dup.output.area();
					let changed = *area != now;
					*area = now;
					changed
				};
				self.dup = Some(dup);
				self.gone_since = None;
				self.retrying = None;
				if let Some(ready) = self.ready.take() {
					let _ = ready.send(Ok(()));
				} else if changed {
					for sink in self.capture.sinks() {
						sink.displays_changed();
					}
				}
				true
			},
			Err(Setup::Gone) => {
				if let Some(ready) = self.ready.take() {
					let _ = ready.send(Err(gone()));
					return false;
				}
				if self.gone_since.get_or_insert_with(Instant::now).elapsed() >= GONE_GRACE {
					self.fail(gone());
					return false;
				}
				self.wait();
				true
			},
			Err(Setup::Retry { error, forever }) => {
				tracing::debug!(error = %error, "cannot duplicate the display yet");
				if let Some(ready) = self.ready.take() {
					let _ = ready.send(Ok(()));
				}
				let since = *self.retrying.get_or_insert_with(Instant::now);
				if forever {
					self.retrying = None;
				} else if since.elapsed() >= RETRY_LIMIT {
					self.fail(failure(&error));
					return false;
				}
				self.desktop.attach();
				self.wait();
				true
			},
			Err(Setup::Fatal(failure)) => {
				tracing::debug!(error = %failure, "cannot duplicate the display");
				match self.ready.take() {
					Some(ready) => {
						let _ = ready.send(Err(failure));
					},
					None => self.fail(failure),
				}
				false
			},
		}
	}

	/// Waits out the backoff (or until stopped), then lengthens it.
	fn wait(&mut self) {
		thread::park_timeout(self.backoff);
		self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
	}

	/// Waits for the next desktop image or pointer change and hands it on.
	fn next_frame(&mut self) -> Result<(), Lost> {
		let Some(dup) = self.dup.as_mut() else {
			return Ok(());
		};
		let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
		let mut resource: Option<IDXGIResource> = None;
		// SAFETY: both out pointers are valid; every acquired frame is released
		// (`Held`) before the next acquire.
		let acquired = unsafe {
			dup.stream
				.AcquireNextFrame(ACQUIRE_TIMEOUT_MS, &mut info, &mut resource)
		};
		match acquired {
			Ok(()) => {},
			Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
				if dup.have_image && self.capture.has_fresh() {
					let viewers = self.capture.take_viewers();
					dup.deliver(&viewers, Change::None)?;
					self.pointer.replay(&viewers);
				}
				return Ok(());
			},
			Err(e) => return Err(e.into()),
		}
		let _held = Held(dup.stream.clone());
		let _span = tracing::trace_span!("screen_frame").entered();
		self.backoff = BACKOFF_START;
		let new_image = info.LastPresentTime != 0 || !dup.have_image;
		if let Some(resource) = resource
			&& (new_image || self.capture.has_fresh())
		{
			let change = if new_image {
				dup.update(&info, &resource)?
			} else {
				Change::None
			};
			let viewers = self.capture.take_viewers();
			dup.deliver(&viewers, change)?;
			self.pointer.replay(&viewers);
		}
		self
			.pointer
			.update(&dup.stream, &info, &self.capture.sinks());
		Ok(())
	}

	/// Checks now and then whether the desktop's outputs changed.
	fn watch_displays(&mut self) {
		if self.checked.elapsed() < DISPLAYS_POLL {
			return;
		}
		self.checked = Instant::now();
		let current = self.factory.as_ref().is_some_and(|factory| {
			// SAFETY: plain COM call on a live factory.
			unsafe { factory.IsCurrent() }.as_bool()
		});
		if !current {
			self.list_displays(true);
		}
	}

	/// Lists the displays again; `notify`: tells the viewers when they
	/// changed.
	fn list_displays(&mut self, notify: bool) {
		// SAFETY: plain factory creation.
		let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
			return;
		};
		let displays = output::displays(&factory).unwrap_or_default();
		self.factory = Some(factory);
		if notify && displays != self.displays {
			for sink in self.capture.sinks() {
				sink.displays_changed();
			}
		}
		self.displays = displays;
	}

	/// Sharing stopped for good: every viewer hears why.
	fn fail(&self, failure: Failure) {
		tracing::debug!(error = %failure, "screen capture failed");
		for sink in self.capture.sinks() {
			sink.fail(failure.clone());
		}
	}
}

/// Releases the acquired frame when dropped.
struct Held(IDXGIOutputDuplication);

impl Drop for Held {
	fn drop(&mut self) {
		// SAFETY: a frame is held (AcquireNextFrame succeeded) and nothing of
		// it is used past this point.
		let _ = unsafe { self.0.ReleaseFrame() };
	}
}

/// Unmaps a mapped staging texture when dropped.
struct Mapped {
	/// The context that mapped it.
	context: ID3D11DeviceContext,
	/// The texture.
	texture: ID3D11Texture2D,
}

impl Drop for Mapped {
	fn drop(&mut self) {
		// SAFETY: subresource 0 of the texture is mapped, and the slice that
		// borrowed it is gone.
		unsafe { self.context.Unmap(&self.texture, 0) };
	}
}

/// The CPU-readable copy of the desktop image.
#[derive(Clone)]
struct Staging {
	/// The texture.
	texture: ID3D11Texture2D,
	/// Its width in px.
	width:   u32,
	/// Its height in px.
	height:  u32,
	/// Its pixels' format.
	format:  DXGI_FORMAT,
}

/// An scRGB desktop image's way to sRGB.
struct Wide {
	/// The conversion.
	scrgb:  ScRgb,
	/// The whole current image as BGRA, rows `width × 4` bytes apart.
	pixels: Vec<u8>,
}

/// One output's duplication and the textures and buffers it reuses.
struct Duplication {
	/// The duplication.
	stream:     IDXGIOutputDuplication,
	/// The device on the output's adapter.
	device:     ID3D11Device,
	/// Its immediate context.
	context:    ID3D11DeviceContext,
	/// The output.
	output:     Output,
	/// How the desktop image is turned.
	rotation:   Rotation,
	/// The CPU-readable copy of the desktop image.
	staging:    Option<Staging>,
	/// Where the image is scRGB: its conversion.
	wide:       Option<Wide>,
	/// The staging texture holds the whole current image.
	have_image: bool,
	/// A rotated output's image, upright.
	scratch:    Vec<u8>,
	/// What changed, image px.
	dirty:      Vec<Rect>,
	/// What changed, upright.
	upright:    Vec<Rect>,
	/// `GetFrameDirtyRects`'s buffer.
	rects:      Vec<RECT>,
	/// `GetFrameMoveRects`'s buffer.
	moves:      Vec<DXGI_OUTDUPL_MOVE_RECT>,
}

impl Duplication {
	/// Duplicates output `id` on a new device on its adapter.
	fn new(id: &str) -> Result<Self, Setup> {
		// SAFETY: plain factory creation.
		let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
		let found = output::find(&factory, id)?.ok_or(Setup::Gone)?;
		let (mut device, mut context) = (None, None);
		// SAFETY: a live adapter with the driver type it requires (UNKNOWN), no
		// software module, the SDK version of these bindings; the out pointers
		// are valid.
		unsafe {
			D3D11CreateDevice(
				&found.adapter,
				D3D_DRIVER_TYPE_UNKNOWN,
				HMODULE::default(),
				D3D11_CREATE_DEVICE_BGRA_SUPPORT,
				None,
				D3D11_SDK_VERSION,
				Some(&mut device),
				None,
				Some(&mut context),
			)
		}?;
		let (Some(device), Some(context)) = (device, context) else {
			return Err(Setup::Fatal(Failure::new(
				FailureKind::Other,
				stencil_i18n::tr!("windows.no_d3d_device"),
			)));
		};
		let stream = duplicate(&found.dxgi, &device)?;
		// SAFETY: plain COM call on a live duplication.
		let desc = unsafe { stream.GetDesc() };
		Ok(Self {
			stream,
			device,
			context,
			output: found,
			rotation: Rotation::from_dxgi(desc.Rotation.0),
			staging: None,
			wide: None,
			have_image: false,
			scratch: Vec::new(),
			dirty: Vec::new(),
			upright: Vec::new(),
			rects: Vec::new(),
			moves: Vec::new(),
		})
	}

	/// Copies what changed of the acquired desktop image into the staging
	/// texture.
	fn update(
		&mut self,
		info: &DXGI_OUTDUPL_FRAME_INFO,
		resource: &IDXGIResource,
	) -> Result<Change, Lost> {
		let texture: ID3D11Texture2D = resource.cast()?;
		let mut desc = D3D11_TEXTURE2D_DESC::default();
		// SAFETY: `desc` is a valid out pointer.
		unsafe { texture.GetDesc(&mut desc) };
		let format = desc.Format;
		if ![
			DXGI_FORMAT_B8G8R8A8_UNORM,
			DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
			DXGI_FORMAT_R16G16B16A16_FLOAT,
		]
		.contains(&format)
		{
			tracing::warn!(format = format.0, "cannot read the desktop image's format");
			return Err(Lost::Fatal(Failure::new(
				FailureKind::Unsupported,
				stencil_i18n::tr!("windows.bad_format"),
			)));
		}
		let (width, height) = (desc.Width, desc.Height);
		let staging = match &self.staging {
			Some(s) if (s.width, s.height, s.format) == (width, height, format) => s.texture.clone(),
			_ => {
				let staging_desc = D3D11_TEXTURE2D_DESC {
					Width:          width,
					Height:         height,
					MipLevels:      1,
					ArraySize:      1,
					Format:         format,
					SampleDesc:     DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
					Usage:          D3D11_USAGE_STAGING,
					BindFlags:      0,
					CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
					MiscFlags:      0,
				};
				let mut staging = None;
				// SAFETY: a complete staging texture description, no initial data,
				// a valid out pointer.
				unsafe {
					self
						.device
						.CreateTexture2D(&staging_desc, None, Some(&mut staging))
				}?;
				let texture: ID3D11Texture2D =
					staging.ok_or_else(|| Lost::Device(Error::from_hresult(E_INVALIDARG)))?;
				self.staging = Some(Staging { texture: texture.clone(), width, height, format });
				self.have_image = false;
				let bytes = width as usize * height as usize * 4;
				self.scratch = if self.rotation == Rotation::Identity {
					Vec::new()
				} else {
					vec![0; bytes]
				};
				self.wide = (format == DXGI_FORMAT_R16G16B16A16_FLOAT).then(|| Wide {
					scrgb:  ScRgb::new(self.output.sdr_white()),
					pixels: vec![0; bytes],
				});
				texture
			},
		};
		let change = if self.have_image && self.read_dirty(info, width, height) {
			for r in &self.dirty {
				let area = D3D11_BOX {
					left:   r.x,
					top:    r.y,
					front:  0,
					right:  r.x + r.width,
					bottom: r.y + r.height,
					back:   1,
				};
				// SAFETY: both textures are 2D, alike in format, and `area` lies
				// within both (clipped to the image, which is the staging
				// texture's size).
				unsafe {
					self.context.CopySubresourceRegion(
						&staging,
						0,
						r.x,
						r.y,
						0,
						&texture,
						0,
						Some(&area),
					);
				}
			}
			Change::Rects
		} else {
			// SAFETY: same size and format, as `CopyResource` requires.
			unsafe { self.context.CopyResource(&staging, &texture) };
			Change::Full
		};
		self.have_image = true;
		Ok(change)
	}

	/// Reads this frame's move destinations and dirty rectangles into
	/// [`Self::dirty`]; whether they say what changed (else: all of it may
	/// have).
	fn read_dirty(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, width: u32, height: u32) -> bool {
		self.dirty.clear();
		let bytes = info.TotalMetadataBufferSize as usize;
		if bytes == 0 {
			return false;
		}
		self
			.moves
			.resize(bytes / size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1, Default::default());
		let mut used = 0;
		// SAFETY: the buffer holds the byte size passed with it; the call writes
		// at most that and the size it wrote.
		let moved = unsafe {
			self.stream.GetFrameMoveRects(
				(self.moves.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32,
				self.moves.as_mut_ptr(),
				&mut used,
			)
		};
		if moved.is_err() {
			return false;
		}
		let count = (used as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>()).min(self.moves.len());
		for m in &self.moves[..count] {
			let d = m.DestinationRect;
			self
				.dirty
				.extend(pure::clip(d.left, d.top, d.right, d.bottom, width, height));
		}
		self
			.rects
			.resize(bytes / size_of::<RECT>() + 1, RECT::default());
		let mut used = 0;
		// SAFETY: as above.
		let dirtied = unsafe {
			self.stream.GetFrameDirtyRects(
				(self.rects.len() * size_of::<RECT>()) as u32,
				self.rects.as_mut_ptr(),
				&mut used,
			)
		};
		if dirtied.is_err() {
			return false;
		}
		let count = (used as usize / size_of::<RECT>()).min(self.rects.len());
		for r in &self.rects[..count] {
			self
				.dirty
				.extend(pure::clip(r.left, r.top, r.right, r.bottom, width, height));
		}
		!self.dirty.is_empty()
	}

	/// Hands the image to `viewers`: everyone when it changed (`change`),
	/// whole to fresh ones.
	fn deliver(&mut self, viewers: &[(Sink, bool)], change: Change) -> Result<(), Lost> {
		let Some(Staging { texture: staging, width, height, .. }) = self.staging.clone() else {
			return Ok(());
		};
		let send = |pixels: &[u8], width: u32, height: u32, stride: usize, dirty: &[Rect]| {
			for (sink, fresh) in viewers {
				if *fresh || change != Change::None {
					let dirty = if *fresh || change == Change::Full {
						&[][..]
					} else {
						dirty
					};
					sink.frame(&Frame { width, height, stride, pixels, dirty });
				}
			}
		};
		if self.rotation == Rotation::Identity || change != Change::None {
			let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
			// SAFETY: a staging texture with CPU read access, subresource 0, a
			// valid out pointer; `Mapped` unmaps it.
			unsafe {
				self
					.context
					.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
			}?;
			let unmap = Mapped { context: self.context.clone(), texture: staging };
			let stride = mapped.RowPitch as usize;
			// SAFETY: a mapped 2D texture's memory holds `RowPitch` bytes per row
			// for each of its rows, readable until `unmap` drops; the slice
			// dies first.
			let pixels = unsafe {
				std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * height as usize)
			};
			let all = [Rect { x: 0, y: 0, width, height }];
			let rects = match change {
				Change::None => &[],
				Change::Full => &all[..],
				Change::Rects => &self.dirty[..],
			};
			let (pixels, stride) = match &mut self.wide {
				Some(wide) => {
					let to = width as usize * 4;
					for &rect in rects {
						wide
							.scrgb
							.convert(pixels, stride, rect, &mut wide.pixels, to);
					}
					(&wide.pixels[..], to)
				},
				None => (pixels, stride),
			};
			if self.rotation == Rotation::Identity {
				send(pixels, width, height, stride, &self.dirty);
				return Ok(());
			}
			let (upright_width, _) = self.rotation.upright(width, height);
			self.upright.clear();
			for &rect in rects {
				pure::rotate(
					pixels,
					stride,
					width,
					height,
					self.rotation,
					rect,
					&mut self.scratch,
					upright_width as usize * 4,
				);
				self.upright.push(self.rotation.rect(rect, width, height));
			}
			drop(unmap);
		}
		let (upright_width, upright_height) = self.rotation.upright(width, height);
		send(&self.scratch, upright_width, upright_height, upright_width as usize * 4, &self.upright);
		Ok(())
	}
}

/// Requests BGRA8 through `DuplicateOutput1`, falling back to
/// `DuplicateOutput`. Either call can still yield scRGB on an Advanced Color
/// desktop, including the first acquired frame when `LastPresentTime` is zero.
fn duplicate(output: &IDXGIOutput, device: &ID3D11Device) -> Result<IDXGIOutputDuplication, Error> {
	if let Ok(output5) = output.cast::<IDXGIOutput5>() {
		// SAFETY: a live device on the output's adapter and a format list.
		match unsafe { output5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) } {
			Ok(duplication) => return Ok(duplication),
			// Without per-monitor awareness for the whole process (or on drivers
			// that refuse it) DuplicateOutput1 fails where DuplicateOutput works;
			// where both fail, DuplicateOutput's error says why.
			Err(e) => tracing::debug!(error = %e, "DuplicateOutput1 failed, trying DuplicateOutput"),
		}
	}
	let output1: IDXGIOutput1 = output.cast()?;
	// SAFETY: a live device on the output's adapter.
	unsafe { output1.DuplicateOutput(device) }
}

/// The pointer as duplication reports it, for every viewer.
#[derive(Default)]
struct Pointer {
	/// Its shape.
	shape:   Option<Cursor>,
	/// Whether it is on this output and shown.
	visible: bool,
	/// Its shape's top left corner, display px.
	at:      Option<POINT>,
	/// `GetFramePointerShape`'s buffer.
	buffer:  Vec<u8>,
}

impl Pointer {
	/// Takes the frame's pointer news and tells `sinks`.
	fn update(
		&mut self,
		duplication: &IDXGIOutputDuplication,
		info: &DXGI_OUTDUPL_FRAME_INFO,
		sinks: &[Sink],
	) {
		let mut reshaped = false;
		if info.PointerShapeBufferSize > 0 {
			let size = info.PointerShapeBufferSize;
			self.buffer.resize(size as usize, 0);
			let (mut used, mut shape) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
			// SAFETY: the buffer holds the size passed with it; the out pointers
			// are valid.
			let read = unsafe {
				duplication.GetFramePointerShape(
					size,
					self.buffer.as_mut_ptr().cast(),
					&mut used,
					&mut shape,
				)
			};
			match read {
				Ok(()) => {
					if let Some(kind) = ShapeKind::from_dxgi(shape.Type) {
						let used = (used as usize).min(self.buffer.len());
						self.shape = pure::cursor(
							kind,
							shape.Width,
							shape.Height,
							shape.Pitch as usize,
							[shape.HotSpot.x, shape.HotSpot.y],
							&self.buffer[..used],
						);
						reshaped = true;
					}
				},
				Err(e) => tracing::debug!(error = %e, "cannot read the pointer's shape"),
			}
		}
		let mut moved = false;
		let mut shown = false;
		if info.LastMouseUpdateTime != 0 {
			let visible = info.PointerPosition.Visible.as_bool();
			shown = visible != self.visible;
			self.visible = visible;
			if visible {
				self.at = Some(info.PointerPosition.Position);
				moved = true;
			}
		}
		if shown || (reshaped && self.visible) {
			for sink in sinks {
				sink.cursor(self.current());
			}
		}
		if moved && let Some(at) = self.position() {
			for sink in sinks {
				sink.cursor_at(at.x, at.y);
			}
		}
	}

	/// Tells fresh viewers the pointer's state.
	fn replay(&self, viewers: &[(Sink, bool)]) {
		for (sink, _) in viewers.iter().filter(|(_, fresh)| *fresh) {
			sink.cursor(self.current());
			if let Some(at) = self.position() {
				sink.cursor_at(at.x, at.y);
			}
		}
	}

	/// The shape viewers draw: none while hidden.
	fn current(&self) -> Option<Cursor> {
		if self.visible {
			self.shape.clone()
		} else {
			None
		}
	}

	/// Where the pointer points (its shape's corner plus hotspot), while
	/// shown.
	fn position(&self) -> Option<stencil_math::Vec2> {
		let at = self.at.filter(|_| self.visible)?;
		let [hx, hy] = self.shape.as_ref().map_or_default(|s| s.hotspot);
		Some(stencil_math::Vec2::new((at.x + hx as i32) as f32, (at.y + hy as i32) as f32))
	}
}

/// Keeps the capture thread on the desktop that receives input (the
/// secure desktop comes and goes), restoring its own on drop.
struct InputDesktop {
	/// The thread's desktop at the start (not ours to close).
	original: Option<HDESK>,
	/// The input desktop the thread is on, opened by us.
	attached: Option<HDESK>,
}

impl InputDesktop {
	/// The calling thread's desktop, not switched yet.
	fn new() -> Self {
		// SAFETY: plain calls about the calling thread.
		let original = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
		Self { original, attached: None }
	}

	/// Moves the thread to the desktop receiving input now. Fails quietly
	/// (logged): without the right (the Winlogon desktop needs SYSTEM)
	/// duplication keeps answering access denied until it leaves.
	fn attach(&mut self) {
		// SAFETY: plain call; the handle is ours to close.
		let desktop = match unsafe {
			OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0))
		} {
			Ok(desktop) => desktop,
			Err(e) => {
				tracing::debug!(error = %e, "cannot open the input desktop");
				return;
			},
		};
		// SAFETY: the capture thread owns no windows or hooks, as switching
		// requires; a desktop handle no thread uses any more may be closed.
		unsafe {
			match SetThreadDesktop(desktop) {
				Ok(()) => {
					if let Some(previous) = self.attached.replace(desktop) {
						let _ = CloseDesktop(previous);
					}
				},
				Err(e) => {
					tracing::debug!(error = %e, "cannot switch to the input desktop");
					let _ = CloseDesktop(desktop);
				},
			}
		}
	}
}

impl Drop for InputDesktop {
	fn drop(&mut self) {
		let Some(attached) = self.attached.take() else {
			return;
		};
		// SAFETY: back to the thread's own desktop, after which nothing uses the
		// handle we opened.
		unsafe {
			if let Some(original) = self.original {
				let _ = SetThreadDesktop(original);
			}
			let _ = CloseDesktop(attached);
		}
	}
}

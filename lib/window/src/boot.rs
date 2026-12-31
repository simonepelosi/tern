//! The app's main window launch ([`run`]): its GPU device opens on a
//! thread of its own ([`open_gpu`]) while the app boots and the platform
//! launches, and the window it shows the app in opens once both are
//! ready, without blocking a platform callback. On Linux the device must also
//! present to that window: where it cannot, the device of the other graphics
//! API (Vulkan or OpenGL) opens on the worker instead.

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
	panic::{self, AssertUnwindSafe},
	rc::Rc,
	sync::Arc,
	thread,
};

use parking_lot::Mutex;
use serde_json::Value as Json;
use stencil_platform::{App as _, Event, Host, Proxy, WindowOptions};
use stencil_thread::{Builder, Qos};
use stencil_ui::gfx::{Gpu, GpuOptions};

use crate::{App, Doc, DocWindow};

impl<A: App> DocWindow<A> {
	/// The app's main window, opened with `options` ([`App::window`]'s, as
	/// [`run`] adapts them), with its extensions ([`App::extensions`]), its
	/// `state` and the app's control channel
	/// ([`set_channels`](crate::set_channels)).
	pub(crate) fn app(gpu: Rc<Gpu>, app: Box<A>, options: &WindowOptions) -> Self {
		let mut window = Self::with_channel(gpu, app, A::extensions(), options, true);
		window.state = Some(A::state);
		window
	}
}

impl<D: crate::Doc> DocWindow<D> {
	/// The app's state as the `state` command reports it (`null` for a
	/// window other than the app's main one).
	pub(crate) fn app_state(&mut self) -> Json {
		self.state.map_or(Json::Null, |state| state(&mut *self.doc))
	}
}

/// The GPU device opening on a thread of its own ([`open_gpu`]).
pub struct GpuOpening {
	completion: Completion<Gpu, Proxy>,
	/// Whether the device's pipelines are warm.
	warming:    Arc<Warming>,
	/// The app's GPU settings if the first API cannot present to the window.
	#[cfg(target_os = "linux")]
	options:    fn() -> GpuOptions,
	/// No adapter runs the renderer, so the CPU renderer may be tried.
	#[cfg(target_os = "linux")]
	no_adapter: Arc<AtomicBool>,
}

type OpeningResult<T> = thread::Result<Result<T, String>>;

/// One result shared by the detached worker and the window. Registration
/// and publication use the same lock so a result cannot miss its wake.
struct Completion<T, W>(Arc<Mutex<OpeningState<T, W>>>);

enum OpeningState<T, W> {
	Waiting(Option<W>),
	/// `None` if the worker exited without a result: before running the
	/// opening work, or ended in place during it.
	Ready(Option<OpeningResult<T>>),
}

impl<T, W> Completion<T, W> {
	fn pair(wake: fn(&W)) -> (Self, PublishesOpening<T, W>) {
		let state = Arc::new(Mutex::new(OpeningState::Waiting(None)));
		let publisher = PublishesOpening { state: Arc::clone(&state), result: None, wake };
		(Self(state), publisher)
	}

	#[cfg(test)]
	fn spawn(
		wake: fn(&W),
		work: impl FnOnce() -> Result<T, String> + Send + 'static,
	) -> std::io::Result<Self>
	where
		T: Send + 'static,
		W: Send + 'static,
	{
		Self::spawn_then(wake, move || (work(), None::<fn()>), || {})
	}

	/// Runs `work` on a worker thread, publishes its result, then runs the
	/// follow-up it returned on the same thread; `exited` runs once the
	/// thread is gone, however it ended.
	fn spawn_then<F: FnOnce()>(
		wake: fn(&W),
		work: impl FnOnce() -> (Result<T, String>, Option<F>) + Send + 'static,
		exited: impl FnOnce() + Send + 'static,
	) -> std::io::Result<Self>
	where
		T: Send + 'static,
		W: Send + 'static,
	{
		// Capture the publisher before the worker starts, so dropping it
		// also reports an exit before `work` runs.
		let (completion, publisher) = Self::pair(wake);
		let worker = Builder::new("stencil-gpu-open", Qos::Interactive)
			.spawn(move || publisher.run_then(work))?;
		// A graphics driver can end the worker in place (a raw exit, a
		// seccomp kill), so its publisher never drops: once the thread is
		// gone, a result still missing reads as an exit without one instead
		// of leaving the window waiting forever.
		let state = Arc::clone(&completion.0);
		let watched = Builder::new("stencil-gpu-watch", Qos::Utility).spawn(move || {
			stencil_thread::wait_exit(worker);
			publish(&state, None, wake);
			exited();
		});
		if let Err(err) = watched {
			tracing::warn!(error = %err, "cannot watch the gpu worker's exit");
		}
		Ok(completion)
	}

	/// Registers `wake` for a pending result; `false` if it is already in.
	fn wake_when_ready(&self, wake: W) -> bool {
		let mut state = self.0.lock();
		let OpeningState::Waiting(waker) = &mut *state else {
			return false;
		};
		*waker = Some(wake);
		true
	}

	fn ready(&self) -> bool {
		matches!(*self.0.lock(), OpeningState::Ready(_))
	}

	fn take(self) -> Result<T, String> {
		let result = match &mut *self.0.lock() {
			OpeningState::Ready(result) => result.take(),
			OpeningState::Waiting(_) => unreachable!("GPU result taken before publication"),
		};
		match result {
			Some(Ok(result)) => result,
			Some(Err(payload)) => panic::resume_unwind(payload),
			None => Err("GPU opening worker exited without a result".into()),
		}
	}

	fn cancel_wake(&self) {
		let waker = match &mut *self.0.lock() {
			OpeningState::Waiting(waker) => waker.take(),
			OpeningState::Ready(_) => None,
		};
		drop(waker);
	}
}

/// Publishes the result before waking the window, whether the worker
/// returns, panics during opening, or drops the work before running it.
struct PublishesOpening<T, W> {
	state:  Arc<Mutex<OpeningState<T, W>>>,
	result: Option<OpeningResult<T>>,
	wake:   fn(&W),
}

impl<T, W> PublishesOpening<T, W> {
	#[cfg(test)]
	fn run(mut self, work: impl FnOnce() -> Result<T, String>) {
		self.result = Some(panic::catch_unwind(AssertUnwindSafe(work)));
	}

	/// Publishes what `work` returns, then runs its follow-up.
	fn run_then<F: FnOnce()>(mut self, work: impl FnOnce() -> (Result<T, String>, Option<F>)) {
		let then = match panic::catch_unwind(AssertUnwindSafe(work)) {
			Ok((result, then)) => {
				self.result = Some(Ok(result));
				then
			},
			Err(payload) => {
				self.result = Some(Err(payload));
				None
			},
		};
		drop(self);
		if let Some(then) = then {
			then();
		}
	}
}

impl<T, W> Drop for PublishesOpening<T, W> {
	fn drop(&mut self) {
		publish(&self.state, self.result.take(), self.wake);
	}
}

/// Publishes `result` unless one is in already, then wakes a waiting window
/// outside the lock.
fn publish<T, W>(
	state: &Mutex<OpeningState<T, W>>,
	result: Option<OpeningResult<T>>,
	wake: fn(&W),
) {
	let mut state = state.lock();
	let OpeningState::Waiting(waker) = &mut *state else {
		return;
	};
	let waker = waker.take();
	*state = OpeningState::Ready(result);
	drop(state);
	if let Some(waker) = waker {
		wake(&waker);
	}
}

/// Starts opening the GPU device `app` asks for ([`App::gpu_options`],
/// called on that thread, under the GPU environment variables:
/// [`crate::gpu_options`]) on a thread of its own, so it overlaps the app's
/// boot and the platform's launch instead of preceding them. The first frame
/// waits for it, so the thread runs in [`Qos::Interactive`]. On Linux the
/// shaders it compiles are kept in the cache folder of the app `name`s
/// (its display name) unless the app keeps them elsewhere, and the heap
/// returns what the driver's compiles free
/// ([`stencil_os::memory::keep_heap_trimmed`]).
///
/// # Errors
/// The thread could not be spawned.
pub fn open_gpu(name: &'static str, app: fn() -> GpuOptions) -> std::io::Result<GpuOpening> {
	#[cfg(not(target_os = "linux"))]
	let _ = name;
	stencil_os::memory::keep_heap_trimmed();
	open_selected_gpu(app, move |options| {
		#[cfg(target_os = "linux")]
		{
			keep_shaders(name);
			crate::gpu_recovery::prepare(name, options)
		}
		#[cfg(not(target_os = "linux"))]
		options
	})
}

fn open_selected_gpu(
	app: fn() -> GpuOptions,
	select: impl FnOnce(GpuOptions) -> GpuOptions + Send + 'static,
) -> std::io::Result<GpuOpening> {
	let warming = Arc::new(Warming::default());
	#[cfg(target_os = "linux")]
	let no_adapter = Arc::new(AtomicBool::new(false));
	#[cfg(target_os = "linux")]
	let missing = Arc::clone(&no_adapter);
	let (finished, gone) = (Arc::clone(&warming), Arc::clone(&warming));
	let completion = Completion::spawn_then(
		Proxy::wake,
		move || {
			let span = tracing::debug_span!("gpu_open").entered();
			let options = crate::gpu_options(app())
				.map(select)
				.map_err(|err| err.to_string());
			#[cfg(target_os = "linux")]
			let _ = finished.display.set(());
			let gpu = options.and_then(|options| match open(options) {
				Ok(gpu) => Ok(gpu),
				Err(err) => {
					#[cfg(target_os = "linux")]
					if matches!(err, stencil_ui::gfx::Error::Adapter(_)) {
						missing.store(true, Ordering::Release);
					}
					Err(err.to_string())
				},
			});
			crate::perf::launch_mark("gpu");
			drop(span);
			// The renderer's pipelines compile here, beside the boot, instead
			// of on the main thread as the window attaches. On Linux the
			// window takes the device first: creating its surface and
			// swapchain overlaps the compiles, and the window waits for them
			// ([`Warming`]) before its renderer takes them.
			let Some(warmed) = gpu.as_ref().ok().cloned() else {
				finished.finish(Ok(()));
				return (gpu, None);
			};
			#[cfg(target_os = "linux")]
			warmed.defer_drawables();
			#[cfg(not(target_os = "linux"))]
			if !finished.warm(&warmed) {
				return (gpu, None);
			}
			let then = move || {
				#[cfg(target_os = "linux")]
				{
					// Finished even as it unwinds: either way the pipelines'
					// lock is free.
					let finished = Finished(finished);
					if !finished.0.warm(&warmed) {
						return;
					}
				}
				warmed.warm_background();
				warmed.device.keep_pipelines();
			};
			(gpu, Some(then))
		},
		move || gone.finish(Err("the GPU worker ended while it built the pipelines".into())),
	)?;
	Ok(GpuOpening {
		completion,
		warming,
		#[cfg(target_os = "linux")]
		options: app,
		#[cfg(target_os = "linux")]
		no_adapter,
	})
}

/// Whether the device's pipelines are warm ([`Gpu::warm`] on the worker
/// that opened it), which the window waits for (its event loop running)
/// before its renderer takes them: a worker a driver ended in place (no
/// unwinding) during the warm left them locked for good, and the window
/// must not wait on that lock. Nor does it open on a device whose driver
/// refused the pipelines every window draws with.
#[derive(Default)]
struct Warming {
	/// The worker chose a display (or exited before it could). Both the
	/// device and the event loop must attach to that same server.
	#[cfg(target_os = "linux")]
	display: std::sync::OnceLock<()>,
	state:   Mutex<WarmingState>,
}

/// A [`Warming`]'s answer, and the wake a window waiting for it left.
#[derive(Default)]
struct WarmingState {
	/// How the warm ended, once known: the error is why no window can draw.
	warm: Option<Result<(), String>>,
	/// Called once it is known.
	wake: Option<Box<dyn FnOnce() + Send>>,
}

impl Warming {
	/// Builds the renderer's pipelines on `gpu` ([`Gpu::warm`]) and finishes
	/// with the outcome; whether windows can draw with them.
	fn warm(&self, gpu: &Gpu) -> bool {
		let warm = gpu.warm().map_err(|err| format!("{}: {err}", gpu.info));
		crate::perf::launch_mark("gpu_warm");
		let usable = warm.is_ok();
		self.finish(warm);
		usable
	}

	/// The warm finished, or no window can draw: the driver refused the
	/// pipelines, or the worker is gone without finishing them. The first
	/// answer stands. Wakes a waiting window outside the lock.
	fn finish(&self, warm: Result<(), String>) {
		#[cfg(target_os = "linux")]
		if warm.is_err() {
			// Even a raw worker exit (no unwinding) releases the host.
			let _ = self.display.set(());
		}
		let wake = {
			let mut state = self.state.lock();
			if state.warm.is_some() {
				return;
			}
			state.warm = Some(warm);
			state.wake.take()
		};
		if let Some(wake) = wake {
			wake();
		}
	}

	/// How the warm ended, once known; else `None`, and `wake` runs once it
	/// is (replacing an earlier wake).
	fn answer_or_wake(&self, wake: impl FnOnce() + Send + 'static) -> Option<Result<(), String>> {
		let mut state = self.state.lock();
		if state.warm.is_none() {
			state.wake = Some(Box::new(wake));
		}
		state.warm.clone()
	}

	/// Drops a wake [`Self::answer_or_wake`] left.
	fn cancel_wake(&self) {
		let wake = self.state.lock().wake.take();
		drop(wake);
	}
}

/// Finishes a [`Warming`] as it drops, unless it has an answer.
#[cfg(target_os = "linux")]
struct Finished(Arc<Warming>);

#[cfg(target_os = "linux")]
impl Drop for Finished {
	fn drop(&mut self) {
		self.0.finish(Ok(()));
	}
}

/// Keeps the shaders the device compiles in `app`'s cache folder (`app` is
/// its display name: `~/.cache/<app>/shaders`) unless the app named a folder
/// of its own as it chose its device ([`App::gpu_options`]), so later
/// launches find them compiled.
#[cfg(target_os = "linux")]
fn keep_shaders(app: &str) {
	if let Some(dir) = stencil_os::user::Env::current().cache_dir(app) {
		stencil_ui::gfx::set_shader_cache(dir.join("shaders"));
	}
}

/// Opens the device `options` pick, on the display server connection the
/// windows present to (GL binds its EGL display to it; Vulkan alone would
/// not need it).
#[cfg(target_os = "linux")]
fn open(options: GpuOptions) -> Result<Gpu, stencil_ui::gfx::Error> {
	match stencil_platform::gpu_display() {
		// SAFETY: the platform's connection lives for the process.
		Ok(stencil_platform::GpuDisplay::Wayland(display)) => unsafe {
			Gpu::new_on_wayland(display, options, crate::gpu_recovery::opening)
		},
		// SAFETY: as above.
		Ok(stencil_platform::GpuDisplay::Xcb { connection, screen }) => unsafe {
			Gpu::new_on_xcb(connection, screen, options, crate::gpu_recovery::opening)
		},
		Err(_) => Gpu::with_options(options),
	}
}

/// Opens the device `options` pick.
#[cfg(not(target_os = "linux"))]
fn open(options: GpuOptions) -> Result<Gpu, stencil_ui::gfx::Error> {
	Gpu::with_options(options)
}

/// Starts the app's main window, delivering the launch's open requests
/// `opens` once it attached; never returns. The window waits for `gpu` only
/// when it attaches, so the platform launches while the device opens.
pub fn run<A: App>(app: Box<A>, gpu: GpuOpening, opens: Vec<Event>) -> ! {
	run_window(A::NAME, Some(A::DISPLAY_NAME), A::window(), gpu, move |gpu, options| {
		DocWindow::app(gpu, app, options).opening(opens)
	})
}

/// Runs a standalone desktop process with an extension's document as its
/// root window, using the same GPU opening and platform callbacks as an app.
///
/// # Errors
/// The GPU-opening thread could not start.
#[cfg(desktop)]
pub fn run_child<D: Doc>(
	name: &'static str,
	doc: D,
	extensions: crate::Extensions<D>,
	options: WindowOptions,
	gpu: fn() -> GpuOptions,
) -> std::io::Result<std::convert::Infallible> {
	let gpu = open_gpu(name, gpu)?;
	run_window(name, None, options, gpu, move |gpu, options| {
		DocWindow::new(gpu, Box::new(doc), extensions, options).named(name)
	})
}

fn run_window<D: Doc, F: FnOnce(Rc<Gpu>, &WindowOptions) -> DocWindow<D> + 'static>(
	name: &'static str,
	display: Option<&'static str>,
	options: WindowOptions,
	gpu: GpuOpening,
	build: F,
) -> ! {
	crate::i18n::init_system_locale();
	let options = crate::window::shown(&options);
	// A pending Launch can queue platform events but cannot answer AppKit's
	// synchronous key equivalent and text input queries. Don't make its view
	// key until the real client is attached.
	//
	// Windows: a window waiting for its device has no frame to show, and
	// Direct3D 11 compiles every shader before the device is ready: for
	// seconds after an update the window would be an empty, see-through
	// frame. It shows once it has drawn its first frame.
	#[cfg(any(target_os = "macos", windows))]
	let show_when_ready = options.visible && !gpu.completion.ready();
	#[cfg(any(target_os = "macos", windows))]
	let platform = WindowOptions { visible: options.visible && !show_when_ready, ..options.clone() };
	#[cfg(not(any(target_os = "macos", windows)))]
	let platform = options.clone();
	// The app may boot before the GPU worker has read the crash record.
	// Wait for its display choice only, not device opening or shader warmup.
	#[cfg(target_os = "linux")]
	gpu.warming.display.wait();
	// The driver's exit handlers must not run while a background thread still
	// uses, or destroys, the closed windows' device.
	#[cfg(target_os = "linux")]
	stencil_platform::before_exit(stencil_ui::gfx::finish_device_uses);
	stencil_platform::run(platform, Launch {
		name,
		display,
		pending: Some((build, gpu, options)),
		#[cfg(any(target_os = "macos", windows))]
		show_when_ready,
		#[cfg(target_os = "linux")]
		first_device: None,
		warming: None,
		waited: Vec::new(),
		window: None,
	})
}

/// A window whose device opened (and, on Linux, presents to it) waiting for
/// the device's pipelines to warm before its renderer takes them.
struct Warm<F> {
	build:   F,
	gpu:     Gpu,
	/// The surface the launch checked (Linux).
	#[cfg(target_os = "linux")]
	surface: Option<stencil_ui::gfx::Surface>,
	options: WindowOptions,
	warming: Arc<Warming>,
}

/// Takes the published device result without waiting for the worker to
/// exit, with whether its pipelines are warm and, on Linux, whether no
/// adapter runs the renderer.
fn opened(opening: GpuOpening) -> (Result<Gpu, String>, Arc<Warming>, bool) {
	let receiving = tracing::debug_span!("gpu_receive").entered();
	let gpu = opening.completion.take();
	drop(receiving);
	crate::perf::launch_mark("gpu_joined");
	#[cfg(target_os = "linux")]
	let no_adapter = opening.no_adapter.load(Ordering::Acquire);
	#[cfg(not(target_os = "linux"))]
	let no_adapter = false;
	(gpu, opening.warming, no_adapter)
}

/// The main window before and after it opens: until then the booted app,
/// its GPU device (opening on its worker thread), the window's options and
/// the launch's open requests; from then on
/// the [`DocWindow`] every callback goes to (the platform drops events and
/// resizes before attaching, and a window waiting for its device keeps the
/// events until the device is ready).
struct Launch<D: Doc, F> {
	/// The process's window role and its label for launch failures.
	name:            &'static str,
	display:         Option<&'static str>,
	/// What the window is built from once it opens.
	pending:         Option<(F, GpuOpening, WindowOptions)>,
	/// The window's first showing is held back while the device opens,
	/// until its first frame.
	#[cfg(any(target_os = "macos", windows))]
	show_when_ready: bool,
	/// A device that opened but could not present; retained until its
	/// alternative opens, so failure takes the original window refusal path.
	#[cfg(target_os = "linux")]
	first_device:    Option<(Gpu, Arc<Warming>)>,
	/// The window waiting for its device's pipelines, its event loop running.
	warming:         Option<Warm<F>>,
	/// Events that came while the attached window waited for its device,
	/// delivered once it opens.
	waited:          Vec<Event>,
	/// The window, once open.
	window:          Option<DocWindow<D>>,
}

impl<D: Doc, F> Drop for Launch<D, F> {
	fn drop(&mut self) {
		if let Some((_, gpu, _)) = &self.pending {
			gpu.completion.cancel_wake();
		}
		if let Some(warm) = &self.warming {
			warm.warming.cancel_wake();
		}
	}
}

impl<D: Doc, F: FnOnce(Rc<Gpu>, &WindowOptions) -> DocWindow<D>> Launch<D, F> {
	/// Opens the window on `host` with the device, waiting for it if need be.
	fn open(&mut self, host: &mut Host) {
		let Some((build, gpu, options)) = self.pending.take() else {
			return;
		};
		#[cfg(target_os = "linux")]
		let gpu_options = gpu.options;
		let (gpu, warming, no_adapter) = opened(gpu);
		#[cfg(target_os = "linux")]
		let ((gpu, warming), surface) = match (self.first_device.take(), gpu) {
			(Some(first), Ok(other)) => {
				match crate::window::checked_surface(&other, host, options.translucent()) {
					Ok(surface) => ((other, warming), Some(surface)),
					Err(err) => {
						tracing::error!(error = %err, "the other graphics api cannot present either");
						(first, None)
					},
				}
			},
			(Some(first), Err(err)) => {
				tracing::error!(error = %err, "no other graphics api opens a device");
				(first, None)
			},
			(None, result) => {
				let first = self.device_or_exit(result, no_adapter);
				match crate::window::checked_surface(&first, host, options.translucent()) {
					Ok(surface) => ((first, warming), Some(surface)),
					Err(err) => {
						tracing::warn!(error = %err, "trying another graphics api");
						let without = Some(first.api());
						match open_selected_gpu(gpu_options, move |options| GpuOptions {
							without,
							..options
						}) {
							Ok(other) => {
								let waits = other.completion.wake_when_ready(host.proxy());
								self.first_device = Some((first, warming));
								self.pending = Some((build, other, options));
								if !waits {
									host.proxy().wake();
								}
								return;
							},
							Err(err) => {
								tracing::error!(error = %err, "could not start the fallback gpu worker");
								((first, warming), None)
							},
						}
					},
				}
			},
		};
		#[cfg(target_os = "linux")]
		if surface.is_none() {
			// Neither API could present. Setup tries the first device again.
			crate::gpu_recovery::opening(gpu.device.info());
		}
		#[cfg(not(target_os = "linux"))]
		let gpu = self.device_or_exit(gpu, no_adapter);
		self.open_when_warm(host, Warm {
			build,
			gpu,
			#[cfg(target_os = "linux")]
			surface,
			options,
			warming,
		});
	}

	/// Builds the window once the device's pipelines are warm, which its
	/// renderer's setup takes; until then it leaves `warm` and a wake for
	/// when they are, so the event loop runs meanwhile. Ends the process
	/// where no window can draw with them.
	fn open_when_warm(&mut self, host: &mut Host, warm: Warm<F>) {
		let proxy = host.proxy();
		match warm.warming.answer_or_wake(move || proxy.wake()) {
			None => {
				tracing::debug!(app = self.name, "window waiting for the gpu pipelines");
				self.warming = Some(warm);
				return;
			},
			Some(Err(err)) => {
				#[cfg(target_os = "linux")]
				crate::gpu_recovery::failed();
				self.exit_without_gpu(err);
			},
			Some(Ok(())) => {},
		}
		let Warm { build, gpu, options, .. } = warm;
		tracing::info!(app = self.name, "window opening");
		let _span = tracing::debug_span!("window_attach").entered();
		let window = build(Rc::new(gpu), &options);
		#[cfg(target_os = "linux")]
		let window = match warm.surface {
			Some(surface) => window.presenting(surface),
			None => window,
		};
		self.window.insert(window).attached(host);
	}

	/// The window opened: draws its first frame and shows it with that, or
	/// asks for the frame where the window shows already.
	#[cfg_attr(
		not(target_os = "macos"),
		expect(
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "only macOS draws the frame ahead of showing the window"
		)
	)]
	fn first_frame(&mut self, host: &mut Host) {
		#[cfg(target_os = "macos")]
		if let Some(window) = &mut self.window
			&& std::mem::take(&mut self.show_when_ready)
		{
			host.frame_before_showing(|host, time| window.frame(host, time));
			host.window().show(true);
			return;
		}
		host.request_frame();
	}

	/// Tells the open window the view's size, which the platform reported
	/// while there was no window.
	fn sized(&mut self, host: &mut Host) {
		let size = host.size();
		if let Some(window) = &mut self.window
			&& !size.is_empty()
		{
			window.resized(host, size, host.scale());
		}
	}

	#[cfg(target_os = "linux")]
	fn device_or_exit(&self, result: Result<Gpu, String>, no_adapter: bool) -> Gpu {
		match result {
			Ok(gpu) => gpu,
			Err(err) => {
				if should_retry_cpu(no_adapter, !matches!(crate::gpu_preference(), Ok(None)))
					&& retry_with_cpu()
				{
					unreachable!("exec replaces the process");
				}
				self.exit_without_gpu(err)
			},
		}
	}

	#[cfg(not(target_os = "linux"))]
	fn device_or_exit(&self, result: Result<Gpu, String>, _no_adapter: bool) -> Gpu {
		result.unwrap_or_else(|err| self.exit_without_gpu(err))
	}

	/// Tells the person no GPU draws (`err` says why) and ends the process.
	fn exit_without_gpu(&self, err: String) -> ! {
		tracing::error!(app = self.name, error = %err, "no GPU");
		let message = stencil_i18n::tr!("gpu.unavailable", error = err,);
		if let Some(display) = self.display {
			stencil_os::console::alert(display, &message);
		} else {
			stencil_trace::errln!("{}: {message}", self.name);
		}
		std::process::exit(1);
	}
}

/// Whether a launch that found no adapter running the renderer should retry
/// with the CPU renderer: only when no `STENCIL_GPU` choice was given.
#[cfg_attr(
	not(target_os = "linux"),
	allow(dead_code, reason = "the CPU fallback exists on Linux only")
)]
const fn should_retry_cpu(no_adapter: bool, gpu_env_set: bool) -> bool {
	no_adapter && !gpu_env_set
}

/// Set on the process an automatic CPU fallback starts, which tells it from a
/// `STENCIL_GPU` the user gave.
#[cfg(target_os = "linux")]
pub const GPU_RETRY_ENV: &str = "STENCIL_GPU_RETRY";

/// Replaces this process with one started for the CPU renderer, so Mesa's
/// software rasterizer is prepared before any graphics library loads. Returns
/// only when the process could not be replaced.
#[cfg(target_os = "linux")]
fn retry_with_cpu() -> bool {
	use std::os::unix::process::CommandExt as _;

	let Ok(exe) = std::env::current_exe() else {
		return false;
	};
	tracing::warn!(
		"no GPU adapter runs the renderer; retrying with the CPU renderer (STENCIL_GPU=cpu)"
	);
	stencil_trace::flush();
	let mut command = std::process::Command::new(exe);
	command
		.args(std::env::args_os().skip(1))
		.env("STENCIL_GPU", "cpu")
		.env(GPU_RETRY_ENV, "1");
	// SAFETY: `restore` is async-signal-safe. The new image finds the user's
	// open-file limit, not the one this process raised to.
	unsafe { command.pre_exec(stencil_os::open_files::restore) };
	let error = command.exec();
	tracing::warn!(%error, "cannot restart with the CPU renderer");
	false
}

impl<D: Doc, F: FnOnce(Rc<Gpu>, &WindowOptions) -> DocWindow<D> + 'static> stencil_platform::App
	for Launch<D, F>
{
	fn attached(&mut self, host: &mut Host) {
		if self
			.pending
			.as_ref()
			.is_some_and(|(_, gpu, ..)| gpu.completion.wake_when_ready(host.proxy()))
		{
			tracing::info!(app = self.name, "window waiting for the gpu device");
			return;
		}
		self.open(host);
		// The device was ready only after the window was made hidden.
		#[cfg(target_os = "macos")]
		if self.show_when_ready && self.window.is_some() {
			self.sized(host);
			self.first_frame(host);
		}
	}

	fn resized(&mut self, host: &mut Host, size: stencil_platform::Size, scale: f64) {
		if let Some(window) = &mut self.window {
			window.resized(host, size, scale);
		}
	}

	fn frame(&mut self, host: &mut Host, time: stencil_platform::FrameTime) {
		// The initial configure can run a frame before there's a device.
		// Wayland cannot pace the first real frame against a missing buffer.
		#[cfg(target_os = "linux")]
		if self.window.is_none() {
			host.frame_held();
		}
		if let Some(window) = &mut self.window {
			window.frame(host, time);
			#[cfg(windows)]
			if std::mem::take(&mut self.show_when_ready) {
				host.window().show(true);
			}
		}
	}

	fn event(&mut self, host: &mut Host, event: Event) -> bool {
		if let Some(window) = &mut self.window {
			return window.event(host, event);
		}
		// Nothing was done in a window still starting: quitting is for the
		// open ones to answer, and waits for no GPU.
		if matches!(event, Event::QuitRequested) {
			return false;
		}
		self.waited.push(event);
		true
	}

	fn wake(&mut self, host: &mut Host) {
		if let Some(window) = &mut self.window {
			window.wake(host);
			return;
		}
		if let Some(warm) = self.warming.take() {
			self.open_when_warm(host, warm);
		} else if self
			.pending
			.as_ref()
			.is_some_and(|(_, gpu, ..)| gpu.completion.ready())
		{
			self.open(host);
		} else {
			return;
		}
		self.sized(host);
		let Some(window) = self.window.as_mut() else {
			return;
		};
		for event in std::mem::take(&mut self.waited) {
			let close = matches!(event, Event::CloseRequested);
			if !window.event(host, event) && close {
				host.close();
				return;
			}
		}
		self.first_frame(host);
	}

	#[cfg(target_os = "android")]
	fn surface_destroyed(&mut self, host: &mut Host) {
		if let Some(window) = &mut self.window {
			window.surface_destroyed(host);
		}
	}

	#[cfg(target_os = "android")]
	fn surface_created(&mut self, host: &mut Host) {
		if let Some(window) = &mut self.window {
			window.surface_created(host);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	const WAIT: Duration = Duration::from_secs(5);

	fn signal(wake: &flume::Sender<()>) {
		let _ = wake.send(());
	}

	#[test]
	fn gpu_opening_delivers_result_before_worker_exit() {
		struct HeldWake {
			woken:   flume::Sender<()>,
			release: flume::Receiver<()>,
		}

		impl HeldWake {
			fn wake(&self) {
				if self.woken.send(()).is_ok() {
					let _ = self.release.recv_timeout(WAIT);
				}
			}
		}

		let (start, started) = flume::bounded::<()>(1);
		let (wake, woken) = flume::bounded(1);
		let (release, released) = flume::bounded(1);
		let completion = Completion::spawn(HeldWake::wake, move || {
			started.recv().unwrap();
			Ok(42)
		})
		.unwrap();
		assert!(!completion.ready());
		assert!(completion.wake_when_ready(HeldWake { woken: wake, release: released }));
		start.send(()).unwrap();

		woken.recv_timeout(WAIT).unwrap();
		assert!(completion.ready());
		assert_eq!(completion.take(), Ok(42));
		// A join would wait until the worker timed out and dropped `released`.
		release.send(()).unwrap();
	}

	#[test]
	fn gpu_opening_error_published_before_attach_needs_no_wake() {
		let (completion, publisher) = Completion::<(), _>::pair(signal);
		publisher.run(|| Err("adapter unavailable".into()));

		let (wake, woken) = flume::bounded(1);
		assert!(completion.ready());
		assert!(!completion.wake_when_ready(wake));
		assert_eq!(woken.try_recv(), Err(flume::TryRecvError::Disconnected));
		assert_eq!(completion.take(), Err("adapter unavailable".into()));
	}

	#[test]
	fn gpu_opening_panic_wakes_and_retains_its_payload() {
		let (start, started) = flume::bounded::<()>(1);
		let (wake, woken) = flume::bounded(1);
		let completion = Completion::<(), _>::spawn(signal, move || {
			started.recv().unwrap();
			panic::panic_any(17_u32);
		})
		.unwrap();
		assert!(completion.wake_when_ready(wake));
		start.send(()).unwrap();

		woken.recv_timeout(WAIT).unwrap();
		let payload = panic::catch_unwind(AssertUnwindSafe(|| completion.take())).unwrap_err();
		assert_eq!(payload.downcast_ref::<u32>(), Some(&17));
	}

	#[test]
	fn gpu_opening_early_worker_exit_wakes_with_an_error() {
		let (completion, publisher) = Completion::<(), _>::pair(signal);
		let (wake, woken) = flume::bounded(1);
		assert!(completion.wake_when_ready(wake));

		drop(publisher);
		woken.recv_timeout(WAIT).unwrap();
		assert_eq!(completion.take(), Err("GPU opening worker exited without a result".into()));
	}

	/// A graphics driver may end the worker in place, so its publisher never
	/// drops.
	#[cfg(any(target_os = "linux", target_os = "macos"))]
	#[test]
	fn gpu_opening_worker_ended_in_place_wakes_with_an_error() {
		let (start, started) = flume::bounded::<()>(1);
		let (wake, woken) = flume::bounded(1);
		let completion = Completion::<(), _>::spawn(signal, move || {
			started.recv().unwrap();
			end_thread_in_place()
		})
		.unwrap();
		assert!(completion.wake_when_ready(wake));
		start.send(()).unwrap();

		woken.recv_timeout(WAIT).unwrap();
		assert_eq!(completion.take(), Err("GPU opening worker exited without a result".into()));
	}

	/// A worker that published its device and then ended in place while it
	/// warmed the pipelines (holding their lock) answers that the warm never
	/// finished, instead of leaving the window to wait on that lock forever.
	#[cfg(target_os = "linux")]
	#[test]
	fn a_worker_ended_in_place_while_warming_answers_unwarmed() {
		let warming = Arc::new(Warming::default());
		let (finished, gone) = (Arc::clone(&warming), Arc::clone(&warming));
		let completion = Completion::<(), _>::spawn_then(
			signal,
			move || {
				let then = move || {
					let _finished = Finished(finished);
					end_thread_in_place()
				};
				(Ok(()), Some(then))
			},
			move || gone.finish(Err("gone".into())),
		)
		.unwrap();
		let (wake, woken) = flume::bounded(1);
		let answer = warming.answer_or_wake(move || wake.send(()).unwrap());
		if answer.is_none() {
			woken.recv_timeout(WAIT).unwrap();
		}
		assert_eq!(warming.answer_or_wake(|| {}), Some(Err("gone".into())));
		assert!(warming.display.get().is_some(), "the event loop is not waiting for a dead worker");
		assert_eq!(completion.take(), Ok(()));
	}

	/// A driver that refused the pipelines wakes the waiting window with why,
	/// and the worker's end does not turn that into a warm.
	#[cfg(target_os = "linux")]
	#[test]
	fn a_refused_warm_wakes_the_window_with_the_drivers_error() {
		let warming = Arc::new(Warming::default());
		let (wake, woken) = flume::bounded(1);
		assert_eq!(warming.answer_or_wake(move || wake.send(()).unwrap()), None);
		let finished = Finished(Arc::clone(&warming));
		finished.0.finish(Err("compiler error".into()));
		woken.try_recv().unwrap();
		drop(finished);
		warming.finish(Err("gone".into()));
		assert_eq!(warming.answer_or_wake(|| {}), Some(Err("compiler error".into())));
	}

	/// A warm that unwinds answers warm.
	#[cfg(target_os = "linux")]
	#[test]
	fn an_unwound_warm_answers_warm() {
		let warming = Arc::new(Warming::default());
		let finished = Arc::clone(&warming);
		let unwound = Builder::new("warm", Qos::Utility)
			.spawn(move || {
				let _finished = Finished(finished);
				panic!("the driver refused a pipeline");
			})
			.unwrap()
			.join();
		assert!(unwound.is_err());
		assert_eq!(warming.answer_or_wake(|| {}), Some(Ok(())));
		// Later answers do not change it.
		warming.finish(Err("gone".into()));
		assert_eq!(warming.answer_or_wake(|| {}), Some(Ok(())));
	}

	/// Ends the calling thread without unwinding it: its frames' values leak.
	#[cfg(target_os = "linux")]
	fn end_thread_in_place() -> ! {
		// SAFETY: the raw exit ends only this thread and skips glibc's
		// unwinding and cleanup; nothing touches its frames again.
		unsafe { libc::syscall(libc::SYS_exit, 0) };
		unreachable!("SYS_exit returned")
	}

	/// Ends the calling thread without unwinding it: its frames' values leak.
	#[cfg(target_os = "macos")]
	fn end_thread_in_place() -> ! {
		// SAFETY: Darwin's `pthread_exit` ends only this thread without
		// unwinding it; nothing touches its frames again.
		unsafe { libc::pthread_exit(std::ptr::null_mut()) }
	}

	#[test]
	fn cpu_fallback_runs_only_when_no_adapter_was_found_and_no_gpu_was_asked_for() {
		assert!(should_retry_cpu(true, false));
		assert!(!should_retry_cpu(true, true));
		assert!(!should_retry_cpu(false, false));
		assert!(!should_retry_cpu(false, true));
	}

	#[test]
	fn gpu_opening_shutdown_disarms_the_window_wake() {
		let (completion, publisher) = Completion::pair(signal);
		let (wake, woken) = flume::bounded(1);
		assert!(completion.wake_when_ready(wake));

		completion.cancel_wake();
		drop(completion);
		publisher.run(|| Ok(()));
		assert_eq!(woken.try_recv(), Err(flume::TryRecvError::Disconnected));
	}
}

//! On-demand Choreographer frames, not a render loop paced by a full swapchain.
//! Android 13 supplies the presentation timestamp; older systems use the
//! display's refresh period. Newer NDK symbols are looked up at runtime so
//! the APK still loads on Android 9 (API 28).

use std::{
	cell::Cell,
	ffi::c_void,
	ptr::NonNull,
	rc::Rc,
	sync::atomic::{AtomicI64, Ordering},
};

use android_activity::{AndroidApp, ndk::native_window::NativeWindow};
use jni::{
	Env, JavaVM, jni_sig, jni_str,
	objects::{JObject, JObjectArray, JValue},
};
use ndk_sys::{AChoreographer, AChoreographerFrameCallbackData};

use super::refresh;
use crate::FrameTime;

type PostVsync =
	unsafe extern "C" fn(*mut AChoreographer, ndk_sys::AChoreographer_vsyncCallback, *mut c_void);
type FrameStart = unsafe extern "C" fn(*const AChoreographerFrameCallbackData) -> i64;
type Preferred = unsafe extern "C" fn(*const AChoreographerFrameCallbackData) -> usize;
type Presentation = unsafe extern "C" fn(*const AChoreographerFrameCallbackData, usize) -> i64;
type Refresh = unsafe extern "C" fn(
	*mut AChoreographer,
	ndk_sys::AChoreographer_refreshRateCallback,
	*mut c_void,
);
type SetRate = unsafe extern "C" fn(*mut ndk_sys::ANativeWindow, f32, i8) -> i32;

/// The API 33 frame timeline functions: present together or not at all.
#[derive(Clone, Copy)]
struct Timeline {
	post:         PostVsync,
	start:        FrameStart,
	preferred:    Preferred,
	presentation: Presentation,
	deadline:     Presentation,
}

/// Callback storage, retained until an outstanding one-shot callback runs.
struct Clock {
	pending:  Cell<bool>,
	ready:    Cell<Option<FrameTime>>,
	period:   AtomicI64,
	timeline: Option<Timeline>,
}

/// Main-thread display clock. Posting another frame takes an `Rc` reference,
/// not an allocation, and repeated requests share the outstanding callback.
pub(super) struct Frames {
	choreographer: NonNull<AChoreographer>,
	clock:         Rc<Clock>,
	unregister:    Option<Refresh>,
	set_rate:      Option<SetRate>,
	/// Preferred uncapped surface vote set by [`Self::configure`] (`0.0` until
	/// configured, which resets the vote to the system default).
	base_hz:       Cell<f32>,
}

impl Frames {
	/// Called on the `NativeActivity`'s already-prepared looper thread.
	pub fn new() -> Self {
		// SAFETY: android-activity prepared this thread's ALooper before run.
		let choreographer = NonNull::new(unsafe { ndk_sys::AChoreographer_getInstance() })
			.expect("the activity thread has a Choreographer");
		macro_rules! symbol {
			($name:literal, $ty:ty) => {{
				// SAFETY: the name is NUL-terminated; libandroid is already loaded.
				let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, $name.as_ptr()) };
				if address.is_null() {
					None
				} else {
					// SAFETY: each symbol below has exactly the NDK signature named.
					Some(unsafe { std::mem::transmute::<*mut c_void, $ty>(address) })
				}
			}};
		}
		let timeline = (|| {
			Some(Timeline {
				post:         symbol!(c"AChoreographer_postVsyncCallback", PostVsync)?,
				start:        symbol!(
					c"AChoreographerFrameCallbackData_getFrameTimeNanos",
					FrameStart
				)?,
				preferred:    symbol!(
					c"AChoreographerFrameCallbackData_getPreferredFrameTimelineIndex",
					Preferred
				)?,
				presentation: symbol!(
					c"AChoreographerFrameCallbackData_getFrameTimelineExpectedPresentationTimeNanos",
					Presentation
				)?,
				deadline:     symbol!(
					c"AChoreographerFrameCallbackData_getFrameTimelineDeadlineNanos",
					Presentation
				)?,
			})
		})();
		let clock = Rc::new(Clock {
			pending: Cell::new(false),
			ready: Cell::new(None),
			period: AtomicI64::new(1_000_000_000 / 60),
			timeline,
		});
		let register = symbol!(c"AChoreographer_registerRefreshRateCallback", Refresh);
		let unregister = symbol!(c"AChoreographer_unregisterRefreshRateCallback", Refresh);
		let unregister = register.zip(unregister).map(|(register, unregister)| {
			// SAFETY: the atomic's stable address lives until Drop unregisters it.
			unsafe {
				register(
					choreographer.as_ptr(),
					Some(refresh),
					(&raw const clock.period).cast_mut().cast(),
				);
			}
			unregister
		});
		Self {
			choreographer,
			clock,
			unregister,
			set_rate: symbol!(c"ANativeWindow_setFrameRate", SetRate),
			base_hz: Cell::new(0.0),
		}
	}

	/// Updates the surface's preferred frame rate vote without touching
	/// window display modes: lightweight, seamless LTPO/VRR rate step-down
	/// while the app is quiet or running paced ambient animation.
	pub fn set_surface_rate(&self, window: &NativeWindow, hz: f32) {
		if let Some(set_rate) = self.set_rate {
			// SAFETY: the window is live; 0 is FRAME_RATE_COMPATIBILITY_DEFAULT.
			let result = unsafe { set_rate(window.ptr().as_ptr(), hz, 0) };
			if result != 0 {
				tracing::debug!(result, hz, "cannot update the preferred display rate");
			}
		}
	}

	/// The uncapped baseline rate stored by [`Self::configure`] (`0.0` if no
	/// mode has been configured yet).
	pub fn base_hz(&self) -> f32 {
		self.base_hz.get()
	}

	/// Votes for the highest refresh at the surface's resolution, lowered to
	/// the user cap. The OS still chooses the rate (including battery and
	/// thermal limits). Called again when the display's configuration changes:
	/// mode ids belong to a display and its resolution.
	pub fn configure(&self, app: &AndroidApp, window: &NativeWindow, limit: Option<f64>) {
		match display_modes(app) {
			Ok(modes) => {
				if let Some((hz, mode)) = refresh::pick(&modes, limit) {
					self.base_hz.set(hz);
					// Some Android window managers cap NativeActivity at 60 Hz
					// without a window preference, even with a faster surface vote.
					super::ime::on_ui_thread(
						app,
						"set the window refresh rate",
						move |env, activity| {
							env.call_method(
								activity,
								jni_str!("setPreferredRefreshRate"),
								jni_sig!("(FI)V"),
								&[JValue::Float(hz), JValue::Int(mode)],
							)?;
							Ok(())
						},
					);
					if let Some(set_rate) = self.set_rate {
						// SAFETY: the window is live; 0 is
						// FRAME_RATE_COMPATIBILITY_DEFAULT (interactive UI, not
						// fixed-rate video). This API only switches seamlessly.
						let result = unsafe { set_rate(window.ptr().as_ptr(), hz, 0) };
						if result != 0 {
							tracing::warn!(result, hz, "cannot request the preferred display rate");
						}
					}
				}
			},
			Err(error) => tracing::warn!(%error, "cannot read the display's refresh rates"),
		}
		self.read_refresh(app);
	}

	/// API 28/29 have no native refresh callback. Read on surface/configuration
	/// changes and resume, never in the frame path.
	pub fn read_refresh(&self, app: &AndroidApp) {
		if self.unregister.is_some() {
			return;
		}
		// SAFETY: the activity owns this VM for the process lifetime.
		let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
		let rate = vm.attach_current_thread(|env| -> jni::errors::Result<f32> {
			let display = display(env, app)?;
			env.call_method(&display, jni_str!("getRefreshRate"), jni_sig!("()F"), &[])?
				.f()
		});
		match rate {
			Ok(hz) if hz.is_finite() && hz > 0.0 => {
				self
					.clock
					.period
					.store((1e9 / f64::from(hz)) as i64, Ordering::Relaxed);
			},
			Ok(_) => {},
			Err(error) => tracing::warn!(%error, "cannot read the display refresh rate"),
		}
	}

	/// Arms at most one callback, without spinning the activity looper.
	pub fn request(&self) {
		if self.clock.pending.replace(true) {
			return;
		}
		let data = Rc::into_raw(Rc::clone(&self.clock)).cast_mut().cast();
		// SAFETY: callbacks consume this one strong reference on the same looper
		// thread, so storage outlives even a pending callback at shutdown.
		unsafe {
			if let Some(timeline) = self.clock.timeline {
				(timeline.post)(self.choreographer.as_ptr(), Some(vsync), data);
			} else {
				// API 24's long is 64-bit on the arm64 Android target we ship.
				ndk_sys::AChoreographer_postFrameCallback(
					self.choreographer.as_ptr(),
					Some(frame),
					data,
				);
			}
		}
	}

	/// The latest display callback, consumed once after input is drained.
	pub fn take(&self) -> Option<FrameTime> {
		self.clock.ready.take()
	}

	/// The display's refresh period (ns).
	pub fn period(&self) -> i64 {
		self.clock.period.load(Ordering::Relaxed)
	}
}

/// The activity's display.
fn display<'local>(
	env: &mut Env<'local>,
	app: &AndroidApp,
) -> jni::errors::Result<JObject<'local>> {
	// SAFETY: borrow the glue's global activity reference without deleting it.
	let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
	let manager = env
		.call_method(
			&activity,
			jni_str!("getWindowManager"),
			jni_sig!("()Landroid/view/WindowManager;"),
			&[],
		)?
		.l()?;
	env.call_method(
		&manager,
		jni_str!("getDefaultDisplay"),
		jni_sig!("()Landroid/view/Display;"),
		&[],
	)?
	.l()
}

/// The display's supported modes with the current mode's resolution: modes at
/// another resolution never switch seamlessly.
fn display_modes(app: &AndroidApp) -> jni::errors::Result<Vec<refresh::Mode>> {
	// SAFETY: the activity owns this VM for the process lifetime.
	let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| -> jni::errors::Result<Vec<refresh::Mode>> {
		let display = display(env, app)?;
		let size = |env: &mut Env<'_>, mode: &JObject<'_>| -> jni::errors::Result<[i32; 2]> {
			let width = env
				.call_method(mode, jni_str!("getPhysicalWidth"), jni_sig!("()I"), &[])?
				.i()?;
			let height = env
				.call_method(mode, jni_str!("getPhysicalHeight"), jni_sig!("()I"), &[])?
				.i()?;
			Ok([width, height])
		};
		let current = env
			.call_method(&display, jni_str!("getMode"), jni_sig!("()Landroid/view/Display$Mode;"), &[
			])?
			.l()?;
		let current = size(env, &current)?;
		let modes = env
			.call_method(
				&display,
				jni_str!("getSupportedModes"),
				jni_sig!("()[Landroid/view/Display$Mode;"),
				&[],
			)?
			.l()?;
		let modes = env.cast_local::<JObjectArray>(modes)?;
		let mut same = Vec::new();
		for index in 0..modes.len(env)? {
			// A frame per mode, so local references do not accumulate.
			same.extend(env.with_local_frame(
				4,
				|env| -> jni::errors::Result<Option<refresh::Mode>> {
					let mode = modes.get_element(env, index)?;
					if size(env, &mode)? != current {
						return Ok(None);
					}
					let id = env
						.call_method(&mode, jni_str!("getModeId"), jni_sig!("()I"), &[])?
						.i()?;
					let hz = env
						.call_method(&mode, jni_str!("getRefreshRate"), jni_sig!("()F"), &[])?
						.f()?;
					Ok(Some(refresh::Mode { id, hz }))
				},
			)?);
		}
		Ok(same)
	})
}

impl Drop for Frames {
	fn drop(&mut self) {
		if let Some(unregister) = self.unregister {
			// SAFETY: the same live pointer and callback as registration. Return
			// guarantees no refresh callback still accesses the atomic.
			unsafe {
				unregister(
					self.choreographer.as_ptr(),
					Some(refresh),
					(&raw const self.clock.period).cast_mut().cast(),
				);
			}
		}
	}
}

/// Only touches the atomic registered for refresh updates.
unsafe extern "C" fn refresh(period: i64, data: *mut c_void) {
	if period > 0 {
		// SAFETY: Frames keeps this atomic alive until refresh is unregistered.
		unsafe { &*data.cast::<AtomicI64>() }.store(period, Ordering::Relaxed);
	}
}

/// API 28–32: the callback's vsync time plus the actual display period.
unsafe extern "C" fn frame(start: libc::c_long, data: *mut c_void) {
	// SAFETY: request transferred one strong reference to this one-shot
	// callback.
	let clock = unsafe { Rc::from_raw(data.cast::<Clock>()) };
	let target = (start as f64 + clock.period.load(Ordering::Relaxed) as f64) / 1e9;
	clock
		.ready
		.set(Some(FrameTime { now: start as f64 / 1e9, target }));
	clock.pending.set(false);
}

/// API 33+: animate for the system's expected presentation time.
unsafe extern "C" fn vsync(info: *const AChoreographerFrameCallbackData, data: *mut c_void) {
	// SAFETY: request transferred one strong reference to this one-shot
	// callback.
	let clock = unsafe { Rc::from_raw(data.cast::<Clock>()) };
	if let Some(timeline) = clock.timeline {
		// SAFETY: the payload lives for this callback and its preferred index is
		// valid.
		let (preferred, target) = unsafe {
			let preferred = (timeline.preferred)(info);
			(preferred, (timeline.presentation)(info, preferred))
		};
		// SAFETY: the same live payload. The start records the intended callback
		// time rather than CPU scheduling jitter in animation/frame-gap samples.
		let now = unsafe { (timeline.start)(info) };
		if tracing::enabled!(tracing::Level::TRACE) {
			// SAFETY: the same live payload and its preferred index.
			let deadline = unsafe { (timeline.deadline)(info, preferred) };
			let at = (super::now() * 1e9) as i64;
			// Against the callback's own time: how late it ran, how long the
			// frame has until the compositor latches, and when it should show.
			// `at_us` places a trace on the clock of the system's frame stats.
			tracing::trace!(
				at_us = at / 1000,
				late_us = (at - now) / 1000,
				deadline_us = (deadline - now) / 1000,
				present_us = (target - now) / 1000,
				"vsync callback"
			);
		}
		clock
			.ready
			.set(Some(FrameTime { now: now as f64 / 1e9, target: target as f64 / 1e9 }));
	}
	clock.pending.set(false);
}

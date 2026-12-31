//! Web views drawn by WPE WebKit ([`crate::webengine`]) instead of the
//! system's `WKWebView`: the engine installed for the user (`~/.o2/lib/abkit`),
//! the same on every desktop host. An app uses it for all its web views
//! when it is installed, or when started with `STENCIL_WEBKIT=wpe` or
//! `=agent` ([`enabled`]; any other value keeps `WKWebView`); the calls are
//! [`super::webview::WebViews`]' own.
//!
//! A page renders offscreen in its web process and hands each frame over as
//! a GPU buffer (or shared memory). The frames go to the app
//! ([`Presenter`], [`WebViewEvent::Frame`]), which draws them where the
//! page's element shows, so the page stacks, clips, fades and transforms
//! like the rest of its document ([`crate::Host::webview_in_scene`]); a page
//! in a window of its own (a Web Inspector's) shows them in its view's
//! layer. [`PageView`] takes the page's input from `AppKit`: the mouse and
//! the wheel while the pointer is over it (trackpad gestures and their
//! momentum as precise steps closed by an end, mouse notches as notches:
//! [`wheel_steps`]), the keyboard while it is first responder. It sits
//! where a `WKWebView` would, in the same clipping container under the same
//! look ([`Placement`]), drawing nothing, so the pointer reaches it where
//! the page shows and the app's own view where the look's holes are (what
//! the app paints over the page).
//!
//! By default, and with `STENCIL_WEBKIT=agent`, the engine runs in an
//! `ABHost` child process ([`agent`]) and each web view is one of its
//! blocks. The views, the presenter and the calls are the same; what
//! differs is that there is no GLib main context here to pump, that the
//! display link ticks the host process, that the page's cursor comes as a
//! report, and that Edit commands and driven calls are the host's ops. A
//! page whose host ended opens again in a new host; once ABKit is given up
//! ([`agent::verdict`]), the app's web views are the system's: a view whose
//! page ABKit cannot serve moves there ([`Views::recover`]), and new ones
//! start there. The host starts shortly after the launch ([`start_ahead`]),
//! so the first web view finds it up with a block ready; a web view that
//! goes leaves its page parked a while, for a new one made for the same
//! address to take up as it is ([`agent::Host::page`]).
//!
//! Keys: plain keys go to the page as WPE key events (the US position of
//! the key and the keysym of what it types); the engine runs the Mac's key
//! bindings (⌥← moves by word, ⌘⌫ deletes to the line's start). ⌘ chords
//! pass the app's view first, as for a `WKWebView`; the Edit menu's Undo,
//! Redo, Cut, Copy, Paste and Select All reach the view as actions. Chosen
//! with their keys, the keys themselves go to the page, which sees them
//! as Safari's would and leaves them to the engine's bindings; chosen with
//! the mouse, they run the page's editing commands. A host process's
//! clipboard is the system's; the engine in this process keeps its own,
//! and the system clipboard is carried to and from it.
//!
//! Input methods: [`PageView`] is an `NSTextInputClient`, so every input
//! source works in a page as in Safari (Japanese, Chinese, Korean, dead
//! keys, the emoji picker). Keys go to the input method first; one it
//! only types goes to the page as the key it is. The engine shows no
//! composition: it shows over the page at the page's caret
//! ([`PagePreedit`]), and what the input method commits goes in as text,
//! without key events.
//!
//! A right-click (or ⌃-click) the page leaves to the engine asks for its
//! context menu, which the app shows
//! ([`WebViewEvent::ContextMenu`], placed at the pointer here). A host
//! process's page's Web Inspector opens in a window of its own
//! ([`Inspector`]): its page is a block of the host's, shown there as any
//! page is.
//!
//! The engine's GLib main context runs on the main thread without a loop of
//! its own ([`Pump`]): a helper thread waits on its descriptors and timer,
//! and the main queue dispatches what became ready.

use std::{
	cell::{Cell, RefCell},
	ffi::c_void,
	ptr::{self, NonNull},
	rc::{Rc, Weak},
	sync::{
		Arc, LazyLock, Once,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use dispatch2::{DispatchQueue, DispatchTime, MainThreadBound};
use objc2::{
	AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
	rc::Retained,
	runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel},
	sel,
};
use objc2_app_kit::{
	NSApplication, NSBackingStoreType, NSColor, NSControl, NSControlStateValueOff,
	NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSEventPhase, NSEventType, NSFont,
	NSFontAttributeName, NSMenu, NSMenuItem, NSResponder, NSScreen, NSTextField, NSTextInputClient,
	NSTrackingArea, NSTrackingAreaOptions, NSUnderlineStyle, NSUnderlineStyleAttributeName, NSView,
	NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CFRetained};
use objc2_core_graphics::{
	CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
	kCGColorSpaceSRGB,
};
use objc2_foundation::{
	NSArray, NSAttributedString, NSAttributedStringKey, NSMutableAttributedString, NSNotification,
	NSNumber, NSPoint, NSProcessInfo, NSRange, NSRangePointer, NSRect, NSRunLoop,
	NSRunLoopCommonModes, NSSize, NSString, NSUInteger,
};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};
use objc2_quartz_core::{CADisplayLink, CALayer, CAShapeLayer, CATransaction, kCAGravityResize};
use stencil_hash::HashMap;
use stencil_input::Held;
use stencil_thread::Wake;

use super::{
	Post as _, clipboard,
	cursor::{self, ns_cursor},
	input,
	view::{NOT_FOUND, StencilView, ns_text},
	webview::{Placement, Target, WebFrame, by_rank},
};
#[cfg(feature = "webview-drive")]
use crate::webengine::drive;
use crate::{
	ClipboardData, Cursor, DRect, DVec2, EditCommand, PointerButton, WebInspector, WebNav,
	WebPixels, WebProxy, WebRelease, WebStore, WebViewEvent, WebViewId, WebViewLook,
	WebViewSnapshot, keycodes,
	webengine::{
		self, Clipboard, Effects, Eraser, KeptProxy, KeptStore, Web, agent,
		engine::{
			self, Buttons, Caps, Clock, Engine, Format, Frame, Input, Page, Shm, Sink, Tick, WheelStep,
		},
		keys,
		pump::Pump,
		webkit::Report,
	},
};
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebCall};

/// What draws this process's web views.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawn {
	/// The system's `WKWebView`.
	System,
	/// WPE WebKit, loaded into this process (`STENCIL_WEBKIT=wpe`).
	Wpe,
	/// WPE WebKit in an `ABHost` child process
	/// (`STENCIL_WEBKIT=agent`, and the default when it is installed).
	Agent,
}

/// What draws this process's web views: what `STENCIL_WEBKIT` said when it
/// started (`wpe`, `agent`; any other value the system's), else the
/// installed WPE WebKit's host process when there is one
/// ([`webengine::wpe::host`]), else the system's.
fn drawn() -> Drawn {
	static DRAWN: LazyLock<Drawn> = LazyLock::new(|| match std::env::var_os("STENCIL_WEBKIT") {
		Some(engine) if engine == "wpe" => Drawn::Wpe,
		Some(engine) if engine == "agent" => Drawn::Agent,
		Some(_) => Drawn::System,
		None if webengine::wpe::host().is_some() => Drawn::Agent,
		None => Drawn::System,
	});
	*DRAWN
}

/// Whether this process draws its new web views with WPE WebKit rather
/// than `WKWebView`: the engine is installed and `STENCIL_WEBKIT` did not
/// say otherwise (in a host process, until ABKit is given up:
/// [`agent::verdict`]), or the app was started with `STENCIL_WEBKIT=wpe`
/// (the engine in this process) or `=agent`.
pub fn enabled() -> bool {
	match drawn() {
		Drawn::System => false,
		Drawn::Wpe => true,
		Drawn::Agent => agent::verdict().is_none(),
	}
}

/// Whether the engine [`enabled`] loads pages through a
/// [`WebProxy`]: the one in this process does, a host process has no proxy
/// to set.
pub fn proxies() -> bool {
	drawn() == Drawn::Wpe
}

/// The wheel steps a scroll event with `phase` and `momentum` makes, `moved`
/// when it carries travel: a phaseless one is a notch, a gesture's or its
/// momentum's end closes the gesture (after its last travel), a touch that
/// may begin makes none.
fn wheel_steps(phase: NSEventPhase, momentum: NSEventPhase, moved: bool) -> &'static [WheelStep] {
	let ended = NSEventPhase::Ended | NSEventPhase::Cancelled;
	if phase == NSEventPhase::MayBegin {
		&[]
	} else if phase.is_empty() && momentum.is_empty() {
		&[WheelStep::Notch]
	} else if phase.intersects(ended) || momentum.intersects(ended) {
		if moved {
			&[WheelStep::Gesture, WheelStep::End]
		} else {
			&[WheelStep::End]
		}
	} else {
		&[WheelStep::Gesture]
	}
}

/// Seconds on the clock of `NSEvent.timestamp` (since the system started).
pub fn now() -> f64 {
	NSProcessInfo::processInfo().systemUptime()
}

// --------------------------------------------------------------- clock

/// The tick the pages' display link fires; `None` while the engine observes
/// no refreshes (no page animates or composites; a host process: none of
/// its pages is shown).
static TICK: parking_lot::Mutex<Option<Tick>> = parking_lot::Mutex::new(None);

struct Link {
	link:  Retained<CADisplayLink>,
	stale: bool,
}

thread_local! {
	/// The pages' display link, on the main run loop; paused while there is
	/// no [`TICK`].
	static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
}

define_class!(
	/// The target of the pages' display link.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[name = "StencilWebClock"]
	struct WebClock;

	impl WebClock {
		#[unsafe(method(stencilWebTick:))]
		fn tick(&self, _link: &CADisplayLink) {
			let tick = *TICK.lock();
			if let Some(tick) = tick {
				tick.fire();
			}
		}
	}
);

/// The main screen and its refreshes as the pages' clock, so pages animate
/// and composite at the display's rate and phase; `None` before macOS 14,
/// whose screens have no display link (the engine's 60 Hz timer runs).
fn clock(mtm: MainThreadMarker) -> Option<Clock> {
	let screen = NSScreen::mainScreen(mtm)?;
	if !screen.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
		return None;
	}
	if LINK.with_borrow(|slot| slot.as_ref().is_none_or(|link| link.stale)) {
		install_link(&screen, mtm);
	}
	let size = screen.frame().size;
	let hz = screen.maximumFramesPerSecond() as f64;
	Some(Clock {
		size: (size.width as i32, size.height as i32),
		scale: screen.backingScaleFactor(),
		hz: if hz >= 1.0 { hz } else { 60.0 },
		run,
	})
}

fn install_link(screen: &NSScreen, mtm: MainThreadMarker) {
	// SAFETY: a new object of the class defined above, which has no state.
	let target: Retained<WebClock> = unsafe { msg_send![WebClock::alloc(mtm), init] };
	let target: &AnyObject = &target;
	// SAFETY: the target implements `stencilWebTick:` taking the
	// CADisplayLink, which retains it.
	let new = unsafe { screen.displayLinkWithTarget_selector(target, sel!(stencilWebTick:)) };
	let paused = TICK.lock().is_none();
	new.setPaused(paused);
	// SAFETY: scheduling on the main run loop from the main thread; the
	// mode is an immutable Foundation constant.
	unsafe { new.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
	// A page opened during AppKit's calls may have already installed a link.
	if let Some(other) = LINK.replace(Some(Link { link: new, stale: false })) {
		other.link.invalidate();
	}
}

/// Rebinds the shared web clock to the live main screen, if it was started.
pub(super) fn rebuild_display_link(mtm: MainThreadMarker) {
	let Some(mut old) = LINK.take() else {
		return;
	};
	let Some(screen) = NSScreen::mainScreen(mtm) else {
		// A display change can arrive before a replacement screen is ready.
		old.stale = true;
		LINK.set(Some(old));
		return;
	};
	old.link.invalidate();
	install_link(&screen, mtm);
}

/// Retries a wake that arrived before the main screen was ready.
pub(super) fn retry_display_link(mtm: MainThreadMarker) {
	if LINK.with_borrow(|link| link.as_ref().is_some_and(|link| link.stale)) {
		rebuild_display_link(mtm);
	}
}

/// Starts ([`Tick`]) or stops the display link's ticks; the engine calls
/// from any thread, the link is the main thread's.
fn run(tick: Option<Tick>) {
	*TICK.lock() = tick;
	DispatchQueue::main().post(|| {
		let paused = TICK.lock().is_none();
		// A page can resume in a window whose occlusion never changed.
		if !paused && let Some(mtm) = MainThreadMarker::new() {
			retry_display_link(mtm);
		}
		LINK.with_borrow(|link| {
			if let Some(slot) = link {
				slot.link.setPaused(paused);
			}
		});
	});
}

// ----------------------------------------------------------- presenter

/// A GPU buffer of the engine's, as threads share it.
pub struct Surface(pub CFRetained<IOSurfaceRef>);

// SAFETY: an `IOSurface` is made to be used from any thread (and any
// process); its reference count is atomic.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the safety comment")]
unsafe impl Send for Surface {}
// SAFETY: as above: what is read of it is read under its lock.
unsafe impl Sync for Surface {}

/// What a page's presenter shares with an `ABHost`'s frame thread: whether
/// frames are read for a still instead of going to the app
/// ([`Presenter::grab`]), and the GPU buffers the host destroyed since the
/// presenter last looked ([`Screen::gone`]).
#[derive(Default)]
pub struct Screen {
	/// Frames are read.
	grabbed: AtomicBool,
	/// Keys of buffers the host destroyed, for the presenter.
	gone:    parking_lot::Mutex<Vec<usize>>,
}

impl Screen {
	/// Whether the main thread reads frames instead of handing them to the
	/// app ([`Presenter::grab`]).
	pub fn grabbing(&self) -> bool {
		self.grabbed.load(Ordering::Acquire)
	}

	/// The host destroyed GPU buffer `key` (from any thread): the app's
	/// release of it hands nothing back, even once the key names another
	/// buffer.
	pub fn gone(&self, key: usize) {
		self.gone.lock().push(key);
	}
}

/// The latest frame handed to the app, kept for stills.
enum Shown {
	/// A copy of a shared-memory frame.
	Still(WebViewSnapshot),
	/// The engine's GPU buffer (a reference of the presenter's own).
	Surface(Surface),
}

/// Where a page's frames go: to the app, which draws them where the page
/// shows ([`WebViewEvent::Frame`]), the page's view only taking its input;
/// or, for a page in a window of its own (a Web Inspector's), into its
/// view's layer ([`PageIvars::layer`]).
///
/// A GPU buffer handed to the app goes back to the engine once the app's
/// release of it runs (its GPU work drawing it completed), on the main
/// thread. Each one handed out gets a number ([`Presenter::out`]): a
/// release whose number no longer stands (the engine destroyed the buffer
/// meanwhile, and may reuse its key for another) hands nothing back.
pub struct Presenter {
	/// The view.
	view:   Retained<PageView>,
	/// Whether frames are read instead, shared with the frame thread.
	screen: Arc<Screen>,
	/// The page's rectangle (view points).
	page:   DRect,
	/// Frames are read instead of shown until one of this aspect (width
	/// over height) comes ([`grab`](Self::grab)).
	grab:   Option<f64>,
	/// The latest frame handed to the app.
	shown:  Option<Shown>,
	/// The GPU buffers the app holds, by key: the number each was handed
	/// out as.
	out:    HashMap<usize, u64>,
	/// GPU buffers handed out so far.
	handed: u64,
	/// What hands back the GPU buffer a window of its own shows.
	kept:   Option<WebRelease>,
}

impl Presenter {
	/// The page's rectangle (view points).
	pub const fn page(&self) -> DRect {
		self.page
	}

	/// Whether frames are read instead, which an `ABHost`'s frame thread
	/// asks too.
	pub fn screen(&self) -> Arc<Screen> {
		Arc::clone(&self.screen)
	}

	/// Reads the page's next frames instead of handing them to the app (the
	/// one it has stays) until one of `aspect` (width over height, within 2
	/// px) comes, which goes out as [`Effects::grabbed`]; `None` hands
	/// frames on again.
	pub fn grab(&mut self, aspect: Option<f64>) {
		self.grab = aspect;
		self
			.screen
			.grabbed
			.store(aspect.is_some(), Ordering::Release);
	}

	/// Takes a new frame of the page, of web view `web`: what to ask of the
	/// page, and the pixels to hand to the app (none while it reads frames).
	/// The page may draw its next at once: the engine paces itself.
	pub fn frame(&mut self, frame: Frame<'_>, web: &Weak<Web>) -> (Effects, Option<WebPixels>) {
		let _span = tracing::trace_span!("web_present").entered();
		self.forget_gone();
		let mut effects = Effects { frame_done: true, ..Effects::default() };
		let fits = |width: u32, height: u32, aspect: f64| {
			(f64::from(width) - aspect * f64::from(height)).abs() <= 2.0
		};
		let pixels = match frame {
			Frame::Shm(shm) => {
				if let Some(aspect) = self.grab {
					effects.grabbed = fits(shm.width, shm.height, aspect).then(|| shm.still());
					None
				} else {
					let still = shm.still();
					self.shown = Some(Shown::Still(still.clone()));
					Some(WebPixels::Still(still))
				}
			},
			Frame::Patch(patch) => {
				if let Some(Shown::Still(shown)) = &mut self.shown
					&& shown.width == patch.width
					&& shown.height == patch.height
				{
					let stride = shown.width as usize * 4;
					for (rect, bytes) in &patch.regions {
						let row_bytes = rect.width as usize * 4;
						for r in 0..rect.height as usize {
							let dst = (rect.y as usize + r) * stride + rect.x as usize * 4;
							let src = r * row_bytes;
							if let (Some(to), Some(from)) =
								(shown.rgba.get_mut(dst..dst + row_bytes), bytes.get(src..src + row_bytes))
							{
								to.copy_from_slice(from);
							}
						}
					}
				}
				if let Some(aspect) = self.grab {
					if fits(patch.width, patch.height, aspect)
						&& let Some(Shown::Still(shown)) = &self.shown
					{
						effects.grabbed = Some(shown.clone());
					}
					None
				} else {
					Some(WebPixels::Patch(patch))
				}
			},
			Frame::IoSurface(frame) => {
				// SAFETY: the engine's live surface; the presenter keeps a
				// reference of its own.
				let surface = NonNull::new(frame.surface.cast::<IOSurfaceRef>())
					.map(|surface| unsafe { CFRetained::retain(surface) });
				match (surface, self.grab) {
					(Some(surface), None) => {
						self.handed += 1;
						self.out.insert(frame.key, self.handed);
						self.shown = Some(Shown::Surface(Surface(surface.clone())));
						let release = give_back(web, frame.key, self.handed);
						Some(WebPixels::Surface { surface, release })
					},
					(surface, grab) => {
						// Read (or unusable), not handed on: the engine has it
						// back.
						if let (Some(surface), Some(aspect)) = (surface, grab)
							&& fits(frame.width, frame.height, aspect)
						{
							effects.grabbed = still(&surface);
						}
						effects.release.push(frame.key);
						None
					},
				}
			},
			// The engine has no `linux-dmabuf` buffers here.
			Frame::Dmabuf(_) => None,
		};
		match (self.view.ivars().layer.clone(), pixels) {
			(Some(layer), Some(pixels)) => {
				self.show(&layer, pixels);
				(effects, None)
			},
			(_, pixels) => (effects, pixels),
		}
	}

	/// Shows `pixels` as the contents of `layer`, a window of its own's: the
	/// GPU buffer it showed before goes back.
	fn show(&mut self, layer: &CALayer, pixels: WebPixels) {
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		match pixels {
			WebPixels::Clear => unreachable!("only an embedded page retires its screen"),
			WebPixels::Still(still) => {
				if let Some(image) = image(&still) {
					let contents: &AnyObject = image.as_ref();
					// SAFETY: a layer takes a `CGImage` as its contents.
					unsafe { layer.setContents(Some(contents)) };
					self.kept = None;
				}
			},
			WebPixels::Patch(_) => {
				if let Some(Shown::Still(still)) = &self.shown
					&& let Some(image) = image(still)
				{
					let contents: &AnyObject = image.as_ref();
					// SAFETY: a layer takes a `CGImage` as its contents.
					unsafe { layer.setContents(Some(contents)) };
					self.kept = None;
				}
			},
			WebPixels::Surface { surface, release } => {
				let contents: &AnyObject = surface.as_ref();
				// SAFETY: a layer takes an `IOSurface` as its contents.
				unsafe { layer.setContents(Some(contents)) };
				self.kept = Some(release);
			},
		}
		CATransaction::commit();
	}

	/// The engine destroyed GPU buffer `key`: the app's release of it hands
	/// nothing back.
	pub fn gone(&mut self, gone: usize) {
		self.out.remove(&gone);
	}

	/// Forgets the buffers the host destroyed since the last look
	/// ([`Screen::gone`]).
	fn forget_gone(&mut self) {
		let gone = std::mem::take(&mut *self.screen.gone.lock());
		for key in gone {
			self.out.remove(&key);
		}
	}

	/// The app is done with GPU buffer `key`, handed out as number `n`:
	/// whether it goes back to the engine (it still stands).
	fn back(&mut self, key: usize, n: u64) -> bool {
		self.forget_gone();
		if self.out.get(&key) == Some(&n) {
			self.out.remove(&key);
			true
		} else {
			false
		}
	}

	/// A still of the latest frame; `None` before the first. (A GPU buffer
	/// handed out last is not drawn into again until the app hands it back,
	/// which it does only once a newer frame replaced it.)
	pub fn snapshot(&self) -> Option<WebViewSnapshot> {
		match self.shown.as_ref()? {
			Shown::Still(still) => Some(still.clone()),
			Shown::Surface(surface) => still(&surface.0),
		}
	}
}

/// `still`'s pixels as an image for a layer.
fn image(still: &WebViewSnapshot) -> Option<CFRetained<CGImage>> {
	let stride = still.width as usize * 4;
	let data = CFData::from_bytes(still.rgba.get(..stride * still.height as usize)?);
	let provider = CGDataProvider::with_cf_data(Some(&data))?;
	// SAFETY: immutable CoreGraphics color-space name constant.
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
	// RGBA in memory, alpha premultiplied, last.
	let info = CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0);
	// SAFETY: `data` holds `height` rows of `stride` bytes of 32-bit pixels
	// in `space`, and the provider keeps it alive.
	unsafe {
		CGImage::new(
			still.width as usize,
			still.height as usize,
			8,
			32,
			stride,
			Some(&space),
			info,
			Some(&provider),
			std::ptr::null(),
			false,
			CGColorRenderingIntent::RenderingIntentDefault,
		)
	}
}

/// What hands GPU buffer `key` of web view `web`, handed out as number `n`,
/// back to its engine once the app is done with it: on the main thread,
/// after the turn the app let go of it in (it may hold the page's
/// presenter meanwhile).
fn give_back(web: &Weak<Web>, key: usize, n: u64) -> WebRelease {
	let web = MainThreadBound::new(
		web.clone(),
		MainThreadMarker::new().expect("frames reach the main thread"),
	);
	WebRelease::new(move || {
		DispatchQueue::main().post(move || {
			let Some(mtm) = MainThreadMarker::new() else {
				return;
			};
			if let Some(web) = web.get(mtm).upgrade() {
				let mut present = web.present.borrow_mut();
				let back = present.back(key, n);
				let drained = present.out.is_empty();
				drop(present);
				web.with_page(|page| {
					if back {
						page.release(key);
					}
					if drained && let Page::Agent(page) = page {
						page.drained();
					}
				});
			}
		});
	})
}

/// `surface`'s pixels as a still, read under its lock.
fn still(surface: &IOSurfaceRef) -> Option<WebViewSnapshot> {
	// SAFETY: no seed is asked for.
	if unsafe { surface.lock(IOSurfaceLockOptions::ReadOnly, std::ptr::null_mut()) } != 0 {
		return None;
	}
	let (width, height, stride) = (surface.width(), surface.height(), surface.bytes_per_row());
	let still = (width > 0 && height > 0 && stride >= width * 4).then(|| {
		// SAFETY: the locked surface's `stride * height` bytes, read before
		// it unlocks.
		let data = unsafe {
			std::slice::from_raw_parts(surface.base_address().as_ptr().cast::<u8>(), stride * height)
		};
		Shm {
			width: width as u32,
			height: height as u32,
			stride: stride as u32,
			format: Format::Argb8888,
			data,
		}
		.still()
	});
	// SAFETY: as for the lock.
	unsafe { surface.unlock(IOSurfaceLockOptions::ReadOnly, std::ptr::null_mut()) };
	still
}

// ---------------------------------------------------------------- view

/// Instance variables of [`PageView`].
pub struct PageIvars {
	/// Where the page reports to.
	target:        Target,
	/// The web view it shows (set once it exists).
	web:           RefCell<Weak<Web>>,
	/// Mouse buttons held over the page.
	buttons:       Cell<Buttons>,
	/// The cursor the page asks for (a host process's page says; the
	/// engine in this process does not, so its pages keep the arrow).
	cursor:        Cell<Cursor>,
	/// The primary button is down for a ⌃-click, which the page gets as
	/// the secondary button's (its context click).
	context_click: Cell<bool>,
	/// Trackpad pinches go to the page as Ctrl+wheel instead of bubbling up
	/// to the host view ([`WebViewLook::pinch_to_page`]).
	pinch_to_page: Cell<bool>,
	/// Whether the active trackpad pinch gesture is owned by the page
	/// (latched on `NSEventPhase::Began`).
	pinching:      Cell<bool>,
	/// Whether its frames are read for a still instead, shared with an
	/// `ABHost`'s frame thread.
	screen:        Arc<Screen>,
	/// The layer filling it whose contents are the page's frames, when the
	/// page shows in a window of its own (a Web Inspector's); `None` for an
	/// app's page, whose frames the app draws.
	layer:         Option<Retained<CALayer>>,
	/// The input method's composition in the page.
	ime:           Composer,
}

/// A page's input method composition, through [`PageView`]'s
/// `NSTextInputClient`. The engine shows none of it: the text being
/// composed shows over the page at its caret ([`PagePreedit`]), and what
/// the input method commits goes in as text, without key events, as it
/// does in Safari. A key the input method only types (what the key says
/// under the layout, outside a composition) goes in as the key it is, so
/// the page sees its key events as before.
struct Composer {
	/// The text being composed; empty while there is none.
	marked:   RefCell<String>,
	/// The selected part of `marked` (UTF-16 units).
	selected: Cell<NSRange>,
	/// The key-down being interpreted, while it is.
	keying:   RefCell<Option<Keying>>,
	/// Key codes whose key-downs the input method took: the page gets
	/// their key-ups no more than their key-downs.
	taken:    RefCell<Vec<u16>>,
	/// Where the page edits, in the view's points: its caret once the page
	/// says, else where it was last clicked.
	caret:    Cell<NSRect>,
	/// Shows `marked`, made with the first composition.
	preedit:  RefCell<Option<Retained<PagePreedit>>>,
}

impl Composer {
	const fn new() -> Self {
		Self {
			marked:   RefCell::new(String::new()),
			selected: Cell::new(NSRange::new(0, 0)),
			keying:   RefCell::new(None),
			taken:    RefCell::new(Vec::new()),
			caret:    Cell::new(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 18.0))),
			preedit:  RefCell::new(None),
		}
	}
}

/// A key-down the input method interprets ([`PageView::interpret`]).
struct Keying {
	/// What the key types under the layout.
	typed:   String,
	/// What became of it.
	outcome: Outcome,
}

/// What became of a key-down the input method interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
	/// Nothing yet: the page gets the key.
	Pending,
	/// The input method left it (it typed what it says, or a key binding
	/// command): the page gets the key.
	Key,
	/// The input method composed or committed with it: the page gets
	/// what it committed instead.
	Taken,
}

define_class!(
	// SAFETY:
	// - NSView may be subclassed; it is main-thread-only, declared below.
	// - `PageView` does not implement `Drop`.
	#[unsafe(super(NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = PageIvars]
	pub struct PageView;

	// SAFETY: the method signatures match `NSView`'s and `NSResponder`'s.
	impl PageView {
		#[unsafe(method(isFlipped))]
		fn is_flipped(&self) -> bool {
			true
		}

		#[unsafe(method(acceptsFirstResponder))]
		fn accepts_first_responder(&self) -> bool {
			true
		}

		#[unsafe(method(setFrameSize:))]
		fn set_frame_size(&self, size: NSSize) {
			// SAFETY: NSView's own implementation, with its argument.
			let () = unsafe { msg_send![super(self), setFrameSize: size] };
			if let Some(layer) = self.ivars().layer.as_ref() {
				CATransaction::begin();
				CATransaction::setDisableActions(true);
				layer.setFrame(self.bounds());
				CATransaction::commit();
			}
		}

		#[unsafe(method(acceptsFirstMouse:))]
		fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
			true
		}

		#[unsafe(method(becomeFirstResponder))]
		fn become_first_responder(&self) -> bool {
			self.focused(true);
			true
		}

		#[unsafe(method(resignFirstResponder))]
		fn resign_first_responder(&self) -> bool {
			self.finish_composition();
			// Their key-ups go elsewhere now.
			self.ivars().ime.taken.borrow_mut().clear();
			self.focused(false);
			true
		}

		#[unsafe(method(mouseDown:))]
		fn mouse_down(&self, event: &NSEvent) {
			// A ⌃-click is the Mac's context click.
			let context = event.modifierFlags().contains(NSEventModifierFlags::Control);
			self.ivars().context_click.set(context);
			let button = if context { PointerButton::Secondary } else { PointerButton::Primary };
			self.button(event, button, true);
		}

		#[unsafe(method(mouseUp:))]
		fn mouse_up(&self, event: &NSEvent) {
			let button = if self.ivars().context_click.take() {
				PointerButton::Secondary
			} else {
				PointerButton::Primary
			};
			self.button(event, button, false);
		}

		#[unsafe(method(rightMouseDown:))]
		fn right_mouse_down(&self, event: &NSEvent) {
			self.button(event, PointerButton::Secondary, true);
		}

		#[unsafe(method(rightMouseUp:))]
		fn right_mouse_up(&self, event: &NSEvent) {
			self.button(event, PointerButton::Secondary, false);
		}

		#[unsafe(method(otherMouseDown:))]
		fn other_mouse_down(&self, event: &NSEvent) {
			if let Some(button) = input::other_button(event) {
				self.button(event, button, true);
			}
		}

		#[unsafe(method(otherMouseUp:))]
		fn other_mouse_up(&self, event: &NSEvent) {
			if let Some(button) = input::other_button(event) {
				self.button(event, button, false);
			}
		}

		#[unsafe(method(mouseMoved:))]
		fn mouse_moved(&self, event: &NSEvent) {
			self.motion(event);
		}

		#[unsafe(method(mouseDragged:))]
		fn mouse_dragged(&self, event: &NSEvent) {
			self.motion(event);
		}

		#[unsafe(method(rightMouseDragged:))]
		fn right_mouse_dragged(&self, event: &NSEvent) {
			self.motion(event);
		}

		#[unsafe(method(otherMouseDragged:))]
		fn other_mouse_dragged(&self, event: &NSEvent) {
			self.motion(event);
		}

		#[unsafe(method(cursorUpdate:))]
		fn cursor_update(&self, event: &NSEvent) {
			if self.shows_cursor(event.locationInWindow()) {
				ns_cursor(self.ivars().cursor.get()).set();
			}
		}

		#[unsafe(method(mouseExited:))]
		fn mouse_exited(&self, _event: &NSEvent) {
			if self.ivars().buttons.get() == 0 {
				self.feed(&Input::Leave);
			}
		}

		#[unsafe(method(scrollWheel:))]
		fn scroll_wheel(&self, event: &NSEvent) {
			let Some(web) = self.web() else {
				return;
			};
			let at = self.at(&web, event);
			let (dx, dy, _) = input::scroll_delta(event);
			let steps = wheel_steps(event.phase(), event.momentumPhase(), dx != 0.0 || dy != 0.0);
			if steps.is_empty() {
				return;
			}
			let d = web.density();
			let held = held(event.modifierFlags());
			let (x, y, dx, dy) = (at.x, at.y, dx * d.x, dy * d.y);
			web.with_page(|page| {
				for &step in steps {
					page.input(&Input::Scroll { x, y, dx, dy, held, step });
				}
			});
		}

		#[unsafe(method(magnifyWithEvent:))]
		fn magnify_with_event(&self, event: &NSEvent) {
			let iv = self.ivars();
			let web = self.web();
			let mut pinching = iv.pinching.get();
			let (at, scale) = web
				.as_ref()
				.map_or((DVec2::ZERO, 0.0), |w| (self.at(w, event), w.layout.get().2));
			let outcome = pinch_input(
				iv.pinch_to_page.get(),
				web.is_some(),
				&mut pinching,
				event.phase(),
				event.magnification(),
				at,
				scale,
			);
			iv.pinching.set(pinching);
			match outcome {
				PinchOutcome::Forward => {
					// SAFETY: forwarding the same selector and argument to NSView so
					// the gesture reaches the host view along the responder chain.
					let () = unsafe { msg_send![super(self), magnifyWithEvent: event] };
				},
				PinchOutcome::Consume(Some(input)) => {
					if let Some(web) = web {
						web.with_page(|page| page.input(&input));
					}
				},
				PinchOutcome::Consume(None) => {},
			}
		}

		#[unsafe(method(keyDown:))]
		fn key_down(&self, event: &NSEvent) {
			let composing = self.composing();
			// The app's first where it asked ([`WebViewLook::escapes`]),
			// unless it ends a composition.
			if !composing && self.ivars().target.escaped(event) {
				return;
			}
			// A ⌘ chord the app's view and the menus left is the page's
			// (its engine runs the Mac's bindings), unless it ends a
			// composition.
			if !composing && event.modifierFlags().contains(NSEventModifierFlags::Command) {
				self.press(event);
				return;
			}
			self.interpret(event);
		}

		#[unsafe(method(keyUp:))]
		fn key_up(&self, event: &NSEvent) {
			let code = event.keyCode();
			let mut taken = self.ivars().ime.taken.borrow_mut();
			let before = taken.len();
			taken.retain(|&key| key != code);
			let was_taken = taken.len() != before;
			drop(taken);
			if !was_taken {
				self.key(event, false);
			}
		}

		#[unsafe(method(performKeyEquivalent:))]
		fn perform_key_equivalent(&self, event: &NSEvent) -> Bool {
			// ⌘W closes a Web Inspector's window, whose page is in no app
			// view to take it (the app's menu would close what it shows).
			let closes = self.ivars().target.view().is_none()
				&& event.modifierFlags().contains(NSEventModifierFlags::Command)
				&& event
					.charactersIgnoringModifiers()
					.is_some_and(|chars| chars.to_string() == "w");
			if let Some(window) = self.window().filter(|_| closes) {
				window.performClose(None);
				return Bool::YES;
			}
			// SAFETY: forwarding the same selector and argument to NSView.
			unsafe { msg_send![super(self), performKeyEquivalent: event] }
		}

		#[unsafe(method(flagsChanged:))]
		fn flags_changed(&self, event: &NSEvent) {
			// Input methods switch modes on modifiers alone (⇪, ⇧).
			if let Some(context) = self.inputContext() {
				context.handleEvent(event);
			}
			let down = input::modifier_key_down(event.keyCode(), event.modifierFlags());
			self.key(event, down);
		}

		// The Edit menu's actions, which reach the first responder.
		#[unsafe(method(copy:))]
		fn copy(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::Copy);
		}

		#[unsafe(method(cut:))]
		fn cut(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::Cut);
		}

		#[unsafe(method(paste:))]
		fn paste(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::Paste);
		}

		#[unsafe(method(selectAll:))]
		fn select_all(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::SelectAll);
		}

		#[unsafe(method(undo:))]
		fn undo(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::Undo);
		}

		// An item of a menu of the page's own items ([`PageView::show_menu`]).
		#[unsafe(method(stencilPageMenuItem:))]
		fn page_menu_item(&self, item: &NSMenuItem) {
			let Ok(id) = u32::try_from(item.tag()) else {
				return;
			};
			if let Some(web) = self.web() {
				web.with_page(|page| {
					if let Page::Agent(page) = page {
						page.choose(id);
					}
				});
			}
		}

		#[unsafe(method(redo:))]
		fn redo(&self, _sender: Option<&AnyObject>) {
			self.edit(Edit::Redo);
		}
	}

	unsafe impl NSObjectProtocol for PageView {}

	// SAFETY: all required methods are implemented with the protocol's
	// signatures; out-pointers are checked for null before writing.
	unsafe impl NSTextInputClient for PageView {
		#[unsafe(method(insertText:replacementRange:))]
		fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
			let text = ns_text(string);
			let composed = !self.unmark().is_empty();
			let ime = &self.ivars().ime;
			if let Some(keying) = ime.keying.borrow_mut().as_mut() {
				// The key typed what it says: the page gets the key.
				if !composed && keying.outcome == Outcome::Pending && text == keying.typed {
					keying.outcome = Outcome::Key;
					return;
				}
				keying.outcome = Outcome::Taken;
			}
			if !text.is_empty() {
				self.commit(&text);
			}
		}

		#[unsafe(method(doCommandBySelector:))]
		fn do_command_by_selector(&self, _selector: Sel) {
			// The key's binding: the page gets the key, and its engine runs
			// the Mac's bindings itself.
			if let Some(keying) = self.ivars().ime.keying.borrow_mut().as_mut()
				&& keying.outcome == Outcome::Pending
			{
				keying.outcome = Outcome::Key;
			}
		}

		#[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
		fn set_marked_text(&self, string: &AnyObject, selected: NSRange, _replacement: NSRange) {
			let text = ns_text(string);
			let ime = &self.ivars().ime;
			if let Some(keying) = ime.keying.borrow_mut().as_mut() {
				keying.outcome = Outcome::Taken;
			}
			if text.is_empty() {
				self.unmark();
				return;
			}
			let started = ime.marked.borrow().is_empty();
			ime.selected.set(if selected.location == NOT_FOUND {
				NSRange::new(input::utf16_len(&text), 0)
			} else {
				selected
			});
			ime.marked.replace(text);
			if started {
				self.locate();
			}
			self.show_preedit();
		}

		#[unsafe(method(unmarkText))]
		fn unmark_text(&self) {
			let text = self.unmark();
			if text.is_empty() {
				return;
			}
			if let Some(keying) = self.ivars().ime.keying.borrow_mut().as_mut() {
				keying.outcome = Outcome::Taken;
			}
			self.commit(&text);
		}

		#[unsafe(method(selectedRange))]
		fn selected_range(&self) -> NSRange {
			let ime = &self.ivars().ime;
			if ime.marked.borrow().is_empty() {
				NSRange::new(0, 0)
			} else {
				ime.selected.get()
			}
		}

		#[unsafe(method(markedRange))]
		fn marked_range(&self) -> NSRange {
			let marked = self.ivars().ime.marked.borrow();
			if marked.is_empty() {
				NSRange::new(NOT_FOUND, 0)
			} else {
				NSRange::new(0, input::utf16_len(&marked))
			}
		}

		#[unsafe(method(hasMarkedText))]
		fn has_marked_text(&self) -> bool {
			self.composing()
		}

		#[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
		fn attributed_substring_for_proposed_range(
			&self,
			_range: NSRange,
			actual: NSRangePointer,
		) -> Option<Retained<NSAttributedString>> {
			if !actual.is_null() {
				// SAFETY: AppKit passes either null or a valid, writable
				// `NSRange` out-pointer.
				unsafe { actual.write(NSRange::new(NOT_FOUND, 0)) };
			}
			None
		}

		#[unsafe(method_id(validAttributesForMarkedText))]
		fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
			NSArray::new()
		}

		#[unsafe(method(firstRectForCharacterRange:actualRange:))]
		fn first_rect_for_character_range(&self, range: NSRange, actual: NSRangePointer) -> NSRect {
			if !actual.is_null() {
				// SAFETY: AppKit passes either null or a valid, writable
				// `NSRange` out-pointer.
				unsafe { actual.write(range) };
			}
			self.composition_screen_rect()
		}

		#[unsafe(method(characterIndexForPoint:))]
		fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
			NOT_FOUND
		}
	}
);

define_class!(
	// SAFETY:
	// - NSTextField may be subclassed; it is main-thread-only, declared
	//   below.
	// - `PagePreedit` does not implement `Drop`.
	#[unsafe(super(NSTextField, NSControl, NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	pub struct PagePreedit;

	// SAFETY: `hitTest:` has NSView's signature.
	impl PagePreedit {
		// The pointer goes through to the page under it.
		#[unsafe(method(hitTest:))]
		fn hit_test(&self, _point: NSPoint) -> *mut NSView {
			ptr::null_mut()
		}
	}
);

impl PagePreedit {
	/// A hidden label over `page`, above its frames.
	fn new(page: &PageView) -> Retained<Self> {
		let this = page.mtm().alloc::<Self>().set_ivars(());
		// SAFETY: `initWithFrame:` is NSView's designated initializer, and
		// NSTextField's.
		let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
		this.setEditable(false);
		this.setSelectable(false);
		this.setBezeled(false);
		this.setBordered(false);
		this.setDrawsBackground(true);
		this.setBackgroundColor(Some(&*NSColor::textBackgroundColor()));
		this.setTextColor(Some(&*NSColor::textColor()));
		this.setWantsLayer(true);
		if let Some(layer) = this.layer() {
			layer.setZPosition(1.0);
			layer.setCornerRadius(3.0);
			layer.setBorderWidth(1.0);
			layer.setBorderColor(Some(&*NSColor::separatorColor().CGColor()));
		}
		this.setHidden(true);
		page.addSubview(&this);
		this
	}

	/// Shows `text` at `size` points, underlined as input methods do: its
	/// `selected` part (UTF-16 units), the clause being converted, thicker.
	fn show(&self, text: &str, selected: NSRange, size: f64) {
		let string = NSMutableAttributedString::initWithString(
			NSMutableAttributedString::alloc(),
			&NSString::from_str(text),
		);
		let all = NSRange::new(0, input::utf16_len(text));
		let font = NSFont::systemFontOfSize(size);
		let single = NSNumber::numberWithInteger(NSUnderlineStyle::Single.0);
		let thick = NSNumber::numberWithInteger(NSUnderlineStyle::Thick.0);
		// SAFETY: AppKit's attribute keys with values of their types (a
		// font, underline styles as numbers), over ranges in the string.
		unsafe {
			string.addAttribute_value_range(NSFontAttributeName, &font, all);
			string.addAttribute_value_range(NSUnderlineStyleAttributeName, &single, all);
			if selected.length > 0 && selected.location.saturating_add(selected.length) <= all.length {
				string.addAttribute_value_range(NSUnderlineStyleAttributeName, &thick, selected);
			}
		}
		self.setAttributedStringValue(&string);
		self.sizeToFit();
	}
}

/// An Edit menu action a page carries out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
	/// Copies the selection.
	Copy,
	/// Cuts the selection.
	Cut,
	/// Pastes the system clipboard.
	Paste,
	/// Selects everything.
	SelectAll,
	/// Undoes the page's last edit.
	Undo,
	/// Redoes the page's last undone edit.
	Redo,
}

impl Edit {
	/// The Edit action that carries out `command`; `None` for commands
	/// that are not the Edit menu's.
	const fn of(command: EditCommand) -> Option<Self> {
		Some(match command {
			EditCommand::Copy => Self::Copy,
			EditCommand::Cut => Self::Cut,
			EditCommand::Paste => Self::Paste,
			EditCommand::SelectAll => Self::SelectAll,
			EditCommand::Undo => Self::Undo,
			EditCommand::Redo => Self::Redo,
			_ => return None,
		})
	}
}

impl PageView {
	/// A view taking the input of the page reporting to `target`, showing
	/// its frames too when `own` (a window of its own; else the app draws
	/// them).
	fn open(target: Target, own: bool, mtm: MainThreadMarker) -> Retained<Self> {
		let layer = own.then(|| {
			let layer = CALayer::new();
			// A frame fills the page's box, whatever it is scaled to.
			// SAFETY: an immutable Core Animation constant.
			layer.setContentsGravity(unsafe { kCAGravityResize });
			layer
		});
		let this = mtm.alloc::<Self>().set_ivars(PageIvars {
			target,
			web: RefCell::new(Weak::new()),
			buttons: Cell::new(0),
			cursor: Cell::new(Cursor::Default),
			context_click: Cell::new(false),
			pinch_to_page: Cell::new(false),
			pinching: Cell::new(false),
			screen: Arc::default(),
			layer,
			ime: Composer::new(),
		});
		// SAFETY: `initWithFrame:` is NSView's designated initializer.
		let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
		this.setWantsLayer(true);
		if let (Some(own), Some(layer)) = (this.layer(), this.ivars().layer.as_ref()) {
			own.addSublayer(layer);
		}
		// AppKit doesn't send cursor updates for ActiveAlways areas; pointer
		// moves set it.
		let options = NSTrackingAreaOptions::MouseMoved
			| NSTrackingAreaOptions::MouseEnteredAndExited
			| NSTrackingAreaOptions::ActiveAlways
			| NSTrackingAreaOptions::InVisibleRect;
		let owner: &AnyObject = &this;
		// SAFETY: the view owns the area and outlives it; no user info.
		let area = unsafe {
			NSTrackingArea::initWithRect_options_owner_userInfo(
				NSTrackingArea::alloc(),
				NSRect::ZERO,
				options,
				Some(owner),
				None,
			)
		};
		this.addTrackingArea(&area);
		this
	}

	/// Shows `cursor` while the pointer is over the page: at once when it
	/// is, and on every move over it (the host reports only changes).
	fn set_cursor(&self, cursor: Cursor) {
		if self.ivars().cursor.replace(cursor) == cursor {
			return;
		}
		let over = self
			.window()
			.is_some_and(|window| self.shows_cursor(window.mouseLocationOutsideOfEventStream()));
		if over {
			ns_cursor(cursor).set();
		}
	}

	/// Whether the page takes the pointer at `at` (window coordinates): not
	/// in a hole cut in it, nor while it takes no pointer input.
	fn shows_cursor(&self, at: NSPoint) -> bool {
		cursor::owner(self, at).is_some_and(|hit| ptr::eq(&*hit, &**self))
	}

	/// The web view it shows, while it exists.
	fn web(&self) -> Option<Rc<Web>> {
		self.ivars().web.borrow().upgrade()
	}

	/// Feeds `input` to the page.
	fn feed(&self, input: &Input) {
		if let Some(web) = self.web() {
			web.with_page(|page| page.input(input));
		}
	}

	/// Where `event` is in device px of `web`'s frames.
	fn at(&self, web: &Web, event: &NSEvent) -> crate::DVec2 {
		// The page's rectangle is in the app's view, which is flipped too.
		let within = self.ivars().target.view();
		let within: Option<&NSView> = within.as_deref().map(|view| &**view);
		let p = within.map_or_else(
			|| self.convertPoint_fromView(event.locationInWindow(), None),
			|view| view.convertPoint_fromView(event.locationInWindow(), None),
		);
		web.to_page(crate::DVec2 { x: p.x, y: p.y })
	}

	/// The page gained or lost the keyboard with the view.
	fn focused(&self, focused: bool) {
		if let Some(web) = self.web() {
			web.set_focused(focused);
		}
		self.ivars().target.focused(self, focused);
	}

	/// The pointer moved (a drag included).
	fn motion(&self, event: &NSEvent) {
		let Some(web) = self.web() else {
			return;
		};
		if self.shows_cursor(event.locationInWindow()) {
			ns_cursor(self.ivars().cursor.get()).set();
		}
		let at = self.at(&web, event);
		let buttons = self.ivars().buttons.get();
		let held = held(event.modifierFlags());
		web.with_page(|page| {
			page.input(&Input::Motion { x: at.x, y: at.y, buttons, held });
		});
	}

	/// `button` went down or up: a press focuses the page.
	fn button(&self, event: &NSEvent, button: PointerButton, pressed: bool) {
		let Some(web) = self.web() else {
			return;
		};
		let bit: Buttons = match button {
			PointerButton::Primary => 1,
			PointerButton::Secondary => 2,
			PointerButton::Auxiliary => 4,
			PointerButton::Back => 8,
			PointerButton::Forward => 16,
		};
		let iv = self.ivars();
		if pressed {
			// A click ends the composition, as in Safari, and is where the
			// next one shows until the page says where it edits.
			self.finish_composition();
			let at = self.convertPoint_fromView(event.locationInWindow(), None);
			let line = iv.ime.caret.get().size.height;
			iv.ime
				.caret
				.set(NSRect::new(NSPoint::new(at.x, at.y - line / 2.0), NSSize::new(0.0, line)));
			iv.buttons.update(|held| held | bit);
			if let Some(window) = self.window() {
				let responder: &NSResponder = self;
				window.makeFirstResponder(Some(responder));
			}
		} else {
			iv.buttons.update(|held| held & !bit);
		}
		let at = self.at(&web, event);
		let input = Input::Button {
			x: at.x,
			y: at.y,
			button,
			pressed,
			buttons: iv.buttons.get(),
			clicks: event.clickCount().max(1) as u32,
			held: held(event.modifierFlags()),
		};
		web.with_page(|page| page.input(&input));
	}

	/// A key went down or up: the key at its US position, with the keysym
	/// of what it types (a named key's own).
	fn key(&self, event: &NSEvent, pressed: bool) {
		let code = keycodes::from_mac(event.keyCode());
		let typed = (event.r#type() != objc2_app_kit::NSEventType::FlagsChanged)
			.then(|| event.characters())
			.flatten()
			.and_then(|chars| chars.to_string().chars().next())
			.filter(|ch| !ch.is_control() && !('\u{f700}'..='\u{f8ff}').contains(ch));
		let Some(stroke) = keys::host_stroke(code, typed) else {
			tracing::debug!(?code, "a key the web engine has no keysym for");
			return;
		};
		self.feed(&Input::Key {
			code: stroke.code,
			sym: stroke.sym,
			pressed,
			text: stroke.text,
			held: held(event.modifierFlags()),
		});
	}

	/// A key went down. With ⌘ held it goes up with it: `AppKit` sends no
	/// `keyUp:` for a ⌘ chord.
	fn press(&self, event: &NSEvent) {
		self.key(event, true);
		if event
			.modifierFlags()
			.contains(NSEventModifierFlags::Command)
		{
			self.key(event, false);
		}
	}

	/// Whether the input method is composing in the page.
	fn composing(&self) -> bool {
		!self.ivars().ime.marked.borrow().is_empty()
	}

	/// A key went down: it goes to the input method, then to the page as
	/// the key it is unless the input method took it.
	fn interpret(&self, event: &NSEvent) {
		let Some(context) = self.inputContext() else {
			self.press(event);
			return;
		};
		let ime = &self.ivars().ime;
		let typed = event.characters().map_or_default(|chars| chars.to_string());
		ime.keying
			.replace(Some(Keying { typed, outcome: Outcome::Pending }));
		context.handleEvent(event);
		let outcome = ime
			.keying
			.take()
			.map_or(Outcome::Pending, |keying| keying.outcome);
		if outcome == Outcome::Taken {
			ime.taken.borrow_mut().push(event.keyCode());
		} else {
			self.press(event);
		}
	}

	/// Types `text` in the page, as the input method committed it.
	fn commit(&self, text: &str) {
		if let Some(web) = self.web() {
			web.with_page(|page| page.commit(text));
		}
	}

	/// Ends the composition without typing it, hiding it; what it was.
	fn unmark(&self) -> String {
		let ime = &self.ivars().ime;
		ime.selected.set(NSRange::new(0, 0));
		if let Some(preedit) = ime.preedit.borrow().as_ref() {
			preedit.setHidden(true);
		}
		ime.marked.take()
	}

	/// Types the composition as it stands, and has the input method forget
	/// it: the page is clicked or loses the keyboard, as Safari commits
	/// it then.
	fn finish_composition(&self) {
		let text = self.unmark();
		if text.is_empty() {
			return;
		}
		self.commit(&text);
		if let Some(context) = self.inputContext() {
			context.discardMarkedText();
		}
	}

	/// Asks the page where it edits, for the composition to show there.
	fn locate(&self) {
		let Some(web) = self.web() else {
			return;
		};
		let view = self.retain();
		web.with_page(|page| {
			page.caret(move |caret| {
				if let Some(caret) = caret {
					view.located(caret);
				}
			});
		});
	}

	/// The page says where it edits (`caret`, CSS px of its viewport).
	fn located(&self, caret: engine::Caret) {
		let Some(web) = self.web() else {
			return;
		};
		let page = web.present.borrow().page();
		let (width, height, _) = web.layout.get();
		let sx = page.w / f64::from(width.max(1));
		let sy = page.h / f64::from(height.max(1));
		let rect = NSRect::new(
			NSPoint::new(page.x + caret.x * sx, page.y + caret.y * sy),
			NSSize::new(0.0, caret.height * sy),
		);
		// The page's rectangle is in the app's view (none: in this one).
		let within = self.ivars().target.view();
		let rect = match within.as_deref() {
			Some(view) => self.convertRect_fromView(rect, Some(&**view)),
			None => rect,
		};
		let ime = &self.ivars().ime;
		ime.caret.set(rect);
		if self.composing() {
			self.show_preedit();
			if let Some(context) = self.inputContext() {
				context.invalidateCharacterCoordinates();
			}
		}
	}

	/// Shows the composition at the page's caret, in the size of its text,
	/// within the view.
	fn show_preedit(&self) {
		let ime = &self.ivars().ime;
		let marked = ime.marked.borrow();
		if marked.is_empty() {
			return;
		}
		let preedit = ime
			.preedit
			.borrow_mut()
			.get_or_insert_with(|| PagePreedit::new(self))
			.clone();
		let caret = ime.caret.get();
		// A line is 1.2 times its font's size.
		let size = (caret.size.height / 1.2).clamp(11.0, 40.0);
		preedit.show(&marked, ime.selected.get(), size);
		let fitted = preedit.frame().size;
		let bounds = self.bounds().size;
		let x = caret.origin.x.min(bounds.width - fitted.width).max(0.0);
		let y = (caret.origin.y + (caret.size.height - fitted.height) / 2.0)
			.min(bounds.height - fitted.height)
			.max(0.0);
		preedit.setFrameOrigin(NSPoint::new(x, y));
		preedit.setHidden(false);
	}

	/// Where the composition shows (else the page's caret), in screen
	/// coordinates: the input method's candidates open beside it.
	fn composition_screen_rect(&self) -> NSRect {
		let ime = &self.ivars().ime;
		let shown = ime
			.preedit
			.borrow()
			.as_ref()
			.filter(|preedit| !preedit.isHidden())
			.map(|preedit| preedit.frame());
		let local = shown.unwrap_or_else(|| ime.caret.get());
		let in_window = self.convertRect_toView(local, None);
		self
			.window()
			.map_or(NSRect::ZERO, |window| window.convertRectToScreen(in_window))
	}

	/// Carries out an Edit menu action in the page. Chosen with its key
	/// in a host process's page, the key goes to the page as any other:
	/// the page sees it first, then the engine's bindings run the command,
	/// on the system clipboard. Otherwise the page runs the command, and
	/// the engine in this process has the system clipboard stand in for its
	/// own.
	fn edit(&self, edit: Edit) {
		let Some(web) = self.web() else {
			return;
		};
		let command = match edit {
			Edit::Copy => c"Copy",
			Edit::Cut => c"Cut",
			Edit::Paste => c"Paste",
			Edit::SelectAll => c"SelectAll",
			Edit::Undo => c"Undo",
			Edit::Redo => c"Redo",
		};
		let key = NSApplication::sharedApplication(self.mtm())
			.currentEvent()
			.filter(|event| {
				event.r#type() == NSEventType::KeyDown
					&& event
						.modifierFlags()
						.contains(NSEventModifierFlags::Command)
			});
		web.with_page(|page| {
			if let Page::Agent(page) = page {
				if let Some(key) = key.as_deref().filter(|_| page.system_clipboard()) {
					self.press(key);
					return;
				}
				let edit = match edit {
					Edit::Copy => agent::Edit::Copy,
					Edit::Cut => agent::Edit::Cut,
					Edit::Paste => agent::Edit::Paste,
					Edit::SelectAll => agent::Edit::SelectAll,
					Edit::Undo => agent::Edit::Undo,
					Edit::Redo => agent::Edit::Redo,
				};
				page.edit(edit, Pasteboard);
				return;
			}
			let (Some(engine), Some(view)) = (Engine::loaded(), page.view()) else {
				return;
			};
			match edit {
				Edit::Paste => {
					let clip = clipboard::read();
					engine.stage_paste(&clip.text.unwrap_or_default(), clip.html.as_deref());
					view.edit(command);
				},
				Edit::Copy | Edit::Cut => {
					view.watch_copy(|text| {
						// `None`: nothing was selected, so the clipboard stays.
						if text.is_some() {
							clipboard::write(&ClipboardData { text, ..ClipboardData::default() });
						}
					});
					view.edit(command);
				},
				Edit::SelectAll | Edit::Undo | Edit::Redo => view.edit(command),
			}
		});
	}

	/// Shows `entries`, a menu of the page's own items (a Web Inspector's),
	/// at the pointer once the current callback returns; the item chosen
	/// goes back to the page.
	fn show_menu(&self, entries: Vec<agent::MenuEntry>) {
		let view = MainThreadBound::new(self.retain(), self.mtm());
		DispatchQueue::main().post(move || {
			let Some(mtm) = MainThreadMarker::new() else {
				return;
			};
			let view = view.into_inner(mtm);
			let Some(window) = view.window() else {
				return;
			};
			let menu = view.page_menu(&entries);
			let at = view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
			menu.popUpMenuPositioningItem_atLocation_inView(None, at, Some(&view));
		});
	}

	/// `entries` as a menu whose items send `stencilPageMenuItem:` here.
	fn page_menu(&self, entries: &[agent::MenuEntry]) -> Retained<NSMenu> {
		let mtm = self.mtm();
		let menu = NSMenu::new(mtm);
		menu.setAutoenablesItems(false);
		for entry in entries {
			let agent::MenuEntry::Item { id, label, enabled, checked, submenu } = entry else {
				menu.addItem(&NSMenuItem::separatorItem(mtm));
				continue;
			};
			let action = submenu.is_empty().then_some(sel!(stencilPageMenuItem:));
			// SAFETY: the view implements `stencilPageMenuItem:` taking the
			// sending NSMenuItem; the item references its target weakly.
			let item = unsafe {
				let item = NSMenuItem::initWithTitle_action_keyEquivalent(
					NSMenuItem::alloc(mtm),
					&NSString::from_str(label),
					action,
					&NSString::from_str(""),
				);
				let target: &AnyObject = self;
				item.setTarget(Some(target));
				item
			};
			item.setTag(*id as isize);
			item.setEnabled(*enabled);
			if let Some(checked) = checked {
				item.setState(if *checked {
					NSControlStateValueOn
				} else {
					NSControlStateValueOff
				});
			}
			if !submenu.is_empty() {
				item.setSubmenu(Some(&self.page_menu(submenu)));
			}
			menu.addItem(&item);
		}
		menu
	}

	/// Where the context menu the page asked for opens (the app's view
	/// points): at the pointer over the page, else in the page's middle
	/// (the Menu key).
	fn menu_at(&self, page: DRect) -> DVec2 {
		self
			.window()
			.zip(self.ivars().target.view())
			.map(|(window, app)| {
				let at = app.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
				DVec2 { x: at.x, y: at.y }
			})
			.filter(|&at| page.contains(at))
			.unwrap_or_else(|| page.center())
	}
}

/// The engines' held modifiers of `flags` (⌘ is their Super key).
const fn held(flags: NSEventModifierFlags) -> Held {
	let mods = input::modifiers(flags);
	Held { shift: mods.shift, ctrl: mods.secondary, alt: mods.alt, meta: mods.primary }
}

// --------------------------------------------------------------- views

/// The system clipboard, for a driven page's Edit commands and a host
/// process's.
struct Pasteboard;

impl Clipboard for Pasteboard {
	fn read(&self) -> ClipboardData {
		clipboard::read()
	}

	fn write(&self, data: &ClipboardData) {
		clipboard::write(data);
	}
}

// ---------------------------------------------------------- inspector

/// Where a page's [`Inspector`] is kept while it is open: in the page's
/// entry, which closes it with the page.
type InspectorSlot = Rc<RefCell<Option<Inspector>>>;

/// A host process's page's Web Inspector, in a window of its own. Its page
/// is the block the host made for the inspector, shown in the window as a
/// page is in the app's view. Closing the window closes the inspector;
/// dropping it closes both.
struct Inspector {
	/// The window.
	window:   Retained<NSWindow>,
	/// The inspector's page and its view, the window's content.
	web:      Rc<Web>,
	/// The window's delegate, kept here: the window does not retain it.
	#[expect(dead_code, reason = "held for the window, which only points at it")]
	delegate: Retained<InspectorDelegate>,
}

/// The window's first size (points).
const INSPECTOR_SIZE: NSSize = NSSize::new(1100.0, 720.0);

impl Inspector {
	/// A window titled `title` showing `inspected`, the Web Inspector of web
	/// view `id`, kept in `slot` while it is open.
	fn open(
		id: WebViewId,
		inspected: agent::Inspected,
		title: &str,
		slot: &InspectorSlot,
		mtm: MainThreadMarker,
	) -> Self {
		let style = NSWindowStyleMask::Titled
			| NSWindowStyleMask::Closable
			| NSWindowStyleMask::Miniaturizable
			| NSWindowStyleMask::Resizable;
		let content = NSRect::new(NSPoint::ZERO, INSPECTOR_SIZE);
		// SAFETY: created on the main thread; `releasedWhenClosed` is turned
		// off before anything else.
		let window = unsafe {
			NSWindow::initWithContentRect_styleMask_backing_defer(
				NSWindow::alloc(mtm),
				content,
				style,
				NSBackingStoreType::Buffered,
				false,
			)
		};
		// SAFETY: the window is kept (`Inspector::window`) and closed once.
		unsafe { window.setReleasedWhenClosed(false) };
		// Inspectors are recreated by their host; avoid AppKit encoding unused
		// restoration state.
		window.setRestorable(false);
		window.setTitle(&NSString::from_str(title));
		window.setMinSize(NSSize::new(480.0, 320.0));
		let view = PageView::open(Target::detached(id), true, mtm);
		window.setContentView(Some(&view));
		let rect = DRect { x: 0.0, y: 0.0, w: content.size.width, h: content.size.height };
		let web = web(id, view.clone(), rect, None, None);
		let cursor = {
			let view = view.clone();
			move |cursor| view.set_cursor(cursor)
		};
		let menus = {
			let view = view.clone();
			move |entries| view.show_menu(entries)
		};
		let page = inspected.page(closer(slot), sink(&web), cursor, menus);
		web.page.replace(Some(Page::Agent(page)));
		let delegate = InspectorDelegate::new(slot, mtm);
		window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
		window.center();
		window.makeKeyAndOrderFront(None);
		let responder: &NSResponder = &view;
		window.makeFirstResponder(Some(responder));
		let inspector = Self { window, web, delegate };
		inspector.relayout();
		inspector
	}

	/// Lays the inspector's page out for the window's content at its scale.
	fn relayout(&self) {
		let bounds = self.web.present.borrow().view.bounds();
		self.web.present.borrow_mut().page =
			DRect { x: 0.0, y: 0.0, w: bounds.size.width, h: bounds.size.height };
		self
			.web
			.relayout(&WebViewLook::default(), self.window.backingScaleFactor());
	}
}

impl Drop for Inspector {
	fn drop(&mut self) {
		self.web.close(Vec::new());
		self.window.setDelegate(None);
		self.window.close();
	}
}

/// What takes inspector `slot`'s window down once its page is lost (its
/// host ended): the window closes.
fn closer(slot: &InspectorSlot) -> Report {
	let slot = Rc::downgrade(slot);
	Box::new(move |event| {
		if matches!(event, WebViewEvent::Failed(_) | WebViewEvent::Gone(_)) {
			close_later(&slot);
		}
	})
}

/// Takes the inspector out of `slot` and closes it after the current
/// callback: what asks may be its own window or page.
fn close_later(slot: &Weak<RefCell<Option<Inspector>>>) {
	let (Some(slot), Some(mtm)) = (slot.upgrade(), MainThreadMarker::new()) else {
		return;
	};
	let Some(inspector) = slot.borrow_mut().take() else {
		return;
	};
	let inspector = MainThreadBound::new(inspector, mtm);
	DispatchQueue::main().post(move || {
		if let Some(mtm) = MainThreadMarker::new() {
			drop(inspector.into_inner(mtm));
		}
	});
}

define_class!(
	/// The delegate of an [`Inspector`]'s window: lays the page out when
	/// the window changes size or scale, and closes the inspector with it.
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `InspectorDelegate` does not implement `Drop`.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = Weak<RefCell<Option<Inspector>>>]
	struct InspectorDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for InspectorDelegate {}

	// SAFETY: the method signatures match `NSWindowDelegate`.
	unsafe impl NSWindowDelegate for InspectorDelegate {
		#[unsafe(method(windowDidResize:))]
		fn window_did_resize(&self, _notification: &NSNotification) {
			self.relayout();
		}

		#[unsafe(method(windowDidChangeBackingProperties:))]
		fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
			self.relayout();
		}

		#[unsafe(method(windowWillClose:))]
		fn window_will_close(&self, _notification: &NSNotification) {
			close_later(self.ivars());
		}
	}
);

impl InspectorDelegate {
	/// The delegate of the inspector kept in `slot`.
	fn new(slot: &InspectorSlot, mtm: MainThreadMarker) -> Retained<Self> {
		let this = mtm.alloc::<Self>().set_ivars(Rc::downgrade(slot));
		// SAFETY: `init` is NSObject's designated initializer.
		unsafe { msg_send![super(this), init] }
	}

	/// Lays the inspector's page out again, while it is open.
	fn relayout(&self) {
		if let Some(slot) = self.ivars().upgrade()
			&& let Ok(inspector) = slot.try_borrow()
			&& let Some(inspector) = inspector.as_ref()
		{
			inspector.relayout();
		}
	}
}

/// The state of web view `id`, whose page `view` shows at `rect` (view
/// points), its data kept in store directory `store` (`None`: a private
/// one) beside `family` (a proxied store's).
fn web(
	id: WebViewId,
	view: Retained<PageView>,
	rect: DRect,
	store: Option<String>,
	family: Option<String>,
) -> Rc<Web> {
	let web = Rc::new(Web {
		id,
		store,
		family,
		page: RefCell::new(None),
		present: RefCell::new(Presenter {
			view:   view.clone(),
			screen: view.ivars().screen.clone(),
			page:   rect,
			grab:   None,
			shown:  None,
			out:    HashMap::default(),
			handed: 0,
			kept:   None,
		}),
		visible: Cell::new(true),
		layout: Cell::new((0, 0, 0.0)),
		focused: Cell::new(false),
		#[cfg(feature = "webview-drive")]
		driver: RefCell::new(None),
		grabbing: RefCell::new(None),
	});
	view.ivars().web.replace(Rc::downgrade(&web));
	web
}

/// How long a web view made hidden (as the app makes them, until a frame
/// places them) keeps its page presented before it is first shown
/// ([`unplaced`]).
const UNPLACED: Duration = Duration::from_secs(1);

/// Whether `web`'s page runs (is presented): while it shows, or a script
/// drives it.
fn running(web: &Web) -> bool {
	#[cfg(feature = "webview-drive")]
	let driven = web.driver.borrow().is_some();
	#[cfg(not(feature = "webview-drive"))]
	let driven = false;
	web.visible.get() || driven
}

/// `web`, never shown yet, was hidden: its page stays presented a while
/// ([`UNPLACED`]), so the frames it draws before the app first places the
/// view (a frame after making it) are on screen as it shows, rather than
/// waiting for a presentation stopped and started again; still hidden then,
/// it stops as any hidden page does.
fn unplaced(web: &Rc<Web>, mtm: MainThreadMarker) {
	let web = MainThreadBound::new(Rc::downgrade(web), mtm);
	let stop = move || {
		let Some(mtm) = MainThreadMarker::new() else {
			return;
		};
		if let Some(web) = web.into_inner(mtm).upgrade()
			&& !web.visible.get()
		{
			web.with_page(|page| page.set_visible(running(&web)));
		}
	};
	let queued = DispatchTime::try_from(UNPLACED)
		.ok()
		.map(|when| DispatchQueue::main().post_after(when, stop));
	if !matches!(queued, Some(Ok(()))) {
		tracing::debug!("a hidden web view's page stays presented");
	}
}

/// One embedded web view.
struct Entry {
	/// Its page and where it shows.
	web:       Rc<Web>,
	/// Where it reports to.
	target:    Target,
	/// The container: shows the part of the page its clip leaves.
	frame:     Retained<WebFrame>,
	/// The page's box in `frame`.
	tilt:      Retained<NSView>,
	/// The view showing the frames, filling `tilt`.
	view:      Retained<PageView>,
	/// How it shows.
	look:      RefCell<WebViewLook>,
	/// `tilt`'s layer mask while its corners are uneven.
	corners:   RefCell<Option<Retained<CAShapeLayer>>>,
	/// `tilt`'s layer carries a transform of the page's own.
	tilted:    Cell<bool>,
	/// The address the page shows, else the one it was last asked to
	/// load: where a page opened again loads ([`Entry::reopen`]).
	address:   Rc<RefCell<String>>,
	/// The store it was made with.
	store:     KeptStore,
	/// The proxy it was made with.
	proxy:     Option<KeptProxy>,
	/// Its page's Web Inspector, while open in a window of its own.
	inspector: InspectorSlot,
	/// The app showed it once: it is placed.
	placed:    Cell<bool>,
}

/// What became of a web view whose engine failed its page
/// ([`Views::recover`]).
pub enum Recovery {
	/// Its page opened again in a new host, loading its address.
	Reopened,
	/// It left for the system's engine, to be made again there.
	Moved(Box<Moved>),
}

/// A web view leaving for the system's engine ([`Views::recover`]): what it
/// is made again with, and how it showed.
pub struct Moved {
	/// The address it loads.
	pub url:     String,
	/// Its rectangle (view points).
	pub rect:    DRect,
	/// How it showed.
	pub look:    WebViewLook,
	/// Shown by the app.
	pub visible: bool,
	/// It had the keyboard.
	pub focused: bool,
	/// Its place in the stacking (the ranks of [`Views::order`]).
	pub rank:    usize,
	/// The store it was made with.
	store:       KeptStore,
	/// The proxy it was made with.
	proxy:       Option<KeptProxy>,
}

impl Moved {
	/// The store it keeps its data in.
	pub fn store(&self) -> WebStore<'_> {
		self.store.get()
	}

	/// The proxy it loads through.
	pub fn proxy(&self) -> Option<WebProxy<'_>> {
		self.proxy.as_ref().map(KeptProxy::get)
	}
}

impl Entry {
	/// How the page's views are placed and styled.
	fn placement(&self) -> Placement<'_> {
		Placement {
			frame:   &self.frame,
			tilt:    &self.tilt,
			content: &self.view,
			rect:    self.web.present.borrow().page(),
			look:    &self.look,
			corners: &self.corners,
			tilted:  &self.tilted,
		}
	}

	/// Whether its page failed for its engine's sake, not the page's: none
	/// opened (no engine loaded, no host started), or its host ended. Not
	/// while something holds the page.
	fn engine_failed(&self) -> bool {
		self
			.web
			.page
			.try_borrow_mut()
			.is_ok_and(|page| match page.as_ref() {
				None => true,
				Some(Page::Agent(page)) => page.ended(),
				Some(_) => false,
			})
	}

	/// Opens a page of a new host in place of the one that failed, laid
	/// out, shown and focused as the view is, loading its address.
	///
	/// # Errors
	/// No host starts (ABKit was given up).
	fn reopen(&self) -> Result<(), String> {
		let page = open_hosted(&self.web, &self.target, &self.address)?;
		tracing::debug!(id = self.web.id.0, "web page reopened");
		let (width, height, scale) = self.web.layout.get();
		if width > 0 {
			page.resize(width, height, scale);
		}
		if self.look.borrow().offstage {
			self.offstage(&page, true);
		} else {
			page.set_visible(self.web.visible.get());
		}
		page.set_focused(self.web.focused.get());
		let url = self.address.borrow().clone();
		if !url.is_empty() && !resumed(&page) {
			page.load(&url);
		}
		drop(self.web.page.replace(Some(page)));
		Ok(())
	}

	/// An in-process engine must keep drawing for scripts. A hosted page
	/// runs without presenting, but stopping hands *all* its buffers back
	/// to the host. Retire the screen first and let the last GPU release
	/// finish the stop. Never read that presentation for a later still.
	fn offstage(&self, page: &Page, offstage: bool) {
		page.set_muted(offstage);
		if let Page::Agent(page) = page {
			let mut present = self.web.present.borrow_mut();
			let clear = offstage && present.shown.take().is_some();
			present.forget_gone();
			let unanswered = page.offstage(offstage, self.web.visible.get(), present.out.is_empty());
			drop(present);
			if clear {
				self
					.target
					.report(WebViewEvent::Frame(crate::WebFrame::new(WebPixels::Clear)));
			}
			if unanswered {
				self.target.report(WebViewEvent::SnapshotFailed);
			}
		}
	}

	/// Lays the page out for its rectangle and look at the window's scale.
	fn relayout(&self) {
		let scale = self
			.view
			.window()
			.map_or(1.0, |window| window.backingScaleFactor());
		self.web.relayout(&self.look.borrow(), scale);
	}

	/// Opens its host process's page's Web Inspector in a window of its
	/// own, or brings the one open to the front.
	fn inspect(&self, page: &agent::Page) {
		if let Some(inspector) = self.inspector.borrow().as_ref() {
			inspector.window.makeKeyAndOrderFront(None);
			return;
		}
		let (id, mtm) = (self.web.id, self.view.mtm());
		let title = format!("Web Inspector — {}", self.address.borrow());
		let slot = Rc::downgrade(&self.inspector);
		page.inspect(move |inspected| {
			// The page closed meanwhile, and its inspector with it; or an
			// earlier answer opened the window.
			let Some(slot) = slot.upgrade().filter(|slot| slot.borrow().is_none()) else {
				return;
			};
			match inspected {
				Ok(inspected) => {
					let inspector = Inspector::open(id, inspected, &title, &slot, mtm);
					drop(slot.borrow_mut().replace(inspector));
				},
				Err(why) => tracing::warn!(id = id.0, error = %why, "the Web Inspector did not open"),
			}
		});
	}

	/// Stops the page and takes its views out of the window, handing the
	/// keyboard back to the app's view; its Web Inspector closes.
	fn close(&self) {
		drop(self.inspector.take());
		focus(&self.view, &self.target, false);
		self.web.close(Vec::new());
		self.frame.removeFromSuperview();
	}
}

/// Gives `view` the keyboard (`on`), or hands it back to the app's view
/// when `view` has it.
fn focus(view: &PageView, target: &Target, on: bool) {
	let Some(window) = view.window() else {
		return;
	};
	let has = window.firstResponder().is_some_and(|responder| {
		std::ptr::eq(Retained::as_ptr(&responder).cast::<c_void>(), std::ptr::from_ref(view).cast())
	});
	if on && !has {
		let responder: &NSResponder = view;
		window.makeFirstResponder(Some(responder));
	} else if !on
		&& has
		&& let Some(app) = target.view()
	{
		let responder: &NSResponder = &app;
		window.makeFirstResponder(Some(responder));
	}
}

/// A window's web views drawn by WPE WebKit.
pub struct Views(Vec<Entry>);

impl Views {
	/// None yet.
	pub const fn new() -> Self {
		Self(Vec::new())
	}

	/// Web view `id`'s entry, while it exists.
	fn entry(&self, id: WebViewId) -> Option<&Entry> {
		self.0.iter().find(|entry| entry.web.id == id)
	}

	/// Whether web view `id` is one of these.
	pub fn has(&self, id: WebViewId) -> bool {
		self.entry(id).is_some()
	}

	/// Whether web view `id`'s page is a block of an `ABHost`.
	pub fn hosted(&self, id: WebViewId) -> bool {
		self
			.entry(id)
			.is_some_and(|entry| matches!(&*entry.web.page.borrow(), Some(Page::Agent(_))))
	}

	/// Embeds web view `id` loading `url` at `rect` in `view`, in front of
	/// the others, its data kept in `store` (through `proxy`: in the store
	/// of the proxy's realm beside it); a page that cannot exist reports
	/// why ([`WebViewEvent::Failed`]).
	pub fn create(
		&mut self,
		id: WebViewId,
		view: &StencilView,
		url: &str,
		rect: DRect,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
	) {
		let (kept_store, kept_proxy) = (KeptStore::of(store), proxy.map(KeptProxy::of));
		let proxied = proxy.and_then(|proxy| engine::proxied_name(store, proxy));
		let (store, family) = match &proxied {
			Some(name) => (WebStore::Named(name), engine::store_dir(store)),
			None => (store, None),
		};
		let target = Target::new(id, view);
		let frame = WebFrame::open(view);
		let tilt = NSView::initWithFrame(view.mtm().alloc(), NSRect::ZERO);
		tilt.setWantsLayer(true);
		frame.addSubview(&tilt);
		let page_view = PageView::open(target.clone(), false, view.mtm());
		tilt.addSubview(&page_view);
		let rank = self
			.0
			.iter()
			.map(|entry| entry.frame.ivars().rank.get() + 1)
			.max()
			.unwrap_or(0);
		frame.ivars().rank.set(rank);
		let web = web(id, page_view.clone(), rect, engine::store_dir(store), family);
		let entry = Entry {
			web: Rc::clone(&web),
			target: target.clone(),
			frame,
			tilt,
			view: page_view,
			look: RefCell::new(WebViewLook::default()),
			corners: RefCell::new(None),
			tilted: Cell::new(false),
			address: Rc::new(RefCell::new(url.to_owned())),
			store: kept_store,
			proxy: kept_proxy,
			inspector: InspectorSlot::default(),
			placed: Cell::new(false),
		};
		entry.placement().arrange(|_| {});
		entry.placement().restyle();
		let address = Rc::clone(&entry.address);
		self.0.push(entry);
		let page = match open(&web, &target, &address, store, proxy) {
			Ok(page) => page,
			Err(why) => {
				tracing::warn!(error = %why, "cannot create a web page");
				target.report(WebViewEvent::Failed(why));
				return;
			},
		};
		let resumed = resumed(&page);
		tracing::debug!(
			id = id.0,
			count = self.0.len(),
			store = store.kind(),
			resumed,
			"web view created"
		);
		web.page.replace(Some(page));
		if let Some(entry) = self.entry(id) {
			entry.relayout();
		}
		if !url.is_empty() && !resumed {
			web.with_page(|page| page.load(url));
		}
	}

	/// Moves web view `id` to `rect` and, with `look`, restyles it, in one
	/// arrangement.
	pub fn update(&self, id: WebViewId, rect: DRect, look: Option<&WebViewLook>) {
		let Some(entry) = self.entry(id) else {
			return;
		};
		let mut placed = {
			let mut present = entry.web.present.borrow_mut();
			std::mem::replace(&mut present.page, rect) != rect
		};
		if let Some(look) = look {
			let mut old = entry.look.borrow_mut();
			if old.offstage != look.offstage {
				entry
					.web
					.with_page(|page| entry.offstage(page, look.offstage));
			}
			placed |= old.clip != look.clip
				|| old.size != look.size
				|| old.transform != look.transform
				|| old.zoom != look.zoom;
			old.clone_from(look);
			entry.target.set_escapes(look.escapes);
			entry.view.ivars().pinch_to_page.set(look.pinch_to_page);
		} else if !placed {
			return;
		}
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		if placed {
			entry.placement().arrange(|_| {});
		}
		if look.is_some() {
			entry.placement().restyle();
		}
		CATransaction::commit();
		entry.relayout();
	}

	/// Stacks the web views in `order` (back to front); ones it leaves out
	/// go behind, in their current order.
	pub fn order(&self, view: &StencilView, order: &[WebViewId]) {
		for entry in &self.0 {
			let at = order.iter().position(|id| *id == entry.web.id);
			entry.frame.ivars().rank.set(at.map_or_default(|at| at + 1));
		}
		// SAFETY: the comparator only reads ranks of the view's own subviews.
		unsafe { view.sortSubviewsUsingFunction_context(by_rank, std::ptr::null_mut()) };
	}

	/// Shows or hides web view `id` (a hidden one gives up focus). A driven
	/// page draws on while hidden: its scripts wait for its frames; so does
	/// one hidden before it ever showed, a while ([`unplaced`]).
	pub fn set_visible(&self, id: WebViewId, visible: bool) {
		let Some(entry) = self.entry(id) else {
			return;
		};
		if entry.web.visible.replace(visible) == visible {
			return;
		}
		if !visible {
			focus(&entry.view, &entry.target, false);
		}
		entry.frame.setHidden(!visible);
		if visible {
			entry.placed.set(true);
		} else if !entry.placed.get() {
			unplaced(&entry.web, entry.view.mtm());
			return;
		}
		entry
			.web
			.with_page(|page| page.set_visible(running(&entry.web)));
	}

	/// Loads `url` in web view `id`.
	pub fn navigate(&self, id: WebViewId, url: &str) {
		if let Some(entry) = self.entry(id) {
			url.clone_into(&mut entry.address.borrow_mut());
			entry.web.with_page(|page| page.load(url));
		}
	}

	/// Moves web view `id` through its history, reloads or stops it.
	pub fn go(&self, id: WebViewId, nav: WebNav) {
		if let Some(entry) = self.entry(id) {
			entry.web.with_page(|page| page.go(nav));
		}
	}

	/// Carries Edit command `command` (Undo, Redo, Cut, Copy, Paste, Select
	/// All) out in web view `id`'s page, as its Edit menu item does: a row
	/// of the context menu the page asked for. Other commands do nothing.
	pub fn edit(&self, id: WebViewId, command: EditCommand) {
		if let (Some(entry), Some(edit)) = (self.entry(id), Edit::of(command)) {
			entry.view.edit(edit);
		}
	}

	/// Recovers web view `id` after its page reported a failure, when the
	/// failure was its engine's ([`Entry::engine_failed`]): while ABKit is
	/// usable the page opens again in a new host, else the view leaves for
	/// the system's engine. `None` for any other failure (a page that did
	/// not load), which is the app's to hear.
	pub fn recover(&mut self, id: WebViewId) -> Option<Recovery> {
		let at = self.0.iter().position(|entry| entry.web.id == id)?;
		let entry = &self.0[at];
		if !entry.engine_failed() {
			return None;
		}
		if drawn() == Drawn::Agent && agent::verdict().is_none() {
			match entry.reopen() {
				Ok(()) => return Some(Recovery::Reopened),
				Err(why) => tracing::warn!(error = %why, "cannot reopen a web page"),
			}
		}
		let entry = self.0.remove(at);
		// Closing hands the keyboard back.
		let focused = entry.web.focused.get();
		entry.close();
		tracing::info!(id = id.0, "a web view moves to the system's engine");
		Some(Recovery::Moved(Box::new(Moved {
			url: entry.address.take(),
			rect: entry.web.present.borrow().page(),
			look: entry.look.take(),
			visible: entry.web.visible.get(),
			focused,
			rank: entry.frame.ivars().rank.get(),
			store: entry.store,
			proxy: entry.proxy,
		})))
	}

	/// Gives web view `id` the keyboard, or hands it back to the app's view.
	pub fn focus(&self, id: WebViewId, on: bool) {
		if let Some(entry) = self.entry(id) {
			focus(&entry.view, &entry.target, on);
		}
	}

	/// Reports a still of web view `id`'s frame ([`WebViewEvent::Snapshot`]),
	/// or that there is none ([`WebViewEvent::SnapshotFailed`]): before the
	/// first frame, and until the next one after a hosted page was offstage.
	/// Offstage a hosted page draws a fresh frame on demand instead.
	pub fn snapshot(&self, id: WebViewId) {
		let Some(entry) = self.entry(id) else {
			return;
		};
		if let Some(Page::Agent(page)) = entry.web.page.borrow().as_ref()
			&& page.snapshot_offstage()
		{
			return;
		}
		let still = entry.web.present.borrow().snapshot();
		entry
			.target
			.report(still.map_or(WebViewEvent::SnapshotFailed, WebViewEvent::Snapshot));
	}

	/// Opens web view `id`'s Web Inspector: a host process's page's in a
	/// window of its own (`None`), else says where it is (WPE WebKit in this
	/// process inspects pages through its server). `None` without such a
	/// view or a page.
	pub fn inspect(&self, id: WebViewId) -> Option<WebInspector> {
		let entry = self.entry(id)?;
		let page = entry.web.page.try_borrow().ok()?;
		match page.as_ref()? {
			Page::Agent(page) if page.inspectable() => {
				entry.inspect(page);
				None
			},
			page => page.inspect(),
		}
	}

	/// Readies `store` for a page about to load `url` (a private store,
	/// whose pages each have their own, is not): the host process connects
	/// to its server ([`agent::Host::warm`], starting the host when none
	/// runs), the engine in this process connects or looks the host up once
	/// it is loaded ([`Engine::warm`]). `WKWebView` offers apps no
	/// connecting ahead of a page: nothing for the system's.
	pub fn warm(store: WebStore<'_>, url: &str) {
		let Some(dir) = engine::store_dir(store) else {
			return;
		};
		match drawn() {
			Drawn::System => {},
			Drawn::Wpe => {
				if let Some(engine) = Engine::loaded() {
					engine.warm(&dir, url);
				}
			},
			Drawn::Agent if agent::verdict().is_none() => match agent_host() {
				Ok(host) => host.warm(&dir, url),
				Err(why) => tracing::debug!(reason = why, "no web host to warm"),
			},
			Drawn::Agent => {},
		}
	}

	/// Erases every cookie, storage and cache entry of `store` and of the
	/// proxied stores beside it this window's pages keep theirs in (nothing
	/// for a private one), then reloads this window's pages keeping their
	/// data there. Before any page loaded the engine, the store's
	/// directories are removed; nothing in a process WPE WebKit never draws
	/// for ([`enabled`]).
	pub fn clear(&self, store: WebStore<'_>) {
		if drawn() == Drawn::System {
			return;
		}
		let Some(dir) = engine::store_dir(store) else {
			return;
		};
		let hosted = drawn() == Drawn::Agent;
		let Some(eraser) = Eraser::running(hosted) else {
			Eraser::remove(hosted, &dir);
			return;
		};
		let mut dirs = vec![dir.clone()];
		for own in self
			.0
			.iter()
			.filter(|entry| entry.web.family.as_ref() == Some(&dir))
			.filter_map(|entry| entry.web.store.clone())
		{
			if !dirs.contains(&own) {
				dirs.push(own);
			}
		}
		for dir in dirs {
			let pages: Vec<Weak<Web>> = self
				.0
				.iter()
				.filter(|entry| entry.web.store.as_ref() == Some(&dir))
				.map(|entry| Rc::downgrade(&entry.web))
				.collect();
			tracing::debug!(pages = pages.len(), "erasing website data");
			let reload = move || {
				for web in pages.iter().filter_map(Weak::upgrade) {
					web.with_page(|page| page.go(WebNav::Reload));
				}
			};
			eraser.clear(&dir, reload);
		}
	}

	/// Runs `op` on web view `id`'s page (driven from its first call on);
	/// `None` when the answer follows as [`WebViewEvent::Answer`].
	#[cfg(feature = "webview-drive")]
	pub fn call(&self, id: WebViewId, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		let Some(entry) = self.entry(id) else {
			return Some(Err(format!("no web view {}", id.0)));
		};
		let web = &entry.web;
		// A host process's page is the host's to drive.
		if let Ok(page) = web.page.try_borrow()
			&& let Some(Page::Agent(page)) = page.as_ref()
		{
			return page.call(call, op, Pasteboard);
		}
		let Some(engine) = Engine::loaded() else {
			return Some(Err(stencil_i18n::tr!("web_error.no_engine").into_owned()));
		};
		if web.driver.borrow().is_none() {
			let target = entry.target.clone();
			let report = move |event| target.report(event);
			let Some(driver) = drive::Driver::new(engine, web, Pasteboard, report) else {
				tracing::warn!(id = id.0, "cannot start driving a web view");
				return Some(Err(stencil_i18n::tr!("web_error.not_loaded").into_owned()));
			};
			web.driver.replace(Some(driver));
			if !web.visible.get() {
				web.with_page(|page| page.set_visible(true));
			}
		}
		let driver = web.driver.borrow();
		driver.as_ref().and_then(|driver| driver.call(call, op))
	}

	/// Removes web view `id`.
	pub fn destroy(&mut self, id: WebViewId) {
		if let Some(at) = self.0.iter().position(|entry| entry.web.id == id) {
			self.0.swap_remove(at).close();
			tracing::debug!(id = id.0, count = self.0.len(), "web view destroyed");
		}
	}
}

impl Drop for Views {
	fn drop(&mut self) {
		for entry in self.0.drain(..) {
			entry.close();
		}
	}
}

/// A page for `web` keeping its data in `store` and loading through
/// `proxy` when given, reporting to `target` and the address it shows to
/// `address`: the engine's in this process (loaded, and its main context
/// pumped, with the first), or a block of the host process
/// ([`open_hosted`]).
fn open(
	web: &Rc<Web>,
	target: &Target,
	address: &Rc<RefCell<String>>,
	store: WebStore<'_>,
	proxy: Option<WebProxy<'_>>,
) -> Result<Page, String> {
	if drawn() == Drawn::Agent {
		if proxy.is_some() {
			tracing::warn!("ABHost cannot proxy a page; it loads directly");
		}
		return open_hosted(web, target, address);
	}
	let caps = Caps { clock: MainThreadMarker::new().and_then(clock) };
	let engine = Engine::get(caps)?;
	Pump::start(engine.glib(), || DispatchQueue::main().post(Pump::ready));
	engine.page(store, proxy, report(web, target, address), sink(web))
}

/// A block of the host process for `web`, keeping its data in `web`'s
/// store, reporting to `target` and the address it shows to `address` (the
/// one it is made for: a parked page showing it is taken up,
/// [`agent::Host::page`]): the host starts with the first page when it did
/// not start ahead ([`start_ahead`]), and again with the first after it
/// ended.
fn open_hosted(
	web: &Rc<Web>,
	target: &Target,
	address: &Rc<RefCell<String>>,
) -> Result<Page, String> {
	let host = agent_host()?;
	let cursor = {
		let view = web.present.borrow().view.clone();
		move |cursor| view.set_cursor(cursor)
	};
	let url = address.borrow().clone();
	host
		.page(web.store.as_deref(), &url, report(web, target, address), sink(web), cursor)
		.map(Page::Agent)
}

/// Whether `page` is a host process's parked page taken up showing the
/// address its web view was made for ([`agent::Page::resumed`]): loading
/// that would reload it.
fn resumed(page: &Page) -> bool {
	matches!(page, Page::Agent(page) if page.resumed())
}

/// What the app's host process runs with: the display's clock, and its
/// threads' news drained on the main queue.
fn agent_caps() -> (Caps, Wake) {
	let caps = Caps { clock: MainThreadMarker::new().and_then(clock) };
	(caps, Wake::new(|| DispatchQueue::main().post(agent::drain)))
}

/// The app's host process, started when none runs ([`agent::Host::get`]),
/// ticked by the display's clock and drained on the main queue.
fn agent_host() -> Result<Rc<agent::Host>, String> {
	let (caps, wake) = agent_caps();
	agent::Host::get(caps, wake)
}

/// How long after the launch turned interactive the host process starts
/// ahead of the first page ([`start_ahead`]): the launch's own work (the
/// windows' restored content, their first frames) goes first.
const START_AHEAD: Duration = Duration::from_secs(1);

/// The launch turned interactive: once, a moment later ([`START_AHEAD`]),
/// the host process starts ahead of the first page with blocks ready for
/// the pages to come ([`agent::start_ahead`]), when the app shows web views
/// (it set their policy, [`crate::set_webview_policy`]) and they are a host
/// process's ([`enabled`]; the start is skipped once ABKit was given up).
/// The first page then needs no process started, and no block opened.
pub fn start_ahead() {
	static ONCE: Once = Once::new();
	if !crate::webview::policy_set() || drawn() != Drawn::Agent {
		return;
	}
	ONCE.call_once(|| {
		let Ok(when) = DispatchTime::try_from(START_AHEAD) else {
			return;
		};
		let queued = DispatchQueue::main().post_after(when, || {
			if enabled() {
				let (caps, wake) = agent_caps();
				agent::start_ahead(caps, wake);
			}
		});
		if let Err(error) = queued {
			tracing::debug!(?error, "the web host does not start ahead");
		}
	});
}

/// Where `web`'s page reports: `target`, the address it shows kept in
/// `address` on the way, and the context menu it asks for placed at the
/// pointer.
fn report(web: &Rc<Web>, target: &Target, address: &Rc<RefCell<String>>) -> Report {
	let (web, target, address) = (Rc::downgrade(web), target.clone(), Rc::clone(address));
	Box::new(move |mut event| {
		match &mut event {
			WebViewEvent::Url(url) if !url.is_empty() => url.clone_into(&mut address.borrow_mut()),
			WebViewEvent::ContextMenu(menu) => {
				if let Some(web) = web.upgrade() {
					let present = web.present.borrow();
					menu.at = present.view.menu_at(present.page()).as_vec2();
				}
			},
			_ => {},
		}
		target.report(event);
	})
}

/// Where `web`'s frames go: its presenter, then its page for what the
/// presenter asks back, then the app for the pixels it draws.
fn sink(web: &Rc<Web>) -> Sink {
	let (screen, target) = {
		let present = web.present.borrow();
		(present.screen(), present.view.ivars().target.clone())
	};
	let web = Rc::downgrade(web);
	let gone = web.clone();
	Sink {
		frame: Box::new(move |frame| {
			let Some(strong) = web.upgrade() else {
				return;
			};
			let (effects, pixels) = strong.present.borrow_mut().frame(frame, &web);
			strong.apply(effects);
			if let Some(pixels) = pixels {
				target.report(WebViewEvent::Frame(crate::WebFrame::new(pixels)));
			}
		}),
		gone: Box::new(move |key| {
			if let Some(web) = gone.upgrade() {
				web.present.borrow_mut().gone(key);
			}
		}),
		screen,
	}
}

/// Outcome of one `magnifyWithEvent:` step on [`PageView`].
enum PinchOutcome {
	/// Forward the gesture to `super` so the host view handles page/app zoom.
	Forward,
	/// Consume the gesture in the WPE page, optionally dispatching a Ctrl+wheel
	/// scroll input to the page.
	Consume(Option<Input>),
}

/// Decides whether [`PageView`] owns a trackpad pinch step and builds the
/// page-level Ctrl+wheel [`Input::Scroll`] for WPE WebKit.
///
/// Ownership latches at `Began` and clears at `Ended`/`Cancelled` so toggling
/// `pinch_to_page` mid-gesture never splits a gesture between page and host.
fn pinch_input(
	pinch_to_page: bool,
	has_web: bool,
	pinching: &mut bool,
	phase: NSEventPhase,
	magnification: f64,
	at: DVec2,
	scale: f64,
) -> PinchOutcome {
	let owned = if phase.contains(NSEventPhase::Began) {
		let take = pinch_to_page && has_web;
		*pinching = take;
		take
	} else if phase.intersects(NSEventPhase::Ended | NSEventPhase::Cancelled) {
		std::mem::replace(pinching, false)
	} else {
		*pinching
	};
	if !owned {
		return PinchOutcome::Forward;
	}
	if !phase.intersects(NSEventPhase::Began | NSEventPhase::Changed) || !has_web {
		return PinchOutcome::Consume(None);
	}
	let dy = crate::conventions::magnification_wheel(magnification);
	if dy == 0.0 || scale <= 0.0 {
		return PinchOutcome::Consume(None);
	}
	PinchOutcome::Consume(Some(Input::Scroll {
		x:    at.x,
		y:    at.y,
		dx:   0.0,
		dy:   dy * scale,
		held: Held { ctrl: true, ..Held::default() },
		step: WheelStep::Gesture,
	}))
}

#[cfg(test)]
mod wheel_tests {
	use objc2_app_kit::NSEventPhase as P;

	use super::{DVec2, Input, PinchOutcome, WheelStep as W, pinch_input, wheel_steps};

	#[test]
	fn scroll_phases_map_to_wheel_steps() {
		let none = P::empty();
		assert_eq!(wheel_steps(P::MayBegin, none, false), &[] as &[W]);
		assert_eq!(wheel_steps(none, none, true), &[W::Notch]);
		assert_eq!(wheel_steps(P::Changed, none, true), &[W::Gesture]);
		assert_eq!(wheel_steps(P::Ended, none, false), &[W::End]);
		assert_eq!(wheel_steps(P::Cancelled, none, true), &[W::Gesture, W::End]);
		assert_eq!(wheel_steps(none, P::Changed, true), &[W::Gesture]);
		assert_eq!(wheel_steps(none, P::Ended, false), &[W::End]);
	}

	#[test]
	fn pinch_input_forwards_when_disabled_or_detached() {
		let mut pinching = false;
		let at = DVec2::new(120.0, 240.0);
		assert!(matches!(
			pinch_input(false, true, &mut pinching, P::Began, 0.25, at, 2.0),
			PinchOutcome::Forward
		));
		assert!(!pinching);
		assert!(matches!(
			pinch_input(false, true, &mut pinching, P::Changed, 0.25, at, 2.0),
			PinchOutcome::Forward
		));
		assert!(matches!(
			pinch_input(false, true, &mut pinching, P::Ended, 0.0, at, 2.0),
			PinchOutcome::Forward
		));

		assert!(matches!(
			pinch_input(true, false, &mut pinching, P::Began, 0.25, at, 2.0),
			PinchOutcome::Forward
		));
		assert!(!pinching);
	}

	#[test]
	fn pinch_input_emits_signed_ctrl_wheel_at_pointer_and_latches_phase() {
		let mut pinching = false;
		let at = DVec2::new(320.0, 180.0);

		// Began with zero magnification latches ownership without emitting
		// scroll.
		assert!(matches!(
			pinch_input(true, true, &mut pinching, P::Began, 0.0, at, 2.0),
			PinchOutcome::Consume(None)
		));
		assert!(pinching);

		// Positive magnification (pinch out / zoom in) -> negative dy * scale
		// with Held::CTRL.
		let expected_in = crate::conventions::magnification_wheel(0.25) * 2.0;
		assert!(expected_in < 0.0);
		match pinch_input(true, true, &mut pinching, P::Changed, 0.25, at, 2.0) {
			PinchOutcome::Consume(Some(Input::Scroll { x, y, dx, dy, held, step })) => {
				assert_eq!((x, y, dx), (320.0, 180.0, 0.0));
				assert!((dy - expected_in).abs() < 1e-9);
				assert!(held.ctrl && !held.shift && !held.alt && !held.meta);
				assert_eq!(step, W::Gesture);
			},
			_ => panic!("expected signed zoom-in Ctrl+wheel input"),
		}

		// Toggling pinch_to_page off mid-gesture keeps ownership until Ended.
		let expected_out = crate::conventions::magnification_wheel(-0.2) * 2.0;
		assert!(expected_out > 0.0);
		match pinch_input(false, true, &mut pinching, P::Changed, -0.2, at, 2.0) {
			PinchOutcome::Consume(Some(Input::Scroll { x, y, dx, dy, held, step })) => {
				assert_eq!((x, y, dx), (320.0, 180.0, 0.0));
				assert!((dy - expected_out).abs() < 1e-9);
				assert!(held.ctrl);
				assert_eq!(step, W::Gesture);
			},
			_ => panic!("expected signed zoom-out Ctrl+wheel input while latched"),
		}

		// Ended consumes without emitting WheelStep::End and releases latch.
		assert!(matches!(
			pinch_input(false, true, &mut pinching, P::Ended, 0.0, at, 2.0),
			PinchOutcome::Consume(None)
		));
		assert!(!pinching);

		// Next gesture observes pinch_to_page == false and forwards to host view.
		assert!(matches!(
			pinch_input(false, true, &mut pinching, P::Began, 0.1, at, 2.0),
			PinchOutcome::Forward
		));
	}
}

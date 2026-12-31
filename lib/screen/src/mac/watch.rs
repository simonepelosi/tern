//! What the stream does not carry: the pointer (its shape, from
//! `NSCursor.currentSystemCursor`, and its position) and changes to the
//! display layout. A thread polls both about 30 times a second and tells the
//! [`Sink`] only what changed; Quartz's display reconfiguration callback
//! wakes it to report a layout change at once.

use std::{
	ffi::c_void,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	thread::JoinHandle,
	time::Duration,
};

use flume::RecvTimeoutError;
use objc2::{
	AnyThread,
	rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{NSBitmapImageRep, NSCursor, NSImage};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGColorSpace, CGContext, CGDirectDisplayID, CGDisplayBounds,
	CGDisplayChangeSummaryFlags, CGDisplayCopyDisplayMode, CGDisplayMode,
	CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
	CGEvent, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use parking_lot::Mutex;
use stencil_color::PremulRgba8;
use stencil_thread::{Builder, Qos};

use super::{Geometry, active_displays, px};
use crate::{Failure, FailureKind, proto::Cursor, source::Sink};

/// How often the pointer is looked at.
const TICK: Duration = Duration::from_millis(33);

/// Ticks between two looks at the display layout without a callback.
const LAYOUT_TICKS: u32 = 30;

/// Follows the pointer and the display layout for one session. Dropping it
/// unregisters its callback and stops its thread before it returns.
pub struct Watch {
	/// Stops the thread (by sending or by being dropped).
	stop:   Option<flume::Sender<()>>,
	/// The thread.
	thread: Option<JoinHandle<()>>,
	/// Its registration with the reconfiguration callback.
	token:  usize,
}

/// Whether `NSCursor.currentSystemCursor` tells the pointer's shape here
/// (macOS may stop answering it); when it does not, frames draw the pointer.
pub fn cursor_supported() -> bool {
	autoreleasepool(|_| {
		#[expect(deprecated, reason = "the only public way to read another process's pointer shape")]
		NSCursor::currentSystemCursor().is_some()
	})
}

impl Watch {
	/// Starts watching `display` (at `geometry`) for `sink`; `shapes`: the
	/// pointer's shape is sent as [`Cursor`]s, else frames draw it.
	///
	/// # Errors
	///
	/// [`FailureKind::Other`] when the thread cannot start.
	pub fn start(
		display: CGDirectDisplayID,
		geometry: Geometry,
		shapes: bool,
		sink: Sink,
	) -> Result<Self, Failure> {
		let poke = Arc::new(AtomicBool::new(false));
		let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
		POKES.lock().push((token, poke.clone()));
		// SAFETY: the callback only reads its token (an integer, not a
		// pointer) and is removed in `Drop` with the same pair.
		let error = unsafe {
			CGDisplayRegisterReconfigurationCallback(
				Some(reconfigured),
				std::ptr::without_provenance_mut(token),
			)
		};
		if error != CGError::Success {
			tracing::debug!(error = error.0, "no display reconfiguration callback");
		}
		let (stop, stopped) = flume::bounded(1);
		// Unregisters again if the thread cannot start.
		let mut watch = Self { stop: Some(stop), thread: None, token };
		let thread = Builder::new("mac-screen-watch", Qos::User)
			.spawn(move || run(display, geometry, shapes, &sink, &stopped, &poke))
			.map_err(|error| {
				Failure::new(
					FailureKind::Other,
					stencil_i18n::tr!("mac.follow_pointer", error = stencil_i18n::Arg::display(&error)),
				)
			})?;
		watch.thread = Some(thread);
		Ok(watch)
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		// SAFETY: the pair registered in `start`.
		unsafe {
			CGDisplayRemoveReconfigurationCallback(
				Some(reconfigured),
				std::ptr::without_provenance_mut(self.token),
			);
		}
		POKES.lock().retain(|(token, _)| *token != self.token);
		drop(self.stop.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Each running watch's token and the flag that wakes it.
static POKES: Mutex<Vec<(usize, Arc<AtomicBool>)>> = parking_lot::const_mutex(Vec::new());

/// The next watch's token.
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);

/// Quartz's display reconfiguration callback: once a change completed,
/// the watch with this token reports the layout.
unsafe extern "C-unwind" fn reconfigured(
	_display: CGDirectDisplayID,
	flags: CGDisplayChangeSummaryFlags,
	token: *mut c_void,
) {
	if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
		return;
	}
	let token = token.addr();
	if let Some((_, poke)) = POKES.lock().iter().find(|(id, _)| *id == token) {
		poke.store(true, Ordering::Relaxed);
	}
}

/// The watch's thread: until `stop` closes, sends the pointer's position
/// and shape when they change, and the layout when a callback pokes or a
/// periodic look finds it changed.
fn run(
	display: CGDirectDisplayID,
	geometry: Geometry,
	shapes: bool,
	sink: &Sink,
	stop: &flume::Receiver<()>,
	poke: &AtomicBool,
) {
	let mut at = None;
	let mut shape = None;
	let mut layout = Layout::now();
	let mut tick = 0_u32;
	if !shapes {
		sink.cursor(None);
	}
	loop {
		match stop.recv_timeout(TICK) {
			Err(RecvTimeoutError::Timeout) => {},
			_ => return,
		}
		let _span = tracing::trace_span!("screen_watch").entered();
		autoreleasepool(|_| {
			let now = pointer(display, geometry.scale);
			if at != Some(now) {
				at = Some(now);
				sink.cursor_at(now.x, now.y);
			}
			if shapes {
				let now = cursor_shape(geometry.scale);
				if shape.as_ref() != Some(&now) {
					sink.cursor(now.clone());
					shape = Some(now);
				}
			}
		});
		tick = tick.wrapping_add(1);
		let poked = poke.swap(false, Ordering::Relaxed);
		if poked || tick.is_multiple_of(LAYOUT_TICKS) {
			let now = Layout::now();
			if poked || now != layout {
				layout = now;
				sink.displays_changed();
			}
		}
	}
}

/// Where the pointer is, in `display`'s px (outside its size when the
/// pointer is on another display).
fn pointer(display: CGDirectDisplayID, scale: f64) -> stencil_math::Vec2 {
	let event = CGEvent::new(None);
	let at = CGEvent::location(event.as_deref());
	let origin = CGDisplayBounds(display).origin;
	let at = stencil_math::DVec2::new(at.x, at.y);
	let origin = stencil_math::DVec2::new(origin.x, origin.y);
	((at - origin) * scale).as_vec2()
}

/// The system pointer's shape at `scale` px per point; `None` when macOS
/// does not tell it (hidden, or no answer).
fn cursor_shape(scale: f64) -> Option<Cursor> {
	#[expect(deprecated, reason = "the only public way to read another process's pointer shape")]
	let cursor = NSCursor::currentSystemCursor()?;
	let image = cursor.image();
	let size = image.size();
	let (width, height) = (px(size.width * scale), px(size.height * scale));
	if width == 0 || height == 0 {
		return None;
	}
	let picture = cursor_bitmap(&image, width, height)?;
	let (columns, rows) = (width as usize, height as usize);
	let mut premul = vec![PremulRgba8::default(); columns * rows];
	// SAFETY: an immutable CoreGraphics color-space name constant.
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
	let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
	// SAFETY: `premul` holds `rows` rows of `columns × 4` bytes and outlives
	// the context, which is dropped before `premul` is read.
	let context = unsafe {
		CGBitmapContextCreate(
			premul.as_mut_ptr().cast(),
			columns,
			rows,
			8,
			columns * 4,
			Some(&space),
			info,
		)
	}?;
	let bounds =
		CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(f64::from(width), f64::from(height)));
	CGContext::draw_image(Some(&context), bounds, Some(&picture));
	drop(context);
	let hotspot = cursor.hotSpot();
	Some(Cursor {
		width,
		height,
		hotspot: [px(hotspot.x * scale).min(width - 1), px(hotspot.y * scale).min(height - 1)],
		rgba: premul
			.iter()
			.flat_map(|pixel| pixel.unpremultiply().0)
			.collect(),
	})
}

/// `image`'s bitmap nearest `width`×`height` pixels.
///
/// Takes a bitmap representation's `CGImage` instead of asking `NSImage` for
/// a proposed rect: `CGImageForProposedRect_context_hints:` checks the process
/// in with Launch Services as the app, and the session daemon hosts screen
/// sharing too (so it must stay out of Launch Services, as `display_name` in
/// `mac/mod.rs` explains). Cursor images carry 1× and 2× bitmap
/// representations; the one whose pixels match the display's scale is used,
/// else the nearest. A TIFF representation covers other image storage.
fn cursor_bitmap(image: &NSImage, width: u32, height: u32) -> Option<Retained<CGImage>> {
	let (want_w, want_h) = (isize::try_from(width).ok()?, isize::try_from(height).ok()?);
	let mut best: Option<(isize, Retained<CGImage>)> = None;
	for rep in image.representations().iter() {
		let Ok(bitmap) = rep.downcast::<NSBitmapImageRep>() else {
			continue;
		};
		let Some(picture) = bitmap.CGImage() else {
			continue;
		};
		let distance = (bitmap.pixelsWide() - want_w).abs() + (bitmap.pixelsHigh() - want_h).abs();
		if best.as_ref().is_none_or(|(nearest, _)| distance < *nearest) {
			best = Some((distance, picture));
		}
	}
	if let Some((_, picture)) = best {
		return Some(picture);
	}
	let data = image.TIFFRepresentation()?;
	let bitmap = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &data)?;
	bitmap.CGImage()
}

/// The active displays, where they are and their modes' sizes: a change
/// is a layout change.
#[derive(Debug, PartialEq)]
struct Layout(Vec<(CGDirectDisplayID, stencil_math::DRect, [usize; 2])>);

impl Layout {
	/// The layout now.
	fn now() -> Self {
		Self(
			active_displays()
				.into_iter()
				.map(|id| {
					let bounds = CGDisplayBounds(id);
					let mode = CGDisplayCopyDisplayMode(id);
					(
						id,
						stencil_math::DRect::new(
							bounds.origin.x,
							bounds.origin.y,
							bounds.size.width,
							bounds.size.height,
						),
						[
							CGDisplayMode::pixel_width(mode.as_deref()),
							CGDisplayMode::pixel_height(mode.as_deref()),
						],
					)
				})
				.collect(),
		)
	}
}

#[cfg(test)]
mod tests {
	use std::{
		fs,
		path::{Path, PathBuf},
		process::{Child, Command, Stdio},
		time::{Duration, Instant, SystemTime, UNIX_EPOCH},
	};

	use super::*;

	/// The child writes this file once it read the cursor, so the parent knows
	/// it is running the code under test.
	const READY_ENV: &str = "STENCIL_SCREEN_LS_READY";

	/// A temporary folder removed on drop.
	struct TempDir(PathBuf);

	impl TempDir {
		fn new() -> Self {
			let unique = SystemTime::now()
				.duration_since(UNIX_EPOCH)
				.map_or_default(|time| time.as_nanos());
			let path = std::env::temp_dir()
				.join(format!("stencil-screen-watch-{}-{unique}", std::process::id()));
			fs::create_dir_all(&path).expect("a temporary folder");
			Self(path)
		}

		fn path(&self) -> &Path {
			&self.0
		}
	}

	impl Drop for TempDir {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	/// A screen-sharing host in Tern's session daemon must not check in with
	/// Launch Services: a daemon registered as Tern makes Finder and `open`
	/// fail with -600 until it exits. Reading the cursor's shape used to go
	/// through `NSImage.CGImageForProposedRect_context_hints:`, which checks
	/// the process in; only a process running from an app bundle does, so the
	/// test runs the cursor read in a copy of the test binary inside one.
	#[test]
	fn screen_cursor_shapes_stay_out_of_launch_services() {
		if let Some(ready) = std::env::var_os(READY_ENV) {
			let status = if cursor_supported() {
				if cursor_shape(2.0).is_some() {
					"read"
				} else {
					"no-shape"
				}
			} else {
				"no-cursor"
			};
			fs::write(ready, status).expect("ready file");
			std::thread::sleep(Duration::from_secs(3));
			return;
		}
		// Without a window server there is no cursor to read and no
		// registration to observe; the check runs where a display exists.
		if !cursor_supported() || lsappinfo().is_none() {
			return;
		}
		let exe = std::env::current_exe().expect("the test executable");
		let dir = TempDir::new();
		let app = dir.path().join("ScreenWatchTest.app");
		let macos = app.join("Contents/MacOS");
		fs::create_dir_all(&macos).expect("the bundle's folder");
		let bundle_id = format!("so.stencil.screen-watch-test.{}", std::process::id());
		fs::write(
			app.join("Contents/Info.plist"),
			format!(
				r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{bundle_id}</string>
<key>CFBundleName</key><string>ScreenWatchTest</string>
<key>CFBundleExecutable</key><string>screen-watch-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>
"#
			),
		)
		.expect("Info.plist");
		let bundled = macos.join("screen-watch-test");
		if fs::hard_link(&exe, &bundled).is_err() {
			fs::copy(&exe, &bundled).expect("a copy of the test executable");
		}
		let ready = dir.path().join("ready");
		let mut child = Command::new(&bundled)
			.arg("screen_cursor_shapes_stay_out_of_launch_services")
			.arg("--nocapture")
			.env(READY_ENV, &ready)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.expect("the bundled test child");
		let pid = child.id();
		let Some(reading) = wait_ready(&mut child, &ready) else {
			let _ = child.kill();
			let _ = child.wait();
			panic!("the bundled test child did not read a cursor");
		};
		if reading != "read" {
			let _ = child.kill();
			let _ = child.wait();
			assert_ne!(reading, "no-shape", "the cursor shape could not be read");
			return;
		}
		let deadline = Instant::now() + Duration::from_secs(2);
		let mut registered = None;
		while Instant::now() < deadline {
			let needle = format!("pid = {pid} ");
			if let Some(listing) = lsappinfo()
				&& let Some(line) = listing.lines().find(|line| line.contains(&needle))
			{
				registered = Some(line.to_owned());
				break;
			}
			std::thread::sleep(Duration::from_millis(50));
		}
		let _ = child.kill();
		let _ = child.wait();
		if let Some(line) = registered {
			panic!("the screen-sharing child checked in with Launch Services: {line}");
		}
	}

	/// Waits for the child's ready file; `None` when it exits without one.
	fn wait_ready(child: &mut Child, ready: &Path) -> Option<String> {
		let deadline = Instant::now() + Duration::from_secs(60);
		loop {
			if let Ok(text) = fs::read_to_string(ready)
				&& !text.is_empty()
			{
				return Some(text);
			}
			if child.try_wait().ok().flatten().is_some() {
				return None;
			}
			if Instant::now() >= deadline {
				return None;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	/// The system's Launch Services process list.
	fn lsappinfo() -> Option<String> {
		let output = Command::new("/usr/bin/lsappinfo")
			.arg("list")
			.output()
			.ok()?;
		output
			.status
			.success()
			.then(|| String::from_utf8_lossy(&output.stdout).into_owned())
	}
}

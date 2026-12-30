//! Hardware-accelerated Apple `AVFoundation` video backend (macOS and iOS).
//!
//! Uses `AVURLAsset`, `AVPlayerItem`, `AVPlayer`, and `AVPlayerItemVideoOutput`
//! configured for `32BGRA` `IOSurface`-backed `CVPixelBuffer`s via
//! `objc2::msg_send!`. On macOS, decoded frames are exposed zero-copy as
//! [`VideoFrame::External`] backed by `stencil_gfx::ExternalImage`; on
//! iOS (or when a software buffer lacks an `IOSurface`), frames fall back to
//! premultiplied RGBA8.

use std::{
	ffi::c_void,
	path::{Path, PathBuf},
	ptr::{self, NonNull},
	sync::Arc,
	time::{Duration, Instant},
};

use objc2::{
	encode::{Encode, Encoding},
	msg_send,
	rc::{Allocated, Retained, autoreleasepool},
	runtime::{AnyClass, AnyObject},
};
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags, kCMTimePositiveInfinity, kCMTimeZero};
use objc2_core_video::{
	CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
	CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
	CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
	kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVReturnSuccess,
};
use objc2_foundation::{NSNumber, NSString, NSURL};
#[cfg(target_os = "macos")]
use objc2_io_surface::IOSurfaceRef;
use parking_lot::Mutex;

fn cm_seconds(time: CMTime) -> f64 {
	// SAFETY: `CMTime::seconds` is a pure value-to-float CoreMedia helper.
	unsafe { time.seconds() }
}

fn cm_from_seconds(secs: f64) -> CMTime {
	// SAFETY: `CMTime::with_seconds` is a pure CoreMedia value constructor.
	unsafe { CMTime::with_seconds(secs.max(0.0), 600) }
}
use stencil_color::{PremulRgba8, Rgba8};
use stencil_image::Bitmap;
use stencil_thread::{Builder, Qos, Wake};

use super::{VideoBackend, VideoFrame, VideoInfo, VideoState, materialize_path, notify_wake};
use crate::{AvError, MediaSource, Result};

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
	fn CMFormatDescriptionGetMediaSubType(desc: *const c_void) -> u32;
}

/// `CMTimeRange` ABI-compatible layout (`{ CMTime start; CMTime duration; }`).
#[repr(C)]
#[derive(Clone, Copy)]
struct CmTimeRange {
	start:    CMTime,
	duration: CMTime,
}

// SAFETY: `CmTimeRange` matches CoreMedia's `CMTimeRange` C layout and
// Objective-C type encoding `{?={?=qiIq}{?=qiIq}}`.
unsafe impl Encode for CmTimeRange {
	const ENCODING: Encoding = Encoding::Struct("?", &[CMTime::ENCODING, CMTime::ENCODING]);
}

/// `FourCC` for `kCVPixelFormatType_32BGRA` (`'BGRA'`).
const PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;

/// `AVPlayerItemStatusReadyToPlay`.
const ITEM_STATUS_READY: isize = 1;
/// `AVPlayerItemStatusFailed`.
const ITEM_STATUS_FAILED: isize = 2;
/// `AVPlayerActionAtItemEndPause`.
const ACTION_AT_END_PAUSE: isize = 1;

/// Returns whether `AVFoundation` should be attempted for `source`.
///
/// Containers `AVFoundation` does not natively demux (`.webm`, `.mkv`, `.avi`,
/// `.ogv`, `.flv`) are skipped immediately so they fall straight through to the
/// portable or `FFmpeg` engines.
pub fn should_try(source: &MediaSource) -> bool {
	if let Some(ext) = source.extension()
		&& matches!(ext.as_str(), "avi" | "webm" | "mkv" | "ogv" | "ogg" | "flv")
	{
		return false;
	}
	if let MediaSource::Bytes { data, .. } = source {
		if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"AVI " {
			return false;
		}
		if data.len() >= 4 && data[0..4] == [0x1a, 0x45, 0xdf, 0xa3] {
			return false;
		}
	}
	true
}

/// Retained `CVPixelBuffer` shared between the `AVFoundation` pacer and GPU
/// frame consumers.
struct HeldPixelBuffer {
	buf:      CFRetained<CVPixelBuffer>,
	width:    u32,
	height:   u32,
	pts_secs: f64,
}

// SAFETY: `CVPixelBuffer` is a reference-counted CoreVideo object whose
// retain/release and read-only lock / `IOSurface` extraction are thread-safe;
// we never mutate its backing pixels.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see safety comment above")]
unsafe impl Send for HeldPixelBuffer {}
// SAFETY: as for `Send` — shared access only performs read-only locks or
// retains its `IOSurface`.
unsafe impl Sync for HeldPixelBuffer {}

/// Shared state synchronized between the public handle and the `AVFoundation`
/// worker thread.
struct SharedState {
	playing:       bool,
	position_secs: f64,
	duration_secs: Option<f64>,
	volume:        f32,
	muted:         bool,
	rate:          f32,
	looping:       bool,
	ended:         bool,
	ready:         bool,
	info:          VideoInfo,
	frame_seq:     u64,
	latest_buf:    Option<Arc<HeldPixelBuffer>>,
}

/// Control commands sent to the `AVFoundation` worker thread.
enum Cmd {
	Play,
	Pause,
	Seek(f64),
	StepFrame(i32),
	SetVolume(f32),
	SetMuted(bool),
	SetRate(f32),
	SetLooping(bool),
}

/// `AVFoundation` video backend.
pub struct AppleVideoBackend {
	shared: Arc<Mutex<SharedState>>,
	/// Closing it stops the worker, which must never be joined: it may be
	/// seeking or tearing down `AVFoundation`.
	cmd_tx: flume::Sender<Cmd>,
}

impl AppleVideoBackend {
	/// Opens `source` with `AVFoundation`, waiting for track readiness and
	/// decoding frame 0.
	pub fn open(source: &MediaSource, headless: bool, wake: Option<Wake>) -> Result<Self> {
		let (path, temp_file) = materialize_path(source)?;
		let (init_tx, init_rx) = flume::bounded::<Result<Arc<Mutex<SharedState>>>>(1);
		let (cmd_tx, cmd_rx) = flume::unbounded::<Cmd>();

		Builder::new("av-apple-video", Qos::User)
			.spawn(move || {
				run_worker(path, headless, wake, init_tx, cmd_rx);
				// Keep the materialized source until the player is torn down.
				drop(temp_file);
			})
			.map_err(|err| AvError::Backend(format!("failed to spawn AVFoundation thread: {err}")))?;

		let shared = init_rx.recv().map_err(|_| {
			AvError::Backend("AVFoundation worker terminated during open".to_string())
		})??;
		Ok(Self { shared, cmd_tx })
	}
}

impl VideoBackend for AppleVideoBackend {
	fn play(&self) {
		let _ = self.cmd_tx.send(Cmd::Play);
	}

	fn pause(&self) {
		let _ = self.cmd_tx.send(Cmd::Pause);
	}

	fn seek(&self, secs: f64) {
		let _ = self.cmd_tx.send(Cmd::Seek(secs));
	}

	fn step_frame(&self, delta: i32) {
		let _ = self.cmd_tx.send(Cmd::StepFrame(delta));
	}

	fn set_volume(&self, volume: f32) {
		let _ = self.cmd_tx.send(Cmd::SetVolume(volume));
	}

	fn set_muted(&self, muted: bool) {
		let _ = self.cmd_tx.send(Cmd::SetMuted(muted));
	}

	fn set_rate(&self, rate: f32) {
		let _ = self.cmd_tx.send(Cmd::SetRate(rate));
	}

	fn set_looping(&self, looping: bool) {
		let _ = self.cmd_tx.send(Cmd::SetLooping(looping));
	}

	fn state(&self) -> VideoState {
		let s = self.shared.lock();
		VideoState {
			playing:       s.playing,
			position_secs: s.position_secs,
			duration_secs: s.duration_secs,
			volume:        s.volume,
			muted:         s.muted,
			rate:          s.rate,
			looping:       s.looping,
			ended:         s.ended,
			ready:         s.ready,
			info:          s.info.clone(),
		}
	}

	fn latest_frame(&self) -> Option<(u64, VideoFrame)> {
		let (seq, held) = {
			let s = self.shared.lock();
			(s.frame_seq, s.latest_buf.clone()?)
		};

		#[cfg(target_os = "macos")]
		if let Some(surface) = cv_pixel_buffer_get_io_surface(&held.buf) {
			let keep = Arc::clone(&held);
			let image = stencil_gfx::ExternalImage::iosurface(surface, move || drop(keep));
			return Some((seq, VideoFrame::External {
				image,
				width: held.width,
				height: held.height,
				pts_secs: held.pts_secs,
			}));
		}

		let pixels = pixel_buffer_to_premul_rgba(&held.buf)?;
		Some((seq, VideoFrame::Rgba {
			width:    held.width,
			height:   held.height,
			pixels:   Arc::from(pixels),
			pts_secs: held.pts_secs,
		}))
	}

	fn copy_frame_rgba(&self) -> Option<Bitmap> {
		let held = self.shared.lock().latest_buf.clone()?;
		pixel_buffer_to_straight_bitmap(&held.buf)
	}
}

/// Dedicated thread owning the `AVPlayer`, `AVPlayerItem`, and
/// `AVPlayerItemVideoOutput`, until the backend closes `cmd_rx`.
fn run_worker(
	path: PathBuf,
	headless: bool,
	wake: Option<Wake>,
	init_tx: flume::Sender<Result<Arc<Mutex<SharedState>>>>,
	cmd_rx: flume::Receiver<Cmd>,
) {
	if headless {
		run_reader_worker(&path, true, wake, init_tx, cmd_rx);
		return;
	}

	let setup = autoreleasepool(|_| setup_av_player(&path, false));
	let mut ctx = match setup {
		Ok(ctx) => ctx,
		Err(err) => {
			tracing::debug!(%err, "AVPlayer open failed; falling back to AVAssetReader");
			run_reader_worker(&path, false, wake, init_tx, cmd_rx);
			return;
		},
	};

	let shared = Arc::new(Mutex::new(SharedState {
		playing:       false,
		position_secs: ctx.initial_buf.as_ref().map_or(0.0, |b| b.pts_secs),
		duration_secs: ctx.info.duration_secs,
		volume:        1.0,
		muted:         headless,
		rate:          1.0,
		looping:       false,
		ended:         false,
		ready:         true,
		info:          ctx.info.clone(),
		frame_seq:     u64::from(ctx.initial_buf.is_some()),
		latest_buf:    ctx.initial_buf.take(),
	}));

	if init_tx.send(Ok(Arc::clone(&shared))).is_err() {
		autoreleasepool(|_| ctx.teardown());
		return;
	}
	notify_wake(wake.as_ref());

	let frame_poll = Duration::from_millis(
		((500.0 / ctx.info.fps.clamp(24.0, 120.0)).round() as u64).clamp(4, 16),
	);
	let mut playing = false;
	let mut desired_rate = 1.0f32;
	let mut looping = false;
	// After a seek or frame step while paused, poll briefly for VideoToolbox's
	// async frame.
	let mut pending_settle_until: Option<Instant> = None;

	while !cmd_rx.is_disconnected() {
		let poll = if playing {
			Some(frame_poll)
		} else {
			pending_settle_until
				.map(|deadline| deadline.saturating_duration_since(Instant::now()))
				.filter(|left| !left.is_zero())
				.map(|left| left.min(Duration::from_millis(16)))
		};
		let cmd = if let Some(wait) = poll {
			match cmd_rx.recv_timeout(wait) {
				Ok(cmd) => Some(cmd),
				Err(flume::RecvTimeoutError::Timeout) => None,
				Err(flume::RecvTimeoutError::Disconnected) => break,
			}
		} else {
			pending_settle_until = None;
			let Ok(cmd) = cmd_rx.recv() else { break };
			Some(cmd)
		};

		autoreleasepool(|_| {
			if let Some(cmd) = cmd {
				match cmd {
					Cmd::Play => {
						let was_ended = shared.lock().ended;
						if was_ended {
							ctx.seek_exact(0.0);
						}
						ctx.set_rate(desired_rate);
						playing = true;
						{
							let mut s = shared.lock();
							s.playing = true;
							s.ended = false;
						}
						notify_wake(wake.as_ref());
					},
					Cmd::Pause => {
						ctx.pause();
						playing = false;
						shared.lock().playing = false;
						notify_wake(wake.as_ref());
					},
					Cmd::Seek(secs) => {
						let target = ctx
							.info
							.duration_secs
							.map_or_else(|| secs.max(0.0), |dur| secs.clamp(0.0, dur));
						ctx.seek_exact(target);
						pending_settle_until = Some(Instant::now() + Duration::from_millis(400));
						{
							let mut s = shared.lock();
							s.position_secs = target;
							s.ended = false;
						}
						// Grab frame immediately if already available.
						if let Some(buf) = ctx.poll_pixel_buffer(Some(target)) {
							publish_frame(&shared, buf, wake.as_ref());
						} else {
							notify_wake(wake.as_ref());
						}
					},
					Cmd::StepFrame(delta) => {
						if playing {
							ctx.pause();
							playing = false;
							shared.lock().playing = false;
						}
						ctx.step_frame(delta, ctx.info.fps);
						pending_settle_until = Some(Instant::now() + Duration::from_millis(400));
						if let Some(buf) = ctx.poll_pixel_buffer(None) {
							publish_frame(&shared, buf, wake.as_ref());
						} else {
							shared.lock().position_secs = ctx.current_time_secs();
							notify_wake(wake.as_ref());
						}
					},
					Cmd::SetVolume(vol) => {
						ctx.set_volume(vol);
						shared.lock().volume = vol;
						notify_wake(wake.as_ref());
					},
					Cmd::SetMuted(muted) => {
						let effective = headless || muted;
						ctx.set_muted(effective);
						shared.lock().muted = effective;
						notify_wake(wake.as_ref());
					},
					Cmd::SetRate(rate) => {
						desired_rate = rate;
						if playing {
							ctx.set_rate(rate);
						}
						shared.lock().rate = rate;
						notify_wake(wake.as_ref());
					},
					Cmd::SetLooping(enabled) => {
						looping = enabled;
						shared.lock().looping = enabled;
					},
				}
			}

			// Poll current position & new video frame.
			let cur_time = ctx.current_time_secs();
			if let Some(buf) = ctx.poll_pixel_buffer(None) {
				publish_frame(&shared, buf, wake.as_ref());
			} else if playing {
				shared.lock().position_secs = cur_time;
			}

			// Detect end-of-stream when AVPlayer pauses automatically at item end.
			if playing {
				let player_rate = ctx.current_rate();
				let at_end = ctx
					.info
					.duration_secs
					.is_some_and(|dur| dur > 0.0 && cur_time >= (dur - 0.035).max(0.0));
				if at_end && player_rate.abs() < 0.001 {
					if looping {
						ctx.seek_exact(0.0);
						ctx.set_rate(desired_rate);
						shared.lock().position_secs = 0.0;
					} else {
						playing = false;
						let mut s = shared.lock();
						s.playing = false;
						s.ended = true;
						if let Some(dur) = s.duration_secs {
							s.position_secs = dur;
						}
					}
					notify_wake(wake.as_ref());
				}
			}
		});
	}

	autoreleasepool(|_| ctx.teardown());
}

/// Publishes a newly decoded pixel buffer into `shared` and wakes the UI.
fn publish_frame(shared: &Arc<Mutex<SharedState>>, buf: HeldPixelBuffer, wake: Option<&Wake>) {
	let mut s = shared.lock();
	if buf.width > 0 && buf.height > 0 {
		s.info.width = buf.width;
		s.info.height = buf.height;
	}
	s.position_secs = buf.pts_secs;
	s.frame_seq = s.frame_seq.saturating_add(1);
	s.latest_buf = Some(Arc::new(buf));
	drop(s);
	notify_wake(wake);
}

/// Live `AVFoundation` objects held exclusively on the worker thread.
struct AvPlayerContext {
	_asset:      Retained<AnyObject>,
	item:        Retained<AnyObject>,
	output:      Retained<AnyObject>,
	player:      Retained<AnyObject>,
	info:        VideoInfo,
	initial_buf: Option<Arc<HeldPixelBuffer>>,
}

impl AvPlayerContext {
	fn pause(&self) {
		// SAFETY: `self.player` is a valid `AVPlayer`.
		let () = unsafe { msg_send![&*self.player, pause] };
	}

	fn set_rate(&self, rate: f32) {
		// SAFETY: `self.player` is a valid `AVPlayer`.
		let () = unsafe { msg_send![&*self.player, setRate: rate] };
	}

	fn current_rate(&self) -> f32 {
		// SAFETY: `self.player` is a valid `AVPlayer`.
		unsafe { msg_send![&*self.player, rate] }
	}

	fn set_volume(&self, volume: f32) {
		// SAFETY: `self.player` is a valid `AVPlayer`.
		let () = unsafe { msg_send![&*self.player, setVolume: volume] };
	}

	fn set_muted(&self, muted: bool) {
		// SAFETY: `self.player` is a valid `AVPlayer`.
		let () = unsafe { msg_send![&*self.player, setMuted: muted] };
	}

	fn current_time(&self) -> CMTime {
		// SAFETY: `self.item` is a valid `AVPlayerItem`.
		unsafe { msg_send![&*self.item, currentTime] }
	}

	fn current_time_secs(&self) -> f64 {
		let secs = cm_seconds(self.current_time());
		if secs.is_finite() && secs >= 0.0 {
			secs
		} else {
			0.0
		}
	}

	fn seek_exact(&self, secs: f64) {
		let target = cm_from_seconds(secs);
		// SAFETY: `kCMTimeZero` is an immutable CoreMedia constant; `self.player`
		// is a valid `AVPlayer`.
		let zero = unsafe { kCMTimeZero };
		// SAFETY: `seekToTime:toleranceBefore:toleranceAfter:` accepts three
		// `CMTime` values.
		unsafe {
			let () = msg_send![
				&*self.player,
				seekToTime: target,
				toleranceBefore: zero,
				toleranceAfter: zero
			];
		}
	}

	fn step_frame(&self, delta: i32, fps: f32) {
		let can_step: bool = if delta > 0 {
			// SAFETY: `self.item` is a valid `AVPlayerItem`.
			unsafe { msg_send![&*self.item, canStepForward] }
		} else {
			// SAFETY: `self.item` is a valid `AVPlayerItem`.
			unsafe { msg_send![&*self.item, canStepBackward] }
		};
		if can_step {
			// SAFETY: `stepByCount:` takes an `NSInteger` (`isize`) on
			// `AVPlayerItem`.
			let () = unsafe { msg_send![&*self.item, stepByCount: delta as isize] };
		} else {
			let step = f64::from(delta) / f64::from(fps.max(1.0));
			let target = (self.current_time_secs() + step).max(0.0);
			self.seek_exact(target);
		}
	}

	/// Checks `AVPlayerItemVideoOutput` for a new `CVPixelBuffer` at
	/// `override_secs` (or the item's current time).
	fn poll_pixel_buffer(&self, override_secs: Option<f64>) -> Option<HeldPixelBuffer> {
		let query_time = match override_secs {
			Some(secs) => cm_from_seconds(secs),
			None => self.current_time(),
		};
		// SAFETY: `self.output` is a valid `AVPlayerItemVideoOutput`.
		let has_new: bool =
			unsafe { msg_send![&*self.output, hasNewPixelBufferForItemTime: query_time] };
		if !has_new {
			return None;
		}
		self.copy_pixel_buffer_at(query_time)
	}

	/// Copies the pixel buffer at `query_time` without gating on
	/// `hasNewPixelBufferForItemTime:`.
	fn copy_pixel_buffer_at(&self, query_time: CMTime) -> Option<HeldPixelBuffer> {
		let mut display_time =
			CMTime { value: 0, timescale: 1, flags: CMTimeFlags(0), epoch: 0 };
		// SAFETY: `copyPixelBufferForItemTime:itemTimeForDisplay:` returns a +1
		// retained `CVPixelBufferRef` (Create/Copy Rule) or NULL, and writes the
		// presentation time into `display_time`.
		let raw: *mut c_void = unsafe {
			msg_send![
				&*self.output,
				copyPixelBufferForItemTime: query_time,
				itemTimeForDisplay: &raw mut display_time
			]
		};
		let ptr = NonNull::new(raw.cast::<CVPixelBuffer>())?;
		// SAFETY: `ptr` is a +1 owned `CVPixelBufferRef` returned by CoreVideo's
		// copy method.
		let buf = unsafe { CFRetained::from_raw(ptr) };
		let width = u32::try_from(CVPixelBufferGetWidth(&buf)).unwrap_or(0);
		let height = u32::try_from(CVPixelBufferGetHeight(&buf)).unwrap_or(0);
		if width == 0 || height == 0 {
			return None;
		}
		let disp = cm_seconds(display_time);
		let pts_secs = if disp.is_finite() && disp >= 0.0 {
			disp
		} else {
			let q = cm_seconds(query_time);
			if q.is_finite() && q >= 0.0 { q } else { 0.0 }
		};
		Some(HeldPixelBuffer { buf, width, height, pts_secs })
	}

	fn teardown(&self) {
		self.pause();
		// SAFETY: `self.item` and `self.output` are valid AVFoundation objects.
		let () = unsafe { msg_send![&*self.item, removeOutput: &*self.output] };
	}
}

/// Initializes `AVURLAsset`, `AVPlayerItem`, `AVPlayerItemVideoOutput`, and
/// `AVPlayer`, waits for readiness, reads track metadata, and captures the
/// initial poster frame.
fn setup_av_player(path: &Path, headless: bool) -> Result<AvPlayerContext> {
	let path_str = path.to_string_lossy();
	let ns_path = NSString::from_str(&path_str);
	let url = NSURL::fileURLWithPath(&ns_path);

	let asset_cls = AnyClass::get(c"AVURLAsset")
		.ok_or_else(|| AvError::Backend("AVURLAsset class unavailable".to_string()))?;
	// SAFETY: `URLAssetWithURL:options:` accepts an `NSURL` and nullable options
	// dictionary.
	let asset: Option<Retained<AnyObject>> =
		unsafe { msg_send![asset_cls, URLAssetWithURL: &*url, options: ptr::null::<AnyObject>()] };
	let asset = asset.ok_or_else(|| AvError::Backend("AVURLAsset returned nil".to_string()))?;

	let item_cls = AnyClass::get(c"AVPlayerItem")
		.ok_or_else(|| AvError::Backend("AVPlayerItem class unavailable".to_string()))?;
	// SAFETY: `playerItemWithAsset:` accepts a valid `AVAsset`.
	let item: Option<Retained<AnyObject>> =
		unsafe { msg_send![item_cls, playerItemWithAsset: &*asset] };
	let item = item.ok_or_else(|| AvError::Backend("AVPlayerItem returned nil".to_string()))?;

	// Build CoreVideo pixel buffer attributes: 32BGRA + IOSurface + Metal
	// compatibility.
	let attrs = build_pixel_buffer_attrs()?;

	let output_cls = AnyClass::get(c"AVPlayerItemVideoOutput")
		.ok_or_else(|| AvError::Backend("AVPlayerItemVideoOutput class unavailable".to_string()))?;
	// SAFETY: standard Objective-C `alloc` + `initWithPixelBufferAttributes:`.
	let alloc: Allocated<AnyObject> = unsafe { msg_send![output_cls, alloc] };
	// SAFETY: `attrs` is a valid `NSDictionary` of CoreVideo pixel buffer keys.
	let output: Option<Retained<AnyObject>> =
		unsafe { msg_send![alloc, initWithPixelBufferAttributes: &*attrs] };
	let output =
		output.ok_or_else(|| AvError::Backend("AVPlayerItemVideoOutput init failed".to_string()))?;
	// SAFETY: attaching `output` to `item`.
	let () = unsafe { msg_send![&*item, addOutput: &*output] };

	let player_cls = AnyClass::get(c"AVPlayer")
		.ok_or_else(|| AvError::Backend("AVPlayer class unavailable".to_string()))?;
	// SAFETY: `playerWithPlayerItem:` accepts a valid `AVPlayerItem`.
	let player: Option<Retained<AnyObject>> =
		unsafe { msg_send![player_cls, playerWithPlayerItem: &*item] };
	let player = player.ok_or_else(|| AvError::Backend("AVPlayer returned nil".to_string()))?;
	// SAFETY: configuring `actionAtItemEnd` and mute state on `AVPlayer`.
	let () = unsafe { msg_send![&*player, setActionAtItemEnd: ACTION_AT_END_PAUSE] };
	if headless {
		// SAFETY: silencing audio in headless mode.
		let () = unsafe { msg_send![&*player, setMuted: true] };
	}

	// Wait briefly for AVPlayerItem to transition out of `Unknown`.
	let deadline = Instant::now() + Duration::from_millis(2000);
	loop {
		// SAFETY: reading `status` property on `AVPlayerItem`.
		let status: isize = unsafe { msg_send![&*item, status] };
		if status == ITEM_STATUS_READY {
			break;
		}
		if status == ITEM_STATUS_FAILED {
			return Err(AvError::Backend("AVPlayerItem failed to load media".to_string()));
		}
		if Instant::now() >= deadline {
			return Err(AvError::Backend("timed out waiting for AVPlayerItem readiness".to_string()));
		}
		std::thread::sleep(Duration::from_millis(10));
	}

	// Inspect video & audio tracks.
	let video_type = NSString::from_str("vide");
	// SAFETY: `tracksWithMediaType:` returns an `NSArray<AVAssetTrack *>`.
	let video_tracks: Retained<AnyObject> =
		unsafe { msg_send![&*asset, tracksWithMediaType: &*video_type] };
	// SAFETY: `count` on `NSArray`.
	let video_count: usize = unsafe { msg_send![&*video_tracks, count] };
	if video_count == 0 {
		// SAFETY: pause and clean up before returning error.
		let () = unsafe { msg_send![&*player, pause] };
		return Err(AvError::NoVideoTrack);
	}

	// SAFETY: `video_count > 0`, so index 0 is valid.
	let video_track: Retained<AnyObject> =
		unsafe { msg_send![&*video_tracks, objectAtIndex: 0usize] };
	// SAFETY: `naturalSize` returns `CGSize` on `AVAssetTrack`.
	let natural: CGSize = unsafe { msg_send![&*video_track, naturalSize] };
	// SAFETY: `nominalFrameRate` returns `f32` on `AVAssetTrack`.
	let raw_fps: f32 = unsafe { msg_send![&*video_track, nominalFrameRate] };
	let fps = if raw_fps.is_finite() && raw_fps > 0.0 {
		raw_fps
	} else {
		30.0
	};
	let codec = track_codec_name(&video_track).unwrap_or_else(|| "Video".to_string());

	let audio_type = NSString::from_str("soun");
	// SAFETY: `tracksWithMediaType:` returns an `NSArray<AVAssetTrack *>`.
	let audio_tracks: Retained<AnyObject> =
		unsafe { msg_send![&*asset, tracksWithMediaType: &*audio_type] };
	// SAFETY: `count` on `NSArray`.
	let audio_count: usize = unsafe { msg_send![&*audio_tracks, count] };
	let (has_audio, audio_codec) = if audio_count > 0 {
		// SAFETY: `audio_count > 0`, so index 0 is valid.
		let audio_track: Retained<AnyObject> =
			unsafe { msg_send![&*audio_tracks, objectAtIndex: 0usize] };
		(true, track_codec_name(&audio_track))
	} else {
		(false, None)
	};

	// Duration from item or asset.
	// SAFETY: `duration` returns `CMTime`.
	let item_dur: CMTime = unsafe { msg_send![&*item, duration] };
	let mut dur_secs = cm_seconds(item_dur);
	if !(dur_secs.is_finite() && dur_secs > 0.0) {
		// SAFETY: `duration` returns `CMTime` on `AVAsset`.
		let asset_dur: CMTime = unsafe { msg_send![&*asset, duration] };
		dur_secs = cm_seconds(asset_dur);
	}
	let duration_secs = (dur_secs.is_finite() && dur_secs > 0.0).then_some(dur_secs);

	let mut ctx = AvPlayerContext {
		_asset: asset,
		item,
		output,
		player,
		info: VideoInfo {
			width: natural.width.round().max(0.0) as u32,
			height: natural.height.round().max(0.0) as u32,
			fps,
			duration_secs,
			codec,
			audio_codec,
			has_audio,
			backend: "AVFoundation",
		},
		initial_buf: None,
	};

	// Trigger frame 0 decode so the poster frame is immediately ready even while
	// paused.
	ctx.seek_exact(0.0);
	let frame_deadline = Instant::now() + Duration::from_millis(400);
	// SAFETY: `kCMTimeZero` is a CoreMedia constant.
	let zero = unsafe { kCMTimeZero };
	while Instant::now() < frame_deadline {
		if let Some(buf) = ctx
			.poll_pixel_buffer(Some(0.0))
			.or_else(|| ctx.copy_pixel_buffer_at(zero))
		{
			if buf.width > 0 && buf.height > 0 {
				ctx.info.width = buf.width;
				ctx.info.height = buf.height;
			}
			ctx.initial_buf = Some(Arc::new(buf));
			break;
		}
		std::thread::sleep(Duration::from_millis(10));
	}

	Ok(ctx)
}

/// Builds `CoreVideo` pixel buffer attributes requesting `32BGRA`, `IOSurface`
/// backing, and Metal compatibility.
fn build_pixel_buffer_attrs() -> Result<Retained<AnyObject>> {
	let dict_cls = AnyClass::get(c"NSMutableDictionary")
		.ok_or_else(|| AvError::Backend("NSMutableDictionary class unavailable".to_string()))?;
	// SAFETY: `dictionaryWithCapacity:` returns an empty mutable dictionary.
	let attrs: Retained<AnyObject> = unsafe { msg_send![dict_cls, dictionaryWithCapacity: 3usize] };

	// SAFETY: `kCVPixelBufferPixelFormatTypeKey` is a static `CFString`
	// toll-free bridged to `NSString`.
	let fmt_key: &AnyObject =
		unsafe { &*(ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<AnyObject>()) };
	let fmt_val = NSNumber::new_u32(PIXEL_FORMAT_32BGRA);
	// SAFETY: `attrs` is a mutable dictionary; key and value are valid
	// Objective-C objects.
	let () = unsafe { msg_send![&*attrs, setObject: &*fmt_val, forKey: fmt_key] };

	// SAFETY: `kCVPixelBufferIOSurfacePropertiesKey` is toll-free bridged to
	// `NSString`.
	let iosurf_key: &AnyObject =
		unsafe { &*(ptr::from_ref(kCVPixelBufferIOSurfacePropertiesKey).cast::<AnyObject>()) };
	// SAFETY: `dictionary` returns an empty `NSMutableDictionary`.
	let empty_dict: Retained<AnyObject> = unsafe { msg_send![dict_cls, dictionary] };
	// SAFETY: `attrs` is a mutable dictionary.
	let () = unsafe { msg_send![&*attrs, setObject: &*empty_dict, forKey: iosurf_key] };

	// SAFETY: `kCVPixelBufferMetalCompatibilityKey` is toll-free bridged to
	// `NSString`.
	let metal_key: &AnyObject =
		unsafe { &*(ptr::from_ref(kCVPixelBufferMetalCompatibilityKey).cast::<AnyObject>()) };
	let yes = NSNumber::new_bool(true);
	// SAFETY: `attrs` is a mutable dictionary.
	let () = unsafe { msg_send![&*attrs, setObject: &*yes, forKey: metal_key] };

	Ok(attrs)
}

/// `AVAssetReader`-based `AVFoundation` decoding context that runs entirely on
/// the worker thread without requiring an active main `CFRunLoop`.
///
/// Decodes hardware-accelerated `VideoToolbox` `32BGRA` `IOSurface`-backed
/// `CVPixelBuffer`s directly, making `AVFoundation` zero-copy playback work in
/// headless sessions, tests, and non-AppKit processes.
struct AvReaderContext {
	asset:       Retained<AnyObject>,
	video_track: Retained<AnyObject>,
	pixel_attrs: Retained<AnyObject>,
	reader:      Option<Retained<AnyObject>>,
	output:      Option<Retained<AnyObject>>,
	info:        VideoInfo,
	initial_buf: Option<Arc<HeldPixelBuffer>>,
}

impl AvReaderContext {
	fn open(path: &Path) -> Result<Self> {
		let path_str = path.to_string_lossy();
		let ns_path = NSString::from_str(&path_str);
		let url = NSURL::fileURLWithPath(&ns_path);

		let asset_cls = AnyClass::get(c"AVURLAsset")
			.ok_or_else(|| AvError::Backend("AVURLAsset class unavailable".to_string()))?;
		// SAFETY: `URLAssetWithURL:options:` accepts an `NSURL` and nullable
		// options dictionary.
		let asset: Option<Retained<AnyObject>> =
			unsafe { msg_send![asset_cls, URLAssetWithURL: &*url, options: ptr::null::<AnyObject>()] };
		let asset = asset.ok_or_else(|| AvError::Backend("AVURLAsset returned nil".to_string()))?;

		let video_type = NSString::from_str("vide");
		// SAFETY: `tracksWithMediaType:` returns an `NSArray<AVAssetTrack *>`.
		let video_tracks: Retained<AnyObject> =
			unsafe { msg_send![&*asset, tracksWithMediaType: &*video_type] };
		// SAFETY: `count` on `NSArray`.
		let video_count: usize = unsafe { msg_send![&*video_tracks, count] };
		if video_count == 0 {
			return Err(AvError::NoVideoTrack);
		}
		// SAFETY: `video_count > 0`, so index 0 is valid.
		let video_track: Retained<AnyObject> =
			unsafe { msg_send![&*video_tracks, objectAtIndex: 0usize] };
		// SAFETY: `naturalSize` returns `CGSize` on `AVAssetTrack`.
		let natural: CGSize = unsafe { msg_send![&*video_track, naturalSize] };
		// SAFETY: `nominalFrameRate` returns `f32` on `AVAssetTrack`.
		let raw_fps: f32 = unsafe { msg_send![&*video_track, nominalFrameRate] };
		let fps = if raw_fps.is_finite() && raw_fps > 0.0 {
			raw_fps
		} else {
			30.0
		};
		let codec = track_codec_name(&video_track).unwrap_or_else(|| "Video".to_string());

		let audio_type = NSString::from_str("soun");
		// SAFETY: `tracksWithMediaType:` returns an `NSArray<AVAssetTrack *>`.
		let audio_tracks: Retained<AnyObject> =
			unsafe { msg_send![&*asset, tracksWithMediaType: &*audio_type] };
		// SAFETY: `count` on `NSArray`.
		let audio_count: usize = unsafe { msg_send![&*audio_tracks, count] };
		let (has_audio, audio_codec) = if audio_count > 0 {
			// SAFETY: `audio_count > 0`, so index 0 is valid.
			let audio_track: Retained<AnyObject> =
				unsafe { msg_send![&*audio_tracks, objectAtIndex: 0usize] };
			(true, track_codec_name(&audio_track))
		} else {
			(false, None)
		};

		// SAFETY: `duration` returns `CMTime` on `AVAsset`.
		let asset_dur: CMTime = unsafe { msg_send![&*asset, duration] };
		let dur_secs = cm_seconds(asset_dur);
		let duration_secs = (dur_secs.is_finite() && dur_secs > 0.0).then_some(dur_secs);

		let pixel_attrs = build_pixel_buffer_attrs()?;
		let mut ctx = Self {
			asset,
			video_track,
			pixel_attrs,
			reader: None,
			output: None,
			info: VideoInfo {
				width: natural.width.round().max(0.0) as u32,
				height: natural.height.round().max(0.0) as u32,
				fps,
				duration_secs,
				codec,
				audio_codec,
				has_audio,
				backend: "AVFoundation",
			},
			initial_buf: None,
		};

		ctx.start_from(0.0)?;
		let first = ctx.next_frame().ok_or_else(|| {
			AvError::Decode("AVAssetReader produced no initial video frame".to_string())
		})?;
		if first.width > 0 && first.height > 0 {
			ctx.info.width = first.width;
			ctx.info.height = first.height;
		}
		ctx.initial_buf = Some(Arc::new(first));
		Ok(ctx)
	}

	fn start_from(&mut self, secs: f64) -> Result<()> {
		self.teardown();

		let reader_cls = AnyClass::get(c"AVAssetReader")
			.ok_or_else(|| AvError::Backend("AVAssetReader class unavailable".to_string()))?;
		let mut ns_err: *mut AnyObject = ptr::null_mut();
		// SAFETY: `assetReaderWithAsset:error:` accepts an `AVAsset` and an
		// optional out-error pointer.
		let reader: Option<Retained<AnyObject>> = unsafe {
			msg_send![reader_cls, assetReaderWithAsset: &*self.asset, error: &raw mut ns_err]
		};
		let reader = reader
			.ok_or_else(|| AvError::Backend("AVAssetReader initialization failed".to_string()))?;

		if secs > 0.0 {
			// SAFETY: `kCMTimePositiveInfinity` is an immutable CoreMedia
			// constant.
			let inf = unsafe { kCMTimePositiveInfinity };
			let range = CmTimeRange { start: cm_from_seconds(secs), duration: inf };
			// SAFETY: `setTimeRange:` accepts a `CMTimeRange` struct by value.
			unsafe {
				let () = msg_send![&*reader, setTimeRange: range];
			}
		}

		let output_cls = AnyClass::get(c"AVAssetReaderTrackOutput").ok_or_else(|| {
			AvError::Backend("AVAssetReaderTrackOutput class unavailable".to_string())
		})?;
		// SAFETY: `assetReaderTrackOutputWithTrack:outputSettings:` accepts a
		// valid `AVAssetTrack` and `NSDictionary` of CoreVideo pixel attributes.
		let output: Option<Retained<AnyObject>> = unsafe {
			msg_send![
				output_cls,
				assetReaderTrackOutputWithTrack: &*self.video_track,
				outputSettings: &*self.pixel_attrs
			]
		};
		let output = output.ok_or_else(|| {
			AvError::Backend("AVAssetReaderTrackOutput initialization failed".to_string())
		})?;
		// SAFETY: `setAlwaysCopiesSampleData:` accepts a `BOOL`.
		let () = unsafe { msg_send![&*output, setAlwaysCopiesSampleData: false] };
		// SAFETY: attaching `output` to `reader` before calling `startReading`.
		let () = unsafe { msg_send![&*reader, addOutput: &*output] };
		// SAFETY: `startReading` starts hardware decoding and returns `BOOL`.
		let started: bool = unsafe { msg_send![&*reader, startReading] };
		if !started {
			return Err(AvError::Backend("AVAssetReader failed to start reading".to_string()));
		}

		self.reader = Some(reader);
		self.output = Some(output);
		Ok(())
	}

	fn next_frame(&self) -> Option<HeldPixelBuffer> {
		let output = self.output.as_ref()?;
		// SAFETY: `copyNextSampleBuffer` returns an owned (+1)
		// `CMSampleBufferRef` or null at end-of-stream.
		let raw: *mut CMSampleBuffer = unsafe { msg_send![&**output, copyNextSampleBuffer] };
		let nn = NonNull::new(raw)?;
		// SAFETY: `copyNextSampleBuffer` transfers ownership (+1 retain count) to
		// the caller.
		let sbuf = unsafe { CFRetained::from_raw(nn) };
		// SAFETY: `presentation_time_stamp` and `image_buffer` are pure CoreMedia
		// accessors on a valid `CMSampleBuffer`.
		let pts = unsafe { sbuf.presentation_time_stamp() };
		let raw_pts = cm_seconds(pts);
		let pts_secs = if raw_pts.is_finite() && raw_pts >= 0.0 {
			raw_pts
		} else {
			0.0
		};
		// SAFETY: `image_buffer` returns a retained `CVImageBuffer`
		// (`CVPixelBuffer`) if the sample contains a video frame.
		let buf = unsafe { sbuf.image_buffer() }?;
		let width = u32::try_from(CVPixelBufferGetWidth(&buf)).unwrap_or(0);
		let height = u32::try_from(CVPixelBufferGetHeight(&buf)).unwrap_or(0);
		Some(HeldPixelBuffer { buf, width, height, pts_secs })
	}

	fn seek(&mut self, secs: f64) -> Option<HeldPixelBuffer> {
		self.start_from(secs).ok()?;
		self.next_frame()
	}

	fn teardown(&mut self) {
		if let Some(reader) = self.reader.take() {
			// SAFETY: `cancelReading` safely aborts an active `AVAssetReader`.
			let () = unsafe { msg_send![&*reader, cancelReading] };
		}
		self.output = None;
	}
}

/// Worker loop driven by `AVAssetReader` (used in headless mode and whenever
/// `AVPlayer` cannot run without an active main `CFRunLoop`), until the backend
/// closes `cmd_rx`.
fn run_reader_worker(
	path: &Path,
	headless: bool,
	wake: Option<Wake>,
	init_tx: flume::Sender<Result<Arc<Mutex<SharedState>>>>,
	cmd_rx: flume::Receiver<Cmd>,
) {
	let setup = autoreleasepool(|_| AvReaderContext::open(path));
	let mut ctx = match setup {
		Ok(ctx) => ctx,
		Err(err) => {
			let _ = init_tx.send(Err(err));
			return;
		},
	};

	let first_pts = ctx.initial_buf.as_ref().map_or(0.0, |b| b.pts_secs);
	let shared = Arc::new(Mutex::new(SharedState {
		playing:       false,
		position_secs: first_pts,
		duration_secs: ctx.info.duration_secs,
		volume:        1.0,
		muted:         headless,
		rate:          1.0,
		looping:       false,
		ended:         false,
		ready:         true,
		info:          ctx.info.clone(),
		frame_seq:     u64::from(ctx.initial_buf.is_some()),
		latest_buf:    ctx.initial_buf.take(),
	}));

	if init_tx.send(Ok(Arc::clone(&shared))).is_err() {
		autoreleasepool(|_| ctx.teardown());
		return;
	}
	notify_wake(wake.as_ref());

	let mut playing = false;
	let mut rate = 1.0f32;
	let mut looping = false;
	let mut last_pts = first_pts;
	let mut pts_origin = first_pts;
	let mut wall_origin = Instant::now();
	let mut pending_cmd: Option<Cmd> = None;

	while !cmd_rx.is_disconnected() {
		let cmd = if let Some(c) = pending_cmd.take() {
			Some(c)
		} else if playing {
			cmd_rx.try_recv().ok()
		} else {
			let Ok(c) = cmd_rx.recv() else { break };
			Some(c)
		};

		autoreleasepool(|_| {
			if let Some(cmd) = cmd {
				match cmd {
					Cmd::Play => {
						let was_ended = shared.lock().ended;
						if was_ended {
							if let Some(buf) = ctx.seek(0.0) {
								last_pts = buf.pts_secs;
								publish_frame(&shared, buf, wake.as_ref());
							} else {
								last_pts = 0.0;
							}
						}
						playing = true;
						pts_origin = last_pts;
						wall_origin = Instant::now();
						{
							let mut s = shared.lock();
							s.playing = true;
							s.ended = false;
						}
						notify_wake(wake.as_ref());
					},
					Cmd::Pause => {
						playing = false;
						shared.lock().playing = false;
						notify_wake(wake.as_ref());
					},
					Cmd::Seek(secs) => {
						let target = ctx
							.info
							.duration_secs
							.map_or_else(|| secs.max(0.0), |dur| secs.clamp(0.0, dur));
						if let Some(buf) = ctx.seek(target) {
							last_pts = buf.pts_secs;
							publish_frame(&shared, buf, wake.as_ref());
						} else {
							last_pts = target;
							shared.lock().position_secs = target;
							notify_wake(wake.as_ref());
						}
						shared.lock().ended = false;
						pts_origin = last_pts;
						wall_origin = Instant::now();
					},
					Cmd::StepFrame(delta) => {
						if playing {
							playing = false;
							shared.lock().playing = false;
						}
						if delta > 0 {
							let mut stepped = None;
							for _ in 0..delta {
								if let Some(buf) = ctx.next_frame() {
									stepped = Some(buf);
								} else {
									break;
								}
							}
							if let Some(buf) = stepped {
								last_pts = buf.pts_secs;
								shared.lock().ended = false;
								publish_frame(&shared, buf, wake.as_ref());
							}
						} else {
							let step = f64::from(delta) / f64::from(ctx.info.fps.max(1.0));
							let target = (last_pts + step).max(0.0);
							if let Some(buf) = ctx.seek(target) {
								last_pts = buf.pts_secs;
								shared.lock().ended = false;
								publish_frame(&shared, buf, wake.as_ref());
							}
						}
					},
					Cmd::SetVolume(vol) => {
						shared.lock().volume = vol;
						notify_wake(wake.as_ref());
					},
					Cmd::SetMuted(muted) => {
						shared.lock().muted = headless || muted;
						notify_wake(wake.as_ref());
					},
					Cmd::SetRate(r) => {
						pts_origin = last_pts;
						wall_origin = Instant::now();
						rate = r;
						shared.lock().rate = r;
						notify_wake(wake.as_ref());
					},
					Cmd::SetLooping(enabled) => {
						looping = enabled;
						shared.lock().looping = enabled;
					},
				}
				return;
			}

			if !playing {
				return;
			}

			if let Some(buf) = ctx.next_frame() {
				let target_wall = ((buf.pts_secs - pts_origin) / f64::from(rate)).max(0.0);
				let elapsed = wall_origin.elapsed().as_secs_f64();
				if target_wall > elapsed {
					let wait = Duration::from_secs_f64((target_wall - elapsed).min(0.25));
					if let Ok(early) = cmd_rx.recv_timeout(wait) {
						pending_cmd = Some(early);
						if matches!(pending_cmd, Some(Cmd::Pause | Cmd::Seek(_) | Cmd::StepFrame(_))) {
							return;
						}
					}
				}
				last_pts = buf.pts_secs;
				publish_frame(&shared, buf, wake.as_ref());
			} else if looping {
				if let Some(buf) = ctx.seek(0.0) {
					last_pts = buf.pts_secs;
					pts_origin = last_pts;
					wall_origin = Instant::now();
					publish_frame(&shared, buf, wake.as_ref());
				} else {
					playing = false;
					shared.lock().playing = false;
					notify_wake(wake.as_ref());
				}
			} else {
				playing = false;
				let mut s = shared.lock();
				s.playing = false;
				s.ended = true;
				if let Some(dur) = s.duration_secs {
					s.position_secs = dur;
				}
				drop(s);
				notify_wake(wake.as_ref());
			}
		});
	}

	autoreleasepool(|_| ctx.teardown());
}

/// Extracts a human-readable codec name from an `AVAssetTrack`'s first
/// `CMFormatDescription`.
fn track_codec_name(track: &AnyObject) -> Option<String> {
	// SAFETY: `formatDescriptions` returns an `NSArray` of
	// `CMFormatDescriptionRef`.
	let descs: Retained<AnyObject> = unsafe { msg_send![track, formatDescriptions] };
	// SAFETY: `count` on `NSArray`.
	let count: usize = unsafe { msg_send![&*descs, count] };
	if count == 0 {
		return None;
	}
	// SAFETY: `count > 0`; element 0 is a `CMFormatDescriptionRef` bridged as an
	// Objective-C object.
	let desc: *const AnyObject = unsafe { msg_send![&*descs, objectAtIndex: 0usize] };
	if desc.is_null() {
		return None;
	}
	// SAFETY: `desc` is a valid non-null `CMFormatDescriptionRef`.
	let sub_type = unsafe { CMFormatDescriptionGetMediaSubType(desc.cast::<c_void>()) };
	let bytes = sub_type.to_be_bytes();
	let name = match &bytes {
		b"avc1" | b"avc3" => "H.264",
		b"hvc1" | b"hev1" => "HEVC",
		b"av01" => "AV1",
		b"vp09" => "VP9",
		b"vp08" => "VP8",
		b"mp4v" => "MPEG-4",
		b"jpeg" | b"dmb1" | b"mjpa" | b"mjpb" => "MJPEG",
		b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => "ProRes",
		b"aac " | b"aach" | b"aacp" => "AAC",
		b"alac" => "ALAC",
		b"Opus" | b"opus" => "Opus",
		b".mp3" | b"mp3 " => "MP3",
		b"flac" => "FLAC",
		b"lpcm" => "PCM",
		b"ac-3" => "AC-3",
		b"ec-3" => "E-AC-3",
		_ => {
			let ascii: String = bytes
				.iter()
				.filter(|&&b| b.is_ascii_graphic())
				.map(|&b| b as char)
				.collect();
			return (!ascii.is_empty()).then_some(ascii);
		},
	};
	Some(name.to_string())
}

/// Returns the retained `IOSurfaceRef` backing `buf`, if any.
#[cfg(target_os = "macos")]
fn cv_pixel_buffer_get_io_surface(buf: &CVPixelBuffer) -> Option<CFRetained<IOSurfaceRef>> {
	unsafe extern "C-unwind" {
		fn CVPixelBufferGetIOSurface(
			pixel_buffer: Option<&CVPixelBuffer>,
		) -> Option<NonNull<IOSurfaceRef>>;
	}
	// SAFETY: `buf` is a valid retained `CVPixelBuffer`; CoreVideo returns a
	// non-owning pointer.
	let ptr = unsafe { CVPixelBufferGetIOSurface(Some(buf)) }?;
	// SAFETY: `ptr` is a valid non-null `IOSurfaceRef`; retain it for
	// `CFRetained`.
	Some(unsafe { CFRetained::retain(ptr) })
}

/// Copies a 32BGRA `CVPixelBuffer` into tightly packed premultiplied RGBA8
/// bytes.
fn pixel_buffer_to_premul_rgba(buf: &CVPixelBuffer) -> Option<Vec<u8>> {
	let width = CVPixelBufferGetWidth(buf);
	let height = CVPixelBufferGetHeight(buf);
	if width == 0 || height == 0 {
		return None;
	}
	// SAFETY: locking `buf` read-only; paired with unlock below before
	// returning.
	let lock_rc = unsafe { CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) };
	if lock_rc != kCVReturnSuccess {
		return None;
	}
	let result = (|| {
		let base = CVPixelBufferGetBaseAddress(buf).cast::<u8>();
		if base.is_null() {
			return None;
		}
		let stride = CVPixelBufferGetBytesPerRow(buf);
		let row_bytes = width.checked_mul(4)?;
		if stride < row_bytes {
			return None;
		}
		let total = height.checked_mul(stride)?;
		// SAFETY: `buf` is locked read-only and has `height` rows of `stride`
		// bytes.
		let src = unsafe { std::slice::from_raw_parts(base, total) };
		let mut out = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
		for y in 0..height {
			let src_row = &src[y * stride..y * stride + row_bytes];
			let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
			for (s, d) in src_row
				.as_chunks::<4>()
				.0
				.iter()
				.zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
			{
				// BGRA -> RGBA (already premultiplied / opaque).
				d[0] = s[2];
				d[1] = s[1];
				d[2] = s[0];
				d[3] = s[3];
			}
		}
		Some(out)
	})();
	// SAFETY: matching unlock for the successful lock above.
	let _ = unsafe { CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) };
	result
}

/// Copies a 32BGRA `CVPixelBuffer` into a straight-alpha RGBA8 [`Bitmap`].
fn pixel_buffer_to_straight_bitmap(buf: &CVPixelBuffer) -> Option<Bitmap> {
	let width = u32::try_from(CVPixelBufferGetWidth(buf)).ok()?;
	let height = u32::try_from(CVPixelBufferGetHeight(buf)).ok()?;
	if width == 0 || height == 0 {
		return None;
	}
	// SAFETY: locking `buf` read-only; paired with unlock below before
	// returning.
	let lock_rc = unsafe { CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) };
	if lock_rc != kCVReturnSuccess {
		return None;
	}
	let result = (|| {
		let base = CVPixelBufferGetBaseAddress(buf).cast::<u8>();
		if base.is_null() {
			return None;
		}
		let w = width as usize;
		let h = height as usize;
		let stride = CVPixelBufferGetBytesPerRow(buf);
		let row_bytes = w.checked_mul(4)?;
		if stride < row_bytes {
			return None;
		}
		let total = h.checked_mul(stride)?;
		// SAFETY: `buf` is locked read-only and has `h` rows of `stride` bytes.
		let src = unsafe { std::slice::from_raw_parts(base, total) };
		let mut pixels = Vec::with_capacity(w.checked_mul(h)?);
		for y in 0..h {
			let src_row = &src[y * stride..y * stride + row_bytes];
			for px in src_row.as_chunks::<4>().0 {
				let (r, g, b, a) = (px[2], px[1], px[0], px[3]);
				let straight = if a == 255 {
					Rgba8([r, g, b, 255])
				} else {
					PremulRgba8([r, g, b, a]).unpremultiply()
				};
				pixels.push(straight);
			}
		}
		Some(Bitmap { width, height, pixels })
	})();
	// SAFETY: matching unlock for the successful lock above.
	let _ = unsafe { CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::ReadOnly) };
	result
}

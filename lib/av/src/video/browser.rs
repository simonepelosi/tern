//! A detached browser video element owns decoding, timing and audio. Only the
//! latest decoded picture crosses into the existing GPU painter.

use std::{
	cell::{Cell, RefCell},
	rc::Rc,
	sync::Arc,
};

use js_sys::{Array, Function, Reflect, Uint8Array};
use stencil_color::Rgba8;
use stencil_filetype::{Class, FileType};
use stencil_image::Bitmap;
use stencil_thread::Wake;
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
	Blob, BlobPropertyBag, CanvasRenderingContext2d, ContextAttributes2d, DomException, Event,
	HtmlCanvasElement, HtmlMediaElement, HtmlVideoElement, MediaError, Url,
};

use super::{
	VideoBackend, VideoFrame, VideoInfo, VideoState, notify_wake, premul_rgba_bytes_to_bitmap,
};
use crate::{AvError, MediaSource, Result};

const MAX_FRAME_SIDE: u32 = 1_920;
const BLOB_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MEDIA_EVENTS: &[&str] = &[
	"canplay",
	"loadedmetadata",
	"loadeddata",
	"durationchange",
	"resize",
	"seeked",
	"play",
	"pause",
	"ratechange",
	"volumechange",
	"ended",
	"error",
];

// web-sys does not bind requestVideoFrameCallback yet. The rest of the DOM
// plumbing uses its generated bindings.
#[wasm_bindgen]
extern "C" {
	#[wasm_bindgen(extends = HtmlVideoElement)]
	type FrameVideo;

	#[wasm_bindgen(method, catch, js_name = requestVideoFrameCallback)]
	fn request_video_frame(
		this: &FrameVideo,
		callback: &Function,
	) -> std::result::Result<u32, JsValue>;

	#[wasm_bindgen(method, catch, js_name = cancelVideoFrameCallback)]
	fn cancel_video_frame(this: &FrameVideo, id: u32) -> std::result::Result<(), JsValue>;

	type FrameMetadata;

	#[wasm_bindgen(method, getter, js_name = mediaTime)]
	fn media_time(this: &FrameMetadata) -> f64;

	#[wasm_bindgen(method, getter, js_name = presentedFrames)]
	fn presented_frames(this: &FrameMetadata) -> u32;
}

#[derive(Clone, Copy)]
struct Presentation {
	pts:   f64,
	count: u32,
}

struct Signals {
	wake:         Option<Wake>,
	seeked:       Cell<bool>,
	request:      Cell<Option<u32>>,
	presentation: Cell<Option<Presentation>>,
	play_error:   RefCell<Option<String>>,
}

impl Signals {
	fn wake(&self) {
		notify_wake(self.wake.as_ref());
	}

	fn play_failed(&self, err: JsValue) {
		let name = err.dyn_ref::<DomException>().map(DomException::name);
		match name.as_deref() {
			// A subsequent pause/load canceled the original play request.
			Some("AbortError") => {},
			// Keep the player available for a direct play gesture, e.g. after
			// resuming from another view under a stricter autoplay policy.
			Some("NotAllowedError") => tracing::debug!(?err, "browser blocked automatic playback"),
			_ => {
				*self.play_error.borrow_mut() =
					Some(format!("could not start video: {}", js_message(&err)));
			},
		}
		self.wake();
	}
}

#[derive(Default)]
struct Readback {
	frame:          Option<VideoFrame>,
	seq:            u64,
	quality_count:  u32,
	presentation:   Option<Presentation>,
	frame_interval: Option<f64>,
	error:          Option<String>,
}

pub(super) struct BrowserVideoBackend {
	video:              HtmlVideoElement,
	canvas:             HtmlCanvasElement,
	context:            CanvasRenderingContext2d,
	url:                String,
	headless:           bool,
	signals:            Rc<Signals>,
	on_event:           Closure<dyn FnMut(Event)>,
	on_frame:           Closure<dyn FnMut(f64, FrameMetadata)>,
	use_frame_callback: Cell<bool>,
	readback:           RefCell<Readback>,
}

impl BrowserVideoBackend {
	pub(super) fn open(source: MediaSource, headless: bool, wake: Option<Wake>) -> Result<Self> {
		let MediaSource::Bytes { data, hint_ext } = source else {
			return Err(AvError::Backend("browser video requires in-memory file data".into()));
		};
		let doc = web_sys::window()
			.and_then(|w| w.document())
			.ok_or_else(|| AvError::Backend("no browser document for video playback".into()))?;
		let video: HtmlVideoElement = doc
			.create_element("video")
			.map_err(backend_error)?
			.unchecked_into();
		video.set_preload("auto");
		video
			.set_attribute("playsinline", "")
			.map_err(backend_error)?;
		video.set_muted(headless);
		let canvas: HtmlCanvasElement = doc
			.create_element("canvas")
			.map_err(backend_error)?
			.unchecked_into();
		let settings = ContextAttributes2d::new();
		settings.set_will_read_frequently(true);
		let context: CanvasRenderingContext2d = canvas
			.get_context_with_context_options("2d", &settings)
			.map_err(backend_error)?
			.ok_or_else(|| AvError::Backend("browser video requires a 2D canvas".into()))?
			.unchecked_into();
		context
			.set_global_composite_operation("copy")
			.map_err(backend_error)?;

		let options = BlobPropertyBag::new();
		if let Some(kind) = hint_ext
			.as_deref()
			.and_then(FileType::from_extension)
			.filter(|kind| kind.class() == Class::Video)
		{
			options.set_type(kind.mime());
		}
		// Blob snapshots each typed array. Compose browser-owned Blob parts
		// to keep the JS transfer buffers bounded for large remote files.
		let parts = Array::new();
		for chunk in data.chunks(BLOB_CHUNK_BYTES) {
			// SAFETY: the Blob constructor copies the view synchronously;
			// no Rust allocation can grow wasm memory while the view is live.
			let bytes = unsafe { Uint8Array::view(chunk) };
			let part = Blob::new_with_u8_array_sequence(&Array::of1(&bytes));
			drop(bytes);
			parts.push(part.map_err(backend_error)?.as_ref());
		}
		let blob =
			Blob::new_with_blob_sequence_and_options(&parts, &options).map_err(backend_error)?;
		let url = Url::create_object_url_with_blob(&blob).map_err(backend_error)?;

		let signals = Rc::new(Signals {
			wake,
			seeked: Cell::new(false),
			request: Cell::new(None),
			presentation: Cell::new(None),
			play_error: RefCell::new(None),
		});
		let notify = Rc::clone(&signals);
		let on_event = Closure::new(move |ev: Event| {
			if ev.type_() == "seeked" {
				notify.seeked.set(true);
			}
			notify.wake();
		});
		let notify = Rc::clone(&signals);
		let on_frame = Closure::new(move |_: f64, metadata: FrameMetadata| {
			notify.request.set(None);
			notify.presentation.set(Some(Presentation {
				pts:   metadata.media_time(),
				count: metadata.presented_frames(),
			}));
			notify.wake();
		});
		let player = Self {
			video,
			canvas,
			context,
			url,
			headless,
			signals,
			on_event,
			on_frame,
			use_frame_callback: Cell::new(true),
			readback: RefCell::default(),
		};
		for &event in MEDIA_EVENTS {
			player
				.video
				.add_event_listener_with_callback(event, player.on_event.as_ref().unchecked_ref())
				.map_err(backend_error)?;
		}
		player.video.set_src(&player.url);
		Ok(player)
	}

	pub(super) fn playback_error(&self) -> Option<AvError> {
		if let Some(err) = self.video.error() {
			return Some(match err.code() {
				MediaError::MEDIA_ERR_SRC_NOT_SUPPORTED => AvError::UnsupportedFormat(
					"the browser does not support this video format or codec".into(),
				),
				MediaError::MEDIA_ERR_DECODE => {
					AvError::Decode("the browser could not decode this video".into())
				},
				MediaError::MEDIA_ERR_ABORTED => {
					AvError::Backend("video loading was interrupted".into())
				},
				_ => AvError::Backend("the browser could not load this video".into()),
			});
		}
		if self.video.ready_state() >= HtmlMediaElement::HAVE_METADATA
			&& self.video.video_width() == 0
		{
			return Some(AvError::NoVideoTrack);
		}
		if let Some(msg) = self.readback.borrow().error.as_deref() {
			return Some(AvError::Backend(msg.into()));
		}
		self
			.signals
			.play_error
			.borrow()
			.as_ref()
			.map(|msg| AvError::Backend(msg.clone()))
	}

	fn duration(&self) -> Option<f64> {
		let duration = self.video.duration();
		duration.is_finite().then_some(duration)
	}

	fn schedule_frame(&self) {
		if self.use_frame_callback.get() && self.signals.request.get().is_none() {
			let video = self.video.unchecked_ref::<FrameVideo>();
			match video.request_video_frame(self.on_frame.as_ref().unchecked_ref()) {
				Ok(id) => self.signals.request.set(Some(id)),
				Err(err) => {
					tracing::debug!(
						?err,
						"using browser video playback-quality counter instead of frame callbacks"
					);
					self.use_frame_callback.set(false);
				},
			}
		}
	}

	fn cancel_frame(&self) {
		if let Some(id) = self.signals.request.take()
			&& let Err(err) = self
				.video
				.unchecked_ref::<FrameVideo>()
				.cancel_video_frame(id)
		{
			tracing::debug!(?err, "could not cancel browser video frame callback");
		}
	}

	fn refresh_frame(&self) {
		let playing = !self.video.paused() && !self.video.ended();
		if playing {
			self.schedule_frame();
		}
		if self.video.seeking() || self.video.ready_state() < HtmlMediaElement::HAVE_CURRENT_DATA {
			return;
		}
		let mut readback = self.readback.borrow_mut();
		if readback.error.is_some() {
			return;
		}
		let (width, height) = (self.video.video_width(), self.video.video_height());
		if width == 0 || height == 0 {
			return;
		}
		let (width, height) = readback_size(width, height);
		let resize = (width, height) != (self.canvas.width(), self.canvas.height());
		let seeked = self.signals.seeked.replace(false);
		let notice = self.signals.presentation.take();
		let mut changed = seeked || resize || readback.frame.is_none();
		if let Some(notice) = notice {
			if let Some(previous) = readback.presentation {
				let frames = notice.count.saturating_sub(previous.count);
				if !seeked && frames > 0 {
					let interval = (notice.pts - previous.pts) / f64::from(frames);
					if (1.0 / 240.0..=1.0 / 5.0).contains(&interval) {
						readback.frame_interval = Some(interval);
					}
				}
			}
			readback.presentation = Some(notice);
			changed |= readback
				.frame
				.as_ref()
				.is_none_or(|frame| frame.pts_secs() != notice.pts);
		} else if !self.use_frame_callback.get() && playing {
			let quality = self.video.get_video_playback_quality();
			let count = quality
				.total_video_frames()
				.saturating_sub(quality.dropped_video_frames());
			changed |= count != readback.quality_count;
			readback.quality_count = count;
		}
		if !changed {
			return;
		}
		let pts = notice
			.filter(|_| !seeked)
			.map_or_else(|| self.video.current_time(), |p| p.pts);
		match self.read_frame(width, height, pts, resize) {
			Ok(frame) => {
				readback.frame = Some(frame);
				readback.seq += 1;
			},
			Err(err) => {
				readback.error = Some(format!("could not read video frame: {}", js_message(&err)))
			},
		}
	}

	fn read_frame(
		&self,
		width: u32,
		height: u32,
		pts: f64,
		resize: bool,
	) -> std::result::Result<VideoFrame, JsValue> {
		if resize {
			self.canvas.set_width(width);
			self.canvas.set_height(height);
			// Resizing resets the context state. Replace rather than blend
			// over the last frame (some codecs support alpha).
			self.context.set_global_composite_operation("copy")?;
		}
		let (w, h) = (f64::from(width), f64::from(height));
		self
			.context
			.draw_image_with_html_video_element_and_dw_and_dh(&self.video, 0.0, 0.0, w, h)?;
		let mut pixels = self.context.get_image_data(0.0, 0.0, w, h)?.data().0;
		for px in pixels.as_chunks_mut::<4>().0 {
			if px[3] < 255 {
				*px = Rgba8(*px).premultiply().0;
			}
		}
		Ok(VideoFrame::Rgba { width, height, pixels: Arc::from(pixels), pts_secs: pts })
	}

	fn set_number(&self, property: &str, value: f64) {
		// These setters can throw, notably for unsupported playback rates.
		if let Err(err) =
			Reflect::set(self.video.as_ref(), &JsValue::from_str(property), &JsValue::from_f64(value))
		{
			tracing::debug!(property, ?err, "browser refused video control change");
		}
		self.signals.wake();
	}
}

impl VideoBackend for BrowserVideoBackend {
	fn play(&self) {
		// Call play synchronously in the input handler so the browser keeps
		// the user's activation. Only promise observation is deferred.
		match self.video.play() {
			Ok(promise) => {
				let signals = Rc::downgrade(&self.signals);
				spawn_local(async move {
					if let Err(err) = JsFuture::from(promise).await
						&& let Some(signals) = signals.upgrade()
					{
						signals.play_failed(err);
					}
				});
			},
			Err(err) => self.signals.play_failed(err),
		}
	}

	fn pause(&self) {
		if let Err(err) = self.video.pause() {
			tracing::debug!(?err, "browser refused to pause video");
		}
	}

	fn seek(&self, secs: f64) {
		let target = self.duration().map_or(secs, |duration| secs.min(duration));
		if target != self.video.current_time() {
			self.set_number("currentTime", target);
		}
	}

	fn step_frame(&self, delta: i32) {
		self.pause();
		// HTML media only supports time seeks. Use observed cadence when
		// available, with a nominal 30 fps step before playback starts.
		let interval = self.readback.borrow().frame_interval.unwrap_or(1.0 / 30.0);
		self.seek((self.video.current_time() + f64::from(delta) * interval).max(0.0));
	}

	fn set_volume(&self, volume: f32) {
		self.set_number("volume", f64::from(volume));
	}

	fn set_muted(&self, muted: bool) {
		self.video.set_muted(self.headless || muted);
	}

	fn set_rate(&self, rate: f32) {
		self.set_number("playbackRate", f64::from(rate));
	}

	fn set_looping(&self, looping: bool) {
		self.video.set_loop(looping);
	}

	fn state(&self) -> VideoState {
		let ended = self.video.ended();
		let duration_secs = self.duration();
		let readback = self.readback.borrow();
		VideoState {
			playing: !self.video.paused() && !ended,
			position_secs: self.video.current_time(),
			duration_secs,
			volume: self.video.volume() as f32,
			muted: self.video.muted(),
			rate: self.video.playback_rate() as f32,
			looping: self.video.loop_(),
			ended,
			ready: readback.frame.is_some(),
			info: VideoInfo {
				width: self.video.video_width(),
				height: self.video.video_height(),
				fps: readback
					.frame_interval
					.map_or(0.0, |secs| secs.recip() as f32),
				duration_secs,
				backend: "Browser",
				// The element plays its audio tracks without needing to enumerate
				// them; browsers don't expose track/codec metadata uniformly.
				..VideoInfo::default()
			},
		}
	}

	fn latest_frame(&self) -> Option<(u64, VideoFrame)> {
		self.refresh_frame();
		let readback = self.readback.borrow();
		let &VideoFrame::Rgba { width, height, ref pixels, pts_secs } = readback.frame.as_ref()?;
		Some((readback.seq, VideoFrame::Rgba { width, height, pixels: Arc::clone(pixels), pts_secs }))
	}

	fn copy_frame_rgba(&self) -> Option<Bitmap> {
		let readback = self.readback.borrow();
		let &VideoFrame::Rgba { width, height, ref pixels, .. } = readback.frame.as_ref()?;
		premul_rgba_bytes_to_bitmap(width, height, pixels)
	}
}

impl Drop for BrowserVideoBackend {
	fn drop(&mut self) {
		self.cancel_frame();
		for &event in MEDIA_EVENTS {
			let _ = self
				.video
				.remove_event_listener_with_callback(event, self.on_event.as_ref().unchecked_ref());
		}
		let _ = self.video.pause();
		let _ = self.video.remove_attribute("src");
		self.video.load();
		let _ = Url::revoke_object_url(&self.url);
	}
}

fn readback_size(width: u32, height: u32) -> (u32, u32) {
	let max = width.max(height);
	if max <= MAX_FRAME_SIDE {
		return (width, height);
	}
	let scale = f64::from(MAX_FRAME_SIDE) / f64::from(max);
	let downscale = |side| (f64::from(side) * scale).round().max(1.0) as u32;
	(downscale(width), downscale(height))
}

fn js_message(err: &JsValue) -> String {
	err.dyn_ref::<DomException>()
		.map(DomException::message)
		.or_else(|| {
			err.dyn_ref::<js_sys::Error>()
				.map(|err| err.message().into())
		})
		.or_else(|| err.as_string())
		.unwrap_or_else(|| "unexpected browser error".into())
}

fn backend_error(err: JsValue) -> AvError {
	AvError::Backend(js_message(&err))
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};

	use js_sys::Promise;
	use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

	use super::*;

	wasm_bindgen_test_configure!(run_in_browser);

	#[wasm_bindgen_test]
	async fn corrupt_video_wakes_the_view_and_reports_a_load_error() {
		let wakes = Arc::new(AtomicUsize::new(0));
		let counter = Arc::clone(&wakes);
		let player = BrowserVideoBackend::open(
			MediaSource::bytes(Arc::<[u8]>::from(&b"not an MP4"[..]), Some("mp4".into())),
			true,
			Some(Wake::new(move || {
				counter.fetch_add(1, Ordering::Relaxed);
			})),
		)
		.unwrap();
		assert!(player.playback_error().is_none());
		let window = web_sys::window().unwrap();
		let mut timer = None;
		let error = Promise::new(&mut |resolve, reject| {
			player
				.video
				.add_event_listener_with_callback("error", &resolve)
				.unwrap();
			timer = Some(
				window
					.set_timeout_with_callback_and_timeout_and_arguments_0(&reject, 3_000)
					.unwrap(),
			);
		});
		let result = JsFuture::from(error).await;
		window.clear_timeout_with_handle(timer.unwrap());
		result.expect("corrupt video should emit an error, not stay loading indefinitely");
		assert!(matches!(
			player.playback_error(),
			Some(AvError::UnsupportedFormat(_) | AvError::Decode(_))
		));
		assert!(player.latest_frame().is_none());
		assert!(wakes.load(Ordering::Relaxed) > 0, "the error must schedule a view update");
	}
}

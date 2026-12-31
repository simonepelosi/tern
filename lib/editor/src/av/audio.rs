//! [`AudioView`]: the native GPU audio player (`Mode::Audio`).
//!
//! Opens audio streams off the UI thread via `stencil_code::work`, extracts a
//! 240-bin waveform and embedded cover art, and renders a Geist Glass audio
//! card with GPU waveform scrubbing, timecode readout, transport controls,
//! speed/loop toggles, and an interactive volume slider.

use std::{
	cell::RefCell,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
};

use stencil_av::{AudioInfo, AudioPlayer, MediaSource, extract_waveform};
use stencil_code::{
	MenuContext,
	work::{self, Budget, Handle, Task},
};
use stencil_color::Rgba;
use stencil_icons::Icon;
use stencil_kit::decorative_icon;
use stencil_math::{Rect, Size};
use stencil_thread::Wake;
use stencil_ui::{
	Document, Event, EventKind, ImageKey, Key, NodeId, PaintCx, Painted, PointerButton, VarColor,
	gfx::{self, Radii, Sampling},
	ui,
};

use super::{
	CoverBitmap, VolumeBarPainted, VolumeBarState, decode_cover_art, file_display_name, format_rate,
	format_sample_rate, format_time_pair, format_timecode, fraction_x, is_secondary_click,
	media_extension, next_rate, set_button_icon, set_vol_drag,
};
use crate::{EditorAction, host::with_state};

/// Number of amplitude bins extracted for the GPU waveform bar graph.
const WAVEFORM_BINS: usize = 240;

/// Identifies the source currently loaded or opening in [`AudioView`].
#[derive(Default)]
enum AudioSourceKey {
	#[default]
	None,
	Path(PathBuf),
	Bytes(Arc<[u8]>),
}

/// Output of [`OpenAudioTask`].
struct AudioOpenResult {
	player:   Result<AudioPlayer, String>,
	waveform: Vec<f32>,
	cover:    Option<CoverBitmap>,
}

/// Background worker task opening [`AudioPlayer`], extracting its waveform, and
/// decoding any embedded cover art.
struct OpenAudioTask {
	source:   MediaSource,
	headless: bool,
	wake:     Wake,
	done:     bool,
}

impl Task for OpenAudioTask {
	type Out = AudioOpenResult;

	fn run(&mut self, _budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let player =
				AudioPlayer::open(self.source.clone(), self.headless, Some(self.wake.clone()))
					.map_err(|err| err.to_string());
			let (waveform, cover) = match &player {
				Ok(p) => {
					let wf = extract_waveform(&self.source, WAVEFORM_BINS).unwrap_or_default();
					let st = p.state();
					let cov = st
						.info
						.metadata
						.cover_art
						.as_deref()
						.and_then(decode_cover_art);
					(wf, cov)
				},
				Err(_) => (Vec::new(), None),
			};
			out.push(AudioOpenResult { player, waveform, cover });
		}
		true
	}
}

/// Shared state read by [`WaveformPainted`].
#[derive(Default)]
struct WaveformState {
	bars:       Vec<f32>,
	progress:   f32,
	hover:      Option<f32>,
	scrubbing:  bool,
	loading:    bool,
	has_source: bool,
}

/// Shared state read by [`CoverArtPainted`].
#[derive(Default)]
struct CoverArtState {
	image: Option<(ImageKey, Size)>,
}

/// GPU painter for embedded album cover art inside `.ed-audio-art`.
struct CoverArtPainted {
	state: Rc<RefCell<CoverArtState>>,
}

impl CoverArtPainted {
	fn new(state: &Rc<RefCell<CoverArtState>>) -> Self {
		Self { state: Rc::clone(state) }
	}
}

impl Painted for CoverArtPainted {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some((key, size)) = self.state.borrow().image else {
			return;
		};
		let Some(img) = cx.image(key) else {
			return;
		};
		let bounds = cx.content.raw();
		if bounds.w <= 1.0 || bounds.h <= 1.0 || size.w <= 0.0 || size.h <= 0.0 {
			return;
		}
		// Aspect-fill (object-fit: cover) inside the rounded artwork square.
		let src_aspect = size.w / size.h;
		let dst_aspect = bounds.w / bounds.h;
		let (w, h) = if src_aspect > dst_aspect {
			(bounds.h * src_aspect, bounds.h)
		} else {
			(bounds.w, bounds.w / src_aspect)
		};
		let rect = Rect::new(bounds.x + (bounds.w - w) * 0.5, bounds.y + (bounds.h - h) * 0.5, w, h);
		let radii = cx.radii();
		cx.scene.push_clip(bounds, radii);
		cx.scene
			.image(rect, Radii::ZERO, img, 1.0, Sampling::HighQuality);
		cx.scene.pop_clip();
	}
}

/// GPU painter for the interactive audio waveform scrubber (`.ed-audio-wave`).
struct WaveformPainted {
	state:  Rc<RefCell<WaveformState>>,
	tokens: [VarColor; 4],
}

impl WaveformPainted {
	fn new(state: &Rc<RefCell<WaveformState>>) -> Self {
		Self { state: Rc::clone(state), tokens: Default::default() }
	}
}

impl Painted for WaveformPainted {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let st = self.state.borrow();
		let bounds = cx.content.raw();
		if bounds.w <= 4.0 || bounds.h <= 4.0 {
			return;
		}

		let [accent_tok, unplayed_tok, hover_tok, head_tok] = &mut self.tokens;
		accent_tok.sync(cx.style, "--accent");
		unplayed_tok.sync(cx.style, "--ed-av-bar");
		hover_tok.sync(cx.style, "--ed-av-hover");
		head_tok.sync(cx.style, "--ed-av-playhead");

		let accent = accent_tok.get(Rgba::new(0.24, 0.56, 0.98, 1.0));
		let unplayed = unplayed_tok.get(Rgba::new(0.54, 0.56, 0.62, 0.34));
		let hover_line = hover_tok.get(Rgba::new(0.65, 0.68, 0.74, 0.55));
		let playhead = head_tok.get(accent);

		let pad_y = 6.0;
		let inner_h = (bounds.h - pad_y * 2.0).max(4.0);
		let mid_y = bounds.y + bounds.h * 0.5;

		// Pick a crisp bar count that fits cleanly in the current width.
		let target_pitch = 4.0_f32;
		let max_bars = ((bounds.w / target_pitch).floor() as usize).clamp(16, WAVEFORM_BINS);
		let bar_count = if st.bars.is_empty() {
			max_bars.min(80)
		} else {
			max_bars.min(st.bars.len())
		};
		let step = bounds.w / bar_count as f32;
		let bar_w = (step * 0.58).clamp(1.5, 3.0);
		let bar_r = Radii::all(bar_w * 0.5);
		let progress = st.progress.clamp(0.0, 1.0);
		let play_x = bounds.x + bounds.w * progress;

		let played_paint = gfx::Paint::Solid(accent);
		let unplayed_paint = gfx::Paint::Solid(unplayed);
		let hover_tint = gfx::Paint::Solid(accent.with_alpha(accent.a() * 0.58));

		for i in 0..bar_count {
			let amp = if !st.bars.is_empty() {
				let start = (i * st.bars.len()) / bar_count;
				let end = (((i + 1) * st.bars.len()) / bar_count)
					.max(start + 1)
					.min(st.bars.len());
				let mut peak = 0.0_f32;
				for &v in &st.bars[start..end] {
					if v > peak {
						peak = v;
					}
				}
				// Perceptual curve so quiet passages remain legible.
				peak.clamp(0.0, 1.0).powf(0.72)
			} else if st.loading || st.has_source {
				// Subtle flat placeholder wave while loading or for silent tracks.
				0.10
			} else {
				0.08
			};

			let h = (amp * inner_h).max(3.0);
			let x = bounds.x + (i as f32 + 0.5) * step - bar_w * 0.5;
			let y = mid_y - h * 0.5;
			let center_x = x + bar_w * 0.5;

			let paint = if center_x <= play_x {
				&played_paint
			} else if let Some(hx) = st.hover.map(|f| bounds.x + bounds.w * f)
				&& center_x <= hx
			{
				&hover_tint
			} else {
				&unplayed_paint
			};

			cx.scene.fill(Rect::new(x, y, bar_w, h), bar_r, paint);
		}

		// Hover preview hairline.
		if let Some(hover) = st.hover {
			let hx = (bounds.x + bounds.w * hover.clamp(0.0, 1.0)).round();
			cx.scene.fill(
				Rect::new(hx - 0.5, bounds.y + 2.0, 1.0, (bounds.h - 4.0).max(2.0)),
				Radii::all(0.5),
				&gfx::Paint::Solid(hover_line),
			);
		}

		// Playhead hairline.
		if !st.loading && st.has_source {
			let px = play_x.clamp(bounds.x + 1.0, bounds.right() - 1.0);
			let head_w = if st.scrubbing { 2.5 } else { 2.0 };
			cx.scene.fill(
				Rect::new(px - head_w * 0.5, bounds.y + 1.0, head_w, (bounds.h - 2.0).max(2.0)),
				Radii::all(head_w * 0.5),
				&gfx::Paint::Solid(playhead),
			);
		}
	}
}

/// Handle to a mounted [`AudioView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AudioHandle {
	pub(crate) root: NodeId,
}

impl AudioHandle {
	/// Mounts an [`AudioView`] inside `parent`.
	pub fn mount(doc: &mut Document, parent: NodeId, waker: &Wake) -> Self {
		AudioView::mount(doc, parent, waker)
	}

	/// Wraps an already-mounted `.ed-audio` root node.
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// `.ed-audio`.
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Borrows the mounted [`AudioView`].
	#[must_use]
	pub fn get(self, doc: &Document) -> Option<&AudioView> {
		doc.state(self.root)
	}

	/// Borrows the mounted [`AudioView`] mutably alongside `doc`.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut AudioView) -> R,
	) -> Option<R> {
		with_state::<AudioView, R>(doc, self.root, f)
	}

	/// Advances one frame of playback; see [`AudioView::tick`].
	pub fn tick(self, doc: &mut Document, now: f64) -> bool {
		self.with(doc, |doc, v| v.tick(doc, now)).unwrap_or(false)
	}

	/// Releases playback resources and removes the `.ed-audio` root node.
	pub fn unmount(self, doc: &mut Document) {
		if let Some(view) = doc.take_state::<AudioView>(self.root) {
			view.unmount(doc);
		}
	}
}

/// Native GPU audio player view (`Mode::Audio`).
pub struct AudioView {
	root:          NodeId,
	card:          NodeId,
	art:           NodeId,
	emblem:        NodeId,
	title_el:      NodeId,
	sub_el:        NodeId,
	badge_el:      NodeId,
	wave:          NodeId,
	play_btn:      NodeId,
	time_el:       NodeId,
	rate_btn:      NodeId,
	loop_btn:      NodeId,
	mute_btn:      NodeId,
	vol_bar:       NodeId,
	error_box:     NodeId,
	error_detail:  NodeId,
	waker:         Wake,
	headless:      bool,
	source_key:    AudioSourceKey,
	name:          String,
	opening:       Option<Handle<AudioOpenResult>>,
	player:        Option<AudioPlayer>,
	info:          Option<AudioInfo>,
	error:         Option<String>,
	wave_state:    Rc<RefCell<WaveformState>>,
	cover_state:   Rc<RefCell<CoverArtState>>,
	vol_state:     Rc<RefCell<VolumeBarState>>,
	shown_playing: bool,
	shown_muted:   bool,
	shown_looping: bool,
	shown_rate:    String,
	shown_time:    String,
	last_pos_secs: f64,
	duration_secs: Option<f64>,
	scrubbing_vol: bool,
}

impl AudioView {
	/// Mounts an [`AudioView`] inside `parent`.
	pub fn mount(doc: &mut Document, parent: NodeId, waker: &Wake) -> AudioHandle {
		let (mut card, mut art, mut emblem, mut title_el, mut sub_el, mut badge_el) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let (mut wave, mut rewind_btn, mut play_btn, mut fwd_btn, mut time_el) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let (mut rate_btn, mut loop_btn, mut mute_btn, mut vol_bar) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let (mut error_box, mut err_ic, mut error_detail) =
			(NodeId::default(), NodeId::default(), NodeId::default());
		let root = ui!(retain doc, parent =>
			<div class="ed-audio" tabindex="0" role="region" aria-label={stencil_i18n::tr!("av.audio_player")}>
				<div ref={&mut card} class="ed-audio-card">
					<div class="ed-audio-head">
						<div ref={&mut art} class="ed-audio-art">
							<span ref={&mut emblem} class="ed-audio-emblem"/>
						</div>
						<div class="ed-audio-meta">
							<div ref={&mut title_el} class="ed-audio-title">{stencil_i18n::tr!("av.audio")}</div>
							<div ref={&mut sub_el} class="ed-audio-sub"/>
							<div ref={&mut badge_el} class="ed-audio-badge"/>
						</div>
					</div>
					<div ref={&mut wave} class="ed-audio-wave" role="slider" aria-label={stencil_i18n::tr!("av.seek_timeline")}/>
					<div class="ed-audio-controls">
						<button ref={&mut play_btn} class="ed-av-play" title={stencil_i18n::tr!("av.play")} aria-label={stencil_i18n::tr!("av.play")}/>
						<div class="ed-av-group ed-av-steps">
							<button ref={&mut rewind_btn} class="ed-av-btn" title={stencil_i18n::tr!("av.back_10s")} aria-label={stencil_i18n::tr!("av.back_10_seconds")}/>
							<button ref={&mut fwd_btn} class="ed-av-btn" title={stencil_i18n::tr!("av.forward_10s")} aria-label={stencil_i18n::tr!("av.forward_10_seconds")}/>
						</div>
						<div class="ed-av-group ed-av-volume">
							<button ref={&mut mute_btn} class="ed-av-btn" title={stencil_i18n::tr!("av.mute")} aria-label={stencil_i18n::tr!("av.toggle_mute")}/>
							<div ref={&mut vol_bar} class="ed-av-vol" role="slider" aria-label={stencil_i18n::tr!("av.volume")}/>
						</div>
						<span ref={&mut time_el} class="ed-av-time">"00:00 / 00:00"</span>
						<span class="ed-av-sp"/>
						<div class="ed-av-group ed-av-opts">
							<button ref={&mut rate_btn} class="ed-av-rate" title={stencil_i18n::tr!("av.playback_speed")} aria-label={stencil_i18n::tr!("av.playback_speed")}>"1×"</button>
							<button ref={&mut loop_btn} class="ed-av-btn" title={stencil_i18n::tr!("media_image.loop")} aria-label={stencil_i18n::tr!("av.toggle_loop")}/>
						</div>
					</div>
				</div>
				<div ref={&mut error_box} class="ed-av-error ed-off" role="alert">
					<span ref={&mut err_ic} class="ed-av-error-ic"/>
					<div class="ed-av-error-t">{stencil_i18n::tr!("av.cannot_play_audio")}</div>
					<div ref={&mut error_detail} class="ed-av-error-s"/>
				</div>
			</div>
		);

		decorative_icon(doc, Icon::Wave, emblem);
		decorative_icon(doc, Icon::Rewind, rewind_btn);
		set_button_icon(doc, play_btn, Icon::Play);
		decorative_icon(doc, Icon::FastForward, fwd_btn);
		decorative_icon(doc, Icon::Repeat, loop_btn);
		set_button_icon(doc, mute_btn, Icon::Volume);
		decorative_icon(doc, Icon::Warn, err_ic);

		doc.on(root, EventKind::KeyDown, move |doc, ev| on_keydown(doc, root, ev));
		doc.on(root, EventKind::PointerDown, move |doc, ev| on_root_down(doc, root, ev));

		doc.on(wave, EventKind::PointerDown, move |doc, ev| on_wave_down(doc, root, ev));
		doc.on(wave, EventKind::PointerMove, move |doc, ev| on_wave_move(doc, root, ev));
		doc.on(wave, EventKind::PointerUp, move |doc, ev| on_wave_up(doc, root, ev));
		doc.on(wave, EventKind::PointerCancel, move |doc, _| on_wave_cancel(doc, root));
		doc.on(wave, EventKind::PointerLeave, move |doc, _| on_wave_leave(doc, root));

		for btn in [rewind_btn, play_btn, fwd_btn, rate_btn, loop_btn, mute_btn] {
			doc.on(btn, EventKind::PointerDown, |_, ev| ev.stop());
		}
		doc.on(rewind_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.seek_delta(doc, -10.0));
		});
		doc.on(play_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.toggle(doc));
		});
		doc.on(fwd_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.seek_delta(doc, 10.0));
		});
		doc.on(rate_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.cycle_rate(doc));
		});
		doc.on(loop_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.toggle_loop(doc));
		});
		doc.on(mute_btn, EventKind::Click, move |doc, _| {
			with_audio(doc, root, |doc, v| v.toggle_mute(doc));
		});

		doc.on(vol_bar, EventKind::PointerDown, move |doc, ev| on_vol_down(doc, root, ev));
		doc.on(vol_bar, EventKind::PointerMove, move |doc, ev| on_vol_move(doc, root, ev));
		doc.on(vol_bar, EventKind::PointerUp, move |doc, ev| on_vol_up(doc, root, ev));
		doc.on(vol_bar, EventKind::PointerCancel, move |doc, _| on_vol_cancel(doc, root));
		doc.on(vol_bar, EventKind::PointerEnter, move |doc, _| on_vol_hover(doc, root, true));
		doc.on(vol_bar, EventKind::PointerLeave, move |doc, _| on_vol_hover(doc, root, false));

		let wave_state = Rc::new(RefCell::new(WaveformState::default()));
		let cover_state = Rc::new(RefCell::new(CoverArtState::default()));
		let vol_state = Rc::new(RefCell::new(VolumeBarState { volume: 1.0, ..Default::default() }));

		doc.set_painted(wave, WaveformPainted::new(&wave_state));
		doc.set_painted(art, CoverArtPainted::new(&cover_state));
		doc.set_painted(vol_bar, VolumeBarPainted::new(&vol_state));

		let view = Self {
			root,
			card,
			art,
			emblem,
			title_el,
			sub_el,
			badge_el,
			wave,
			play_btn,
			time_el,
			rate_btn,
			loop_btn,
			mute_btn,
			vol_bar,
			error_box,
			error_detail,
			waker: waker.clone(),
			headless: false,
			source_key: AudioSourceKey::None,
			name: String::new(),
			opening: None,
			player: None,
			info: None,
			error: None,
			wave_state,
			cover_state,
			vol_state,
			shown_playing: false,
			shown_muted: false,
			shown_looping: false,
			shown_rate: String::from("1×"),
			shown_time: String::from("00:00 / 00:00"),
			last_pos_secs: 0.0,
			duration_secs: None,
			scrubbing_vol: false,
		};
		doc.set_state(root, view);
		AudioHandle { root }
	}

	/// The `.ed-audio` root element.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// Gives the player keyboard focus.
	pub fn focus(&self, doc: &mut Document) {
		doc.focus(self.root);
	}

	/// Releases playback resources and removes the `.ed-audio` root node.
	pub fn unmount(mut self, doc: &mut Document) {
		self.release(doc);
		if doc.contains(self.root) {
			doc.remove(self.root);
		}
	}

	/// Sets whether new streams open against a silent deterministic headless
	/// audio sink.
	pub const fn set_headless(&mut self, headless: bool) {
		self.headless = headless;
	}

	/// Pauses playback if currently playing.
	pub fn pause(&self) {
		if let Some(player) = &self.player {
			player.pause();
		}
	}

	/// Streams an audio file directly from disk at `path`. Cheap no-op when
	/// `path` is already loaded or opening.
	pub fn show_path(&mut self, doc: &mut Document, path: &Path, name: &str) {
		if let AudioSourceKey::Path(prev) = &self.source_key
			&& prev.as_path() == path
		{
			return;
		}
		let display_name = if name.is_empty() {
			path.to_string_lossy().into_owned()
		} else {
			name.to_owned()
		};
		self.source_key = AudioSourceKey::Path(path.to_path_buf());
		self.open_source(doc, MediaSource::path(path), display_name);
	}

	/// Loads an audio file from in-memory `bytes` (remote files, `QuickLook`,
	/// tests). Cheap no-op when `bytes` points to the same allocation.
	pub fn show_bytes(&mut self, doc: &mut Document, bytes: &Arc<[u8]>, name: &str) {
		if let AudioSourceKey::Bytes(prev) = &self.source_key
			&& Arc::ptr_eq(prev, bytes)
		{
			return;
		}
		self.source_key = AudioSourceKey::Bytes(Arc::clone(bytes));
		let ext = media_extension(name);
		self.open_source(doc, MediaSource::bytes(Arc::clone(bytes), ext), name.to_owned());
	}

	/// Starts background opening of `source` after clearing any previous
	/// playback state.
	fn open_source(&mut self, doc: &mut Document, source: MediaSource, name: String) {
		self.clear_active(doc);
		self.name = name;
		self.error = None;
		self.info = None;
		self.duration_secs = None;
		self.last_pos_secs = 0.0;

		let title = file_display_name(&self.name, &stencil_i18n::tr!("av.audio"));
		doc.set_text(self.title_el, &title);
		doc.set_text(self.sub_el, "");
		doc.set_text(self.badge_el, "");
		doc.add_class(self.error_box, "ed-off");
		doc.remove_class(self.card, "ed-off");
		doc.add_class(self.root, "loading");
		doc.remove_class(self.emblem, "ed-off");

		{
			let mut ws = self.wave_state.borrow_mut();
			ws.bars.clear();
			ws.progress = 0.0;
			ws.hover = None;
			ws.scrubbing = false;
			ws.loading = true;
			ws.has_source = true;
		}
		doc.mark_paint(self.wave);
		doc.mark_paint(self.art);

		let wake = self.waker.clone();
		let headless = self.headless;
		self.opening = Some(work::spawn(
			OpenAudioTask { source, headless, wake: wake.clone(), done: false },
			wake,
		));
	}

	/// Polls background open completion and live playback state; returns `true`
	/// while loading or playing so the frame loop keeps advancing.
	pub fn tick(&mut self, doc: &mut Document, _now: f64) -> bool {
		let mut open_result = None;
		if let Some(handle) = &self.opening {
			let done = handle.drain(|res| open_result = Some(res));
			if open_result.is_some() || done {
				self.opening = None;
			} else {
				#[cfg(wasm)]
				work::drive(doc);
			}
		}

		if let Some(res) = open_result {
			self.apply_open_result(doc, res);
		}

		let Some(player) = &self.player else {
			return self.opening.is_some();
		};

		let st = player.state();
		self.duration_secs = st.duration_secs;

		let scrubbing = self.wave_state.borrow().scrubbing;
		if !scrubbing {
			let pos = st.position_secs;
			let progress = st
				.duration_secs
				.filter(|&d| d > 0.0)
				.map_or(0.0, |d| (pos / d).clamp(0.0, 1.0) as f32);
			let moved = (pos - self.last_pos_secs).abs() > 1e-3;
			self.last_pos_secs = pos;
			let old_progress = self.wave_state.borrow().progress;
			if moved || (old_progress - progress).abs() > 1e-4 {
				self.wave_state.borrow_mut().progress = progress;
				doc.mark_paint(self.wave);
			}
			self.sync_timecode(doc, pos, st.duration_secs);
		}

		self.sync_controls(doc, st.playing, st.muted, st.looping, st.rate, st.volume);
		st.playing || self.opening.is_some()
	}

	/// True once background open and waveform extraction have finished (even
	/// when paused).
	pub const fn settled(&self) -> bool {
		self.opening.is_none()
	}

	/// Concise toolbar facts summary, e.g. `"WAV · 44.1 kHz · 2 ch · 00:05"`.
	pub fn summary(&self) -> String {
		let Some(info) = &self.info else {
			return String::new();
		};
		let mut parts = Vec::with_capacity(4);
		let codec = display_codec_name(&info.codec, &self.name);
		if !codec.is_empty() {
			parts.push(codec);
		}
		if info.sample_rate > 0 {
			parts.push(format_sample_rate(info.sample_rate));
		}
		if info.channels > 0 {
			parts.push(format!("{} ch", info.channels));
		}
		if let Some(dur) = self.duration_secs.or(info.duration_secs)
			&& dur.is_finite()
			&& dur >= 0.0
		{
			parts.push(format_timecode(dur));
		}
		parts.join(" · ")
	}

	/// Stops playback, drops the worker thread, and releases uploaded GPU cover
	/// art.
	pub fn release(&mut self, doc: &mut Document) {
		self.clear_active(doc);
		self.source_key = AudioSourceKey::None;
	}

	/// Drops the active player, open handle, and cover texture.
	fn clear_active(&mut self, doc: &mut Document) {
		self.opening = None;
		self.player = None;
		if let Some((key, _)) = self.cover_state.borrow_mut().image.take() {
			doc.release_image_for(self.art, key);
		}
	}

	/// Applies the completed background open result to DOM and painters.
	fn apply_open_result(&mut self, doc: &mut Document, res: AudioOpenResult) {
		doc.remove_class(self.root, "loading");
		match res.player {
			Ok(player) => {
				let st = player.state();
				let info = st.info.clone();
				self.duration_secs = st.duration_secs.or(info.duration_secs);
				self.last_pos_secs = st.position_secs;

				let title = info
					.metadata
					.title
					.as_deref()
					.filter(|s| !s.trim().is_empty())
					.map_or_else(
						|| file_display_name(&self.name, &stencil_i18n::tr!("av.audio")),
						str::to_owned,
					);
				doc.set_text(self.title_el, &title);

				let sub = match (
					info
						.metadata
						.artist
						.as_deref()
						.filter(|s| !s.trim().is_empty()),
					info
						.metadata
						.album
						.as_deref()
						.filter(|s| !s.trim().is_empty()),
				) {
					(Some(a), Some(b)) => format!("{a} · {b}"),
					(Some(a), None) => a.to_owned(),
					(None, Some(b)) => b.to_owned(),
					(None, None) => String::new(),
				};
				doc.set_text(self.sub_el, &sub);

				let mut badge_parts = Vec::with_capacity(4);
				let codec = display_codec_name(&info.codec, &self.name);
				if !codec.is_empty() {
					badge_parts.push(codec);
				}
				if info.sample_rate > 0 {
					badge_parts.push(format_sample_rate(info.sample_rate));
				}
				if info.channels > 0 {
					badge_parts.push(format!("{} ch", info.channels));
				}
				if let Some(kbps) = info.bitrate_kbps
					&& kbps > 0
				{
					badge_parts.push(format!("{kbps} kbps"));
				}
				doc.set_text(self.badge_el, &badge_parts.join(" · "));

				if let Some(bmp) = res.cover {
					let key = doc.add_mipmapped_image_for(self.art, gfx::ImageData {
						width:  bmp.width,
						height: bmp.height,
						format: gfx::ImageFormat::Rgba8Premul,
						bytes:  bmp.pixels,
					});
					let size = Size::new(bmp.width as f32, bmp.height as f32);
					if let Some((old, _)) = self.cover_state.borrow_mut().image.replace((key, size)) {
						doc.release_image_for(self.art, old);
					}
					doc.add_class(self.emblem, "ed-off");
					doc.mark_paint(self.art);
				} else {
					doc.remove_class(self.emblem, "ed-off");
				}

				{
					let mut ws = self.wave_state.borrow_mut();
					ws.bars = res.waveform;
					ws.loading = false;
					ws.progress = 0.0;
					ws.has_source = true;
				}
				doc.mark_paint(self.wave);

				self.info = Some(info);
				self.player = Some(player);
				self.error = None;
				doc.add_class(self.error_box, "ed-off");
				doc.remove_class(self.card, "ed-off");
				self.sync_timecode(doc, st.position_secs, self.duration_secs);
				self.sync_controls(doc, st.playing, st.muted, st.looping, st.rate, st.volume);
			},
			Err(msg) => {
				self.error = Some(msg.clone());
				self.player = None;
				self.wave_state.borrow_mut().loading = false;
				doc.set_text(self.error_detail, &msg);
				doc.add_class(self.card, "ed-off");
				doc.remove_class(self.error_box, "ed-off");
			},
		}
	}

	fn sync_timecode(&mut self, doc: &mut Document, pos: f64, dur: Option<f64>) {
		let label = format_time_pair(pos, dur);
		if label != self.shown_time {
			self.shown_time = label;
			doc.set_text(self.time_el, &self.shown_time);
		}
	}

	fn sync_controls(
		&mut self,
		doc: &mut Document,
		playing: bool,
		muted: bool,
		looping: bool,
		rate: f32,
		volume: f32,
	) {
		if playing != self.shown_playing {
			self.shown_playing = playing;
			set_button_icon(doc, self.play_btn, if playing { Icon::Pause } else { Icon::Play });
			let label = if playing {
				stencil_i18n::tr!("av.pause")
			} else {
				stencil_i18n::tr!("av.play")
			};
			doc.set_attr(self.play_btn, "title", label.clone());
			doc.set_attr(self.play_btn, "aria-label", label);
			doc.toggle_class(self.play_btn, "playing", playing);
		}
		if muted != self.shown_muted {
			self.shown_muted = muted;
			set_button_icon(doc, self.mute_btn, if muted { Icon::VolumeX } else { Icon::Volume });
			doc.toggle_class(self.mute_btn, "on", muted);
			let label = if muted {
				stencil_i18n::tr!("av.unmute")
			} else {
				stencil_i18n::tr!("av.mute")
			};
			doc.set_attr(self.mute_btn, "title", label.clone());
			doc.set_attr(self.mute_btn, "aria-label", label);
		}
		if looping != self.shown_looping {
			self.shown_looping = looping;
			doc.toggle_class(self.loop_btn, "on", looping);
		}
		let rate_str = format_rate(rate);
		if rate_str != self.shown_rate {
			self.shown_rate = rate_str;
			doc.set_text(self.rate_btn, &self.shown_rate);
		}
		let vol_changed = {
			let mut vs = self.vol_state.borrow_mut();
			if (vs.volume - volume).abs() > 1e-3 || vs.muted != muted {
				vs.volume = volume;
				vs.muted = muted;
				true
			} else {
				false
			}
		};
		if vol_changed {
			doc.mark_paint(self.vol_bar);
		}
	}

	fn toggle(&mut self, doc: &mut Document) {
		if let Some(player) = &self.player {
			player.toggle();
			let st = player.state();
			self.sync_controls(doc, st.playing, st.muted, st.looping, st.rate, st.volume);
		}
	}

	fn seek_delta(&mut self, doc: &mut Document, delta_secs: f64) {
		if let Some(player) = &self.player {
			let st = player.state();
			let target = (st.position_secs + delta_secs).max(0.0);
			let target = st.duration_secs.map_or(target, |d| target.min(d));
			player.seek(target);
			self.last_pos_secs = target;
			if let Some(d) = st.duration_secs
				&& d > 0.0
			{
				self.wave_state.borrow_mut().progress = (target / d).clamp(0.0, 1.0) as f32;
				doc.mark_paint(self.wave);
			}
			self.sync_timecode(doc, target, st.duration_secs);
		}
	}

	fn seek_fraction(&mut self, doc: &mut Document, frac: f32) {
		let frac = frac.clamp(0.0, 1.0);
		self.wave_state.borrow_mut().progress = frac;
		doc.mark_paint(self.wave);
		if let Some(dur) = self.duration_secs
			&& dur > 0.0
		{
			let target = f64::from(frac) * dur;
			self.last_pos_secs = target;
			self.sync_timecode(doc, target, Some(dur));
			if let Some(player) = &self.player {
				player.seek(target);
			}
		}
	}

	fn cycle_rate(&mut self, doc: &mut Document) {
		if let Some(player) = &self.player {
			let st = player.state();
			let next = next_rate(st.rate);
			player.set_rate(next);
			self.sync_controls(doc, st.playing, st.muted, st.looping, next, st.volume);
		}
	}

	fn toggle_loop(&mut self, doc: &mut Document) {
		if let Some(player) = &self.player {
			let st = player.state();
			let next = !st.looping;
			player.set_looping(next);
			self.sync_controls(doc, st.playing, st.muted, next, st.rate, st.volume);
		}
	}

	fn toggle_mute(&mut self, doc: &mut Document) {
		if let Some(player) = &self.player {
			let st = player.state();
			let next = !st.muted;
			player.set_muted(next);
			self.sync_controls(doc, st.playing, next, st.looping, st.rate, st.volume);
		}
	}

	fn adjust_volume(&mut self, doc: &mut Document, delta: f32) {
		if let Some(player) = &self.player {
			let st = player.state();
			let next = (st.volume + delta).clamp(0.0, 1.0);
			let muted = if delta > 0.0 { false } else { st.muted };
			if muted != st.muted {
				player.set_muted(muted);
			}
			player.set_volume(next);
			self.sync_controls(doc, st.playing, muted, st.looping, st.rate, next);
		}
	}

	fn set_volume_fraction(&mut self, doc: &mut Document, frac: f32) {
		let vol = frac.clamp(0.0, 1.0);
		if let Some(player) = &self.player {
			let st = player.state();
			let muted = vol <= 0.001;
			if muted != st.muted {
				player.set_muted(muted);
			}
			player.set_volume(vol);
			self.sync_controls(doc, st.playing, muted, st.looping, st.rate, vol);
		} else {
			{
				let mut vs = self.vol_state.borrow_mut();
				vs.volume = vol;
				vs.muted = vol <= 0.001;
			}
			doc.mark_paint(self.vol_bar);
		}
	}
}

/// Formats the codec badge concisely (`"WAV"` for PCM WAV, `"AIFF"` for PCM
/// AIFF, otherwise the decoder's codec label).
fn display_codec_name(codec: &str, name: &str) -> String {
	if codec.eq_ignore_ascii_case("PCM") {
		match media_extension(name).as_deref() {
			Some("wav") => return String::from("WAV"),
			Some("aif" | "aiff") => return String::from("AIFF"),
			Some("caf") => return String::from("CAF"),
			_ => {},
		}
	}
	codec.to_owned()
}

fn with_audio(doc: &mut Document, root: NodeId, f: impl FnOnce(&mut Document, &mut AudioView)) {
	with_state::<AudioView, _>(doc, root, f);
}

fn on_root_down(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if is_secondary_click(ev) {
		ev.prevent();
		ev.stop();
		doc.emit(root, EditorAction::Menu { x: ev.x, y: ev.y, at: MenuContext::Block });
		return;
	}
	if ev.button == PointerButton::Primary {
		with_audio(doc, root, |doc, v| v.focus(doc));
	}
}

fn on_keydown(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.mods.primary || ev.mods.alt || ev.mods.secondary {
		return;
	}
	let Some(key) = ev.key else {
		return;
	};
	let shift = ev.mods.shift;
	let mut handled = true;
	with_audio(doc, root, |doc, v| match key.lowercase() {
		Key::Space => v.toggle(doc),
		Key::Left => v.seek_delta(doc, if shift { -15.0 } else { -5.0 }),
		Key::Right => v.seek_delta(doc, if shift { 15.0 } else { 5.0 }),
		Key::Up => v.adjust_volume(doc, 0.05),
		Key::Down => v.adjust_volume(doc, -0.05),
		Key::Char('m') => v.toggle_mute(doc),
		Key::Char('l') => v.toggle_loop(doc),
		_ => handled = false,
	});
	if handled {
		ev.prevent();
		ev.stop();
	}
}

fn on_wave_down(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if is_secondary_click(ev) {
		ev.prevent();
		ev.stop();
		doc.emit(root, EditorAction::Menu { x: ev.x, y: ev.y, at: MenuContext::Block });
		return;
	}
	if ev.button != PointerButton::Primary {
		return;
	}
	ev.prevent();
	ev.stop();
	let (x, target) = (ev.x, ev.current);
	with_audio(doc, root, |doc, v| {
		v.focus(doc);
		doc.set_pointer_capture(target);
		let frac = fraction_x(doc, v.wave, x);
		{
			let mut ws = v.wave_state.borrow_mut();
			ws.scrubbing = true;
			ws.hover = Some(frac);
		}
		v.seek_fraction(doc, frac);
	});
}

fn on_wave_move(doc: &mut Document, root: NodeId, ev: &Event) {
	let x = ev.x;
	with_audio(doc, root, |doc, v| {
		let frac = fraction_x(doc, v.wave, x);
		let scrubbing = {
			let mut ws = v.wave_state.borrow_mut();
			ws.hover = Some(frac);
			ws.scrubbing
		};
		if scrubbing {
			v.seek_fraction(doc, frac);
		} else {
			doc.mark_paint(v.wave);
		}
	});
}

fn on_wave_up(doc: &mut Document, root: NodeId, ev: &Event) {
	let x = ev.x;
	with_audio(doc, root, |doc, v| {
		let was = v.wave_state.borrow().scrubbing;
		if was {
			doc.release_pointer_capture();
			let frac = fraction_x(doc, v.wave, x);
			v.wave_state.borrow_mut().scrubbing = false;
			v.seek_fraction(doc, frac);
		}
	});
}

fn on_wave_cancel(doc: &mut Document, root: NodeId) {
	with_audio(doc, root, |doc, v| {
		let was = v.wave_state.borrow().scrubbing;
		if was {
			doc.release_pointer_capture();
			v.wave_state.borrow_mut().scrubbing = false;
			doc.mark_paint(v.wave);
		}
	});
}

fn on_wave_leave(doc: &mut Document, root: NodeId) {
	with_audio(doc, root, |doc, v| {
		let cleared = {
			let mut ws = v.wave_state.borrow_mut();
			if !ws.scrubbing && ws.hover.is_some() {
				ws.hover = None;
				true
			} else {
				false
			}
		};
		if cleared {
			doc.mark_paint(v.wave);
		}
	});
}

fn on_vol_down(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	ev.prevent();
	ev.stop();
	let (x, target) = (ev.x, ev.current);
	with_audio(doc, root, |doc, v| {
		doc.set_pointer_capture(target);
		v.scrubbing_vol = true;
		set_vol_drag(doc, v.vol_bar, &v.vol_state, true);
		let frac = fraction_x(doc, v.vol_bar, x);
		v.set_volume_fraction(doc, frac);
	});
}

fn on_vol_move(doc: &mut Document, root: NodeId, ev: &Event) {
	let x = ev.x;
	with_audio(doc, root, |doc, v| {
		if v.scrubbing_vol {
			let frac = fraction_x(doc, v.vol_bar, x);
			v.set_volume_fraction(doc, frac);
		}
	});
}

fn on_vol_up(doc: &mut Document, root: NodeId, ev: &Event) {
	let x = ev.x;
	with_audio(doc, root, |doc, v| {
		if v.scrubbing_vol {
			doc.release_pointer_capture();
			v.scrubbing_vol = false;
			set_vol_drag(doc, v.vol_bar, &v.vol_state, false);
			let frac = fraction_x(doc, v.vol_bar, x);
			v.set_volume_fraction(doc, frac);
			doc.mark_paint(v.vol_bar);
		}
	});
}

fn on_vol_cancel(doc: &mut Document, root: NodeId) {
	with_audio(doc, root, |doc, v| {
		if v.scrubbing_vol {
			doc.release_pointer_capture();
			v.scrubbing_vol = false;
			set_vol_drag(doc, v.vol_bar, &v.vol_state, false);
			doc.mark_paint(v.vol_bar);
		}
	});
}

fn on_vol_hover(doc: &mut Document, root: NodeId, hovered: bool) {
	with_audio(doc, root, |doc, v| {
		let changed = {
			let mut vs = v.vol_state.borrow_mut();
			std::mem::replace(&mut vs.hovered, hovered) != hovered
		};
		if changed {
			doc.mark_paint(v.vol_bar);
		}
	});
}

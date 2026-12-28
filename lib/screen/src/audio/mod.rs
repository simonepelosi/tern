//! Host sound: record through `stencil-platform` into a bounded PCM queue,
//! then encode Opus on a separate thread.

mod synthetic;

use std::{
	collections::VecDeque,
	num::NonZeroU32,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU32, Ordering},
	},
	thread::JoinHandle,
};

use etude::{Application, Bitrate, Channels, Encoder};
use parking_lot::Mutex;
use stencil_platform::audio::{AudioError, Captured, SystemCapture};
use stencil_thread::{Builder, Qos};

use crate::{
	Failure, FailureKind,
	proto::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, Event, SessionEnv},
	source,
};

const CHANNELS: usize = AUDIO_CHANNELS as usize;
const PACKET_SAMPLES: usize = AUDIO_FRAME * CHANNELS;
/// Keep at most 200 ms of unencoded sound if the encoder falls behind.
const BUFFER_SAMPLES: usize = 10 * PACKET_SAMPLES;
/// One Opus frame's payload (up to 1275 bytes) plus its TOC byte.
const PACKET_BYTES: usize = 1276;

struct Shared {
	buffer:  Mutex<Buffer>,
	wake:    flume::Sender<()>,
	/// Latest target in kbps, or zero when stopping or stopped.
	bitrate: AtomicU32,
}

struct Buffer {
	pcm:     VecDeque<f32>,
	failure: Option<Failure>,
}

impl Shared {
	/// Copies captured audio into the queue, preferring new samples to old.
	fn push(&self, interleaved: &[f32]) {
		if interleaved.is_empty() || self.bitrate.load(Ordering::Relaxed) == 0 {
			return;
		}
		let interleaved = &interleaved[interleaved.len().saturating_sub(BUFFER_SAMPLES)..];
		let ready = {
			let mut buffer = self.buffer.lock();
			if buffer.failure.is_some() {
				return;
			}
			let queue = &mut buffer.pcm;
			let needed = queue.len() < PACKET_SAMPLES;
			let discard = queue
				.len()
				.saturating_sub(BUFFER_SAMPLES - interleaved.len());
			if discard != 0 {
				drop(queue.drain(..discard));
			}
			queue.extend(interleaved.iter().copied());
			needed && queue.len() >= PACKET_SAMPLES
		};
		if ready {
			let _ = self.wake.try_send(());
		}
	}

	/// Reports that capture ended for good (device gone, permission withdrawn).
	fn failed(&self, failure: Failure) {
		self.buffer.lock().failure.get_or_insert(failure);
		let _ = self.wake.try_send(());
	}
}

/// Whether the host can share system sound or is using the synthetic source.
pub fn available() -> bool {
	source::synthetic() || SystemCapture::available()
}

fn capture_failure(error: AudioError) -> Failure {
	let (kind, message) = match error {
		AudioError::Unsupported(message) | AudioError::NoDevice(message) => {
			(FailureKind::Unsupported, message)
		},
		AudioError::Permission(message) => (FailureKind::CapturePermission, message),
		AudioError::Failed(message) => (FailureKind::Other, message),
	};
	Failure::new(kind, message)
}

/// The session's sound stream, including its packet numbering across restarts.
#[derive(Default)]
pub struct Stream {
	running: Option<Running>,
	history: History,
}

struct Running {
	shared: Arc<Shared>,
	thread: JoinHandle<History>,
}

#[derive(Clone, Copy, Default)]
struct History {
	seq:    u64,
	failed: bool,
}

impl Stream {
	/// Kilobits per second reserved for sound; zero when stopped.
	pub fn bitrate(&self) -> u32 {
		self
			.running
			.as_ref()
			.map_or(0, |run| run.shared.bitrate.load(Ordering::Relaxed))
	}

	/// Starts capture and encoding, or changes the live encoder's bitrate.
	/// On Linux, capture uses the sound server in the selected graphical
	/// session. Capture and encoding failures are sent to `emit` from the
	/// worker.
	pub fn start(
		&mut self,
		session: Option<&SessionEnv>,
		bitrate: NonZeroU32,
		mut emit: impl FnMut(Event) + Send + 'static,
	) -> Result<(), Failure> {
		if self.running.as_ref().is_some_and(|run| {
			run.shared
				.bitrate
				.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
					(old != 0).then_some(bitrate.get())
				})
				.is_ok()
		}) {
			return Ok(());
		}
		self.stop();
		let (wake, ready) = flume::bounded(1);
		let shared = Arc::new(Shared {
			buffer: Mutex::new(Buffer {
				pcm:     VecDeque::with_capacity(BUFFER_SAMPLES),
				failure: None,
			}),
			wake,
			bitrate: AtomicU32::new(bitrate.get()),
		});
		let mut history = self.history;
		let runtime_dir = session
			.and_then(|s| s.get("XDG_RUNTIME_DIR"))
			.map(PathBuf::from);
		let worker = shared.clone();
		// Above the pool that encodes tiles, which takes every core in a
		// full-motion frame.
		let thread = Builder::new("stencil-screen-audio", Qos::Interactive).spawn(move || {
			let _priority = stencil_thread::audio();
			let result = encode(runtime_dir.as_deref(), &worker, &ready, &mut history, &mut emit);
			if let Err(failure) = result
				&& worker.bitrate.swap(0, Ordering::Relaxed) != 0
			{
				history.failed = true;
				emit(Event::AudioStatus(Some(failure)));
			}
			history
		});
		match thread {
			Ok(thread) => {
				self.running = Some(Running { shared, thread });
				Ok(())
			},
			Err(error) => {
				self.history.failed = true;
				Err(thread_failure(&error))
			},
		}
	}

	/// Stops capture and joins the encoder, keeping the sequence for next time.
	pub fn stop(&mut self) {
		if let Some(run) = self.running.take() {
			run.shared.bitrate.store(0, Ordering::Relaxed);
			let _ = run.shared.wake.try_send(());
			if let Ok(history) = run.thread.join() {
				self.history = history;
			} else {
				tracing::error!("the screen audio thread panicked");
			}
		}
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		self.stop();
	}
}

fn encode(
	runtime_dir: Option<&Path>,
	shared: &Arc<Shared>,
	ready: &flume::Receiver<()>,
	history: &mut History,
	emit: &mut impl FnMut(Event),
) -> Result<(), Failure> {
	if shared.bitrate.load(Ordering::Relaxed) == 0 {
		return Ok(());
	}
	let mut encoder = Encoder::new(AUDIO_RATE, Channels::Stereo, Application::Audio)
		.map_err(|error| Failure::new(FailureKind::Other, error.to_string()))?;
	let _tone;
	let _capture;
	if source::synthetic() {
		_tone = synthetic::open(shared.clone())?;
	} else {
		let shared = shared.clone();
		_capture = SystemCapture::start(
			runtime_dir,
			Box::new(move |captured| match captured {
				Captured::Samples(samples) => shared.push(samples),
				Captured::Failed(error) => shared.failed(capture_failure(error)),
			}),
		)
		.map_err(capture_failure)?;
	}

	let mut pcm = [0.0; PACKET_SAMPLES];
	let mut packet = [0; PACKET_BYTES];
	while shared.bitrate.load(Ordering::Relaxed) != 0 {
		if !take_packet(shared, &mut pcm)? {
			if ready.recv().is_err() {
				break;
			}
			continue;
		}
		let kbps = shared.bitrate.load(Ordering::Relaxed);
		if kbps == 0 {
			break;
		}
		let bps = i32::try_from(kbps.saturating_mul(1000)).unwrap_or(i32::MAX);
		encoder.set_bitrate(Bitrate::Bits(bps));
		let len = encoder
			.encode_float(&pcm, &mut packet)
			.map_err(|error| Failure::new(FailureKind::Other, error.to_string()))?;
		if shared.bitrate.load(Ordering::Relaxed) == 0 {
			break;
		}
		if std::mem::take(&mut history.failed) {
			emit(Event::AudioStatus(None));
		}
		history.seq += 1;
		emit(Event::Audio { seq: history.seq, data: packet[..len].to_vec() });
	}
	Ok(())
}

fn take_packet(shared: &Shared, pcm: &mut [f32; PACKET_SAMPLES]) -> Result<bool, Failure> {
	let mut buffer = shared.buffer.lock();
	if let Some(failure) = buffer.failure.take() {
		return Err(failure);
	}
	let queue = &mut buffer.pcm;
	if queue.len() < PACKET_SAMPLES {
		return Ok(false);
	}
	let (head, tail) = queue.as_slices();
	let first = head.len().min(PACKET_SAMPLES);
	pcm[..first].copy_from_slice(&head[..first]);
	pcm[first..].copy_from_slice(&tail[..PACKET_SAMPLES - first]);
	drop(queue.drain(..PACKET_SAMPLES));
	Ok(true)
}

fn thread_failure(error: &std::io::Error) -> Failure {
	Failure::new(
		FailureKind::Other,
		stencil_i18n::tr!("capture.thread_start", error = stencil_i18n::Arg::display(error)),
	)
}

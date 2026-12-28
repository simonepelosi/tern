//! The viewer's jitter buffer and Opus decoder for a shared screen's sound.

use std::{collections::BTreeMap, fmt, sync::Arc};

use etude::{Channels, Decoder};
use parking_lot::Mutex;

use crate::proto::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};

const CHANNELS: usize = AUDIO_CHANNELS as usize;
const PACKET_SAMPLES: usize = AUDIO_FRAME * CHANNELS;

// Each queued packet is 20 ms.
const INITIAL_TARGET: usize = 3;
const MAX_TARGET: usize = 10;
const BACKLOG: usize = 5;
const MAX_MISSING: usize = 5;
const MAX_JUMP: u64 = 50;
/// Frames sound takes to come back after a silence (5 ms).
const FADE_IN: usize = AUDIO_FRAME / 4;

/// Shared playback state for a screen's sound. Push packets on arrival and pull
/// PCM on demand.
#[derive(Clone, Debug, Default)]
pub struct Speaker {
	inner: Arc<Mutex<Inner>>,
}

struct Inner {
	queue:     BTreeMap<u64, Vec<u8>>,
	// Sequences through this one have already been played or skipped.
	played:    u64,
	target:    usize,
	buffering: bool,
	missing:   usize,
	decoder:   Option<Decoder>,
	decoded:   [f32; PACKET_SAMPLES],
	offset:    usize,
}

impl Default for Inner {
	fn default() -> Self {
		Self {
			queue:     BTreeMap::new(),
			played:    0,
			target:    INITIAL_TARGET,
			buffering: true,
			missing:   0,
			decoder:   None,
			decoded:   [0.0; PACKET_SAMPLES],
			offset:    PACKET_SAMPLES,
		}
	}
}

impl fmt::Debug for Inner {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Inner")
			.field("queued", &self.queue.len())
			.field("played", &self.played)
			.field("target", &self.target)
			.field("buffering", &self.buffering)
			.finish_non_exhaustive()
	}
}

impl Speaker {
	/// An empty speaker, silent until it has buffered enough packets.
	pub fn new() -> Self {
		Self::default()
	}

	/// Queue one 20 ms Opus packet, ignoring duplicate and already played
	/// sequences.
	pub fn push(&self, seq: u64, data: &[u8]) {
		let mut inner = self.inner.lock();
		if seq <= inner.played {
			return;
		}
		inner.queue.entry(seq).or_insert_with(|| data.to_vec());
		if inner.queue.len() > inner.target + BACKLOG {
			while inner.queue.len() > inner.target {
				inner.queue.pop_first();
			}
			let first = *inner.queue.first_key_value().expect("target is nonzero").0;
			inner.skip_to(first);
		}
	}

	/// Fill `out` with 48 kHz interleaved stereo PCM, or silence while
	/// buffering.
	pub fn pull(&self, mut out: &mut [f32]) {
		let mut inner = self.inner.lock();
		while !out.is_empty() {
			if inner.offset == PACKET_SAMPLES && !inner.decode_next() {
				out.fill(0.0);
				break;
			}
			let count = out.len().min(PACKET_SAMPLES - inner.offset);
			let end = inner.offset + count;
			out[..count].copy_from_slice(&inner.decoded[inner.offset..end]);
			inner.offset = end;
			out = &mut out[count..];
		}
	}

	/// Forget queued audio, decoder history and the current buffering target.
	pub fn clear(&self) {
		*self.inner.lock() = Inner::default();
	}
}

impl Inner {
	/// Plays `seq` next. The decoder keeps its history, whose overlap joins
	/// the two sides without a click.
	const fn skip_to(&mut self, seq: u64) {
		self.played = seq - 1;
		self.missing = 0;
	}

	/// Stops to buffer, after one last concealed packet that fades to silence:
	/// cutting the sound mid-wave would click.
	fn fade_out(&mut self) -> bool {
		self.buffering = true;
		let Some(decoder) = &mut self.decoder else {
			return false;
		};
		conceal(decoder, &mut self.decoded);
		ramp(&mut self.decoded, |at| 1.0 - at);
		self.offset = 0;
		true
	}

	fn decode_next(&mut self) -> bool {
		let Some((&first, _)) = self.queue.first_key_value() else {
			if self.buffering {
				return false;
			}
			self.target = (self.target + 1).min(MAX_TARGET);
			return self.fade_out();
		};
		if self.buffering && self.queue.len() < self.target {
			return false;
		}

		let gap = first - (self.played + 1);
		if self.decoder.is_some() && (gap > MAX_JUMP || gap > 0 && self.missing == MAX_MISSING) {
			self.skip_to(first);
			if self.queue.len() < self.target {
				return self.fade_out();
			}
		}
		let resumes = std::mem::take(&mut self.buffering) && self.decoder.is_some();
		if self.decoder.is_none() {
			// With no prior audio, start at the first packet rather than conceal a
			// lead-in.
			self.played = first - 1;
		}
		let decoder = self.decoder.get_or_insert_with(new_decoder);
		self.played += 1;
		let decoded = if let Some(packet) = self.queue.remove(&self.played) {
			self.missing = 0;
			decoder.decode_float(&packet, &mut self.decoded, false) == Ok(AUDIO_FRAME)
		} else {
			self.missing += 1;
			false
		};
		if !decoded {
			conceal(decoder, &mut self.decoded);
		}
		if resumes {
			ramp(&mut self.decoded[..FADE_IN * CHANNELS], |at| at);
		}
		self.offset = 0;
		true
	}
}

/// Fills `pcm` with the decoder's guess at a packet that never came.
fn conceal(decoder: &mut Decoder, pcm: &mut [f32; PACKET_SAMPLES]) {
	if decoder.decode_float(&[], pcm, false).is_err() {
		pcm.fill(0.0);
	}
}

/// Scales each frame of `pcm` by `gain` of how far through it lies, up to 1 at
/// the last.
fn ramp(pcm: &mut [f32], gain: impl Fn(f32) -> f32) {
	let frames = pcm.as_chunks_mut::<CHANNELS>().0;
	let len = frames.len() as f32;
	for (i, frame) in frames.iter_mut().enumerate() {
		let gain = gain((i + 1) as f32 / len);
		for sample in frame {
			*sample *= gain;
		}
	}
}

fn new_decoder() -> Decoder {
	Decoder::new(AUDIO_RATE, Channels::Stereo).expect("48 kHz stereo is a valid Opus format")
}

#[cfg(test)]
mod tests {
	use etude::{Application, Bitrate, Encoder};

	use super::*;

	fn packets(count: usize) -> Vec<Vec<u8>> {
		let mut encoder =
			Encoder::new(AUDIO_RATE, Channels::Stereo, Application::RestrictedLowDelay).unwrap();
		encoder.set_bitrate(Bitrate::Bits(128_000));
		let mut pcm = [0.0; PACKET_SAMPLES];
		let mut packet = [0; 1276];
		(0..count)
			.map(|i| {
				let frequency = 300.0 + 77.0 * i as f32;
				for (j, frame) in pcm.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
					let phase = std::f32::consts::TAU * frequency * j as f32 / AUDIO_RATE as f32;
					frame.copy_from_slice(&[0.4 * phase.sin(), 0.3 * phase.cos()]);
				}
				let len = encoder.encode_float(&pcm, &mut packet).unwrap();
				packet[..len].to_vec()
			})
			.collect()
	}

	fn pull(speaker: &Speaker) -> [f32; PACKET_SAMPLES] {
		let mut pcm = [1.0; PACKET_SAMPLES];
		speaker.pull(&mut pcm);
		pcm
	}

	/// Pulls the packet that fades out as the queue runs dry, then silence.
	fn runs_dry(speaker: &Speaker) {
		let fade = pull(speaker);
		assert_eq!(fade.last_chunk(), Some(&[0.0; CHANNELS]));
		assert_eq!(pull(speaker), [0.0; PACKET_SAMPLES]);
	}

	/// Pulls the packet that ends a silence: `expected` once it has faded in.
	fn resumes(speaker: &Speaker, expected: &[f32; PACKET_SAMPLES]) {
		const FADED: usize = FADE_IN * CHANNELS;
		assert_eq!(pull(speaker)[FADED..], expected[FADED..]);
	}

	fn decode(decoder: &mut Decoder, packet: &[u8]) -> [f32; PACKET_SAMPLES] {
		let mut pcm = [0.0; PACKET_SAMPLES];
		assert_eq!(decoder.decode_float(packet, &mut pcm, false), Ok(AUDIO_FRAME));
		pcm
	}

	#[test]
	fn buffers_three_packets_then_plays_across_pulls() {
		let speaker = Speaker::new();
		let packets = packets(3);
		speaker.push(1, &packets[0]);
		speaker.push(2, &packets[1]);
		assert_eq!(pull(&speaker), [0.0; PACKET_SAMPLES]);

		speaker.push(3, &packets[2]);
		let mut pcm = [0.0; PACKET_SAMPLES];
		let (first, rest) = pcm.split_at_mut(PACKET_SAMPLES / 3);
		speaker.pull(first);
		speaker.pull(rest);
		assert!(pcm.iter().any(|sample| sample.abs() > 0.01));
		assert_eq!(pcm, decode(&mut new_decoder(), &packets[0]));
	}

	#[test]
	fn conceals_missing_or_broken_packets() {
		let packets = packets(4);
		for broken in [None, Some(&[3, 0][..])] {
			let speaker = Speaker::new();
			speaker.push(1, &packets[0]);
			speaker.push(2, &packets[1]);
			if let Some(packet) = broken {
				speaker.push(3, packet);
			}
			speaker.push(4, &packets[3]);

			let mut decoder = new_decoder();
			for packet in &packets[..2] {
				assert_eq!(pull(&speaker), decode(&mut decoder, packet));
			}
			assert_eq!(pull(&speaker), decode(&mut decoder, &[]));
			assert_eq!(pull(&speaker), decode(&mut decoder, &packets[3]));
		}
	}

	#[test]
	fn plays_reordered_packets_once() {
		let speaker = Speaker::new();
		let packets = packets(3);
		speaker.push(3, &packets[2]);
		speaker.push(1, &packets[0]);
		speaker.push(1, &packets[2]);
		speaker.push(2, &packets[1]);

		let mut decoder = new_decoder();
		assert_eq!(pull(&speaker), decode(&mut decoder, &packets[0]));
		speaker.push(1, &packets[1]);
		for packet in &packets[1..] {
			assert_eq!(pull(&speaker), decode(&mut decoder, packet));
		}
		runs_dry(&speaker);
	}

	#[test]
	fn starvation_increases_the_buffering_target_once() {
		let speaker = Speaker::new();
		let packets = packets(7);
		for (i, packet) in packets[..3].iter().enumerate() {
			speaker.push(i as u64 + 1, packet);
		}
		let mut decoder = new_decoder();
		for packet in &packets[..3] {
			assert_eq!(pull(&speaker), decode(&mut decoder, packet));
		}
		runs_dry(&speaker);
		decode(&mut decoder, &[]);

		for (i, packet) in packets[3..6].iter().enumerate() {
			speaker.push(i as u64 + 4, packet);
		}
		assert_eq!(pull(&speaker), [0.0; PACKET_SAMPLES]);
		speaker.push(7, &packets[6]);
		resumes(&speaker, &decode(&mut decoder, &packets[3]));
	}

	#[test]
	fn starving_and_catching_up_do_not_click() {
		const HZ: f32 = 440.0;
		let mut encoder = Encoder::new(AUDIO_RATE, Channels::Stereo, Application::Audio).unwrap();
		encoder.set_bitrate(Bitrate::Bits(128_000));
		let mut packet = [0; 1276];
		let mut packets = (0..).map(|i| {
			let mut pcm = [0.0; PACKET_SAMPLES];
			for (j, frame) in pcm.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
				let cycles = (i * AUDIO_FRAME + j) as f32 * HZ / AUDIO_RATE as f32;
				frame.fill(0.4 * (std::f32::consts::TAU * cycles.fract()).sin());
			}
			let len = encoder.encode_float(&pcm, &mut packet).unwrap();
			(i as u64 + 1, packet[..len].to_vec())
		});

		// Steady, then nothing for 200 ms, then everything late at once.
		let speaker = Speaker::new();
		let mut heard = vec![];
		for burst in [vec![1; 20], vec![0; 10], vec![20], vec![1; 20]].concat() {
			for (seq, packet) in packets.by_ref().take(burst) {
				speaker.push(seq, &packet);
			}
			heard.extend(
				pull(&speaker)
					.as_chunks::<CHANNELS>()
					.0
					.iter()
					.map(|frame| frame[0]),
			);
		}
		let silent = heard.iter().filter(|sample| **sample == 0.0).count();
		assert!(silent > 5 * AUDIO_FRAME, "the queue never ran dry");
		// The tone's own steepest step between samples, with room for the codec.
		let step = 0.4 * std::f32::consts::TAU * HZ / AUDIO_RATE as f32;
		let worst = heard
			.array_windows()
			.map(|&[a, b]| (b - a).abs())
			.fold(0.0, f32::max);
		assert!(worst < 2.0 * step, "a jump of {worst}, against {step} in the tone");
	}

	#[test]
	fn skips_long_gaps_and_rebuffers() {
		let packets = packets(6);
		for (gap, concealed) in [(6, 5), (51, 0)] {
			let speaker = Speaker::new();
			for (i, packet) in packets[..3].iter().enumerate() {
				speaker.push(i as u64 + 1, packet);
			}
			let next = 4 + gap;
			speaker.push(next, &packets[3]);

			let mut decoder = new_decoder();
			for packet in &packets[..3] {
				assert_eq!(pull(&speaker), decode(&mut decoder, packet));
			}
			for _ in 0..concealed {
				assert_eq!(pull(&speaker), decode(&mut decoder, &[]));
			}
			runs_dry(&speaker);
			decode(&mut decoder, &[]);
			speaker.push(next + 1, &packets[4]);
			speaker.push(next + 2, &packets[5]);
			resumes(&speaker, &decode(&mut decoder, &packets[3]));
		}
	}

	#[test]
	fn drops_oldest_packets_to_catch_up() {
		let speaker = Speaker::new();
		let packets = packets(9);
		for (i, packet) in packets.iter().enumerate() {
			speaker.push(i as u64 + 1, packet);
		}
		speaker.push(6, &packets[5]);

		let mut decoder = new_decoder();
		for packet in &packets[6..] {
			assert_eq!(pull(&speaker), decode(&mut decoder, packet));
		}
		runs_dry(&speaker);
	}

	#[test]
	fn clear_discards_partly_played_audio_and_restarts_the_sequence() {
		let speaker = Speaker::new();
		let packets = packets(3);
		for (i, packet) in packets.iter().enumerate() {
			speaker.push(i as u64 + 1, packet);
		}
		let mut prefix = [0.0; PACKET_SAMPLES / 2];
		speaker.pull(&mut prefix);
		speaker.clear();
		assert_eq!(pull(&speaker), [0.0; PACKET_SAMPLES]);

		for (i, packet) in packets.iter().enumerate() {
			speaker.push(i as u64 + 1, packet);
		}
		assert_eq!(pull(&speaker), decode(&mut new_decoder(), &packets[0]));
	}
}

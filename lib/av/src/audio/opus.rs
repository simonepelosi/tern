//! Symphonia [`AudioDecoder`] backed by [`etude::MultistreamDecoder`].

use std::sync::LazyLock;

use etude::{ChannelMapping, MultistreamDecoder};
use symphonia::core::{
	audio::{
		AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec, Channels, GenericAudioBufferRef,
		Position,
	},
	codecs::{
		CodecInfo,
		audio::{
			AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
			well_known::CODEC_ID_OPUS,
		},
		registry::{RegisterableAudioDecoder, SupportedAudioCodec},
	},
	errors::{Error as SymphoniaError, Result, unsupported_error},
	packet::PacketRef,
};

/// Maximum Opus packet duration: 120 ms at 48 kHz.
const MAX_FRAME_SAMPLES: usize = 5_760;

static CODEC_INFO: CodecInfo =
	CodecInfo { short_name: "opus", long_name: "Opus (etude)", profiles: &[] };

static SUPPORTED_CODECS: LazyLock<[SupportedAudioCodec; 1]> =
	LazyLock::new(|| [SupportedAudioCodec { id: CODEC_ID_OPUS, info: CODEC_INFO }]);

/// Symphonia [`AudioDecoder`] for Opus streams using `etude`.
pub struct OpusDecoder {
	params:      AudioCodecParameters,
	decoder:     MultistreamDecoder,
	channels:    usize,
	gain:        f32,
	interleaved: Box<[f32]>,
	buffer:      AudioBuffer<f32>,
}

impl OpusDecoder {
	/// Creates a new Opus decoder from Symphonia codec parameters.
	///
	/// # Errors
	///
	/// Returns an error if the codec is not Opus, the `OpusHead` header is
	/// malformed, or the channel layout is invalid.
	pub fn try_new(params: &AudioCodecParameters, _options: &AudioDecoderOptions) -> Result<Self> {
		if params.codec != CODEC_ID_OPUS {
			return unsupported_error("opus: invalid codec");
		}

		// Opus always decodes at 48 kHz unless a valid native rate is explicitly
		// requested.
		let sample_rate = match params.sample_rate {
			Some(r @ (8_000 | 12_000 | 16_000 | 24_000 | 48_000)) => r,
			_ => 48_000,
		};

		let head = params
			.extra_data
			.as_deref()
			.filter(|d| d.len() >= 19 && d.starts_with(b"OpusHead"));

		let (channel_count, gain, streams, coupled, mapping): (usize, f32, u8, u8, Vec<u8>) =
			if let Some(extra) = head {
				let ch = usize::from(extra[9]);
				if ch == 0 {
					return unsupported_error("opus: zero channels in OpusHead");
				}
				let output_gain = i16::from_le_bytes([extra[16], extra[17]]);
				let gain = if output_gain == 0 {
					1.0
				} else {
					10.0_f32.powf(f32::from(output_gain) / 5120.0)
				};
				let family = extra[18];
				if family == 0 {
					if ch > 2 {
						return unsupported_error("opus: mapping family 0 requires 1 or 2 channels");
					}
					let mapping = if ch == 2 { vec![0, 1] } else { vec![0] };
					(ch, gain, 1, u8::from(ch == 2), mapping)
				} else {
					if extra.len() < 21 + ch {
						return unsupported_error("opus: truncated OpusHead channel mapping");
					}
					(ch, gain, extra[19], extra[20], extra[21..21 + ch].to_vec())
				}
			} else {
				let ch = params.channels.as_ref().map(Channels::count).unwrap_or(2);
				if ch == 0 || ch > 2 {
					return unsupported_error("opus: unsupported channel count without OpusHead");
				}
				let mapping = if ch == 2 { vec![0, 1] } else { vec![0] };
				(ch, 1.0, 1, u8::from(ch == 2), mapping)
			};

		let channel_mapping =
			ChannelMapping::new(channel_count, usize::from(streams), usize::from(coupled), &mapping)
				.map_err(|_| SymphoniaError::Unsupported("opus: invalid multistream configuration"))?;
		let decoder = MultistreamDecoder::new(sample_rate, channel_mapping)
			.map_err(|_| SymphoniaError::Unsupported("opus: invalid multistream configuration"))?;

		let channels = params
			.channels
			.clone()
			.unwrap_or_else(|| default_channels(channel_count));
		let mut params = params.clone();
		params
			.with_sample_rate(sample_rate)
			.with_channels(channels.clone());

		let max_frames = (MAX_FRAME_SAMPLES * sample_rate as usize) / 48_000;
		let spec = AudioSpec::new(sample_rate, channels);
		let buffer = AudioBuffer::new(spec, max_frames);
		let interleaved = vec![0.0_f32; max_frames * channel_count].into_boxed_slice();

		Ok(Self { params, decoder, channels: channel_count, gain, interleaved, buffer })
	}
}

fn default_channels(count: usize) -> Channels {
	match count {
		1 => Channels::Positioned(Position::FRONT_CENTER),
		2 => Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT),
		n => Channels::Discrete(u16::try_from(n).unwrap_or(u16::MAX)),
	}
}

impl AudioDecoder for OpusDecoder {
	fn reset(&mut self) {
		self.decoder.reset_state();
		self.buffer.clear();
	}

	fn codec_info(&self) -> &CodecInfo {
		&CODEC_INFO
	}

	fn codec_params(&self) -> &AudioCodecParameters {
		&self.params
	}

	fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
		self.buffer.clear();
		let frames = self
			.decoder
			.decode_float(packet.data, &mut self.interleaved, false)
			.map_err(|_| SymphoniaError::DecodeError("opus: packet decode failed"))?;

		self.buffer.render_uninit(Some(frames));
		let gain = self.gain;
		let ch_count = self.channels;
		for ch in 0..ch_count {
			let plane = self
				.buffer
				.plane_mut(ch)
				.ok_or(SymphoniaError::DecodeError("opus: missing output plane"))?;
			if (gain - 1.0).abs() < f32::EPSILON {
				for (i, dst) in plane[..frames].iter_mut().enumerate() {
					*dst = self.interleaved[i * ch_count + ch];
				}
			} else {
				for (i, dst) in plane[..frames].iter_mut().enumerate() {
					*dst = self.interleaved[i * ch_count + ch] * gain;
				}
			}
		}

		Ok(self.buffer.as_generic_audio_buffer_ref())
	}

	fn finalize(&mut self) -> FinalizeResult {
		FinalizeResult::default()
	}

	fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
		self.buffer.as_generic_audio_buffer_ref()
	}
}

impl RegisterableAudioDecoder for OpusDecoder {
	fn try_registry_new(
		params: &AudioCodecParameters,
		opts: &AudioDecoderOptions,
	) -> Result<Box<dyn AudioDecoder>> {
		Ok(Box::new(Self::try_new(params, opts)?))
	}

	fn supported_codecs() -> &'static [SupportedAudioCodec] {
		&SUPPORTED_CODECS[..]
	}
}

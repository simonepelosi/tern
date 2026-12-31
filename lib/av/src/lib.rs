//! Audio and video decoding and playback for Stencil apps.
//!
//! - **Audio** ([`AudioPlayer`], [`probe_audio`], [`extract_waveform`]):
//!   pure-Rust decoding via Symphonia (MP3, FLAC, WAV, Ogg/Vorbis, AAC, ALAC,
//!   AIFF, CAF, PCM, and Opus via `symphonia-opus`) with streaming OS audio
//!   sinks from [`stencil_platform::audio`], including silent pacing in
//!   headless mode.
//! - **Video** ([`VideoPlayer`], [`VideoFrame`], [`VideoInfo`],
//!   [`VideoState`]): hardware-accelerated OS playback where available
//!   (`AVFoundation` with zero-copy `IOSurface` frames on macOS and `CoreVideo`
//!   on iOS; Media Foundation on Windows), a pure-Rust portable engine
//!   (Symphonia MP4/MKV/`WebM` + RIFF AVI demuxing, `rav1d` AV1 decoding,
//!   `zune-jpeg` MJPEG decoding, and synchronized audio), and an optional
//!   runtime `ffmpeg`/`ffprobe` fallback when installed on `PATH` or in
//!   standard install locations.

pub mod audio;
pub mod error;
#[cfg(not(target_arch = "wasm32"))]
mod ffmpeg;
pub mod source;
#[cfg(test)]
mod test_support;
pub mod thumbnail;
pub mod video;

pub use audio::{AudioInfo, AudioMetadata, AudioPlayer, AudioState, extract_waveform, probe_audio};
pub use error::{AvError, Result};
#[cfg(not(target_arch = "wasm32"))]
pub use ffmpeg::set_login_path;
pub use source::MediaSource;
pub use video::{VideoFrame, VideoInfo, VideoPlayer, VideoState};

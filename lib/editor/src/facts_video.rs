//! Video container fact extraction (`MP4`/`MOV`, `Matroska`/`WebM`, `AVI`,
//! `WMV`/`ASF`) and magic-number sniffing.
//!
//! All parsers operate synchronously on an untrusted byte slice (which may be a
//! head+tail sample for large files) with strict bounds checking, bounded
//! recursion and bounded loop counts.

use std::path::Path;

use stencil_code::Kind;
use stencil_i18n::tr;

use crate::facts::{FactProvider, FactRow, FactSheet};

/// Maximum box/element/chunk recursion depth across all container parsers.
const MAX_DEPTH: usize = 12;
/// Maximum sibling boxes/elements/chunks scanned within a single container.
const MAX_ITEMS: usize = 1024;
/// Maximum `stts` entries summed per ISO-BMFF track.
const MAX_STTS_ENTRIES: usize = 4096;
/// Maximum candidate `moov` offsets inspected when scanning a head+tail sample.
const MAX_MOOV_CANDIDATES: usize = 64;
/// Minimum plausible video frame rate (filters still cover-art tracks).
const MIN_FPS: f64 = 0.5;
/// Maximum plausible video frame rate.
const MAX_FPS: f64 = 1000.0;

/// EBML header magic (`0x1a45dfa3`).
const EBML_MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

/// ASF Header Object GUID (`75B22630-668E-11CF-A6D9-00AA0062CE6C`).
const ASF_HEADER_GUID: [u8; 16] =
	[0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce, 0x6c];
/// ASF File Properties Object GUID (`8CABDCA1-A947-11CF-8EE4-00C00C205365`).
const ASF_FILE_PROPS_GUID: [u8; 16] =
	[0xa1, 0xdc, 0xab, 0x8c, 0x47, 0xa9, 0xcf, 0x11, 0x8e, 0xe4, 0x00, 0xc0, 0x0c, 0x20, 0x53, 0x65];
/// ASF Stream Properties Object GUID (`B7DC0791-A9B7-11CF-8EE6-00C00C205365`).
const ASF_STREAM_PROPS_GUID: [u8; 16] =
	[0x91, 0x07, 0xdc, 0xb7, 0xb7, 0xa9, 0xcf, 0x11, 0x8e, 0xe6, 0x00, 0xc0, 0x0c, 0x20, 0x53, 0x65];
/// ASF Header Extension Object GUID (`5FBF03B5-A92E-11CF-8EE3-00C00C205365`).
const ASF_HEADER_EXT_GUID: [u8; 16] =
	[0xb5, 0x03, 0xbf, 0x5f, 0x2e, 0xa9, 0xcf, 0x11, 0x8e, 0xe3, 0x00, 0xc0, 0x0c, 0x20, 0x53, 0x65];
/// ASF Extended Stream Properties Object GUID
/// (`14E6A5CB-C672-4332-8399-A96952065B5A`).
const ASF_EXT_STREAM_PROPS_GUID: [u8; 16] =
	[0xcb, 0xa5, 0xe6, 0x14, 0x72, 0xc6, 0x32, 0x43, 0x83, 0x99, 0xa9, 0x69, 0x52, 0x06, 0x5b, 0x5a];
/// ASF Video Media Stream Type GUID (`BC19EFC0-5B4D-11CF-A8FD-00805F5C442B`).
const ASF_VIDEO_MEDIA_GUID: [u8; 16] =
	[0xc0, 0xef, 0x19, 0xbc, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44, 0x2b];
/// ASF Audio Media Stream Type GUID (`F8699E40-5B4D-11CF-A8FD-00805F5C442B`).
const ASF_AUDIO_MEDIA_GUID: [u8; 16] =
	[0x40, 0x9e, 0x69, 0xf8, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44, 0x2b];

/// Registered [`FactProvider`] for video containers.
pub const PROVIDER: FactProvider = FactProvider { name: "video", extract };

/// Extracts structured video container facts from `bytes` at `path`.
///
/// Returns `None` when the bytes do not match a supported video container or
/// when an ISO-BMFF container carries no video tracks (such as `.m4a` audio).
pub fn extract(path: &Path, bytes: &[u8]) -> Option<FactSheet> {
	if bytes.len() < 12 {
		return None;
	}
	if bytes.starts_with(&EBML_MAGIC) {
		return parse_ebml(path, bytes).map(build_fact_sheet);
	}
	if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"AVI " {
		return parse_avi(bytes).map(build_fact_sheet);
	}
	if bytes.len() >= 30 && bytes[0..16] == ASF_HEADER_GUID {
		return parse_asf(path, bytes).map(build_fact_sheet);
	}
	if looks_like_isobmff(path, bytes) {
		return parse_isobmff(path, bytes).map(build_fact_sheet);
	}
	None
}

/// Sniffs video container magic numbers for [`crate::sniff`]:
/// - `RIFF....AVI ` -> [`Kind::Video`]
/// - EBML `1a 45 df a3` (`WebM` / Matroska) -> [`Kind::Video`]
/// - ASF Header Object GUID -> [`Kind::Unsupported`]
pub fn sniff_magic(_path: &Path, head: &[u8]) -> Option<Kind> {
	if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"AVI " {
		return Some(Kind::Video);
	}
	if head.starts_with(&EBML_MAGIC) {
		return Some(Kind::Video);
	}
	if head.len() >= 16 && head[0..16] == ASF_HEADER_GUID {
		return Some(Kind::Unsupported);
	}
	None
}

// ---------------------------------------------------------------------------
// Common Parsed Model & Formatting
// ---------------------------------------------------------------------------

/// Extracted container-level and track-level metadata for a video file.
#[derive(Debug, Default)]
struct VideoFacts {
	/// Display container kind (e.g. `"MP4 Video"`, `"Matroska Video"`).
	kind:      String,
	/// Container duration in seconds, if known and positive.
	duration:  Option<f64>,
	/// Parsed video tracks in stream order.
	video:     Vec<VideoTrack>,
	/// Parsed audio tracks in stream order.
	audio:     Vec<AudioTrack>,
	/// Parsed subtitle tracks in stream order.
	subtitles: Vec<String>,
}

/// Extracted metadata for one video stream.
#[derive(Debug, Default)]
struct VideoTrack {
	/// Human-readable codec label (e.g. `"H.264 (avc1)"`).
	codec:         Option<String>,
	/// Pixel width.
	width:         u32,
	/// Pixel height.
	height:        u32,
	/// Frame rate in frames per second.
	fps:           Option<f64>,
	/// Optional container stream number (used to join ASF extended properties).
	stream_number: Option<u16>,
}

/// Extracted metadata for one audio stream.
#[derive(Debug, Default)]
struct AudioTrack {
	/// Human-readable codec label (e.g. `"AAC (mp4a)"`, `"Opus"`).
	codec:       Option<String>,
	/// Sampling rate in Hz.
	sample_rate: Option<f64>,
	/// Channel count.
	channels:    Option<u32>,
}

/// Converts parsed [`VideoFacts`] into a localized [`FactSheet`].
fn build_fact_sheet(facts: VideoFacts) -> FactSheet {
	let mut rows = Vec::new();
	if let Some(dur) = facts.duration.and_then(format_duration) {
		rows.push(FactRow { label: tr!("video_facts.duration").into_owned(), value: dur });
	}
	if let Some(track) = facts.video.iter().find(|v| v.width > 0 && v.height > 0) {
		rows.push(FactRow {
			label: tr!("video_facts.resolution").into_owned(),
			value: format!("{} × {}", track.width, track.height),
		});
	}
	if let Some(fps) = facts.video.iter().find_map(|v| v.fps).and_then(format_fps) {
		rows.push(FactRow { label: tr!("video_facts.frame_rate").into_owned(), value: fps });
	}
	let video_codecs: Vec<&str> = facts
		.video
		.iter()
		.filter_map(|v| v.codec.as_deref())
		.collect();
	if !video_codecs.is_empty() {
		rows.push(FactRow {
			label: tr!("video_facts.video").into_owned(),
			value: video_codecs.join(", "),
		});
	}
	let audio_descs: Vec<String> = facts.audio.iter().filter_map(format_audio_track).collect();
	if !audio_descs.is_empty() {
		rows.push(FactRow {
			label: tr!("video_facts.audio").into_owned(),
			value: audio_descs.join(" · "),
		});
	}
	if !facts.subtitles.is_empty() {
		rows.push(FactRow {
			label: tr!("video_facts.subtitles").into_owned(),
			value: facts.subtitles.join(", "),
		});
	}
	FactSheet { kind: Some(facts.kind), rows, ..FactSheet::default() }
}

/// Formats one audio track as `"Codec, 48 kHz, Stereo"`.
fn format_audio_track(track: &AudioTrack) -> Option<String> {
	let mut parts = Vec::new();
	if let Some(codec) = &track.codec {
		parts.push(codec.clone());
	}
	if let Some(sr) = track.sample_rate.and_then(format_sample_rate) {
		parts.push(sr);
	}
	if let Some(ch) = track.channels.and_then(format_channels) {
		parts.push(ch);
	}
	if parts.is_empty() {
		None
	} else {
		Some(parts.join(", "))
	}
}

/// Formats a positive duration in seconds as `H:MM:SS` or `M:SS`.
fn format_duration(secs: f64) -> Option<String> {
	if !secs.is_finite() || secs <= 0.0 {
		return None;
	}
	let total = secs.round() as u64;
	if total == 0 {
		return Some(String::from("0:00"));
	}
	let hours = total / 3600;
	let mins = (total % 3600) / 60;
	let rem = total % 60;
	if hours > 0 {
		Some(format!("{hours}:{mins:02}:{rem:02}"))
	} else {
		Some(format!("{mins}:{rem:02}"))
	}
}

/// Formats a plausible video frame rate as e.g. `"24 fps"` or `"29.97 fps"`.
fn format_fps(fps: f64) -> Option<String> {
	if !fps.is_finite() || !(MIN_FPS..=MAX_FPS).contains(&fps) {
		return None;
	}
	let rounded = fps.round();
	if (fps - rounded).abs() < 0.005 {
		Some(format!("{} fps", rounded as u64))
	} else {
		let s = format!("{fps:.2}");
		let trimmed = s.trim_end_matches('0').trim_end_matches('.');
		Some(format!("{trimmed} fps"))
	}
}

/// Formats an audio sampling frequency in Hz as e.g. `"48 kHz"` or `"44.1
/// kHz"`.
fn format_sample_rate(hz: f64) -> Option<String> {
	if !hz.is_finite() || !(1_000.0..=1_000_000.0).contains(&hz) {
		return None;
	}
	let khz = hz / 1000.0;
	let rounded = khz.round();
	if (khz - rounded).abs() < 0.005 {
		Some(format!("{} kHz", rounded as u64))
	} else {
		let s = format!("{khz:.3}");
		let trimmed = s.trim_end_matches('0').trim_end_matches('.');
		Some(format!("{trimmed} kHz"))
	}
}

/// Formats an audio channel count as a standard layout name.
fn format_channels(ch: u32) -> Option<String> {
	match ch {
		0 => None,
		1 => Some(String::from("Mono")),
		2 => Some(String::from("Stereo")),
		6 => Some(String::from("5.1")),
		8 => Some(String::from("7.1")),
		n => Some(format!("{n} ch")),
	}
}

/// Lowercased file extension of `path`, if UTF-8.
fn ext_lower(path: &Path) -> Option<String> {
	path.extension()?.to_str().map(str::to_ascii_lowercase)
}

/// Reads a big-endian `u16` at `off`, returning `None` if out of bounds.
const fn read_be_u16(b: &[u8], off: usize) -> Option<u16> {
	let Some(end) = off.checked_add(2) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u16::from_be_bytes([b[off], b[off + 1]]))
}

/// Reads a big-endian `u32` at `off`, returning `None` if out of bounds.
const fn read_be_u32(b: &[u8], off: usize) -> Option<u32> {
	let Some(end) = off.checked_add(4) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]))
}

/// Reads a big-endian `u64` at `off`, returning `None` if out of bounds.
const fn read_be_u64(b: &[u8], off: usize) -> Option<u64> {
	let Some(end) = off.checked_add(8) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u64::from_be_bytes([
		b[off],
		b[off + 1],
		b[off + 2],
		b[off + 3],
		b[off + 4],
		b[off + 5],
		b[off + 6],
		b[off + 7],
	]))
}

/// Reads a big-endian `f64` at `off`, returning `None` if out of bounds.
const fn read_be_f64(b: &[u8], off: usize) -> Option<f64> {
	let Some(bits) = read_be_u64(b, off) else {
		return None;
	};
	Some(f64::from_bits(bits))
}

/// Reads a little-endian `u16` at `off`, returning `None` if out of bounds.
const fn read_le_u16(b: &[u8], off: usize) -> Option<u16> {
	let Some(end) = off.checked_add(2) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u16::from_le_bytes([b[off], b[off + 1]]))
}

/// Reads a little-endian `u32` at `off`, returning `None` if out of bounds.
const fn read_le_u32(b: &[u8], off: usize) -> Option<u32> {
	let Some(end) = off.checked_add(4) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]))
}

/// Reads a little-endian `i32` at `off`, returning `None` if out of bounds.
const fn read_le_i32(b: &[u8], off: usize) -> Option<i32> {
	let Some(end) = off.checked_add(4) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]))
}

/// Reads a little-endian `u64` at `off`, returning `None` if out of bounds.
const fn read_le_u64(b: &[u8], off: usize) -> Option<u64> {
	let Some(end) = off.checked_add(8) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some(u64::from_le_bytes([
		b[off],
		b[off + 1],
		b[off + 2],
		b[off + 3],
		b[off + 4],
		b[off + 5],
		b[off + 6],
		b[off + 7],
	]))
}

/// Reads a 4-byte `FourCC` at `off`, returning `None` if out of bounds.
const fn read_fourcc(b: &[u8], off: usize) -> Option<[u8; 4]> {
	let Some(end) = off.checked_add(4) else {
		return None;
	};
	if end > b.len() {
		return None;
	}
	Some([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Formats a printable ASCII `FourCC` with trailing/leading spaces trimmed.
fn printable_fourcc(code: [u8; 4]) -> Option<String> {
	if !code.iter().all(|&c| (0x20..=0x7e).contains(&c)) {
		return None;
	}
	let s = std::str::from_utf8(&code).ok()?.trim();
	if s.is_empty() {
		None
	} else {
		Some(s.to_owned())
	}
}

// ---------------------------------------------------------------------------
// 1. ISO-BMFF (MP4 / MOV / M4V)
// ---------------------------------------------------------------------------

/// Quick pre-check for ISO-BMFF (`ftyp` box, or legacy `QuickTime` top-level
/// atom).
fn looks_like_isobmff(path: &Path, bytes: &[u8]) -> bool {
	if bytes.len() < 12 {
		return false;
	}
	if &bytes[4..8] == b"ftyp" {
		return true;
	}
	// Legacy QuickTime `.mov` files may begin with `moov`, `wide`, `mdat`,
	// `free`, `skip` or `pnot` without an `ftyp` atom.
	if matches!(ext_lower(path).as_deref(), Some("mov" | "qt")) {
		let tag = &bytes[4..8];
		return matches!(tag, b"moov" | b"wide" | b"mdat" | b"free" | b"skip" | b"pnot");
	}
	false
}

/// Whether an ISO-BMFF `ftyp` major brand names a still image (HEIF/AVIF/JP2).
const fn is_still_image_brand(brand: [u8; 4]) -> bool {
	matches!(
		&brand,
		b"heic"
			| b"heix"
			| b"hevc"
			| b"hevx"
			| b"heim"
			| b"heis"
			| b"hevm"
			| b"hevs"
			| b"mif1"
			| b"msf1"
			| b"avif"
			| b"avis"
			| b"miaf"
			| b"jxl "
			| b"jp2 "
	)
}

/// Whether `tag` is a standard direct child of an ISO-BMFF `moov` box.
const fn is_moov_child(tag: [u8; 4]) -> bool {
	matches!(
		&tag,
		b"mvhd"
			| b"trak"
			| b"udta"
			| b"iods"
			| b"mvex"
			| b"meta"
			| b"free"
			| b"skip"
			| b"cmov"
			| b"prft"
			| b"pssh"
	)
}

/// Parsed ISO-BMFF box header and payload slice.
struct BoxSlice<'a> {
	/// 4-byte box type.
	kind:    [u8; 4],
	/// Box payload bytes (after the 8- or 16-byte header).
	payload: &'a [u8],
	/// Offset immediately following this box within the parent slice.
	next:    usize,
}

/// Reads the next ISO-BMFF box at `offset` in `data`.
fn next_isobmff_box(data: &[u8], offset: usize) -> Option<BoxSlice<'_>> {
	if offset.checked_add(8)? > data.len() {
		return None;
	}
	let size32 = read_be_u32(data, offset)?;
	let kind = read_fourcc(data, offset + 4)?;
	let (header_len, box_size) = match size32 {
		0 => (8usize, (data.len() - offset) as u64),
		1 => {
			let size64 = read_be_u64(data, offset + 8)?;
			if size64 < 16 {
				return None;
			}
			(16usize, size64)
		},
		n if n >= 8 => (8usize, u64::from(n)),
		_ => return None,
	};
	let payload_start = offset.checked_add(header_len)?;
	if payload_start > data.len() {
		return None;
	}
	let end = usize::try_from(box_size)
		.ok()
		.and_then(|s| offset.checked_add(s))
		.unwrap_or(data.len())
		.min(data.len());
	if end < payload_start {
		return None;
	}
	Some(BoxSlice { kind, payload: &data[payload_start..end], next: end })
}

/// Parses an ISO-BMFF (`MP4`/`MOV`/`M4V`) container. Returns `None` if no
/// video track is found (so audio-only `.m4a`/MP4 falls through to the audio
/// provider).
fn parse_isobmff(path: &Path, bytes: &[u8]) -> Option<VideoFacts> {
	let mut major_brand: Option<[u8; 4]> = None;
	let mut moov_payload: Option<&[u8]> = None;

	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(bytes, offset) else {
			break;
		};
		if &bx.kind == b"ftyp" && bx.payload.len() >= 4 {
			let brand = read_fourcc(bx.payload, 0)?;
			if is_still_image_brand(brand) {
				return None;
			}
			major_brand = Some(brand);
		} else if &bx.kind == b"moov" {
			moov_payload = Some(bx.payload);
			break;
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}

	// On files larger than `FULL_READ_MAX`, `facts.rs` concatenates head + tail
	// samples; an `mdat` box before a tail-mounted `moov` will declare a size
	// past `bytes.len()`. Scan for a valid `moov` header in `bytes` as fallback.
	if moov_payload.is_none() {
		moov_payload = find_tail_moov(bytes);
	}

	let moov = moov_payload?;
	let mut facts =
		VideoFacts { kind: isobmff_kind(path, major_brand.as_ref()), ..VideoFacts::default() };
	parse_moov(moov, &mut facts, 0);

	// Do not claim audio-only ISO-BMFF files (e.g. `.m4a` or audio-only `.mp4`).
	if facts.video.is_empty() {
		return None;
	}
	Some(facts)
}

/// Scans `bytes` for a valid `moov` box (handling head+tail sampled large files
/// whose `mdat` extends past the sampled buffer).
fn find_tail_moov(bytes: &[u8]) -> Option<&[u8]> {
	for pos in memchr::memmem::find_iter(bytes, b"moov").take(MAX_MOOV_CANDIDATES) {
		if pos < 4 {
			continue;
		}
		let box_start = pos - 4;
		let Some(size32) = read_be_u32(bytes, box_start) else {
			continue;
		};
		let (header_len, box_size) = match size32 {
			1 => {
				let Some(s64) = read_be_u64(bytes, box_start + 8) else {
					continue;
				};
				if s64 < 24 {
					continue;
				}
				(16usize, s64)
			},
			n if n >= 24 => (8usize, u64::from(n)),
			_ => continue,
		};
		let payload_start = box_start + header_len;
		if payload_start + 8 > bytes.len() {
			continue;
		}
		// Verify the first child looks like a real `moov` child atom.
		let Some(child_size) = read_be_u32(bytes, payload_start) else {
			continue;
		};
		let Some(child_tag) = read_fourcc(bytes, payload_start + 4) else {
			continue;
		};
		if (child_size != 0 && child_size != 1 && child_size < 8) || !is_moov_child(child_tag) {
			continue;
		}
		let end = usize::try_from(box_size)
			.ok()
			.and_then(|s| box_start.checked_add(s))
			.unwrap_or(bytes.len())
			.min(bytes.len());
		if end > payload_start {
			return Some(&bytes[payload_start..end]);
		}
	}
	None
}

/// Determines the container kind string from `ftyp` major brand and path.
fn isobmff_kind(path: &Path, brand: Option<&[u8; 4]>) -> String {
	if let Some(b) = brand {
		match b {
			b"qt  " => return String::from("QuickTime Movie"),
			b"M4V " | b"M4VH" | b"M4VP" => return String::from("M4V Video"),
			b"3gp4" | b"3gp5" | b"3gp6" | b"3gp7" | b"3gp8" | b"3gp9" | b"3g2a" | b"3g2b"
			| b"3g2c" | b"3ge6" | b"3gg6" => return String::from("3GP Video"),
			b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42"
			| b"avc1" | b"dash" | b"av01" | b"f4v " => return String::from("MP4 Video"),
			_ => {},
		}
	}
	match ext_lower(path).as_deref() {
		Some("mov" | "qt") => String::from("QuickTime Movie"),
		Some("m4v") => String::from("M4V Video"),
		Some("3gp" | "3g2") => String::from("3GP Video"),
		_ => String::from("MP4 Video"),
	}
}

/// Parses `moov` children (`mvhd` and `trak` boxes).
fn parse_moov(moov: &[u8], facts: &mut VideoFacts, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut max_track_duration: Option<f64> = None;
	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(moov, offset) else {
			break;
		};
		match &bx.kind {
			b"mvhd" => {
				if let Some(dur) = parse_mvhd(bx.payload) {
					facts.duration = Some(dur);
				}
			},
			b"trak" => {
				if let Some(track_dur) = parse_trak(bx.payload, facts, depth + 1) {
					max_track_duration =
						Some(max_track_duration.map_or(track_dur, |cur| cur.max(track_dur)));
				}
			},
			_ => {},
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}
	if facts.duration.is_none() {
		facts.duration = max_track_duration;
	}
}

/// Parses `mvhd` (Movie Header Box, versions 0 and 1) and returns duration in
/// seconds if positive and known.
fn parse_mvhd(payload: &[u8]) -> Option<f64> {
	let version = *payload.first()?;
	let (timescale, duration) = match version {
		0 => {
			let ts = read_be_u32(payload, 12)?;
			let dur = read_be_u32(payload, 16)?;
			if dur == u32::MAX {
				return None;
			}
			(u64::from(ts), u64::from(dur))
		},
		1 => {
			let ts = read_be_u32(payload, 20)?;
			let dur = read_be_u64(payload, 24)?;
			if dur == u64::MAX {
				return None;
			}
			(u64::from(ts), dur)
		},
		_ => return None,
	};
	if timescale == 0 || duration == 0 {
		return None;
	}
	Some(duration as f64 / timescale as f64)
}

/// Temporary state collected while walking one ISO-BMFF `trak` box.
#[derive(Default)]
struct ParsedTrak {
	/// Track handler type (`vide`, `soun`, `subt`, ...).
	handler:      Option<[u8; 4]>,
	/// Display dimensions from `tkhd` (fallback if `stsd` is 0).
	tkhd_width:   u32,
	/// Display height from `tkhd`.
	tkhd_height:  u32,
	/// Media timescale from `mdhd`.
	timescale:    u32,
	/// Media duration from `mdhd`.
	duration:     u64,
	/// First `stsd` sample entry codec `FourCC`.
	codec_fourcc: Option<[u8; 4]>,
	/// Optional `esds` `objectTypeIndication` for `mp4a`.
	esds_oti:     Option<u8>,
	/// Coded width from visual `stsd`.
	stsd_width:   u32,
	/// Coded height from visual `stsd`.
	stsd_height:  u32,
	/// Audio channel count from audio `stsd`.
	channels:     Option<u32>,
	/// Audio sample rate (Hz) from audio `stsd`.
	sample_rate:  Option<f64>,
	/// Total sample count summed from `stts`.
	stts_samples: u64,
	/// Total decoding duration summed from `stts`.
	stts_delta:   u64,
	/// Sample count from `stsz` (fallback if `stts` absent).
	stsz_samples: u64,
}

/// Parses one `trak` box and appends a video/audio/subtitle track to `facts`.
/// Returns this track's media duration in seconds if known.
fn parse_trak(trak: &[u8], facts: &mut VideoFacts, depth: usize) -> Option<f64> {
	if depth >= MAX_DEPTH {
		return None;
	}
	let mut parsed = ParsedTrak::default();
	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(trak, offset) else {
			break;
		};
		match &bx.kind {
			b"tkhd" => parse_tkhd(bx.payload, &mut parsed),
			b"mdia" => parse_mdia(bx.payload, &mut parsed, depth + 1),
			_ => {},
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}

	let track_dur = if parsed.timescale > 0 && parsed.duration > 0 {
		Some(parsed.duration as f64 / f64::from(parsed.timescale))
	} else {
		None
	};

	match parsed.handler.as_ref() {
		Some(b"vide") => {
			let width = if parsed.stsd_width > 0 {
				parsed.stsd_width
			} else {
				parsed.tkhd_width
			};
			let height = if parsed.stsd_height > 0 {
				parsed.stsd_height
			} else {
				parsed.tkhd_height
			};
			let fps = compute_isobmff_fps(&parsed);
			let codec = parsed.codec_fourcc.and_then(isobmff_video_codec);
			facts
				.video
				.push(VideoTrack { codec, width, height, fps, stream_number: None });
		},
		Some(b"soun") => {
			let codec = parsed
				.codec_fourcc
				.and_then(|c| isobmff_audio_codec(c, parsed.esds_oti));
			facts.audio.push(AudioTrack {
				codec,
				sample_rate: parsed.sample_rate,
				channels: parsed.channels,
			});
		},
		Some(b"subt" | b"text" | b"sbtl" | b"clcp") => {
			if let Some(codec) = parsed.codec_fourcc.and_then(isobmff_subtitle_codec) {
				facts.subtitles.push(codec);
			}
		},
		_ => {},
	}
	track_dur
}

/// Computes an ISO-BMFF video track's frame rate from `stts` or `mdhd`/`stsz`.
fn compute_isobmff_fps(parsed: &ParsedTrak) -> Option<f64> {
	if parsed.timescale == 0 {
		return None;
	}
	let ts = f64::from(parsed.timescale);
	let fps = if parsed.stts_samples > 0 && parsed.stts_delta > 0 {
		(parsed.stts_samples as f64 * ts) / parsed.stts_delta as f64
	} else {
		let samples = if parsed.stts_samples > 0 {
			parsed.stts_samples
		} else {
			parsed.stsz_samples
		};
		if samples > 0 && parsed.duration > 0 {
			(samples as f64 * ts) / parsed.duration as f64
		} else {
			return None;
		}
	};
	if fps.is_finite() && (MIN_FPS..=MAX_FPS).contains(&fps) {
		Some(fps)
	} else {
		None
	}
}

/// Parses `tkhd` (Track Header Box, versions 0 and 1) display width and height.
const fn parse_tkhd(payload: &[u8], out: &mut ParsedTrak) {
	let Some(&version) = payload.first() else {
		return;
	};
	let (w_off, h_off) = match version {
		0 => (76usize, 80usize),
		1 => (88usize, 92usize),
		_ => return,
	};
	if let (Some(w), Some(h)) = (read_be_u32(payload, w_off), read_be_u32(payload, h_off)) {
		out.tkhd_width = w >> 16;
		out.tkhd_height = h >> 16;
	}
}

/// Parses `mdia` children (`mdhd`, `hdlr`, `minf`).
fn parse_mdia(mdia: &[u8], out: &mut ParsedTrak, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	// Pass 1: read `mdhd` and `hdlr` before `minf` so `stsd` knows whether to
	// decode a visual or audio sample entry regardless of box order.
	let mut minf_slice: Option<&[u8]> = None;
	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(mdia, offset) else {
			break;
		};
		match &bx.kind {
			b"mdhd" => parse_mdhd(bx.payload, out),
			b"hdlr" => {
				if let Some(h) = read_fourcc(bx.payload, 8) {
					out.handler = Some(h);
				}
			},
			b"minf" => minf_slice = Some(bx.payload),
			_ => {},
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}
	if let Some(minf) = minf_slice {
		parse_minf(minf, out, depth + 1);
	}
}

/// Parses `mdhd` (Media Header Box, versions 0 and 1).
fn parse_mdhd(payload: &[u8], out: &mut ParsedTrak) {
	let Some(&version) = payload.first() else {
		return;
	};
	match version {
		0 => {
			if let (Some(ts), Some(dur)) = (read_be_u32(payload, 12), read_be_u32(payload, 16)) {
				out.timescale = ts;
				if dur != u32::MAX {
					out.duration = u64::from(dur);
				}
			}
		},
		1 => {
			if let (Some(ts), Some(dur)) = (read_be_u32(payload, 20), read_be_u64(payload, 24)) {
				out.timescale = ts;
				if dur != u64::MAX {
					out.duration = dur;
				}
			}
		},
		_ => {},
	}
}

/// Parses `minf` children to locate `stbl`.
fn parse_minf(minf: &[u8], out: &mut ParsedTrak, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(minf, offset) else {
			break;
		};
		if &bx.kind == b"stbl" {
			parse_stbl(bx.payload, out, depth + 1);
			return;
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}
}

/// Parses `stbl` children (`stsd`, `stts`, `stsz`).
fn parse_stbl(stbl: &[u8], out: &mut ParsedTrak, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut offset = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(bx) = next_isobmff_box(stbl, offset) else {
			break;
		};
		match &bx.kind {
			b"stsd" => parse_stsd(bx.payload, out),
			b"stts" => parse_stts(bx.payload, out),
			b"stsz" => {
				if let Some(count) = read_be_u32(bx.payload, 8) {
					out.stsz_samples = u64::from(count);
				}
			},
			_ => {},
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}
}

/// Parses the first sample entry in `stsd` (Sample Description Box).
fn parse_stsd(payload: &[u8], out: &mut ParsedTrak) {
	let Some(count) = read_be_u32(payload, 4) else {
		return;
	};
	if count == 0 || payload.len() < 16 {
		return;
	}
	let entry_slice = &payload[8..];
	let Some(entry_size) = read_be_u32(entry_slice, 0) else {
		return;
	};
	let Some(format) = read_fourcc(entry_slice, 4) else {
		return;
	};
	if entry_size < 16 {
		return;
	}
	let entry_len = (entry_size as usize).min(entry_slice.len());
	let entry = &entry_slice[..entry_len];
	out.codec_fourcc = Some(format);

	match out.handler.as_ref() {
		Some(b"vide") => {
			if let (Some(w), Some(h)) = (read_be_u16(entry, 32), read_be_u16(entry, 34)) {
				out.stsd_width = u32::from(w);
				out.stsd_height = u32::from(h);
			}
		},
		Some(b"soun") => {
			let version = read_be_u16(entry, 16).unwrap_or(0);
			if version == 2 && entry.len() >= 52 {
				if let Some(sr) = read_be_f64(entry, 40)
					&& sr.is_finite()
					&& sr > 0.0
				{
					out.sample_rate = Some(sr);
				}
				if let Some(ch) = read_be_u32(entry, 48)
					&& ch > 0
				{
					out.channels = Some(ch);
				}
			} else {
				if let Some(ch) = read_be_u16(entry, 24)
					&& ch > 0
				{
					out.channels = Some(u32::from(ch));
				}
				if let Some(sr_fixed) = read_be_u32(entry, 32) {
					let hz = f64::from(sr_fixed >> 16);
					if hz > 0.0 {
						out.sample_rate = Some(hz);
					}
				}
			}
			// Peek into `esds` child box for `mp4a` to distinguish AAC vs MP3.
			if &format == b"mp4a" {
				let children_off = match version {
					0 => 36usize,
					1 => 52usize,
					2 => 72usize,
					_ => entry.len(),
				};
				if children_off < entry.len() {
					out.esds_oti = find_esds_oti(&entry[children_off..], 0);
				}
			}
		},
		_ => {},
	}
}

/// Scans an audio sample entry's child boxes for an `esds` box and returns its
/// `objectTypeIndication` byte if present within the nesting limit.
fn find_esds_oti(children: &[u8], depth: usize) -> Option<u8> {
	if depth >= MAX_DEPTH {
		return None;
	}
	let mut offset = 0usize;
	for _ in 0..32 {
		let bx = next_isobmff_box(children, offset)?;
		if &bx.kind == b"esds" {
			return parse_esds_oti(bx.payload);
		}
		if &bx.kind == b"wave"
			&& let Some(oti) = find_esds_oti(bx.payload, depth + 1)
		{
			return Some(oti);
		}
		if bx.next <= offset {
			break;
		}
		offset = bx.next;
	}
	None
}

/// Extracts `objectTypeIndication` from an `esds` `FullBox` payload.
fn parse_esds_oti(payload: &[u8]) -> Option<u8> {
	// Skip 4-byte FullBox version/flags.
	let mut pos = 4usize;
	if pos >= payload.len() {
		return None;
	}
	// ES_DescrTag (0x03).
	if payload[pos] == 0x03 {
		pos += 1;
		let (_, consumed) = read_mp4_descr_len(&payload[pos..])?;
		pos += consumed;
		// ES_ID (2) + flags (1).
		if pos + 3 > payload.len() {
			return None;
		}
		let flags = payload[pos + 2];
		pos += 3;
		if flags & 0x80 != 0 {
			pos += 2; // dependsOn_ES_ID
		}
		if flags & 0x40 != 0 {
			let url_len = usize::from(*payload.get(pos)?);
			pos += 1 + url_len;
		}
		if flags & 0x20 != 0 {
			pos += 2; // OCR_ES_Id
		}
	}
	// DecoderConfigDescrTag (0x04).
	if *payload.get(pos)? != 0x04 {
		return None;
	}
	pos += 1;
	let (_, consumed) = read_mp4_descr_len(&payload[pos..])?;
	pos += consumed;
	payload.get(pos).copied()
}

/// Reads an ISO/IEC 14496-1 expandable descriptor length (1..=4 bytes).
fn read_mp4_descr_len(data: &[u8]) -> Option<(usize, usize)> {
	let mut len = 0usize;
	for i in 0..4 {
		let b = *data.get(i)?;
		len = (len << 7) | usize::from(b & 0x7f);
		if b & 0x80 == 0 {
			return Some((len, i + 1));
		}
	}
	None
}

/// Parses `stts` (Decoding Time to Sample Box) and accumulates sample counts
/// and deltas.
fn parse_stts(payload: &[u8], out: &mut ParsedTrak) {
	let Some(count) = read_be_u32(payload, 4) else {
		return;
	};
	let max_by_len = payload.len().saturating_sub(8) / 8;
	let entries = (count as usize).min(max_by_len).min(MAX_STTS_ENTRIES);
	let mut samples = 0u64;
	let mut delta = 0u64;
	for i in 0..entries {
		let off = 8 + i * 8;
		let Some(sc) = read_be_u32(payload, off) else {
			break;
		};
		let Some(sd) = read_be_u32(payload, off + 4) else {
			break;
		};
		samples = samples.saturating_add(u64::from(sc));
		delta = delta.saturating_add(u64::from(sc).saturating_mul(u64::from(sd)));
	}
	out.stts_samples = samples;
	out.stts_delta = delta;
}

/// Maps an ISO-BMFF video sample entry `FourCC` to a readable codec name.
fn isobmff_video_codec(fourcc: [u8; 4]) -> Option<String> {
	let label = match &fourcc {
		b"avc1" => "H.264 (avc1)",
		b"avc2" => "H.264 (avc2)",
		b"avc3" => "H.264 (avc3)",
		b"avc4" => "H.264 (avc4)",
		b"hvc1" => "HEVC (hvc1)",
		b"hev1" => "HEVC (hev1)",
		b"dvh1" => "HEVC / Dolby Vision (dvh1)",
		b"dvhe" => "HEVC / Dolby Vision (dvhe)",
		b"av01" => "AV1 (av01)",
		b"vp08" => "VP8 (vp08)",
		b"vp09" => "VP9 (vp09)",
		b"mp4v" => "MPEG-4 (mp4v)",
		b"apch" => "ProRes 422 HQ (apch)",
		b"apcn" => "ProRes 422 (apcn)",
		b"apcs" => "ProRes 422 LT (apcs)",
		b"apco" => "ProRes 422 Proxy (apco)",
		b"ap4h" => "ProRes 4444 (ap4h)",
		b"ap4x" => "ProRes 4444 XQ (ap4x)",
		b"vvc1" => "VVC (vvc1)",
		b"vvi1" => "VVC (vvi1)",
		b"mjpa" | b"mjpb" | b"jpeg" => "Motion JPEG",
		b"dvc " | b"dvcp" | b"dvpp" | b"dv5n" | b"dv5p" => "DV",
		b"theo" => "Theora",
		_ => return printable_fourcc(fourcc),
	};
	Some(String::from(label))
}

/// Maps an ISO-BMFF audio sample entry `FourCC` (and optional `esds` OTI) to a
/// readable codec name.
fn isobmff_audio_codec(fourcc: [u8; 4], esds_oti: Option<u8>) -> Option<String> {
	let label = match &fourcc {
		b"mp4a" => match esds_oti {
			Some(0x69 | 0x6b) => "MP3",
			Some(0xa5) => "AC-3",
			Some(0xa6) => "E-AC-3",
			Some(0xad) => "Opus",
			_ => "AAC (mp4a)",
		},
		b"Opus" => "Opus",
		b"fLaC" => "FLAC",
		b"alac" => "ALAC",
		b"ac-3" => "AC-3",
		b"ec-3" => "E-AC-3",
		b"mlpa" => "Dolby TrueHD",
		b"dtsc" | b"dtse" | b"dtsh" | b"dtsl" => "DTS",
		b"lpcm" | b"sowt" | b"twos" | b"raw " | b"in24" | b"in32" | b"fl32" | b"fl64" => "PCM",
		b"ulaw" => "µ-law PCM",
		b"alaw" => "A-law PCM",
		b".mp3" => "MP3",
		b"samr" => "AMR-NB",
		b"sawb" => "AMR-WB",
		_ => return printable_fourcc(fourcc),
	};
	Some(String::from(label))
}

/// Maps an ISO-BMFF subtitle sample entry `FourCC` to a readable label.
fn isobmff_subtitle_codec(fourcc: [u8; 4]) -> Option<String> {
	let label = match &fourcc {
		b"tx3g" => "Timed Text (tx3g)",
		b"wvtt" => "WebVTT",
		b"stpp" => "TTML",
		b"c608" => "CEA-608",
		b"c708" => "CEA-708",
		b"mp4s" => "VobSub",
		b"text" => "QuickTime Text",
		_ => return printable_fourcc(fourcc),
	};
	Some(String::from(label))
}

// ---------------------------------------------------------------------------
// 2. Matroska / WebM (EBML)
// ---------------------------------------------------------------------------

/// Decodes an EBML Element ID `VINT` (1..=4 bytes, retaining marker bit).
fn read_ebml_id(data: &[u8]) -> Option<(u32, usize)> {
	let first = *data.first()?;
	if first == 0 {
		return None;
	}
	let width = first.leading_zeros() as usize + 1;
	if width > 4 || data.len() < width {
		return None;
	}
	let mut id = 0u32;
	for &b in &data[..width] {
		id = (id << 8) | u32::from(b);
	}
	Some((id, width))
}

/// Decodes an EBML Element Data Size `VINT` (1..=8 bytes, stripping marker
/// bit). Returns `Ok(None)` in the first tuple element when the size is
/// all-ones (unknown/indeterminate size, common on streaming `Segment`
/// elements).
fn read_ebml_size(data: &[u8]) -> Option<(Option<u64>, usize)> {
	let first = *data.first()?;
	if first == 0 {
		return None;
	}
	let width = first.leading_zeros() as usize + 1;
	if width > 8 || data.len() < width {
		return None;
	}
	let mask = if width == 8 {
		0u8
	} else {
		(1u8 << (8 - width)) - 1
	};
	let mut val = u64::from(first & mask);
	for &b in &data[1..width] {
		val = (val << 8) | u64::from(b);
	}
	let all_ones = (1u64 << (7 * width)) - 1;
	if val == all_ones {
		Some((None, width))
	} else {
		Some((Some(val), width))
	}
}

/// Decodes a big-endian unsigned EBML integer (0..=8 bytes).
fn read_ebml_uint(data: &[u8]) -> Option<u64> {
	if data.len() > 8 {
		return None;
	}
	let mut val = 0u64;
	for &b in data {
		val = (val << 8) | u64::from(b);
	}
	Some(val)
}

/// Decodes an EBML IEEE-754 float (0, 4, or 8 bytes).
fn read_ebml_float(data: &[u8]) -> Option<f64> {
	match data.len() {
		0 => Some(0.0),
		4 => Some(f64::from(f32::from_be_bytes([data[0], data[1], data[2], data[3]]))),
		8 => read_be_f64(data, 0),
		_ => None,
	}
}

/// Decodes an EBML UTF-8/ASCII string, stripping trailing NUL padding.
fn read_ebml_str(data: &[u8]) -> Option<&str> {
	let trimmed = data
		.iter()
		.position(|&b| b == 0)
		.map_or(data, |i| &data[..i]);
	std::str::from_utf8(trimmed).ok()
}

/// One parsed EBML element within a parent slice.
struct EbmlElement<'a> {
	/// Element ID (with marker bit).
	id:      u32,
	/// Element payload slice (clamped to parent slice bounds).
	payload: &'a [u8],
	/// Whether the declared size was unknown (indeterminate).
	unknown: bool,
	/// Offset of the next sibling element.
	next:    usize,
}

/// Reads the next EBML element at `offset` in `data`.
fn next_ebml_element(data: &[u8], offset: usize) -> Option<EbmlElement<'_>> {
	if offset >= data.len() {
		return None;
	}
	let (id, id_len) = read_ebml_id(&data[offset..])?;
	let size_off = offset.checked_add(id_len)?;
	let (size_opt, size_len) = read_ebml_size(&data[size_off..])?;
	let payload_start = size_off.checked_add(size_len)?;
	if payload_start > data.len() {
		return None;
	}
	match size_opt {
		Some(size) => {
			let end = usize::try_from(size)
				.ok()
				.and_then(|s| payload_start.checked_add(s))
				.unwrap_or(data.len())
				.min(data.len());
			Some(EbmlElement { id, payload: &data[payload_start..end], unknown: false, next: end })
		},
		None => {
			Some(EbmlElement { id, payload: &data[payload_start..], unknown: true, next: data.len() })
		},
	}
}

/// Extracts the `DocType` string (`0x4282`) from an EBML Header (`0x1a45dfa3`).
fn parse_ebml_doc_type(bytes: &[u8]) -> Option<String> {
	let header = next_ebml_element(bytes, 0)?;
	if header.id != 0x1a45_dfa3 {
		return None;
	}
	let mut pos = 0usize;
	for _ in 0..64 {
		let el = next_ebml_element(header.payload, pos)?;
		if el.id == 0x4282 {
			return read_ebml_str(el.payload).map(str::to_owned);
		}
		if el.next <= pos {
			break;
		}
		pos = el.next;
	}
	None
}

/// Parses a Matroska / `WebM` EBML container.
fn parse_ebml(path: &Path, bytes: &[u8]) -> Option<VideoFacts> {
	let header = next_ebml_element(bytes, 0)?;
	if header.id != 0x1a45_dfa3 || header.unknown {
		return None;
	}
	let doc_type = parse_ebml_doc_type(bytes);
	if let Some(dt) = doc_type.as_deref()
		&& !dt.eq_ignore_ascii_case("matroska")
		&& !dt.eq_ignore_ascii_case("webm")
	{
		return None;
	}

	// Find the top-level `Segment` (`0x18538067`) after the EBML header.
	let mut pos = header.next;
	let mut segment_payload: Option<&[u8]> = None;
	for _ in 0..64 {
		let Some(el) = next_ebml_element(bytes, pos) else {
			break;
		};
		if el.id == 0x1853_8067 {
			segment_payload = Some(el.payload);
			break;
		}
		if el.unknown || el.next <= pos {
			break;
		}
		pos = el.next;
	}

	let segment = segment_payload?;
	let mut facts = VideoFacts::default();
	let mut found_info = false;
	let mut found_tracks = false;

	let mut seg_pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(el) = next_ebml_element(segment, seg_pos) else {
			break;
		};
		match el.id {
			// Info (`0x1549a966`).
			0x1549_a966 => {
				parse_ebml_info(el.payload, &mut facts);
				found_info = true;
			},
			// Tracks (`0x1654ae6b`).
			0x1654_ae6b => {
				parse_ebml_tracks(el.payload, &mut facts, 1);
				found_tracks = true;
			},
			// Stop at Cluster (`0x1f43b675`) once Info & Tracks are read, or if
			// Cluster has indeterminate size.
			0x1f43_b675 if (found_info && found_tracks) || el.unknown => break,
			_ => {},
		}
		if el.unknown || el.next <= seg_pos {
			break;
		}
		seg_pos = el.next;
	}

	if facts.duration.is_none()
		&& facts.video.is_empty()
		&& facts.audio.is_empty()
		&& facts.subtitles.is_empty()
	{
		return None;
	}

	let is_webm = match doc_type.as_deref() {
		Some(dt) => dt.eq_ignore_ascii_case("webm"),
		None => ext_lower(path).as_deref() == Some("webm"),
	};
	facts.kind = if is_webm {
		if facts.video.is_empty() && !facts.audio.is_empty() {
			String::from("WebM Audio")
		} else {
			String::from("WebM Video")
		}
	} else if facts.video.is_empty()
		&& (!facts.audio.is_empty() || ext_lower(path).as_deref() == Some("mka"))
	{
		String::from("Matroska Audio")
	} else {
		String::from("Matroska Video")
	};

	Some(facts)
}

/// Parses Matroska `Info` (`0x1549a966`) for `TimestampScale` and `Duration`.
fn parse_ebml_info(info: &[u8], facts: &mut VideoFacts) {
	let mut timestamp_scale: u64 = 1_000_000;
	let mut raw_duration: Option<f64> = None;

	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(el) = next_ebml_element(info, pos) else {
			break;
		};
		match el.id {
			// TimestampScale (`0x2ad7b1`), default 1,000,000 ns.
			0x2a_d7b1 => {
				if let Some(scale) = read_ebml_uint(el.payload)
					&& scale > 0
				{
					timestamp_scale = scale;
				}
			},
			// Duration (`0x4489`).
			0x4489 => {
				if let Some(d) = read_ebml_float(el.payload)
					&& d.is_finite()
					&& d > 0.0
				{
					raw_duration = Some(d);
				}
			},
			_ => {},
		}
		if el.unknown || el.next <= pos {
			break;
		}
		pos = el.next;
	}

	if let Some(dur) = raw_duration {
		let secs = dur * (timestamp_scale as f64) / 1_000_000_000.0;
		if secs.is_finite() && secs > 0.0 {
			facts.duration = Some(secs);
		}
	}
}

/// Parses Matroska `Tracks` (`0x1654ae6b`) children (`TrackEntry` `0xae`).
fn parse_ebml_tracks(tracks: &[u8], facts: &mut VideoFacts, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(el) = next_ebml_element(tracks, pos) else {
			break;
		};
		if el.id == 0xae {
			parse_ebml_track_entry(el.payload, facts, depth + 1);
		}
		if el.unknown || el.next <= pos {
			break;
		}
		pos = el.next;
	}
}

/// Parses a single Matroska `TrackEntry` (`0xae`).
fn parse_ebml_track_entry(entry: &[u8], facts: &mut VideoFacts, depth: usize) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut track_type: Option<u64> = None;
	let mut codec_id: Option<String> = None;
	let mut codec_private: Option<&[u8]> = None;
	let mut default_duration_ns: Option<u64> = None;
	let mut width = 0u32;
	let mut height = 0u32;
	let mut sample_rate: Option<f64> = None;
	let mut channels: Option<u32> = None;

	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(el) = next_ebml_element(entry, pos) else {
			break;
		};
		match el.id {
			// TrackType (`0x83`): 1=video, 2=audio, 17=subtitle.
			0x83 => track_type = read_ebml_uint(el.payload),
			// CodecID (`0x86`).
			0x86 => codec_id = read_ebml_str(el.payload).map(str::to_owned),
			// CodecPrivate (`0x63a2`).
			0x63a2 => codec_private = Some(el.payload),
			// DefaultDuration (`0x23e383`) in nanoseconds.
			0x23_e383 => default_duration_ns = read_ebml_uint(el.payload).filter(|&v| v > 0),
			// Video (`0xe0`).
			0xe0 => {
				let mut vpos = 0usize;
				for _ in 0..128 {
					let Some(vel) = next_ebml_element(el.payload, vpos) else {
						break;
					};
					match vel.id {
						// PixelWidth (`0xb0`).
						0xb0 => {
							if let Some(w) = read_ebml_uint(vel.payload) {
								width = u32::try_from(w).unwrap_or(0);
							}
						},
						// PixelHeight (`0xba`).
						0xba => {
							if let Some(h) = read_ebml_uint(vel.payload) {
								height = u32::try_from(h).unwrap_or(0);
							}
						},
						_ => {},
					}
					if vel.unknown || vel.next <= vpos {
						break;
					}
					vpos = vel.next;
				}
			},
			// Audio (`0xe1`).
			0xe1 => {
				let mut apos = 0usize;
				for _ in 0..128 {
					let Some(ael) = next_ebml_element(el.payload, apos) else {
						break;
					};
					match ael.id {
						// SamplingFrequency (`0xb5`).
						0xb5 => {
							if let Some(sr) = read_ebml_float(ael.payload)
								&& sr.is_finite()
								&& sr > 0.0
							{
								sample_rate = Some(sr);
							}
						},
						// Channels (`0x9f`).
						0x9f => {
							if let Some(ch) = read_ebml_uint(ael.payload)
								&& ch > 0
							{
								channels = u32::try_from(ch).ok();
							}
						},
						_ => {},
					}
					if ael.unknown || ael.next <= apos {
						break;
					}
					apos = ael.next;
				}
			},
			_ => {},
		}
		if el.unknown || el.next <= pos {
			break;
		}
		pos = el.next;
	}

	match track_type {
		Some(1) => {
			let fps = default_duration_ns
				.map(|ns| 1_000_000_000.0 / ns as f64)
				.filter(|f| f.is_finite() && (MIN_FPS..=MAX_FPS).contains(f));
			let codec = codec_id
				.as_deref()
				.map(|id| ebml_video_codec(id, codec_private));
			facts
				.video
				.push(VideoTrack { codec, width, height, fps, stream_number: None });
		},
		Some(2) => {
			let codec = codec_id.as_deref().map(ebml_audio_codec);
			facts
				.audio
				.push(AudioTrack { codec, sample_rate, channels });
		},
		Some(17) => {
			if let Some(id) = codec_id.as_deref() {
				facts.subtitles.push(ebml_subtitle_codec(id));
			}
		},
		_ => {},
	}
}

/// Maps a Matroska `CodecID` to a readable video codec name.
fn ebml_video_codec(id: &str, codec_private: Option<&[u8]>) -> String {
	match id {
		"V_MPEG4/ISO/AVC" => String::from("H.264"),
		"V_MPEGH/ISO/HEVC" => String::from("HEVC"),
		"V_VP8" => String::from("VP8"),
		"V_VP9" => String::from("VP9"),
		"V_AV1" => String::from("AV1"),
		"V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => String::from("MPEG-4"),
		"V_MPEG2" => String::from("MPEG-2"),
		"V_MPEG1" => String::from("MPEG-1"),
		"V_THEORA" => String::from("Theora"),
		"V_PRORES" => String::from("ProRes"),
		"V_MJPEG" => String::from("Motion JPEG"),
		"V_MS/VFW/FOURCC" => codec_private
			.and_then(|cp| read_fourcc(cp, 16))
			.and_then(fourcc_video_codec)
			.unwrap_or_else(|| String::from("VfW")),
		other => other.strip_prefix("V_").unwrap_or(other).to_owned(),
	}
}

/// Maps a Matroska `CodecID` to a readable audio codec name.
fn ebml_audio_codec(id: &str) -> String {
	if id == "A_AAC" || id.starts_with("A_AAC/") {
		return String::from("AAC");
	}
	if id == "A_DTS" || id.starts_with("A_DTS/") {
		return String::from("DTS");
	}
	match id {
		"A_OPUS" => String::from("Opus"),
		"A_VORBIS" => String::from("Vorbis"),
		"A_FLAC" => String::from("FLAC"),
		"A_AC3" => String::from("AC-3"),
		"A_EAC3" => String::from("E-AC-3"),
		"A_TRUEHD" => String::from("Dolby TrueHD"),
		"A_MPEG/L3" => String::from("MP3"),
		"A_MPEG/L2" => String::from("MP2"),
		"A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE" => String::from("PCM"),
		"A_ALAC" => String::from("ALAC"),
		other => other.strip_prefix("A_").unwrap_or(other).to_owned(),
	}
}

/// Maps a Matroska `CodecID` to a readable subtitle format name.
fn ebml_subtitle_codec(id: &str) -> String {
	match id {
		"S_TEXT/UTF8" => String::from("SRT"),
		"S_TEXT/ASS" | "S_ASS" => String::from("ASS"),
		"S_TEXT/SSA" | "S_SSA" => String::from("SSA"),
		"S_TEXT/WEBVTT" => String::from("WebVTT"),
		"S_HDMV/PGS" => String::from("PGS"),
		"S_VOBSUB" => String::from("VobSub"),
		"S_DVBSUB" => String::from("DVB"),
		other => other.strip_prefix("S_").unwrap_or(other).to_owned(),
	}
}

// ---------------------------------------------------------------------------
// 3. AVI (RIFF AVI)
// ---------------------------------------------------------------------------

/// One RIFF chunk slice within a parent buffer.
struct RiffChunk<'a> {
	/// 4-byte chunk identifier.
	id:      [u8; 4],
	/// Chunk payload slice (clamped to parent buffer).
	payload: &'a [u8],
	/// Offset of the next chunk (including RIFF word-alignment pad byte).
	next:    usize,
}

/// Reads the next RIFF chunk at `offset` in `data`.
fn next_riff_chunk(data: &[u8], offset: usize) -> Option<RiffChunk<'_>> {
	if offset.checked_add(8)? > data.len() {
		return None;
	}
	let id = read_fourcc(data, offset)?;
	let size = read_le_u32(data, offset + 4)? as usize;
	let payload_start = offset + 8;
	let payload_end = payload_start
		.checked_add(size)
		.unwrap_or(data.len())
		.min(data.len());
	let padded_size = size.saturating_add(size & 1);
	let next = payload_start
		.checked_add(padded_size)
		.unwrap_or(data.len())
		.min(data.len());
	Some(RiffChunk { id, payload: &data[payload_start..payload_end], next })
}

/// Parses a RIFF AVI container.
fn parse_avi(bytes: &[u8]) -> Option<VideoFacts> {
	if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"AVI " {
		return None;
	}
	let mut facts = VideoFacts { kind: String::from("AVI Video"), ..VideoFacts::default() };
	let mut found_hdrl = false;

	let body = &bytes[12..];
	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(chunk) = next_riff_chunk(body, pos) else {
			break;
		};
		if &chunk.id == b"LIST" && chunk.payload.len() >= 4 && &chunk.payload[0..4] == b"hdrl" {
			parse_avi_hdrl(&chunk.payload[4..], &mut facts);
			found_hdrl = true;
			break;
		}
		if chunk.next <= pos {
			break;
		}
		pos = chunk.next;
	}

	if !found_hdrl {
		return None;
	}
	if facts.duration.is_none() && facts.video.is_empty() && facts.audio.is_empty() {
		return None;
	}
	Some(facts)
}

/// Parsed `avih` main AVI header fields used as fallbacks.
#[derive(Default)]
struct AviMainHeader {
	/// Microseconds per frame (`dwMicroSecPerFrame`).
	us_per_frame: u32,
	/// Total frames (`dwTotalFrames`).
	total_frames: u32,
	/// Width in pixels (`dwWidth`).
	width:        u32,
	/// Height in pixels (`dwHeight`).
	height:       u32,
}

/// Parses AVI `LIST hdrl` (`avih` and each `LIST strl`).
fn parse_avi_hdrl(hdrl: &[u8], facts: &mut VideoFacts) {
	let mut main_hdr = AviMainHeader::default();
	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(chunk) = next_riff_chunk(hdrl, pos) else {
			break;
		};
		match &chunk.id {
			b"avih" => {
				if chunk.payload.len() >= 40 {
					main_hdr.us_per_frame = read_le_u32(chunk.payload, 0).unwrap_or(0);
					main_hdr.total_frames = read_le_u32(chunk.payload, 16).unwrap_or(0);
					main_hdr.width = read_le_u32(chunk.payload, 32).unwrap_or(0);
					main_hdr.height = read_le_u32(chunk.payload, 36).unwrap_or(0);
				}
			},
			b"LIST" if chunk.payload.len() >= 4 && &chunk.payload[0..4] == b"strl" => {
				parse_avi_strl(&chunk.payload[4..], &main_hdr, facts);
			},
			_ => {},
		}
		if chunk.next <= pos {
			break;
		}
		pos = chunk.next;
	}

	// Fall back to `avih` for duration, dimensions, and fps when streams lacked
	// them.
	if facts.duration.is_none() && main_hdr.us_per_frame > 0 && main_hdr.total_frames > 0 {
		let secs = f64::from(main_hdr.us_per_frame) * f64::from(main_hdr.total_frames) / 1_000_000.0;
		if secs.is_finite() && secs > 0.0 {
			facts.duration = Some(secs);
		}
	}
	let avih_fps = if main_hdr.us_per_frame > 0 {
		let f = 1_000_000.0 / f64::from(main_hdr.us_per_frame);
		(f.is_finite() && (MIN_FPS..=MAX_FPS).contains(&f)).then_some(f)
	} else {
		None
	};
	if facts.video.is_empty() && (main_hdr.width > 0 && main_hdr.height > 0 || avih_fps.is_some()) {
		facts.video.push(VideoTrack {
			codec:         None,
			width:         main_hdr.width,
			height:        main_hdr.height,
			fps:           avih_fps,
			stream_number: None,
		});
	} else if let Some(first) = facts.video.first_mut() {
		if first.width == 0 || first.height == 0 {
			first.width = main_hdr.width;
			first.height = main_hdr.height;
		}
		if first.fps.is_none() {
			first.fps = avih_fps;
		}
	}
}

/// Parses one AVI `LIST strl` (`strh` + `strf`).
fn parse_avi_strl(strl: &[u8], main_hdr: &AviMainHeader, facts: &mut VideoFacts) {
	let mut strh: Option<&[u8]> = None;
	let mut strf: Option<&[u8]> = None;
	let mut pos = 0usize;
	for _ in 0..MAX_ITEMS {
		let Some(chunk) = next_riff_chunk(strl, pos) else {
			break;
		};
		match &chunk.id {
			b"strh" => strh = Some(chunk.payload),
			b"strf" => strf = Some(chunk.payload),
			_ => {},
		}
		if chunk.next <= pos {
			break;
		}
		pos = chunk.next;
	}
	let Some(hdr) = strh else {
		return;
	};
	if hdr.len() < 36 {
		return;
	}
	let Some(fcc_type) = read_fourcc(hdr, 0) else {
		return;
	};
	let fcc_handler = read_fourcc(hdr, 4);
	let scale = read_le_u32(hdr, 20).unwrap_or(0);
	let rate = read_le_u32(hdr, 24).unwrap_or(0);
	let length = read_le_u32(hdr, 32).unwrap_or(0);

	if scale > 0 && rate > 0 && length > 0 {
		let dur = (f64::from(length) * f64::from(scale)) / f64::from(rate);
		if dur.is_finite() && dur > 0.0 {
			facts.duration = Some(facts.duration.map_or(dur, |cur| cur.max(dur)));
		}
	}

	match &fcc_type {
		b"vids" => {
			let mut width = main_hdr.width;
			let mut height = main_hdr.height;
			let compression = if let Some(fmt) = strf
				&& fmt.len() >= 20
			{
				let bi_w = read_le_i32(fmt, 4).unwrap_or(0).unsigned_abs();
				let bi_h = read_le_i32(fmt, 8).unwrap_or(0).unsigned_abs();
				if bi_w > 0 && bi_h > 0 {
					width = bi_w;
					height = bi_h;
				}
				read_fourcc(fmt, 16)
			} else {
				None
			};
			let codec = compression
				.filter(|c| *c != [0; 4])
				.and_then(fourcc_video_codec)
				.or_else(|| {
					fcc_handler
						.filter(|c| *c != [0; 4])
						.and_then(fourcc_video_codec)
				})
				.or_else(|| (compression == Some([0; 4])).then(|| String::from("Uncompressed RGB")));
			let fps = if scale > 0 && rate > 0 {
				let f = f64::from(rate) / f64::from(scale);
				(f.is_finite() && (MIN_FPS..=MAX_FPS).contains(&f)).then_some(f)
			} else {
				None
			};
			facts
				.video
				.push(VideoTrack { codec, width, height, fps, stream_number: None });
		},
		b"auds" => {
			if let Some(fmt) = strf
				&& let Some(track) = parse_waveformatex(fmt)
			{
				facts.audio.push(track);
			}
		},
		b"txts" => {
			let label = fcc_handler
				.and_then(printable_fourcc)
				.unwrap_or_else(|| String::from("Text"));
			facts.subtitles.push(label);
		},
		_ => {},
	}
}

/// Parses a `WAVEFORMATEX` structure (shared by AVI `auds` `strf` and ASF Audio
/// Stream Properties).
fn parse_waveformatex(fmt: &[u8]) -> Option<AudioTrack> {
	if fmt.len() < 8 {
		return None;
	}
	let raw_tag = read_le_u16(fmt, 0)?;
	let channels = u32::from(read_le_u16(fmt, 2)?);
	let sample_rate = f64::from(read_le_u32(fmt, 4)?);
	let tag = if raw_tag == 0xfffe && fmt.len() >= 26 {
		// WAVE_FORMAT_EXTENSIBLE: first 2 bytes of SubFormat GUID carry the tag.
		read_le_u16(fmt, 24).unwrap_or(raw_tag)
	} else {
		raw_tag
	};
	let codec = wave_format_tag_name(tag);
	Some(AudioTrack {
		codec:       Some(codec),
		sample_rate: (sample_rate > 0.0).then_some(sample_rate),
		channels:    (channels > 0).then_some(channels),
	})
}

/// Maps a Microsoft `WAVEFORMATEX` `wFormatTag` to a readable audio codec name.
fn wave_format_tag_name(tag: u16) -> String {
	match tag {
		0x0001 | 0x0003 => String::from("PCM"),
		0x0006 => String::from("A-law PCM"),
		0x0007 => String::from("µ-law PCM"),
		0x0050 => String::from("MP2"),
		0x0055 => String::from("MP3"),
		0x00ff | 0x1600 | 0x1601 | 0x1602 | 0x1610 | 0x706d => String::from("AAC"),
		0x0160 => String::from("WMA v1"),
		0x0161 => String::from("WMA v2"),
		0x0162 => String::from("WMA Pro"),
		0x0163 => String::from("WMA Lossless"),
		0x2000 => String::from("AC-3"),
		0x2001 => String::from("DTS"),
		0x674f | 0x6750 | 0x6751 | 0x676f | 0x6770 | 0x6771 => String::from("Vorbis"),
		0x704f => String::from("Opus"),
		0xf1ac => String::from("FLAC"),
		other => format!("0x{other:04X}"),
	}
}

/// Maps an AVI / WMV `BITMAPINFOHEADER` `FourCC` (case-insensitive) to a
/// readable video codec name.
fn fourcc_video_codec(fourcc: [u8; 4]) -> Option<String> {
	let lower = fourcc.map(|b| b.to_ascii_lowercase());
	let label = match &lower {
		b"h264" | b"x264" | b"avc1" | b"vssh" => "H.264",
		b"hevc" | b"h265" | b"x265" | b"hvc1" | b"hev1" => "HEVC",
		b"av01" => "AV1",
		b"vp80" => "VP8",
		b"vp90" => "VP9",
		b"xvid" => "Xvid (MPEG-4)",
		b"divx" | b"dx50" | b"div3" | b"div4" | b"div5" => "DivX (MPEG-4)",
		b"mp4v" | b"fmp4" | b"mp42" | b"mp43" => "MPEG-4",
		b"mjpg" | b"jpeg" | b"dmb1" => "Motion JPEG",
		b"wmv1" => "WMV7 (WMV1)",
		b"wmv2" => "WMV8 (WMV2)",
		b"wmv3" => "WMV9 (WMV3)",
		b"wvc1" | b"wmva" => "VC-1 (WVC1)",
		b"dvsd" | b"dvhd" | b"dvsl" => "DV",
		b"hfyu" => "HuffYUV",
		b"lags" => "Lagarith",
		b"ffv1" => "FFV1",
		b"theo" => "Theora",
		b"mpg1" => "MPEG-1",
		b"mpg2" | b"mpeg" => "MPEG-2",
		_ => return printable_fourcc(fourcc),
	};
	Some(String::from(label))
}

// ---------------------------------------------------------------------------
// 4. WMV / ASF (GUID Objects)
// ---------------------------------------------------------------------------

/// Parses a Windows Media Video / Advanced Systems Format (`WMV`/`ASF`) header.
fn parse_asf(path: &Path, bytes: &[u8]) -> Option<VideoFacts> {
	if bytes.len() < 30 || bytes[0..16] != ASF_HEADER_GUID {
		return None;
	}
	let header_size = read_le_u64(bytes, 16)?;
	if header_size < 30 {
		return None;
	}
	let num_objects = read_le_u32(bytes, 24)? as usize;
	let header_end = usize::try_from(header_size)
		.unwrap_or(bytes.len())
		.min(bytes.len());

	let mut facts = VideoFacts::default();
	let mut ext_fps: Vec<(u16, f64)> = Vec::new();

	let children = &bytes[30..header_end];
	parse_asf_objects(children, num_objects.min(MAX_ITEMS), &mut facts, &mut ext_fps, 0);

	// Attach frame rates collected from Extended Stream Properties Objects.
	for (stream_num, fps) in ext_fps {
		if let Some(track) = facts
			.video
			.iter_mut()
			.find(|v| v.stream_number == Some(stream_num))
		{
			if track.fps.is_none() {
				track.fps = Some(fps);
			}
		} else if facts.video.len() == 1 && facts.video[0].fps.is_none() {
			facts.video[0].fps = Some(fps);
		}
	}

	let ext = ext_lower(path);
	// Leave audio-only `.wma` files for the audio provider.
	if facts.video.is_empty() && ext.as_deref() == Some("wma") {
		return None;
	}
	if facts.duration.is_none() && facts.video.is_empty() && facts.audio.is_empty() {
		return None;
	}

	facts.kind = if ext.as_deref() == Some("asf") {
		if facts.video.is_empty() {
			String::from("ASF Media")
		} else {
			String::from("ASF Video")
		}
	} else {
		String::from("Windows Media Video")
	};

	Some(facts)
}

/// Walks a contiguous sequence of ASF GUID objects.
fn parse_asf_objects(
	data: &[u8],
	max_count: usize,
	facts: &mut VideoFacts,
	ext_fps: &mut Vec<(u16, f64)>,
	depth: usize,
) {
	if depth >= MAX_DEPTH {
		return;
	}
	let mut pos = 0usize;
	for _ in 0..max_count.min(MAX_ITEMS) {
		if pos.checked_add(24).is_none_or(|e| e > data.len()) {
			break;
		}
		let guid = &data[pos..pos + 16];
		let Some(obj_size) = read_le_u64(data, pos + 16) else {
			break;
		};
		if obj_size < 24 {
			break;
		}
		let payload_start = pos + 24;
		let obj_end = usize::try_from(obj_size)
			.ok()
			.and_then(|s| pos.checked_add(s))
			.unwrap_or(data.len())
			.min(data.len());
		if obj_end < payload_start {
			break;
		}
		let payload = &data[payload_start..obj_end];

		if guid == ASF_FILE_PROPS_GUID {
			parse_asf_file_props(payload, facts);
		} else if guid == ASF_STREAM_PROPS_GUID {
			parse_asf_stream_props(payload, facts);
		} else if guid == ASF_HEADER_EXT_GUID {
			parse_asf_header_ext(payload, facts, ext_fps, depth + 1);
		} else if guid == ASF_EXT_STREAM_PROPS_GUID {
			parse_asf_ext_stream_props(payload, ext_fps);
		}

		if obj_end <= pos {
			break;
		}
		pos = obj_end;
	}
}

/// Parses an ASF File Properties Object for net play duration (`Play Duration`
/// in 100 ns units minus `Preroll` in milliseconds).
fn parse_asf_file_props(payload: &[u8], facts: &mut VideoFacts) {
	if payload.len() < 64 {
		return;
	}
	let Some(play_100ns) = read_le_u64(payload, 40) else {
		return;
	};
	let Some(preroll_ms) = read_le_u64(payload, 56) else {
		return;
	};
	let net_100ns = play_100ns.saturating_sub(preroll_ms.saturating_mul(10_000));
	if net_100ns > 0 {
		facts.duration = Some(net_100ns as f64 / 10_000_000.0);
	}
}

/// Parses an ASF Stream Properties Object (`ASF_Video_Media` or
/// `ASF_Audio_Media`).
fn parse_asf_stream_props(payload: &[u8], facts: &mut VideoFacts) {
	if payload.len() < 54 {
		return;
	}
	let stream_type = &payload[0..16];
	let Some(type_specific_len) = read_le_u32(payload, 40) else {
		return;
	};
	let flags = read_le_u16(payload, 48).unwrap_or(0);
	let stream_number = flags & 0x007f;
	let ts_end = 54usize
		.checked_add(type_specific_len as usize)
		.unwrap_or(payload.len())
		.min(payload.len());
	let type_specific = &payload[54..ts_end];

	if stream_type == ASF_VIDEO_MEDIA_GUID {
		if type_specific.len() < 8 {
			return;
		}
		let mut width = read_le_u32(type_specific, 0).unwrap_or(0);
		let mut height = read_le_u32(type_specific, 4).unwrap_or(0);
		// After 11-byte ASF video media header sits a `BITMAPINFOHEADER`.
		let codec = if type_specific.len() >= 11 + 20 {
			let bih = &type_specific[11..];
			if width == 0 || height == 0 {
				width = read_le_i32(bih, 4).unwrap_or(0).unsigned_abs();
				height = read_le_i32(bih, 8).unwrap_or(0).unsigned_abs();
			}
			read_fourcc(bih, 16).and_then(fourcc_video_codec)
		} else {
			None
		};
		facts.video.push(VideoTrack {
			codec,
			width,
			height,
			fps: None,
			stream_number: (stream_number > 0).then_some(stream_number),
		});
	} else if stream_type == ASF_AUDIO_MEDIA_GUID
		&& let Some(track) = parse_waveformatex(type_specific)
	{
		facts.audio.push(track);
	}
}

/// Parses an ASF Header Extension Object to inspect its nested child objects.
fn parse_asf_header_ext(
	payload: &[u8],
	facts: &mut VideoFacts,
	ext_fps: &mut Vec<(u16, f64)>,
	depth: usize,
) {
	if payload.len() < 22 {
		return;
	}
	let Some(ext_size) = read_le_u32(payload, 18) else {
		return;
	};
	let ext_end = 22usize
		.checked_add(ext_size as usize)
		.unwrap_or(payload.len())
		.min(payload.len());
	parse_asf_objects(&payload[22..ext_end], MAX_ITEMS, facts, ext_fps, depth);
}

/// Parses an ASF Extended Stream Properties Object for `Average Time Per Frame`
/// (in 100 ns units).
fn parse_asf_ext_stream_props(payload: &[u8], ext_fps: &mut Vec<(u16, f64)>) {
	if payload.len() < 60 {
		return;
	}
	let Some(stream_num) = read_le_u16(payload, 48) else {
		return;
	};
	let Some(avg_time_100ns) = read_le_u64(payload, 52) else {
		return;
	};
	if avg_time_100ns > 0 {
		let fps = 10_000_000.0 / avg_time_100ns as f64;
		if fps.is_finite() && (MIN_FPS..=MAX_FPS).contains(&fps) {
			ext_fps.push((stream_num, fps));
		}
	}
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use super::*;

	/// Helper: builds an ISO-BMFF 32-bit box.
	fn mp4_box(tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
		let size = (8 + payload.len()) as u32;
		let mut out = Vec::with_capacity(size as usize);
		out.extend_from_slice(&size.to_be_bytes());
		out.extend_from_slice(&tag);
		out.extend_from_slice(payload);
		out
	}

	/// Helper: builds an `ftyp` box.
	fn mp4_ftyp(major: [u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
		let mut p = Vec::new();
		p.extend_from_slice(&major);
		p.extend_from_slice(&0u32.to_be_bytes());
		for c in compat {
			p.extend_from_slice(*c);
		}
		mp4_box(*b"ftyp", &p)
	}

	/// Helper: builds a version-0 `mvhd` box.
	fn mp4_mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
		let mut p = vec![0u8; 20];
		p[12..16].copy_from_slice(&timescale.to_be_bytes());
		p[16..20].copy_from_slice(&duration.to_be_bytes());
		mp4_box(*b"mvhd", &p)
	}

	/// Helper: builds a version-1 `mvhd` box.
	fn mp4_mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
		let mut p = vec![0u8; 32];
		p[0] = 1;
		p[20..24].copy_from_slice(&timescale.to_be_bytes());
		p[24..32].copy_from_slice(&duration.to_be_bytes());
		mp4_box(*b"mvhd", &p)
	}

	/// Helper: builds an `mdhd` v0 box.
	fn mp4_mdhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
		let mut p = vec![0u8; 20];
		p[12..16].copy_from_slice(&timescale.to_be_bytes());
		p[16..20].copy_from_slice(&duration.to_be_bytes());
		mp4_box(*b"mdhd", &p)
	}

	/// Helper: builds an `hdlr` box.
	fn mp4_hdlr(handler: [u8; 4]) -> Vec<u8> {
		let mut p = vec![0u8; 24];
		p[8..12].copy_from_slice(&handler);
		mp4_box(*b"hdlr", &p)
	}

	/// Helper: builds a visual `stsd` box.
	fn mp4_stsd_video(codec: [u8; 4], width: u16, height: u16) -> Vec<u8> {
		let mut entry = vec![0u8; 78];
		let len = entry.len() as u32;
		entry[0..4].copy_from_slice(&len.to_be_bytes());
		entry[4..8].copy_from_slice(&codec);
		entry[32..34].copy_from_slice(&width.to_be_bytes());
		entry[34..36].copy_from_slice(&height.to_be_bytes());
		let mut p = vec![0u8; 8];
		p[4..8].copy_from_slice(&1u32.to_be_bytes());
		p.extend_from_slice(&entry);
		mp4_box(*b"stsd", &p)
	}

	/// Helper: builds an audio `stsd` v0 box.
	fn mp4_stsd_audio(codec: [u8; 4], channels: u16, sample_rate_hz: u16) -> Vec<u8> {
		let mut entry = vec![0u8; 36];
		let len = entry.len() as u32;
		entry[0..4].copy_from_slice(&len.to_be_bytes());
		entry[4..8].copy_from_slice(&codec);
		entry[24..26].copy_from_slice(&channels.to_be_bytes());
		entry[32..36].copy_from_slice(&(u32::from(sample_rate_hz) << 16).to_be_bytes());
		let mut p = vec![0u8; 8];
		p[4..8].copy_from_slice(&1u32.to_be_bytes());
		p.extend_from_slice(&entry);
		mp4_box(*b"stsd", &p)
	}

	/// Helper: builds a subtitle `stsd` box.
	fn mp4_stsd_subtitle(codec: [u8; 4]) -> Vec<u8> {
		let mut entry = vec![0u8; 20];
		let len = entry.len() as u32;
		entry[0..4].copy_from_slice(&len.to_be_bytes());
		entry[4..8].copy_from_slice(&codec);
		let mut p = vec![0u8; 8];
		p[4..8].copy_from_slice(&1u32.to_be_bytes());
		p.extend_from_slice(&entry);
		mp4_box(*b"stsd", &p)
	}

	/// Helper: builds an `stts` box.
	fn mp4_stts(entries: &[(u32, u32)]) -> Vec<u8> {
		let mut p = vec![0u8; 8];
		p[4..8].copy_from_slice(&(entries.len() as u32).to_be_bytes());
		for &(count, delta) in entries {
			p.extend_from_slice(&count.to_be_bytes());
			p.extend_from_slice(&delta.to_be_bytes());
		}
		mp4_box(*b"stts", &p)
	}

	/// Helper: wraps `stbl` -> `minf` -> `mdia` -> `trak`.
	fn mp4_trak(mdhd: Vec<u8>, hdlr: Vec<u8>, stbl_children: &[Vec<u8>]) -> Vec<u8> {
		let mut stbl_p = Vec::new();
		for c in stbl_children {
			stbl_p.extend_from_slice(c);
		}
		let minf = mp4_box(*b"minf", &mp4_box(*b"stbl", &stbl_p));
		let mut mdia_p = Vec::new();
		mdia_p.extend_from_slice(&mdhd);
		mdia_p.extend_from_slice(&hdlr);
		mdia_p.extend_from_slice(&minf);
		mp4_box(*b"trak", &mp4_box(*b"mdia", &mdia_p))
	}

	/// Helper: encodes an EBML element with exact length.
	fn ebml_el(id: &[u8], payload: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		out.extend_from_slice(id);
		let len = payload.len() as u64;
		if len < 0x7f {
			out.push(0x80 | len as u8);
		} else if len < 0x3fff {
			out.push(0x40 | ((len >> 8) as u8));
			out.push((len & 0xff) as u8);
		} else {
			out.push(0x20 | ((len >> 16) as u8));
			out.push(((len >> 8) & 0xff) as u8);
			out.push((len & 0xff) as u8);
		}
		out.extend_from_slice(payload);
		out
	}

	/// Helper: builds a RIFF chunk with even padding.
	fn riff_chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
		let mut out = Vec::with_capacity(8 + payload.len() + 1);
		out.extend_from_slice(&id);
		out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
		out.extend_from_slice(payload);
		if !payload.len().is_multiple_of(2) {
			out.push(0);
		}
		out
	}

	/// Helper: builds a RIFF `LIST` chunk.
	fn riff_list(list_type: [u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
		let mut p = Vec::new();
		p.extend_from_slice(&list_type);
		for c in children {
			p.extend_from_slice(c);
		}
		riff_chunk(*b"LIST", &p)
	}

	/// Helper: builds an ASF object (16-byte GUID + u64 LE size + payload).
	fn asf_obj(guid: &[u8; 16], payload: &[u8]) -> Vec<u8> {
		let size = (24 + payload.len()) as u64;
		let mut out = Vec::with_capacity(size as usize);
		out.extend_from_slice(guid);
		out.extend_from_slice(&size.to_le_bytes());
		out.extend_from_slice(payload);
		out
	}

	/// Helper: extracts `(label, value)` pairs for crisp assertions.
	fn row_pairs(sheet: &FactSheet) -> Vec<(&str, &str)> {
		sheet
			.rows
			.iter()
			.map(|r| (r.label.as_str(), r.value.as_str()))
			.collect()
	}

	#[test]
	fn parses_synthetic_mp4_video_audio_and_subtitles() {
		let v_trak = mp4_trak(mp4_mdhd_v0(30_000, 3_603_600), mp4_hdlr(*b"vide"), &[
			mp4_stsd_video(*b"avc1", 1920, 1080),
			mp4_stts(&[(3600, 1001)]),
		]);
		let a_trak = mp4_trak(mp4_mdhd_v0(48_000, 5_765_760), mp4_hdlr(*b"soun"), &[mp4_stsd_audio(
			*b"mp4a", 2, 48_000,
		)]);
		let s_trak =
			mp4_trak(mp4_mdhd_v0(1000, 120_120), mp4_hdlr(*b"subt"), &[mp4_stsd_subtitle(*b"tx3g")]);
		let mut moov_p = mp4_mvhd_v0(1000, 125_000);
		moov_p.extend_from_slice(&v_trak);
		moov_p.extend_from_slice(&a_trak);
		moov_p.extend_from_slice(&s_trak);

		let mut data = mp4_ftyp(*b"mp42", &[b"isom", b"avc1"]);
		data.extend_from_slice(&mp4_box(*b"moov", &moov_p));

		let sheet = extract(Path::new("clip.mp4"), &data).expect("valid MP4");
		assert_eq!(sheet.kind.as_deref(), Some("MP4 Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "2:05"),
			("Resolution", "1920 × 1080"),
			("Frame rate", "29.97 fps"),
			("Video", "H.264 (avc1)"),
			("Audio", "AAC (mp4a), 48 kHz, Stereo"),
			("Subtitles", "Timed Text (tx3g)"),
		]);
	}

	#[test]
	fn limits_wave_nesting_without_skipping_sibling_audio_metadata() {
		let mp3 = mp4_box(*b"esds", &[0, 0, 0, 0, 0x04, 1, 0x69]);
		let mut nested = mp3;
		for _ in 1..MAX_DEPTH {
			nested = mp4_box(*b"wave", &nested);
		}
		assert_eq!(find_esds_oti(&nested, 0), Some(0x69));

		let mut children = mp4_box(*b"wave", &nested);
		assert_eq!(find_esds_oti(&children, 0), None);

		let aac = mp4_box(*b"esds", &[0, 0, 0, 0, 0x04, 1, 0x40]);
		children.extend_from_slice(&aac);
		assert_eq!(find_esds_oti(&children, 0), Some(0x40));
	}

	#[test]
	fn parses_quicktime_mov_with_tail_moov_past_oversized_mdat() {
		// Simulate a head+tail sample of a multi-GB `.mov` where `mdat` claims
		// 500 MB (far past `data.len()`) and `moov` sits in the appended tail.
		let v_trak = mp4_trak(mp4_mdhd_v0(24_000, 87_960_000), mp4_hdlr(*b"vide"), &[
			mp4_stsd_video(*b"apch", 3840, 2160),
			mp4_stts(&[(87_960, 1000)]),
		]);
		let a_trak =
			mp4_trak(mp4_mdhd_v0(48_000, 175_920_000), mp4_hdlr(*b"soun"), &[mp4_stsd_audio(
				*b"lpcm", 6, 48_000,
			)]);
		let mut moov_p = mp4_mvhd_v1(1000, 3_665_000);
		moov_p.extend_from_slice(&v_trak);
		moov_p.extend_from_slice(&a_trak);

		let mut data = mp4_ftyp(*b"qt  ", &[b"qt  "]);
		// Oversized `mdat` header claiming 500 MB, with only 32 bytes present.
		data.extend_from_slice(&500_000_000u32.to_be_bytes());
		data.extend_from_slice(b"mdat");
		data.extend_from_slice(&[0xaa; 32]);
		// Appended tail containing `moov`.
		data.extend_from_slice(&mp4_box(*b"moov", &moov_p));

		let sheet = extract(Path::new("master.mov"), &data).expect("tail moov MOV");
		assert_eq!(sheet.kind.as_deref(), Some("QuickTime Movie"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "1:01:05"),
			("Resolution", "3840 × 2160"),
			("Frame rate", "24 fps"),
			("Video", "ProRes 422 HQ (apch)"),
			("Audio", "PCM, 48 kHz, 5.1"),
		]);
	}

	#[test]
	fn parses_m4v_hevc_and_rejects_audio_only_m4a() {
		let v_trak = mp4_trak(mp4_mdhd_v0(60_000, 3_600_000), mp4_hdlr(*b"vide"), &[
			mp4_stsd_video(*b"hvc1", 1280, 720),
			mp4_stts(&[(3600, 1000)]),
		]);
		let mut moov_p = mp4_mvhd_v0(1000, 60_000);
		moov_p.extend_from_slice(&v_trak);
		let mut m4v = mp4_ftyp(*b"M4V ", &[b"isom"]);
		m4v.extend_from_slice(&mp4_box(*b"moov", &moov_p));

		let sheet = extract(Path::new("movie.m4v"), &m4v).expect("M4V");
		assert_eq!(sheet.kind.as_deref(), Some("M4V Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "1:00"),
			("Resolution", "1280 × 720"),
			("Frame rate", "60 fps"),
			("Video", "HEVC (hvc1)"),
		]);

		// Audio-only M4A must return `None` so the audio provider handles it.
		let a_trak = mp4_trak(mp4_mdhd_v0(44_100, 4_410_000), mp4_hdlr(*b"soun"), &[mp4_stsd_audio(
			*b"mp4a", 2, 44_100,
		)]);
		let mut m4a_moov = mp4_mvhd_v0(1000, 100_000);
		m4a_moov.extend_from_slice(&a_trak);
		let mut m4a = mp4_ftyp(*b"M4A ", &[b"mp42"]);
		m4a.extend_from_slice(&mp4_box(*b"moov", &m4a_moov));
		assert_eq!(extract(Path::new("song.m4a"), &m4a), None);

		// Even with `.mp4` and `mp42`, an audio-only ISO-BMFF returns `None`.
		let mut mp4_audio = mp4_ftyp(*b"mp42", &[b"isom"]);
		mp4_audio.extend_from_slice(&mp4_box(*b"moov", &m4a_moov));
		assert_eq!(extract(Path::new("podcast.mp4"), &mp4_audio), None);

		// HEIF / AVIF still images return `None`.
		let heic = mp4_ftyp(*b"heic", &[b"mif1"]);
		assert_eq!(extract(Path::new("photo.heic"), &heic), None);
	}

	#[test]
	fn parses_synthetic_matroska_and_webm() {
		// Matroska with unknown-size Segment, HEVC 4K @ 23.98 fps, FLAC 96 kHz
		// 5.1, ASS.
		let header = ebml_el(&[0x1a, 0x45, 0xdf, 0xa3], &ebml_el(&[0x42, 0x82], b"matroska"));
		let mut info_p = ebml_el(&[0x2a, 0xd7, 0xb1], &1_000_000u32.to_be_bytes());
		info_p.extend_from_slice(&ebml_el(&[0x44, 0x89], &542_000.0f64.to_be_bytes()));
		let info = ebml_el(&[0x15, 0x49, 0xa9, 0x66], &info_p);

		let mut vid_dim = ebml_el(&[0xb0], &3840u16.to_be_bytes());
		vid_dim.extend_from_slice(&ebml_el(&[0xba], &2160u16.to_be_bytes()));
		let mut v_entry = ebml_el(&[0x83], &[1]);
		v_entry.extend_from_slice(&ebml_el(&[0x86], b"V_MPEGH/ISO/HEVC"));
		v_entry.extend_from_slice(&ebml_el(&[0x23, 0xe3, 0x83], &41_708_333u32.to_be_bytes()));
		v_entry.extend_from_slice(&ebml_el(&[0xe0], &vid_dim));

		let mut aud_spec = ebml_el(&[0xb5], &96_000.0f32.to_be_bytes());
		aud_spec.extend_from_slice(&ebml_el(&[0x9f], &[6]));
		let mut a_entry = ebml_el(&[0x83], &[2]);
		a_entry.extend_from_slice(&ebml_el(&[0x86], b"A_FLAC"));
		a_entry.extend_from_slice(&ebml_el(&[0xe1], &aud_spec));

		let mut s_entry = ebml_el(&[0x83], &[17]);
		s_entry.extend_from_slice(&ebml_el(&[0x86], b"S_TEXT/ASS"));

		let mut tracks_p = ebml_el(&[0xae], &v_entry);
		tracks_p.extend_from_slice(&ebml_el(&[0xae], &a_entry));
		tracks_p.extend_from_slice(&ebml_el(&[0xae], &s_entry));
		let tracks = ebml_el(&[0x16, 0x54, 0xae, 0x6b], &tracks_p);

		let mut mkv = header;
		// Segment with unknown size (0xff).
		mkv.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xff]);
		mkv.extend_from_slice(&info);
		mkv.extend_from_slice(&tracks);

		let sheet = extract(Path::new("film.mkv"), &mkv).expect("MKV");
		assert_eq!(sheet.kind.as_deref(), Some("Matroska Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "9:02"),
			("Resolution", "3840 × 2160"),
			("Frame rate", "23.98 fps"),
			("Video", "HEVC"),
			("Audio", "FLAC, 96 kHz, 5.1"),
			("Subtitles", "ASS"),
		]);

		// WebM with VP9 1080p @ 30 fps and Opus 48 kHz Stereo.
		let webm_hdr = ebml_el(&[0x1a, 0x45, 0xdf, 0xa3], &ebml_el(&[0x42, 0x82], b"webm"));
		let webm_info =
			ebml_el(&[0x15, 0x49, 0xa9, 0x66], &ebml_el(&[0x44, 0x89], &45_000.0f32.to_be_bytes()));
		let mut wv_dim = ebml_el(&[0xb0], &1920u16.to_be_bytes());
		wv_dim.extend_from_slice(&ebml_el(&[0xba], &1080u16.to_be_bytes()));
		let mut wv = ebml_el(&[0x83], &[1]);
		wv.extend_from_slice(&ebml_el(&[0x86], b"V_VP9"));
		wv.extend_from_slice(&ebml_el(&[0x23, 0xe3, 0x83], &33_333_333u32.to_be_bytes()));
		wv.extend_from_slice(&ebml_el(&[0xe0], &wv_dim));

		let mut wa_spec = ebml_el(&[0xb5], &48_000.0f32.to_be_bytes());
		wa_spec.extend_from_slice(&ebml_el(&[0x9f], &[2]));
		let mut wa = ebml_el(&[0x83], &[2]);
		wa.extend_from_slice(&ebml_el(&[0x86], b"A_OPUS"));
		wa.extend_from_slice(&ebml_el(&[0xe1], &wa_spec));

		let mut wt_p = ebml_el(&[0xae], &wv);
		wt_p.extend_from_slice(&ebml_el(&[0xae], &wa));
		let mut seg_p = webm_info;
		seg_p.extend_from_slice(&ebml_el(&[0x16, 0x54, 0xae, 0x6b], &wt_p));
		let mut webm = webm_hdr;
		webm.extend_from_slice(&ebml_el(&[0x18, 0x53, 0x80, 0x67], &seg_p));

		let sheet = extract(Path::new("demo.webm"), &webm).expect("WebM");
		assert_eq!(sheet.kind.as_deref(), Some("WebM Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "0:45"),
			("Resolution", "1920 × 1080"),
			("Frame rate", "30 fps"),
			("Video", "VP9"),
			("Audio", "Opus, 48 kHz, Stereo"),
		]);
	}

	#[test]
	fn parses_synthetic_avi_riff() {
		let mut avih = vec![0u8; 56];
		avih[0..4].copy_from_slice(&40_000u32.to_le_bytes()); // 25 fps
		avih[16..20].copy_from_slice(&1500u32.to_le_bytes()); // 60 s
		avih[24..28].copy_from_slice(&2u32.to_le_bytes());
		avih[32..36].copy_from_slice(&1280u32.to_le_bytes());
		avih[36..40].copy_from_slice(&720u32.to_le_bytes());

		let mut v_strh = vec![0u8; 56];
		v_strh[0..4].copy_from_slice(b"vids");
		v_strh[4..8].copy_from_slice(b"H264");
		v_strh[20..24].copy_from_slice(&1u32.to_le_bytes()); // scale
		v_strh[24..28].copy_from_slice(&25u32.to_le_bytes()); // rate
		v_strh[32..36].copy_from_slice(&1500u32.to_le_bytes()); // length

		let mut bih = vec![0u8; 40];
		bih[0..4].copy_from_slice(&40u32.to_le_bytes());
		bih[4..8].copy_from_slice(&1280i32.to_le_bytes());
		bih[8..12].copy_from_slice(&(-720i32).to_le_bytes()); // top-down DIB
		bih[16..20].copy_from_slice(b"H264");

		let mut a_strh = vec![0u8; 56];
		a_strh[0..4].copy_from_slice(b"auds");
		let mut wf = vec![0u8; 18];
		wf[0..2].copy_from_slice(&0x0055u16.to_le_bytes()); // MP3
		wf[2..4].copy_from_slice(&2u16.to_le_bytes());
		wf[4..8].copy_from_slice(&44_100u32.to_le_bytes());

		let v_strl =
			riff_list(*b"strl", &[riff_chunk(*b"strh", &v_strh), riff_chunk(*b"strf", &bih)]);
		let a_strl = riff_list(*b"strl", &[riff_chunk(*b"strh", &a_strh), riff_chunk(*b"strf", &wf)]);
		let hdrl = riff_list(*b"hdrl", &[riff_chunk(*b"avih", &avih), v_strl, a_strl]);

		let mut avi = Vec::new();
		avi.extend_from_slice(b"RIFF");
		avi.extend_from_slice(&((4 + hdrl.len()) as u32).to_le_bytes());
		avi.extend_from_slice(b"AVI ");
		avi.extend_from_slice(&hdrl);

		let sheet = extract(Path::new("capture.avi"), &avi).expect("AVI");
		assert_eq!(sheet.kind.as_deref(), Some("AVI Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "1:00"),
			("Resolution", "1280 × 720"),
			("Frame rate", "25 fps"),
			("Video", "H.264"),
			("Audio", "MP3, 44.1 kHz, Stereo"),
		]);
	}

	#[test]
	fn parses_synthetic_wmv_and_asf_guid_objects() {
		// File Properties: play = 93s (930_000_000 * 100ns), preroll = 3000ms ->
		// 90s (1:30).
		let mut fp = vec![0u8; 80];
		fp[40..48].copy_from_slice(&930_000_000u64.to_le_bytes());
		fp[56..64].copy_from_slice(&3_000u64.to_le_bytes());
		let fp_obj = asf_obj(&ASF_FILE_PROPS_GUID, &fp);

		// Video Stream Properties: stream 1, 1920x1080, WMV3.
		let mut v_ts = vec![0u8; 11 + 40];
		v_ts[0..4].copy_from_slice(&1920u32.to_le_bytes());
		v_ts[4..8].copy_from_slice(&1080u32.to_le_bytes());
		v_ts[9..11].copy_from_slice(&40u16.to_le_bytes());
		v_ts[11 + 4..11 + 8].copy_from_slice(&1920i32.to_le_bytes());
		v_ts[11 + 8..11 + 12].copy_from_slice(&1080i32.to_le_bytes());
		v_ts[11 + 16..11 + 20].copy_from_slice(b"WMV3");

		let mut v_sp = vec![0u8; 54];
		v_sp[0..16].copy_from_slice(&ASF_VIDEO_MEDIA_GUID);
		v_sp[40..44].copy_from_slice(&(v_ts.len() as u32).to_le_bytes());
		v_sp[48..50].copy_from_slice(&1u16.to_le_bytes()); // stream #1
		v_sp.extend_from_slice(&v_ts);
		let v_obj = asf_obj(&ASF_STREAM_PROPS_GUID, &v_sp);

		// Audio Stream Properties: stream 2, WMA v2 (0x0161), 44.1 kHz, Stereo.
		let mut a_wf = vec![0u8; 18];
		a_wf[0..2].copy_from_slice(&0x0161u16.to_le_bytes());
		a_wf[2..4].copy_from_slice(&2u16.to_le_bytes());
		a_wf[4..8].copy_from_slice(&44_100u32.to_le_bytes());
		let mut a_sp = vec![0u8; 54];
		a_sp[0..16].copy_from_slice(&ASF_AUDIO_MEDIA_GUID);
		a_sp[40..44].copy_from_slice(&(a_wf.len() as u32).to_le_bytes());
		a_sp[48..50].copy_from_slice(&2u16.to_le_bytes()); // stream #2
		a_sp.extend_from_slice(&a_wf);
		let a_obj = asf_obj(&ASF_STREAM_PROPS_GUID, &a_sp);

		// Header Extension -> Extended Stream Properties: stream #1, 333667 *
		// 100ns = 29.97 fps.
		let mut esp = vec![0u8; 64];
		esp[48..50].copy_from_slice(&1u16.to_le_bytes());
		esp[52..60].copy_from_slice(&333_667u64.to_le_bytes());
		let esp_obj = asf_obj(&ASF_EXT_STREAM_PROPS_GUID, &esp);

		let mut ext_p = vec![0u8; 22];
		ext_p[18..22].copy_from_slice(&(esp_obj.len() as u32).to_le_bytes());
		ext_p.extend_from_slice(&esp_obj);
		let ext_obj = asf_obj(&ASF_HEADER_EXT_GUID, &ext_p);

		let mut children = Vec::new();
		children.extend_from_slice(&fp_obj);
		children.extend_from_slice(&v_obj);
		children.extend_from_slice(&a_obj);
		children.extend_from_slice(&ext_obj);

		let total_hdr = (30 + children.len()) as u64;
		let mut wmv = Vec::with_capacity(total_hdr as usize);
		wmv.extend_from_slice(&ASF_HEADER_GUID);
		wmv.extend_from_slice(&total_hdr.to_le_bytes());
		wmv.extend_from_slice(&4u32.to_le_bytes());
		wmv.extend_from_slice(&[0x01, 0x02]);
		wmv.extend_from_slice(&children);

		let sheet = extract(Path::new("promo.wmv"), &wmv).expect("WMV");
		assert_eq!(sheet.kind.as_deref(), Some("Windows Media Video"));
		assert_eq!(row_pairs(&sheet), vec![
			("Duration", "1:30"),
			("Resolution", "1920 × 1080"),
			("Frame rate", "29.97 fps"),
			("Video", "WMV9 (WMV3)"),
			("Audio", "WMA v2, 44.1 kHz, Stereo"),
		]);

		let asf_sheet = extract(Path::new("stream.asf"), &wmv).expect("ASF");
		assert_eq!(asf_sheet.kind.as_deref(), Some("ASF Video"));

		// Audio-only WMA returns `None`.
		let mut wma_children = Vec::new();
		wma_children.extend_from_slice(&fp_obj);
		wma_children.extend_from_slice(&a_obj);
		let mut wma = Vec::new();
		wma.extend_from_slice(&ASF_HEADER_GUID);
		wma.extend_from_slice(&((30 + wma_children.len()) as u64).to_le_bytes());
		wma.extend_from_slice(&2u32.to_le_bytes());
		wma.extend_from_slice(&[0x01, 0x02]);
		wma.extend_from_slice(&wma_children);
		assert_eq!(extract(Path::new("track.wma"), &wma), None);
	}

	#[test]
	fn sniffs_avi_ebml_and_asf_magic() {
		assert_eq!(sniff_magic(Path::new("x.bin"), b"RIFF\x24\0\0\0AVI "), Some(Kind::Video));
		assert_eq!(sniff_magic(Path::new("x.bin"), b"RIFF\x24\0\0\0WAVE"), None);

		let webm = ebml_el(&[0x1a, 0x45, 0xdf, 0xa3], &ebml_el(&[0x42, 0x82], b"webm"));
		assert_eq!(sniff_magic(Path::new("x.bin"), &webm), Some(Kind::Video));

		let mkv = ebml_el(&[0x1a, 0x45, 0xdf, 0xa3], &ebml_el(&[0x42, 0x82], b"matroska"));
		assert_eq!(sniff_magic(Path::new("x.bin"), &mkv), Some(Kind::Video));

		assert_eq!(sniff_magic(Path::new("x.bin"), &ASF_HEADER_GUID), Some(Kind::Unsupported));
		assert_eq!(sniff_magic(Path::new("x.bin"), b"plain text"), None);
	}

	#[test]
	fn handles_truncated_corrupt_and_wrong_magic_without_panicking() {
		// Wrong magic & tiny inputs.
		for sample in [
			&[][..],
			b"hello",
			b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
			b"%PDF-1.7\n...",
			b"RIFF\x24\0\0\0WAVEfmt ",
			b"PK\x03\x04\x14\0\0\0\0\0\0\0",
		] {
			assert_eq!(extract(Path::new("clip.mp4"), sample), None);
		}

		// Truncated / corrupt headers for each container.
		let corrupt_samples: &[(&str, &[u8])] = &[
			("bad.mp4", b"\0\0\0\x04ftypmp42\0\0\0\0"),
			("bad.mp4", b"\0\0\0\x01ftyp\0\0\0\0\0\0\0\x08"),
			("bad.mp4", b"\0\0\0\x10ftypmp42\0\0\0\0\xff\xff\xff\xffmoov"),
			("bad.mkv", &[0x1a, 0x45, 0xdf, 0xa3, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 0]),
			("bad.mkv", &[0x1a, 0x45, 0xdf, 0xa3, 0xff, 0x42, 0x82, 0x84, b'w', b'e', b'b', b'm']),
			("bad.avi", b"RIFF\xff\xff\xff\xffAVI LIST\x02\0\0\0hdrl"),
			("bad.avi", b"RIFF\x10\0\0\0AVI \0\0\0\0\0\0\0\0"),
		];
		for &(name, bytes) in corrupt_samples {
			let _ = extract(Path::new(name), bytes);
		}

		// Corrupt ASF with huge object count and zero-size child object.
		let mut bad_asf = Vec::new();
		bad_asf.extend_from_slice(&ASF_HEADER_GUID);
		bad_asf.extend_from_slice(&100u64.to_le_bytes());
		bad_asf.extend_from_slice(&u32::MAX.to_le_bytes());
		bad_asf.extend_from_slice(&[0x01, 0x02]);
		bad_asf.extend_from_slice(&ASF_FILE_PROPS_GUID);
		bad_asf.extend_from_slice(&0u64.to_le_bytes()); // invalid size < 24
		assert_eq!(extract(Path::new("bad.wmv"), &bad_asf), None);
	}
}

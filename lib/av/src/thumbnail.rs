//! File previews for public media on the host. Native thumbnail providers
//! may cache their work. For a private attachment, never materialize a path
//! for this API: pass its bytes straight to [`stencil_image::preview`].

use std::{fs, io::Read as _, path::Path};

use stencil_filetype::{Class, FileType};
use stencil_image::{Format, Limits, PremulBitmap};

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(target_os = "windows")]
mod windows;

/// The longest edge of a generated thumbnail, in pixels.
pub const MAX_SIDE: u32 = 512;
const MAX_IMAGE_BYTES: u64 = 32 << 20;
const SOURCE_LIMITS: Limits = Limits { side: 16_384, pixels: 32 << 20 };

/// Whether a host thumbnail provider should be asked for this media kind.
/// Individual codecs and providers may decline to render a file.
pub const fn supports(kind: FileType) -> bool {
	matches!(kind.class(), Class::Image | Class::Video)
}

/// Generate a premultiplied thumbnail of a regular public file. This can
/// block on the filesystem, an OS provider or a decoder; run it on a worker.
pub fn file(path: &Path) -> Option<PremulBitmap> {
	let kind = FileType::from_path(path)?;
	if !supports(kind) || !fs::metadata(path).ok()?.is_file() {
		return None;
	}
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	use apple as native;
	#[cfg(target_os = "windows")]
	use windows as native;
	#[cfg(any(target_os = "macos", target_os = "ios", target_os = "windows"))]
	if let Some(bitmap) = native::generate(path, MAX_SIDE).filter(|b| {
		(1..=MAX_SIDE).contains(&b.width)
			&& (1..=MAX_SIDE).contains(&b.height)
			&& b.pixels.len() == b.width as usize * b.height as usize
	}) {
		return Some(bitmap);
	}
	match kind.class() {
		Class::Image => raster(path, kind),
		#[cfg(not(target_arch = "wasm32"))]
		Class::Video => movie(path, kind),
		_ => None,
	}
}

fn raster(path: &Path, kind: FileType) -> Option<PremulBitmap> {
	let hint = Format::from_file_type(kind)?;
	let file = fs::File::open(path).ok()?;
	let meta = file.metadata().ok()?;
	let size = meta.len();
	if !meta.is_file() || !(1..=MAX_IMAGE_BYTES).contains(&size) {
		return None;
	}
	let mut bytes = Vec::with_capacity(size as usize + 1);
	file.take(size + 1).read_to_end(&mut bytes).ok()?;
	if bytes.len() != size as usize {
		return None;
	}
	Format::sniff(&bytes)
		.or_else(|| hint.extension_only().then_some(hint))?
		.preview(&bytes, MAX_SIDE, SOURCE_LIMITS)
}

#[cfg(not(target_arch = "wasm32"))]
fn movie(path: &Path, kind: FileType) -> Option<PremulBitmap> {
	use std::{
		process::Command,
		time::{Duration, Instant},
	};

	// Never let a renamed playlist select a demuxer. No network protocols,
	// nested protocols or MOV external track references, even for trusted
	// filenames: the contents may have been supplied by someone else.
	let demuxer = match kind {
		FileType::Mp4 | FileType::Mov => "mov",
		FileType::Mkv | FileType::Webm => "matroska",
		FileType::Avi => "avi",
		FileType::Asf | FileType::Wmv => "asf",
		FileType::MpegVideo => "mpeg",
		_ => return None,
	};
	let mut command = Command::new(crate::ffmpeg::program("ffmpeg"));
	command.args([
		"-nostdin",
		"-v",
		"error",
		"-max_alloc",
		"134217728",
		"-threads",
		"1",
		"-filter_threads",
		"1",
		"-max_pixels",
		"33554432",
		"-probesize",
		"4194304",
		"-analyzeduration",
		"2000000",
		"-protocol_whitelist",
		"file",
		"-f",
		demuxer,
	]);
	if demuxer == "mov" {
		command.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
	}
	// The input is an absolute filesystem path, never a URL or option.
	command.arg("-i").arg(std::path::absolute(path).ok()?);
	// Honor display aspect (including anamorphic pixels) and ffmpeg's default
	// track autorotation. Clamp very thin images to at least one pixel.
	let height = format!("min(ih,{MAX_SIDE}/max(1,dar))");
	let scale = format!("scale=w='max(1,round(({height})*dar))':h='max(1,round({height}))'");
	command
		.args(["-map", "0:V:0", "-an", "-sn", "-dn", "-frames:v", "1", "-vf"])
		.arg(scale)
		.args(["-threads", "1", "-pix_fmt", "rgb24", "-c:v", "ppm", "-f", "image2pipe", "pipe:1"]);
	// PPM is uncompressed (one small header and exactly three bytes/pixel),
	// so no second compression step or unbounded stdout buffer is needed.
	let pixels = MAX_SIDE as usize * MAX_SIDE as usize;
	let deadline = Instant::now() + Duration::from_secs(8);
	let bytes = stencil_os::bounded::output(command, None, deadline, pixels * 3 + 128).ok()?;
	Limits { side: MAX_SIDE, pixels: pixels as u64 }.decode_premul(&bytes)
}

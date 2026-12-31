//! The worker's slideshow. Only the displayed slides keep their decoders.

use std::{
	collections::VecDeque,
	fs,
	io::Read as _,
	path::{Path, PathBuf},
};

use bytes::Bytes;
use stencil_av::{MediaSource, VideoFrame, VideoPlayer};
use stencil_editor::media::AnimationStream;
use stencil_filetype::{Class, FileType, HEAD_BYTES, sniff_binary};
use stencil_i18n::tr;
use stencil_image::{Format, Limits, PremulBitmap, read_info};
use stencil_thread::Wake;

const MAX_BYTES: u64 = 64 << 20;
const MAX_SIDE: u32 = 3840;
const SOURCE_LIMITS: Limits = Limits { side: 16_384, pixels: 64 << 20 };

pub(super) enum Media {
	Still(PremulBitmap),
	Animated { first: PremulBitmap, stream: Box<AnimationStream<Bytes>> },
	Video { player: VideoPlayer, seq: u64, first: VideoFrame },
}

/// The current path stays out of the draw until another slide succeeds.
/// This also excludes it across a round boundary, even after failed draws.
pub(super) struct Deck {
	files:     VecDeque<PathBuf>,
	current:   Option<PathBuf>,
	/// `None` in filename order. Otherwise the first n paths are the rest
	/// of a shuffled round; zero starts a fresh one.
	remaining: Option<usize>,
	folder:    bool,
}

impl Deck {
	/// List a folder once. Decoding is lazy, even for the first slide.
	pub(super) fn open(path: PathBuf, folder: bool) -> Result<Self, String> {
		let files = if folder {
			fs::read_dir(path)
				.map_err(|e| e.to_string())?
				.filter_map(|entry| {
					let entry = entry.ok()?;
					let path = entry.path();
					if extension(&path).is_none() && FileType::from_path(&path)?.class() != Class::Video
					{
						return None;
					}
					let kind = entry.file_type().ok()?;
					(kind.is_file() || (kind.is_symlink() && path.is_file())).then_some(path)
				})
				.collect()
		} else {
			VecDeque::from([path])
		};
		if files.is_empty() {
			return Err(tr!("prefs.background.empty").into_owned());
		}
		Ok(Self { files, current: None, remaining: Some(0), folder })
	}

	/// Whether there is another candidate besides the displayed slide.
	pub(super) const fn has_next(&self) -> bool {
		!self.files.is_empty()
	}

	/// `Ok(None)` leaves the current slide up when no alternative survived.
	pub(super) fn next(&mut self, shuffle: bool, wake: &Wake) -> Result<Option<Media>, String> {
		self.draw(shuffle, wake, crate::random)
	}

	fn draw(
		&mut self,
		shuffle: bool,
		wake: &Wake,
		mut random: impl FnMut() -> Option<u128>,
	) -> Result<Option<Media>, String> {
		if !shuffle && self.remaining.take().is_some() {
			let paths = self.files.make_contiguous();
			paths.sort_unstable();
			if let Some(current) = &self.current {
				let next = paths.partition_point(|p| p < current);
				self.files.rotate_left(next);
			}
		}
		while !self.files.is_empty() {
			let remaining = self.remaining.unwrap_or(0);
			let choices = if remaining == 0 {
				self.files.len()
			} else {
				remaining
			};
			let index = if shuffle && choices > 1 {
				(random().unwrap_or_default() % choices as u128) as usize
			} else {
				0
			};
			let path = self.files.swap_remove_front(index).expect("a candidate");
			if remaining != 0 {
				self.remaining = Some(remaining - 1);
			}
			let slide = match media(&path, wake) {
				Ok(slide) => slide,
				Err(_) if self.folder => continue,
				Err(error) => return Err(error),
			};
			if let Some(previous) = self.current.replace(path) {
				self.files.push_back(previous);
			}
			if shuffle && remaining == 0 {
				self.remaining = Some(self.files.len());
			}
			return Ok(Some(slide));
		}
		if self.current.is_none() {
			return Err(tr!("prefs.background.empty").into_owned());
		}
		Ok(None)
	}
}

fn extension(path: &Path) -> Option<Format> {
	Format::from_extension(path.extension()?.to_str()?)
}

fn unreadable() -> String {
	tr!("stage.surface_media.can_t_read_the_file").into_owned()
}

/// Read an image with the same format detection for previews and playback.
/// A movie only needs its header and is left to the video provider.
fn image_source(path: &Path) -> Result<Option<(Format, Vec<u8>)>, String> {
	// A file may have been replaced since the folder was listed.
	let mut file = crate::files::disk::open_read(path).map_err(|e| e.to_string())?;
	let meta = file.metadata().map_err(|e| e.to_string())?;
	if !meta.is_file() {
		return Err(tr!("files_carly.carly_attach.not_a_regular_file").into_owned());
	}
	let size = meta.len();
	let hint = extension(path);
	// Read only the header of a movie. For pictures, read into the same
	// allocation the decoder will own and leave room to detect a growing file.
	let head = size.min(HEAD_BYTES as u64) as usize;
	let mut bytes = Vec::with_capacity(if hint.is_some() && size <= MAX_BYTES {
		size as usize + 1
	} else {
		head
	});
	bytes.resize(head, 0);
	file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
	if video_container(&bytes) {
		return Ok(None);
	}
	if size > MAX_BYTES {
		return Err(tr!("blocks.notebook.image_too_large").into_owned());
	}
	let remaining = size + 1 - head as u64;
	bytes.reserve_exact(remaining as usize);
	file
		.take(remaining)
		.read_to_end(&mut bytes)
		.map_err(|e| e.to_string())?;
	if bytes.len() != size as usize {
		return Err(unreadable());
	}
	let format = Format::sniff(&bytes)
		.or_else(|| hint.filter(|f| f.extension_only()))
		.ok_or_else(unreadable)?;
	Ok(Some((format, bytes)))
}

pub(in crate::view) fn image_thumbnail(path: &Path) -> Option<PremulBitmap> {
	let (format, bytes) = image_source(path).ok()??;
	format.preview(&bytes, stencil_av::thumbnail::MAX_SIDE, SOURCE_LIMITS)
}

fn media(path: &Path, wake: &Wake) -> Result<Media, String> {
	let Some((format, bytes)) = image_source(path)? else {
		return video(path, wake);
	};
	if matches!(format, Format::Gif | Format::Png | Format::Webp)
		&& let Ok(info) = read_info(format, &bytes)
		&& info.frames > 1
	{
		if info.width == 0 || info.height == 0 {
			return Err(unreadable());
		}
		let (first, stream) =
			AnimationStream::open(Bytes::from(bytes), format, Limits::EMBEDDED, MAX_SIDE)?;
		return Ok(Media::Animated { first, stream: Box::new(stream) });
	}
	format
		.preview(&bytes, MAX_SIDE, SOURCE_LIMITS)
		.map(Media::Still)
		.ok_or_else(unreadable)
}

/// An extension or NUL byte alone must never send a playlist to ffmpeg.
fn video_container(head: &[u8]) -> bool {
	if !sniff_binary(head) {
		return false;
	}
	if let Some(kind) = FileType::sniff(head) {
		return kind.class() == Class::Video;
	}
	// MPEG program / sequence headers and older QuickTime movies without ftyp.
	matches!(head, [0, 0, 1, 0xba | 0xb3, ..])
		|| matches!(head.get(4..8), Some(b"moov" | b"mdat" | b"wide"))
}

fn video(path: &Path, wake: &Wake) -> Result<Media, String> {
	// A relative filename may look like a URL or a command-line option.
	let path = std::path::absolute(path).map_err(|e| e.to_string())?;
	let player = VideoPlayer::open(MediaSource::path(path), true, Some(wake.clone()))
		.map_err(|e| e.to_string())?;
	player.set_looping(true);
	let (seq, first) = player.latest_frame().ok_or_else(unreadable)?;
	if first.width() == 0
		|| first.height() == 0
		|| !SOURCE_LIMITS.allow(first.width(), first.height())
	{
		return Err(unreadable());
	}
	Ok(Media::Video { player, seq, first })
}

#[cfg(test)]
mod tests {
	use super::*;

	fn png(path: &Path, width: u32) {
		let mut bytes = Vec::new();
		let pixels = vec![stencil_color::Rgba8::new(9, 8, 7, 255); width as usize];
		stencil_image::encode_png(width, 1, &pixels, &mut bytes).unwrap();
		fs::write(path, bytes).unwrap();
	}

	fn folder(dir: &Path) -> Result<Deck, String> {
		Deck::open(dir.to_owned(), true)
	}

	fn width(result: Result<Option<Media>, String>) -> u32 {
		let Some(Media::Still(bitmap)) = result.unwrap() else {
			panic!("expected a still")
		};
		bitmap.width
	}

	#[test]
	fn filename_order_loops_over_only_readable_top_level_images() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		png(&root.join("c.PNG"), 3);
		png(&root.join("a.png"), 1);
		fs::write(root.join("b.jpg"), b"broken").unwrap();
		png(&root.join("d.txt"), 4);
		fs::create_dir(root.join("e.png")).unwrap();
		png(&root.join("e.png/child.png"), 5);
		let mut deck = folder(root).unwrap();
		for width in [1, 3, 1, 3] {
			assert_eq!(self::width(deck.next(false, &Wake::Noop)), width);
		}
	}

	#[test]
	fn shuffled_rounds_visit_each_image_once_without_repeating_at_the_seam() {
		let dir = tempfile::tempdir().unwrap();
		for width in 1..=4 {
			png(&dir.path().join(format!("{width}.png")), width);
		}
		let mut deck = folder(dir.path()).unwrap();
		let mut last = width(deck.next(false, &Wake::Noop));
		let mut rolls = [2, 0, 1, 0, 1, 2].into_iter().cycle();
		for _ in 0..4 {
			let mut round = [0; 4];
			for width in &mut round {
				*width = self::width(deck.draw(true, &Wake::Noop, || rolls.next()));
				assert_ne!(*width, last);
				last = *width;
			}
			round.sort_unstable();
			assert_eq!(round, [1, 2, 3, 4]);
		}
		assert_eq!(width(deck.next(false, &Wake::Noop)), last % 4 + 1);
	}

	#[test]
	fn failed_draws_never_redisplay_the_current_image() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		png(&root.join("a.png"), 1);
		fs::write(root.join("b.png"), b"broken").unwrap();
		png(&root.join("c.png"), 3);
		let mut deck = folder(root).unwrap();
		assert_eq!(width(deck.next(false, &Wake::Noop)), 1);
		assert_eq!(width(deck.draw(true, &Wake::Noop, || Some(0))), 3);
		fs::remove_file(root.join("a.png")).unwrap();
		assert!(deck.has_next());
		assert!(deck.next(true, &Wake::Noop).unwrap().is_none());
		assert!(!deck.has_next());
	}

	#[test]
	fn empty_and_unreadable_folders_fail_before_any_picture() {
		let dir = tempfile::tempdir().unwrap();
		let empty = tr!("prefs.background.empty");
		assert_eq!(folder(dir.path()).err().unwrap(), empty);
		fs::write(dir.path().join("broken.png"), b"not a picture").unwrap();
		assert_eq!(
			folder(dir.path())
				.unwrap()
				.next(false, &Wake::Noop)
				.err()
				.unwrap(),
			empty
		);
	}

	#[test]
	fn a_single_picture_is_sniffed_and_never_scheduled_again() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("picture.bin");
		png(&path, 7);
		let mut deck = Deck::open(path.clone(), false).unwrap();
		assert_eq!(width(deck.next(true, &Wake::Noop)), 7);
		assert!(!deck.has_next());
		fs::write(&path, b"broken").unwrap();
		assert!(
			Deck::open(path, false)
				.unwrap()
				.next(false, &Wake::Noop)
				.is_err()
		);
	}

	// A 1x1 GIF with red and green palette entries, no repeat extension.
	const GIF: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\xff\0";
	const RED: &[u8] = b"!\xf9\x04\0\x03\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
	const GREEN: &[u8] = b"!\xf9\x04\0\x0b\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02\x4c\x01\0";

	fn next_frame(
		stream: &mut AnimationStream<Bytes>,
		doc: &mut stencil_ui::Document,
		delay: f64,
	) -> Result<PremulBitmap, String> {
		doc.now += delay - 1.0;
		assert!(stream.tick(doc)?.is_none());
		doc.now += 1.0;
		let (tx, rx) = flume::bounded(1);
		doc.set_work_wake(Wake::Channel(tx));
		if let Some(bitmap) = stream.tick(doc)? {
			return Ok(bitmap);
		}
		rx.recv_timeout(std::time::Duration::from_secs(5))
			.expect("late frame wake");
		Ok(stream.tick(doc)?.expect("decoded frame"))
	}

	#[test]
	fn an_animation_loops_at_its_own_delays_without_advancing_the_deck() {
		let dir = tempfile::tempdir().unwrap();
		fs::write(dir.path().join("a.gif"), [GIF, RED, GREEN, b";"].concat()).unwrap();
		fs::write(dir.path().join("b.gif"), [GIF, RED, b";"].concat()).unwrap();
		let mut deck = folder(dir.path()).unwrap();
		let Some(Media::Animated { first, mut stream }) = deck.next(false, &Wake::Noop).unwrap()
		else {
			panic!("expected an animation");
		};
		let red = [255, 0, 0, 255];
		let green = [0, 255, 0, 255];
		assert_eq!(first.pixel(0, 0).0, red);
		let mut doc = stencil_ui::Document::new();
		assert!(stream.tick(&mut doc).unwrap().is_none());
		for (delay, expected) in [(30.0, green), (110.0, red), (30.0, green), (110.0, red)] {
			let frame = next_frame(&mut stream, &mut doc, delay).unwrap();
			assert_eq!(frame.pixel(0, 0).0, expected);
		}
		assert_eq!(width(deck.next(false, &Wake::Noop)), 1);
	}

	#[test]
	fn an_invalid_later_frame_is_not_decoded_with_the_first() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("animation.bin");
		// A complete second block whose frame is wider than the canvas limit.
		let oversized: &[u8] = b",\0\0\0\0\xff\xff\x01\0\0\x02\x02\x4c\x01\0;";
		fs::write(&path, [GIF, RED, oversized].concat()).unwrap();
		let mut deck = Deck::open(path, false).unwrap();
		let Some(Media::Animated { first, mut stream }) = deck.next(true, &Wake::Noop).unwrap()
		else {
			panic!("expected an animation");
		};
		assert_eq!(first.pixel(0, 0).0, [255, 0, 0, 255]);
		let mut doc = stencil_ui::Document::new();
		assert!(stream.tick(&mut doc).unwrap().is_none());
		assert!(next_frame(&mut stream, &mut doc, 30.0).is_err());
		assert!(!deck.has_next());
	}

	#[test]
	fn video_extensions_do_not_force_the_video_backend() {
		let dir = tempfile::tempdir().unwrap();
		png(&dir.path().join("renamed.MP4"), 7);
		let mut deck = folder(dir.path()).unwrap();
		assert_eq!(width(deck.next(false, &Wake::Noop)), 7);
		assert!(!video_container(b"#EXTM3U\n#EXTINF:1,\nclip.ts\n\0"));
		assert!(!video_container(b"ffconcat version 1.0\nfile clip.mp4\n\0"));
		assert!(video_container(b"\0\0\0\x18ftypisom\0\0\0\0isommp42"));
	}

	#[cfg(unix)]
	#[test]
	fn links_follow_the_current_picture_but_not_directories_or_devices() {
		use std::os::unix::fs::symlink;

		let dir = tempfile::tempdir().unwrap();
		let pictures = dir.path().join("pictures");
		fs::create_dir(&pictures).unwrap();
		let link = dir.path().join("current.png");
		png(&pictures.join("day.png"), 1);
		png(&pictures.join("night.png"), 2);
		symlink("pictures/day.png", &link).unwrap();
		symlink("pictures", dir.path().join("directory.png")).unwrap();
		symlink("missing", dir.path().join("broken.png")).unwrap();
		let device = dir.path().join("device.png");
		symlink("/dev/null", &device).unwrap();
		assert_eq!(
			width(
				Deck::open(link.clone(), false)
					.unwrap()
					.next(false, &Wake::Noop)
			),
			1
		);
		assert!(
			Deck::open(device, false)
				.unwrap()
				.next(false, &Wake::Noop)
				.is_err()
		);

		let mut deck = folder(dir.path()).unwrap();
		fs::remove_file(&link).unwrap();
		symlink("pictures/night.png", link).unwrap();
		assert_eq!(width(deck.next(false, &Wake::Noop)), 2);
		assert!(!deck.has_next());
	}
}

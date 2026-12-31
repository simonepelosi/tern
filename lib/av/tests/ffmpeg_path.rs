//! Locating `ffmpeg` and `ffprobe` when a graphical app inherits only the
//! system `PATH`.
#![cfg(unix)]

use std::{
	os::unix::fs::symlink,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::{
		OnceLock,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use stencil_av::{MediaSource, VideoPlayer};

/// The `PATH` a macOS app launched from the Dock or Finder inherits.
const GUI_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

static TEST_LOGIN_PATH: OnceLock<String> = OnceLock::new();

fn test_login_path() -> Option<&'static str> {
	TEST_LOGIN_PATH.get().map(String::as_str)
}

const fn empty_fallback_path() -> &'static str {
	""
}

struct TempDir {
	path: PathBuf,
}

impl TempDir {
	fn new(prefix: &str) -> Self {
		static COUNTER: AtomicU64 = AtomicU64::new(0);
		let id = COUNTER.fetch_add(1, Ordering::Relaxed);
		let pid = std::process::id();
		let path = std::env::temp_dir().join(format!("stencil-av-path-{prefix}-{pid}-{id}"));
		std::fs::create_dir_all(&path).expect("create temp test directory");
		Self { path }
	}

	fn file(&self, name: &str) -> PathBuf {
		self.path.join(name)
	}
}

impl Drop for TempDir {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.path);
	}
}

fn locate_host_tool(name: &str) -> Option<PathBuf> {
	let cwd = std::env::current_dir().ok();
	if let Some(path) = std::env::var_os("PATH")
		&& let Some(found) = stencil_os::path::which(name, &path, cwd.as_deref())
	{
		return Some(found);
	}
	["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"]
		.into_iter()
		.find_map(|dir| stencil_os::path::which(name, std::ffi::OsStr::new(dir), cwd.as_deref()))
}

fn run_ffmpeg(ffmpeg: &Path, args: &[&str], out: &Path) -> Result<(), String> {
	let output = Command::new(ffmpeg)
		.arg("-hide_banner")
		.arg("-loglevel")
		.arg("error")
		.arg("-y")
		.args(args)
		.arg(out)
		.stdin(Stdio::null())
		.output()
		.map_err(|err| format!("failed to spawn ffmpeg: {err}"))?;
	if output.status.success() {
		Ok(())
	} else {
		Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
	}
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
	let deadline = Instant::now() + timeout;
	while Instant::now() < deadline {
		if pred() {
			return true;
		}
		std::thread::sleep(Duration::from_millis(10));
	}
	pred()
}

fn assert_vp8_decodes_and_plays(webm: &Path) {
	let player = VideoPlayer::open(MediaSource::path(webm), true, None)
		.unwrap_or_else(|err| panic!("VP8 .webm failed to open under GUI PATH: {err}"));
	let state = player.state();
	assert!(state.ready, "video player should report ready after open");
	assert_eq!(state.info.width, 64);
	assert_eq!(state.info.height, 64);
	assert_eq!(state.info.codec, "VP8");

	let frame = player.latest_frame().expect("no first frame decoded");
	assert_eq!(frame.1.width(), 64);
	assert_eq!(frame.1.height(), 64);
	let bitmap = player
		.copy_frame_rgba()
		.expect("copy_frame_rgba returned None");
	assert_eq!(bitmap.width, 64);
	assert_eq!(bitmap.height, 64);
	assert_eq!(bitmap.pixels.len(), 64 * 64);
	let [r, g, b, a] = bitmap.pixels[32 * 64 + 32].0;
	assert_eq!(a, 255);
	assert!(
		g > 150 && g > r.saturating_add(80) && g > b.saturating_add(60),
		"expected vivid green (#22CC44) decoded pixel at center, got RGBA ({r}, {g}, {b}, {a})"
	);

	let initial_seq = player.latest_frame().map_or(0, |(seq, _)| seq);
	player.play();
	assert!(
		wait_until(Duration::from_secs(3), || {
			let s = player.state();
			let advanced = player
				.latest_frame()
				.is_some_and(|(seq, _)| seq > initial_seq);
			advanced || s.ended || s.position_secs > 0.05
		}),
		"video playback did not advance under GUI PATH (state: {:?})",
		player.state()
	);
	player.pause();
}

#[test]
fn vp8_webm_decodes_with_a_minimal_gui_path() {
	let (Some(ffmpeg), Some(ffprobe)) = (locate_host_tool("ffmpeg"), locate_host_tool("ffprobe"))
	else {
		return;
	};
	for tool in [&ffmpeg, &ffprobe] {
		if !Command::new(tool)
			.arg("-version")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.status()
			.is_ok_and(|s| s.success())
		{
			return;
		}
	}

	let tmp = TempDir::new("vp8");
	let webm = tmp.file("clip_vp8.webm");
	run_ffmpeg(
		&ffmpeg,
		&[
			"-f",
			"lavfi",
			"-i",
			"color=c=0x22CC44:s=64x64:d=0.5:r=15",
			"-c:v",
			"libvpx",
			"-pix_fmt",
			"yuv420p",
			"-b:v",
			"120k",
			"-speed",
			"8",
		],
		&webm,
	)
	.expect("generate VP8 .webm");

	// This integration-test binary runs a single test. Set `PATH` to what a
	// macOS app started from the Dock inherits.
	// SAFETY: no other thread reads the environment before this write.
	unsafe { std::env::set_var("PATH", GUI_PATH) };

	// Expose `ffmpeg`/`ffprobe` only through `set_login_path` from a directory
	// outside `GUI_PATH` and the standard fallback directories.
	let login_bin = tmp.file("login-bin");
	std::fs::create_dir(&login_bin).unwrap();
	symlink(&ffmpeg, login_bin.join("ffmpeg")).unwrap();
	symlink(&ffprobe, login_bin.join("ffprobe")).unwrap();
	TEST_LOGIN_PATH
		.set(login_bin.to_str().unwrap().to_owned())
		.unwrap();
	stencil_av::set_login_path(test_login_path, empty_fallback_path);

	assert_vp8_decodes_and_plays(&webm);
}

//! Renders an `.ompcast` v2 recording headlessly to PNGs with the player's
//! own replay and pane glue ([`Player`], driven as a window drives it: app
//! tick, update, fits): one PNG per time, the recording seeked there as the
//! page seeks (the last keyframe at or before it, then every later event up
//! to it).
//!
//! ```text
//! cargo run -p tern-player --example render -- [options] [MS...]
//! ```
//!
//! Without times it renders the start, just after the TSP surface's last
//! frame settled and after the last resize. Options: `--clip FILE` (default
//! `fixtures/tern.ompcast`), `--out DIR` (default
//! `target/tern-player/render`), `--light`, `--width PX` (the canvas's CSS
//! width; its height follows the pane's aspect, 2× device pixels),
//! `--frames N` (frames run before each shot, 16 ms apart; default 90).

use std::{
	path::{Path, PathBuf},
	process::ExitCode,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use stencil_i18n::tr;
use stencil_ui::{gfx, headless};
use stencil_window::Doc;
use tern_player::{Handle, Player, i18n};

/// The fixture `examples/fixture.rs` writes.
const CLIP: &str = "fixtures/tern.ompcast";
/// Device pixels per CSS px.
const SCALE: f32 = 2.0;
/// Frames run before each shot (16 ms apart) unless `--frames` says: the
/// views fill in, motion settles.
const FRAMES: u32 = 90;

/// One event of the clip.
enum Event {
	/// `k`: a keyframe.
	Keyframe(Vec<u8>),
	/// `o` / `x`: output bytes.
	Output(Vec<u8>),
	/// `r`: a resize.
	Resize(u16, u16),
}

/// A parsed clip.
struct Clip {
	/// The header's grid.
	size:   (u16, u16),
	/// Events with their ms, in order.
	events: Vec<(u64, Event)>,
}

/// Parses the JSON lines of a v2 clip; unknown kinds are skipped as a
/// player skips them.
fn parse(text: &str) -> Result<Clip, String> {
	let mut lines = text.lines();
	let first = lines.next().ok_or_else(|| tr!("render.empty_clip"))?;
	let header: Value =
		serde_json::from_str(first).map_err(|e| tr!("render.bad_header", error = e.to_string()))?;
	if header["ompcast"] != 2 {
		return Err(tr!("render.unsupported_version").into_owned());
	}
	let dim = |v: &Value| {
		v.as_u64()
			.and_then(|n| u16::try_from(n).ok())
			.ok_or_else(|| tr!("render.bad_size"))
	};
	let size = (dim(&header["cols"])?, dim(&header["rows"])?);
	let mut events = Vec::new();
	for (n, line) in lines.enumerate().filter(|(_, l)| !l.trim().is_empty()) {
		let index = n + 1;
		let bad = || tr!("render.malformed_event", index = index);
		let event: Vec<Value> = serde_json::from_str(line)
			.map_err(|e| tr!("render.bad_event", index = index, error = e.to_string()))?;
		let ms = event.first().and_then(Value::as_u64).ok_or_else(bad)?;
		let arg = |i: usize| event.get(i).ok_or_else(bad);
		let base64 = |v: &Value| {
			v.as_str()
				.and_then(|s| STANDARD.decode(s).ok())
				.ok_or_else(bad)
		};
		let event = match arg(1)?.as_str() {
			Some("k") => Event::Keyframe(base64(arg(2)?)?),
			Some("o") => Event::Output(arg(2)?.as_str().ok_or_else(bad)?.as_bytes().to_vec()),
			Some("x") => Event::Output(base64(arg(2)?)?),
			Some("r") => Event::Resize(dim(arg(2)?)?, dim(arg(3)?)?),
			_ => continue,
		};
		events.push((ms, event));
	}
	Ok(Clip { size, events })
}

/// Seeks `handle`'s player to `t`: the last keyframe at or before it (a
/// blank header-sized screen before the first), then every later event up
/// to it.
fn seek(handle: &Handle, clip: &Clip, t: u64) -> Result<(), String> {
	let shown = clip.events.iter().take_while(|(ms, _)| *ms <= t).count();
	let shown = &clip.events[..shown];
	let from = shown
		.iter()
		.rposition(|(_, e)| matches!(e, Event::Keyframe(_)));
	match from.map(|at| &shown[at].1) {
		Some(Event::Keyframe(snapshot)) => handle.keyframe(snapshot).map_err(|e| e.to_string())?,
		_ => handle.clear(clip.size.0, clip.size.1),
	}
	for (ms, event) in &shown[from.map_or(0, |at| at + 1)..] {
		match event {
			Event::Keyframe(_) => {},
			Event::Output(bytes) => handle.feed(bytes, *ms as f64),
			Event::Resize(cols, rows) => handle.resize(*cols, *rows),
		}
	}
	Ok(())
}

/// The default times: the start, after the surface's last frame settled,
/// after the last resize (the end).
fn moments(clip: &Clip) -> Vec<u64> {
	let output = |ms: &u64, e: &Event, needle: &[u8]| match e {
		Event::Output(bytes) => bytes
			.windows(needle.len())
			.any(|w| w == needle)
			.then_some(*ms),
		_ => None,
	};
	let surface = clip
		.events
		.iter()
		.rev()
		.find_map(|(ms, e)| output(ms, e, b"\x1b_tsp;f;"));
	let resized = clip
		.events
		.iter()
		.rev()
		.find_map(|(ms, e)| matches!(e, Event::Resize(..)).then_some(*ms));
	let end = clip.events.last().map_or(0, |(ms, _)| *ms);
	let mut times = vec![0];
	times.extend(surface.map(|ms| ms + 400));
	times.extend(resized.map(|_| end));
	times
}

/// Runs `player` as a window would for `frames` frames, then renders it to
/// `path`.
fn shoot(
	player: &mut Player,
	(gpu, renderer): &mut (gfx::Gpu, gfx::Renderer),
	frames: u32,
	path: &Path,
) -> Result<(), String> {
	let mut state = stencil_window::FrameState::default();
	let mut now = 0.0;
	for _ in 0..frames {
		now += 16.0;
		let tick = state.begin(player, now, now);
		state.finish(player, tick);
	}
	// What worker threads produce (highlighting, diagrams) lands first, as
	// the harness's capture waits for it.
	for _ in 0..4 {
		if !headless::settle(headless::Phase::Tick) {
			break;
		}
		state.invalidate();
		let tick = state.begin(player, now, now);
		state.finish(player, tick);
	}
	if headless::settle(headless::Phase::Update) {
		stencil_window::update(player, now);
	}
	while headless::settle(headless::Phase::Updates) {
		stencil_window::update(player, now);
	}
	let clear = Doc::background(player);
	let ui = player.ui();
	ui.scene(gpu, renderer);
	while headless::settle(headless::Phase::Scene) {
		ui.scene(gpu, renderer);
	}
	let (scale, size) = (ui.scale, ui.viewport);
	let px = |v: f32| (v * scale).round() as u32;
	let (scene, glyphs) = ui.frame(gpu, renderer);
	let first =
		renderer.render_to_image(gpu, scene, &mut *glyphs, px(size.w), px(size.h), scale, clear);
	// Glyphs the atlas had no room for draw on a second render.
	let image = if renderer.missing_glyphs() || renderer.settling() {
		renderer.render_to_image(gpu, scene, glyphs, px(size.w), px(size.h), scale, clear)
	} else {
		first
	};
	stencil_image::write_png(path, image.width, image.height, &image.pixels).map_err(|e| {
		tr!("render.path_error", path = path.display().to_string(), error = e.to_string())
	})
}

fn main() -> ExitCode {
	let mut clip_path = None;
	let mut out = PathBuf::from("target/tern-player/render");
	let mut dark = true;
	let mut width = 900.0_f32;
	let mut frames = FRAMES;
	let mut times = Vec::new();
	let mut args = std::env::args().skip(1);
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--clip" => clip_path = args.next().map(PathBuf::from).or(clip_path),
			"--out" => out = args.next().map(PathBuf::from).unwrap_or(out),
			"--light" => dark = false,
			"--width" => width = args.next().and_then(|w| w.parse().ok()).unwrap_or(width),
			"--frames" => frames = args.next().and_then(|n| n.parse().ok()).unwrap_or(frames),
			ms => {
				let Ok(ms) = ms.parse() else {
					eprintln!("{}", tr!("render.unknown_argument", argument = ms));
					return ExitCode::from(2);
				};
				times.push(ms);
			},
		}
	}
	let clip_path = clip_path.unwrap_or_else(|| stencil_checkout::crate_dir!().join(CLIP));
	let clip = match std::fs::read_to_string(&clip_path)
		.map_err(|e| e.to_string())
		.and_then(|text| parse(&text))
	{
		Ok(clip) => clip,
		Err(e) => {
			eprintln!(
				"{}",
				tr!("render.file_error", path = clip_path.display().to_string(), error = e)
			);
			return ExitCode::FAILURE;
		},
	};
	if times.is_empty() {
		times = moments(&clip);
	}
	let gpu = match gfx::Gpu::new() {
		Ok(gpu) => gpu,
		Err(e) => {
			eprintln!("{}", tr!("render.no_gpu", error = e.to_string()));
			return ExitCode::FAILURE;
		},
	};
	let renderer = gfx::Renderer::new(&gpu);
	let mut gfx = (gpu, renderer);
	if let Err(e) = std::fs::create_dir_all(&out) {
		eprintln!(
			"{}",
			tr!("render.file_error", path = out.display().to_string(), error = e.to_string())
		);
		return ExitCode::FAILURE;
	}
	for t in times {
		// A fresh document mints its own glyph and layer keys.
		gfx.1.reset_caches();
		let (mut player, handle) = Player::new(clip.size.0, clip.size.1, dark, SCALE);
		if let Err(e) = seek(&handle, &clip, t) {
			eprintln!("{}", tr!("render.time_error", time = t, error = e));
			return ExitCode::FAILURE;
		}
		// The canvas: `width` CSS px at the pane's aspect after the seek,
		// as the page keeps it.
		let mut state = stencil_window::FrameState::default();
		let tick = state.begin(&mut player, 0.0, 0.0);
		state.finish(&mut player, tick);
		let natural = handle.natural();
		let height = (width * natural.h / natural.w).round();
		player.ui().set_viewport(width, height, SCALE);
		let path = out.join(format!("t{t:05}.{}.png", if dark { "dark" } else { "light" }));
		if let Err(e) = shoot(&mut player, &mut gfx, frames, &path) {
			eprintln!("{}", tr!("render.time_error", time = t, error = e));
			return ExitCode::FAILURE;
		}
		println!(
			"{}",
			tr!(
				"render.result",
				path = path.display().to_string(),
				width = width.to_string(),
				height = height.to_string(),
				pane_width = natural.w.to_string(),
				pane_height = natural.h.to_string(),
			)
		);
	}
	ExitCode::SUCCESS
}

//! `shader-bench`: times the shader cases on this machine's GPU and captures
//! their frames. `lib/shader-bench/sb` drives it to compare a work
//! checkout against a pristine one.
//!
//! ```text
//! shader-bench list
//! shader-bench run [--filter SUBSTR] [--warmup N] [--frames N] [--dump DIR]
//! shader-bench serve
//! shader-bench diff DIR_A DIR_B
//! ```
//!
//! `run` prints one JSON object per case (`case`, `median`, `min`, `ms`);
//! `--dump` also writes each case's frame to `DIR/<case>.frame` (width and
//! height as little-endian u32, then the pixels). `serve` answers one line
//! per command read from stdin: `setup CASE` (`ok`, or `missing`), `frame`
//! (the frame's GPU ms) and `dump PATH` (`ok`), so `sb` can alternate frames
//! of two binaries and cancel the GPU's clock drift. `diff` prints one JSON
//! object per case comparing two dump directories.
//!
//! With `SHADER_BENCH_PATCH` naming a JSON list of `{"path", "from", "to"}`
//! (a shader file's compiled-in text and its edited text), every module
//! created from a source containing `from` gets `to` instead (also after
//! the renderer's `SAMPLING` substitution), so edited shaders run without a
//! rebuild. `serve`'s `patched` command lists the paths applied so far.

mod cases;
mod harness;
mod i18n;

use std::{
	collections::BTreeSet,
	io::{self, BufRead, Write},
	num::NonZeroUsize,
	path::Path,
	process::ExitCode,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use harness::{Case, Frame, Runner};
use serde_json::json;
use stencil_gfx::Gpu;

/// One edited shader file: `from` (compiled in) is replaced by `to`.
struct Swap {
	path: String,
	from: String,
	to:   String,
	hit:  AtomicBool,
}

/// Installs the `SHADER_BENCH_PATCH` swaps, if any, as the gfx shader
/// patch; returns them to report which were applied.
fn install_patch() -> Arc<Vec<Swap>> {
	let Some(file) = std::env::var_os("SHADER_BENCH_PATCH") else {
		return Arc::default();
	};
	let text = std::fs::read_to_string(&file).expect("read SHADER_BENCH_PATCH");
	let list: Vec<serde_json::Value> =
		serde_json::from_str(&text).expect("SHADER_BENCH_PATCH is a JSON list");
	let field =
		|v: &serde_json::Value, k: &str| v[k].as_str().expect("path, from and to strings").to_owned();
	let swaps: Arc<Vec<Swap>> = Arc::new(
		list
			.iter()
			.map(|v| Swap {
				path: field(v, "path"),
				from: field(v, "from"),
				to:   field(v, "to"),
				hit:  AtomicBool::new(false),
			})
			.collect(),
	);
	let patch = Arc::clone(&swaps);
	stencil_gfx::set_shader_patch(move |src| {
		let mut out: Option<String> = None;
		for swap in patch.iter() {
			let cur = out.as_deref().unwrap_or(src);
			// As written, or after the renderer substituted `SAMPLING`.
			let found = ["", "center", "sample"].into_iter().find_map(|sampling| {
				let (from, to) = if sampling.is_empty() {
					(swap.from.clone(), swap.to.clone())
				} else {
					(swap.from.replace("SAMPLING", sampling), swap.to.replace("SAMPLING", sampling))
				};
				cur.contains(&from).then(|| cur.replacen(&from, &to, 1))
			});
			if let Some(next) = found {
				swap.hit.store(true, Ordering::Relaxed);
				out = Some(next);
			}
		}
		out
	});
	swaps
}

fn main() -> ExitCode {
	// GPU faults (a shader that fails to compile) reach the log only; `sb`
	// shows stderr when a server dies.
	tracing_subscriber::fmt()
		.with_writer(std::io::stderr)
		.with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
		.init();
	let swaps = install_patch();
	let args: Vec<String> = std::env::args().skip(1).collect();
	match args.first().map(String::as_str) {
		Some("list") => {
			for case in cases::all() {
				println!("{}", case.name);
			}
			ExitCode::SUCCESS
		},
		Some("run") => run(&args[1..]),
		Some("serve") => serve(&swaps),
		Some("diff") if args.len() == 3 => diff(Path::new(&args[1]), Path::new(&args[2])),
		_ => {
			let _ = writeln!(io::stderr(), "{}", stencil_i18n::tr!("cli.usage"));
			ExitCode::FAILURE
		},
	}
}

fn run(args: &[String]) -> ExitCode {
	let (mut filter, mut warmup, mut frames, mut dump) = (String::new(), 8, 32, None);
	let mut it = args.iter();
	while let Some(flag) = it.next() {
		let value = it.next().map_or_default(String::as_str);
		match flag.as_str() {
			"--filter" => value.clone_into(&mut filter),
			"--warmup" => warmup = value.parse().expect("--warmup N"),
			"--frames" => frames = value.parse::<NonZeroUsize>().expect("--frames N").get(),
			"--dump" => dump = Some(value.to_owned()),
			other => {
				let _ =
					writeln!(io::stderr(), "{}", stencil_i18n::tr!("cli.unknown_flag", flag = other));
				return ExitCode::FAILURE;
			},
		}
	}
	let cases = checked_cases();
	let gpu = Gpu::new().expect("GPU device");
	if let Some(dir) = &dump {
		std::fs::create_dir_all(dir).expect("create the dump directory");
	}
	for case in cases.iter().filter(|c| c.name.contains(&filter)) {
		let mut runner = Runner::new(&gpu, case);
		for _ in 0..warmup {
			runner.frame(&gpu);
		}
		let raw: Vec<f64> = (0..frames).map(|_| runner.frame(&gpu)).collect();
		let mut ms = raw.clone();
		ms.sort_by(f64::total_cmp);
		println!(
			"{}",
			json!({ "case": case.name, "median": ms[ms.len() / 2], "min": ms[0], "ms": raw })
		);
		if let Some(dir) = &dump {
			save(&runner.capture(&gpu), &Path::new(dir).join(format!("{}.frame", case.name)));
		}
	}
	ExitCode::SUCCESS
}

fn serve(swaps: &[Swap]) -> ExitCode {
	let cases = checked_cases();
	let gpu = Gpu::new().expect("GPU device");
	let mut runner = None;
	let mut out = std::io::stdout().lock();
	for line in std::io::stdin().lock().lines() {
		let line = line.expect("read a command");
		let (cmd, arg) = line.split_once(' ').unwrap_or((&line, ""));
		let reply = match cmd {
			"setup" => {
				runner = cases
					.iter()
					.find(|c| c.name == arg)
					.map(|c| Runner::new(&gpu, c));
				if runner.is_some() {
					"ok".to_owned()
				} else {
					"missing".to_owned()
				}
			},
			"frame" => runner
				.as_mut()
				.expect("setup first")
				.frame(&gpu)
				.to_string(),
			"patched" => {
				let hit: Vec<&str> = swaps
					.iter()
					.filter(|s| s.hit.load(Ordering::Relaxed))
					.map(|s| s.path.as_str())
					.collect();
				serde_json::to_string(&hit).expect("paths as JSON")
			},
			"dump" => {
				save(&runner.as_mut().expect("setup first").capture(&gpu), Path::new(arg));
				"ok".to_owned()
			},
			other => panic!("unknown command {other:?}"),
		};
		writeln!(out, "{reply}")
			.and_then(|()| out.flush())
			.expect("answer");
	}
	ExitCode::SUCCESS
}

/// Every case, checked for valid, unique names.
fn checked_cases() -> Vec<Case> {
	let cases = cases::all();
	let mut names = BTreeSet::new();
	for case in &cases {
		let valid = !case.name.is_empty()
			&& case
				.name
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b));
		assert!(valid, "case name {:?} is not [a-z0-9_.-]+", case.name);
		assert!(names.insert(case.name.as_str()), "case {} defined twice", case.name);
	}
	cases
}

/// Writes `frame` as `u32 width, u32 height` (little-endian), then pixels.
fn save(frame: &Frame, path: &Path) {
	let mut out = Vec::with_capacity(8 + frame.bytes.len());
	out.extend(frame.width.to_le_bytes());
	out.extend(frame.height.to_le_bytes());
	out.extend(&frame.bytes);
	std::fs::write(path, out).expect("write the frame");
}

fn load(path: &Path) -> Option<Frame> {
	let bytes = std::fs::read(path).ok()?;
	let (head, pixels) = bytes.split_first_chunk::<8>()?;
	let (w, h) = head.split_at(4);
	Some(Frame {
		width:  u32::from_le_bytes(w.try_into().ok()?),
		height: u32::from_le_bytes(h.try_into().ok()?),
		bytes:  pixels.to_vec(),
	})
}

/// Compares every `*.frame` of `a` with `b`'s: identical, or the largest
/// channel difference and how many pixels differ. Fails when any differ.
fn diff(a: &Path, b: &Path) -> ExitCode {
	let mut entries: Vec<_> = std::fs::read_dir(a)
		.expect("read the first dump directory")
		.filter_map(Result::ok)
		.map(|e| e.path())
		.filter(|p| p.extension().is_some_and(|e| e == "frame"))
		.collect();
	entries.sort();
	let mut same = true;
	for path in entries {
		let case = path
			.file_stem()
			.unwrap_or_default()
			.to_string_lossy()
			.into_owned();
		let (Some(x), Some(y)) = (load(&path), load(&b.join(path.file_name().unwrap_or_default())))
		else {
			println!(
				"{}",
				json!({ "case": case, "error": stencil_i18n::tr!("cli.missing_or_unreadable_frame") })
			);
			same = false;
			continue;
		};
		if (x.width, x.height) != (y.width, y.height) {
			println!("{}", json!({ "case": case, "error": stencil_i18n::tr!("cli.sizes_differ") }));
			same = false;
			continue;
		}
		let (mut max, mut pixels) = (0u8, 0usize);
		for (p, q) in x
			.bytes
			.as_chunks::<4>()
			.0
			.iter()
			.zip(y.bytes.as_chunks::<4>().0)
		{
			let d = p
				.iter()
				.zip(q)
				.map(|(u, v)| u.abs_diff(*v))
				.max()
				.unwrap_or(0);
			if d > 0 {
				pixels += 1;
				max = max.max(d);
			}
		}
		same &= pixels == 0;
		println!(
			"{}",
			json!({
				"case": case,
				"identical": pixels == 0,
				"max_diff": max,
				"pixels_differ": pixels,
				"pixels": x.bytes.len() / 4,
			})
		);
	}
	if same {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	#[should_panic(expected = "--frames N")]
	fn a_run_times_at_least_one_frame() {
		let _ = run(&["--filter", "no such case", "--frames", "0"].map(str::to_owned));
	}
}

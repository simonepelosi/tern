//! VT throughput over a file, with the command line of Ghostty's
//! `ghostty-bench` so `tools/tern/vt-bench.ts` times both terminals over the
//! same bytes:
//!
//! ```text
//! bench +terminal-stream --data=FILE [--terminal-cols=120] [--terminal-rows=80] [--scrollback=2000]
//! bench +terminal-parser --data=FILE
//! ```
//!
//! The file is read in 64 KiB chunks, the size of Tern's pty reads
//! (`pty.rs`, `read_loop`). `+terminal-stream` feeds them to a screen
//! ([`stencil_term::bench::Stream`]; surfaces on, as in Tern's panes; the
//! timing includes the scrollback packing it leaves to a background thread);
//! `+terminal-parser` to the parser alone ([`stencil_term::bench::ParseOnly`]).
//! `--data=-` reads stdin; no `--data` does nothing, to time startup.

use std::{
	fs::File,
	io::{self, Read, Write as _},
	process::ExitCode,
	str::FromStr,
};

use stencil_term::{
	Config,
	bench::{ParseOnly, Stream},
};

const CHUNK: usize = 64 * 1024;

fn main() -> ExitCode {
	match run() {
		Ok(()) => ExitCode::SUCCESS,
		Err(message) => {
			// With stderr gone too, the exit code alone reports the failure.
			let _ = writeln!(io::stderr().lock(), "bench: {message}");
			ExitCode::from(2)
		},
	}
}

fn run() -> Result<(), String> {
	let mut args = std::env::args().skip(1);
	let action = args
		.next()
		.ok_or("expected +terminal-stream or +terminal-parser")?;
	let (mut data, mut cols, mut rows) = (None, 120u16, 80u16);
	let mut scrollback = Config::default().scrollback_lines;
	for arg in args {
		let (key, value) = arg
			.strip_prefix("--")
			.and_then(|arg| arg.split_once('='))
			.ok_or_else(|| format!("expected --key=value, got {arg}"))?;
		match key {
			"data" => data = Some(value.to_owned()),
			"terminal-cols" => cols = number(key, value)?,
			"terminal-rows" => rows = number(key, value)?,
			"scrollback" => scrollback = number(key, value)?,
			_ => return Err(format!("unknown option --{key}")),
		}
	}
	let Some(data) = data else { return Ok(()) };
	let mut input: Box<dyn Read> = if data == "-" {
		Box::new(io::stdin().lock())
	} else {
		Box::new(File::open(&data).map_err(|err| format!("{data}: {err}"))?)
	};
	let stats = std::env::var_os("TERN_BENCH_STATS").is_some();
	let read = match action.as_str() {
		"+terminal-stream" => {
			let config = Config { scrollback_lines: scrollback, surfaces: true, ..Config::default() };
			let mut stream = Stream::new(cols, rows, config);
			let read = feed_all(&mut *input, |bytes| stream.feed(bytes));
			stream.settle();
			if stats {
				let m = stream.mem_stats();
				writeln!(io::stderr().lock(), "STATS {m:?}").map_err(|err| format!("stderr: {err}"))?;
			}
			read
		},
		"+terminal-parser" => {
			let mut parser = ParseOnly::default();
			feed_all(&mut *input, |bytes| parser.feed(bytes))
		},
		_ => return Err(format!("unknown action {action}")),
	};
	read.map_err(|err| format!("{data}: {err}"))
}

/// Hands `input` to `feed` in [`CHUNK`]-sized reads until it ends.
fn feed_all(input: &mut dyn Read, mut feed: impl FnMut(&[u8])) -> io::Result<()> {
	let mut buf = vec![0; CHUNK];
	loop {
		match input.read(&mut buf) {
			Ok(0) => return Ok(()),
			Ok(n) => feed(&buf[..n]),
			Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
			Err(err) => return Err(err),
		}
	}
}

/// Option `--key`'s `value` as a number.
fn number<T: FromStr>(key: &str, value: &str) -> Result<T, String> {
	value
		.parse()
		.map_err(|_| format!("--{key}: not a number: {value}"))
}

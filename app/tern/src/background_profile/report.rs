//! `tern perf [DAYS]`: the background profiler's Markdown report of where
//! Tern's time went over the last DAYS days ([`super::store`]).
//!
//! Main-thread functions show self time (the innermost frame of each busy
//! sample) and *attributed* self time: each busy sample blamed on its
//! innermost own-code frame (a function of Tern or Stencil), so
//! time spent in the standard library or a dependency lands on the Tern
//! function that called it. A sample whose innermost frame is a blocking
//! wait ([`stencil_trace::summary::waits`]) is a thread waiting, not busy.
//!
//! [`digest`] is the same report for [`super::digest`] to send.

use std::{fmt::Write as _, process::ExitCode, time::SystemTime};

use rusqlite::{Connection, params};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::{Arg, tr};
use stencil_trace::summary::{SAMPLE_INTERVAL, waits};

use super::store::{self, DAY_MS};

/// Days reported without an argument.
const DEFAULT_DAYS: i64 = 7;
/// Rows of the main-thread span and function tables.
const TOP: usize = 25;
/// Hot paths shown.
const PATHS: usize = 8;
/// Rows of the other threads' span table.
const OTHER_SPANS: usize = 15;
/// The UI thread's name in a summary.
const MAIN: &str = "main";
/// SQL for a thread's name as recorded.
const THREAD: &str = "thread";
/// SQL for a thread's name without what the user named: plugins, remote
/// hosts and language servers.
const THREAD_KIND: &str = "CASE WHEN thread LIKE 'plugin %' THEN 'plugin *' WHEN thread LIKE \
                           'tern-remote-%' THEN 'tern-remote-*' WHEN thread LIKE 'lsp-%' THEN \
                           'lsp-*' ELSE thread END";
/// The longest report a digest carries, in bytes.
const DIGEST_MAX: usize = 128 * 1024;

/// Runs `tern perf …` (the process's arguments).
pub fn main() -> ExitCode {
	let days = match parse(std::env::args().skip(2)) {
		Ok(Some(days)) => days,
		Ok(None) => {
			stencil_trace::outln!(
				"{}",
				tr!("cli.perf.help", usage = Arg::display(&tr!("cli.perf.usage")))
			);
			return ExitCode::SUCCESS;
		},
		Err(why) => {
			stencil_trace::errln!(
				"{}",
				tr!(
					"cli.perf.usage_error",
					why = Arg::display(&why),
					usage = Arg::display(&tr!("cli.perf.usage")),
				)
			);
			return ExitCode::from(2);
		},
	};
	let path = store::path().filter(|p| p.exists());
	let conn = match path.as_deref().map(store::connect).transpose() {
		Ok(conn) => conn,
		Err(error) => {
			stencil_trace::errln!("{}", tr!("cli.perf.cannot_read", error = Arg::display(&error)));
			return ExitCode::FAILURE;
		},
	};
	let report = match conn {
		Some(conn) if store::has_windows(&conn).unwrap_or(false) => {
			render(&conn, days, store::epoch_ms(SystemTime::now()), THREAD)
		},
		_ => Ok(String::new()),
	};
	match report {
		Ok(text) if !text.is_empty() => {
			stencil_trace::outln!("{}", text.trim_end());
			ExitCode::SUCCESS
		},
		Ok(_) => {
			let on = super::effective(crate::settings::Settings::saved_background_profiling());
			let text = if on {
				tr!("cli.perf.no_windows_yet").into_owned()
			} else {
				tr!("cli.perf.off", env = Arg::display(&super::ENV))
			};
			stencil_trace::outln!("{}", text);
			ExitCode::SUCCESS
		},
		Err(error) => {
			stencil_trace::errln!("{}", tr!("cli.perf.cannot_read", error = Arg::display(&error)));
			ExitCode::FAILURE
		},
	}
}

/// The days asked for, or `None` for `--help`.
fn parse(args: impl Iterator<Item = String>) -> Result<Option<i64>, String> {
	let mut days = None;
	for arg in args {
		match arg.as_str() {
			"--help" | "-h" => return Ok(None),
			flag if flag.starts_with('-') => {
				return Err(tr!("cli.perf.unknown_flag", flag = Arg::display(&arg)));
			},
			_ if days.is_some() => {
				return Err(tr!("cli.perf.extra_word", word = Arg::display(&arg)));
			},
			_ => {
				let n = arg
					.parse::<i64>()
					.ok()
					.filter(|n| (1..=store::RETENTION_DAYS).contains(n))
					.ok_or_else(|| tr!("cli.perf.not_days", value = Arg::display(&arg)))?;
				days = Some(n);
			},
		}
	}
	Ok(Some(days.unwrap_or(DEFAULT_DAYS)))
}

/// Milliseconds a number of samples stands for.
#[expect(clippy::cast_precision_loss, reason = "sample counts are far below 2^52")]
fn sample_ms(samples: u64) -> f64 {
	samples as f64 * SAMPLE_INTERVAL.as_secs_f64() * 1000.0
}

/// `part` of `whole` as a percentage.
fn share(part: f64, whole: f64) -> String {
	if whole > 0.0 {
		format!("{:.1}%", part / whole * 100.0)
	} else {
		"–".to_owned()
	}
}

/// A stored count as samples (negative never stored).
fn count(value: i64) -> u64 {
	u64::try_from(value).unwrap_or(0)
}

/// Whether `function` belongs to Tern's own crates.
fn own(function: &str) -> bool {
	let function = function.strip_prefix('<').unwrap_or(function);
	function.starts_with("tern::")
		|| function.starts_with("tern_")
		|| function.starts_with("stencil_")
}

/// A main-thread function's times, in samples.
#[derive(Default, Clone, Copy)]
struct Times {
	/// Busy samples it was the innermost frame of.
	own:        u64,
	/// Busy samples blamed on it as the innermost own-code frame.
	attributed: u64,
	/// Busy samples it was anywhere in.
	inclusive:  u64,
}

/// The main thread's sampled functions.
#[derive(Default)]
struct Functions {
	/// Busy samples (stacks not ending in a wait).
	busy:  u64,
	/// Times by function name.
	times: HashMap<String, Times>,
	/// Busy samples by own-code path (`outer → … → inner3`).
	paths: HashMap<String, u64>,
}

/// The main thread's functions from `since_day` on.
fn main_functions(conn: &Connection, since_day: &str) -> rusqlite::Result<Functions> {
	let names: HashMap<u32, String> = conn
		.prepare("SELECT id, name FROM functions")?
		.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
		.collect::<rusqlite::Result<_>>()?;
	let mut stmt = conn.prepare(
		"SELECT k.frames, sum(s.samples) FROM samples s JOIN stacks k ON k.id = s.stack
		 WHERE s.thread = ?1 AND s.day >= ?2 GROUP BY s.stack",
	)?;
	let mut rows = stmt.query(params![MAIN, since_day])?;
	let mut out = Functions::default();
	while let Some(row) = rows.next()? {
		let blob: Vec<u8> = row.get(0)?;
		let samples = count(row.get(1)?);
		let stack: Vec<&str> = store::decode(&blob)
			.map(|id| names.get(&id).map_or("?", String::as_str))
			.collect();
		let Some(&inner) = stack.last() else {
			continue;
		};
		if waits(inner) {
			continue;
		}
		out.busy += samples;
		out.times.entry(inner.to_owned()).or_default().own += samples;
		let mut seen = HashSet::default();
		for &function in &stack {
			if seen.insert(function) {
				out.times.entry(function.to_owned()).or_default().inclusive += samples;
			}
		}
		let owned: Vec<&str> = stack.iter().copied().filter(|f| own(f)).collect();
		if let Some(&blamed) = owned.last() {
			out.times.entry(blamed.to_owned()).or_default().attributed += samples;
			let path = if owned.len() <= 4 {
				owned.join(" → ")
			} else {
				format!("{} → … → {}", owned[0], owned[owned.len() - 3..].join(" → "))
			};
			*out.paths.entry(path).or_default() += samples;
		}
	}
	Ok(out)
}

/// What a digest says of the last days.
pub struct Digest {
	/// The oldest window covered, in Unix seconds.
	pub since:  i64,
	/// The newest window covered, in Unix seconds.
	pub until:  i64,
	/// The report.
	pub report: String,
}

/// The digest of the [`store::DIGEST_DAYS`] days up to `now` (epoch ms), in
/// English and without names the user chose; `None` without a window.
pub fn digest(conn: &Connection, now: i64) -> rusqlite::Result<Option<Digest>> {
	let span: (Option<i64>, Option<i64>) = conn.query_row(
		"SELECT min(at), max(at) FROM windows WHERE at >= ?1",
		params![now - store::DIGEST_DAYS * DAY_MS],
		|r| Ok((r.get(0)?, r.get(1)?)),
	)?;
	let (Some(since), Some(until)) = span else {
		return Ok(None);
	};
	let mut report = stencil_i18n::with_locale(stencil_i18n::Locale::EN, || {
		render(conn, store::DIGEST_DAYS, now, THREAD_KIND)
	})?;
	report.truncate(fitting(&report, DIGEST_MAX));
	Ok(Some(Digest { since: since / 1000, until: until / 1000, report }))
}

/// The length of `text`'s whole lines within `max` bytes.
fn fitting(text: &str, max: usize) -> usize {
	if text.len() <= max {
		return text.len();
	}
	text.as_bytes()[..max]
		.iter()
		.rposition(|&b| b == b'\n')
		.map_or(0, |end| end + 1)
}

/// The report over the `days` days up to `now` (epoch ms), threads named by
/// the SQL expression `thread` ([`THREAD`] or [`THREAD_KIND`]).
fn render(conn: &Connection, days: i64, now: i64, thread: &str) -> rusqlite::Result<String> {
	let since_ms = now - days * DAY_MS;
	let since_day = store::day(now - (days - 1) * DAY_MS);
	let mut out = String::new();
	let (windows, wall_ms, first, last): (i64, f64, Option<i64>, Option<i64>) = conn.query_row(
		"SELECT count(*), coalesce(sum(wall_ms), 0), min(at), max(at) FROM windows WHERE at >= ?1",
		params![since_ms],
		|r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
	)?;
	if windows == 0 {
		return Ok(String::new());
	}
	let builds: Vec<String> = conn
		.prepare("SELECT DISTINCT build FROM windows WHERE at >= ?1 ORDER BY build")?
		.query_map(params![since_ms], |r| r.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	let _ = writeln!(out, "# {}\n", tr!("cli.perf.title", days = Arg::display(&days)));
	let _ = writeln!(
		out,
		"{}\n",
		tr!(
			"cli.perf.summary",
			windows = Arg::display(&windows),
			seconds = Arg::display(&format!("{:.0}", wall_ms / 1000.0)),
			from = Arg::display(&store::day(first.unwrap_or(now))),
			to = Arg::display(&store::day(last.unwrap_or(now))),
			builds = Arg::display(&builds.join(", ")),
		)
	);

	// Frames.
	let mut drawn = 0.0;
	let (mut p50, mut p95, mut over, mut dropped) = (0.0, 0.0, 0.0, 0.0);
	{
		let mut stmt =
			conn.prepare("SELECT frames FROM windows WHERE at >= ?1 AND frames IS NOT NULL")?;
		let mut rows = stmt.query(params![since_ms])?;
		while let Some(row) = rows.next()? {
			let text: String = row.get(0)?;
			let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
				continue;
			};
			let n = json["frames"].as_f64().unwrap_or(0.0);
			if n <= 0.0 {
				continue;
			}
			drawn += n;
			p50 += n * json["cpu"]["p50"].as_f64().unwrap_or(0.0);
			p95 += n * json["cpu"]["p95"].as_f64().unwrap_or(0.0);
			over += json["cpuOverBudget"].as_f64().unwrap_or(0.0);
			dropped += json["dropped"].as_f64().unwrap_or(0.0);
		}
	}
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.frames"));
	if drawn > 0.0 {
		let _ = writeln!(out, "| Frames drawn | CPU p50 | CPU p95 | CPU over budget | Dropped |");
		let _ = writeln!(out, "| ---: | ---: | ---: | ---: | ---: |");
		let _ = writeln!(
			out,
			"| {drawn:.0} | {:.2} ms | {:.2} ms | {} | {} |\n",
			p50 / drawn,
			p95 / drawn,
			share(over, drawn),
			share(dropped, drawn),
		);
	} else {
		let _ = writeln!(out, "{}\n", tr!("cli.perf.no_frames"));
	}

	// Threads.
	let mut main_busy = 0.0;
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.threads"));
	let _ = writeln!(out, "| Thread | Windows | Ran ms | Busy ms | Busy |");
	let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: |");
	{
		let mut stmt = conn.prepare(&format!(
			"SELECT {thread} AS role, count(DISTINCT t.window), sum(t.samples), sum(t.busy) FROM \
			 threads t JOIN windows w ON w.id = t.window
			 WHERE w.at >= ?1 GROUP BY role ORDER BY sum(t.busy) DESC"
		))?;
		let mut rows = stmt.query(params![since_ms])?;
		while let Some(row) = rows.next()? {
			let thread: String = row.get(0)?;
			let windows: i64 = row.get(1)?;
			let ran = sample_ms(count(row.get(2)?));
			let busy = sample_ms(count(row.get(3)?));
			if thread == MAIN {
				main_busy = busy;
			}
			let _ =
				writeln!(out, "| {thread} | {windows} | {ran:.0} | {busy:.0} | {} |", share(busy, ran));
		}
	}
	out.push('\n');

	// Main-thread spans.
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.main_spans"));
	let _ = writeln!(out, "| Span | Calls | Self ms | Total ms | µs/call | Of main busy |");
	let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: |");
	{
		let mut stmt = conn.prepare(
			"SELECT target, name, sum(count), sum(self_us), sum(total_us) FROM spans WHERE thread = \
			 ?1 AND day >= ?2
			 GROUP BY target, name ORDER BY sum(self_us) DESC LIMIT ?3",
		)?;
		let mut rows = stmt.query(params![MAIN, since_day, TOP as i64])?;
		while let Some(row) = rows.next()? {
			let (target, name): (String, String) = (row.get(0)?, row.get(1)?);
			let calls: i64 = row.get(2)?;
			let (own_us, total_us): (i64, i64) = (row.get(3)?, row.get(4)?);
			#[expect(clippy::cast_precision_loss, reason = "report figures")]
			let (own_ms, total_ms, per) = (
				own_us as f64 / 1000.0,
				total_us as f64 / 1000.0,
				total_us as f64 / calls.max(1) as f64,
			);
			let _ = writeln!(
				out,
				"| `{target}::{name}` | {calls} | {own_ms:.1} | {total_ms:.1} | {per:.0} | {} |",
				share(own_ms, main_busy),
			);
		}
	}
	out.push('\n');

	// Main-thread functions and hot paths.
	let functions = main_functions(conn, &since_day)?;
	let busy = sample_ms(functions.busy);
	let mut times: Vec<(&String, &Times)> = functions.times.iter().collect();
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.main_functions"));
	let _ = writeln!(out, "| Function | Self ms | Self | Inclusive ms |");
	let _ = writeln!(out, "| --- | ---: | ---: | ---: |");
	times.sort_by(|a, b| b.1.own.cmp(&a.1.own).then_with(|| a.0.cmp(b.0)));
	for (name, t) in times.iter().filter(|(_, t)| t.own > 0).take(TOP) {
		let ms = sample_ms(t.own);
		let _ = writeln!(
			out,
			"| `{name}` | {ms:.0} | {} | {:.0} |",
			share(ms, busy),
			sample_ms(t.inclusive)
		);
	}
	out.push('\n');
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.attributed"));
	let _ = writeln!(out, "| Function | Attributed ms | Attributed | Inclusive ms |");
	let _ = writeln!(out, "| --- | ---: | ---: | ---: |");
	times.sort_by(|a, b| {
		b.1.attributed
			.cmp(&a.1.attributed)
			.then_with(|| a.0.cmp(b.0))
	});
	for (name, t) in times.iter().filter(|(_, t)| t.attributed > 0).take(TOP) {
		let ms = sample_ms(t.attributed);
		let _ = writeln!(
			out,
			"| `{name}` | {ms:.0} | {} | {:.0} |",
			share(ms, busy),
			sample_ms(t.inclusive)
		);
	}
	out.push('\n');
	let mut paths: Vec<(&String, &u64)> = functions.paths.iter().collect();
	paths.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.hot_paths"));
	for (path, &samples) in paths.into_iter().take(PATHS) {
		let ms = sample_ms(samples);
		let _ = writeln!(out, "- {ms:.0} ms ({}): `{path}`", share(ms, busy));
	}
	out.push('\n');

	// Other threads' spans.
	let _ = writeln!(out, "## {}\n", tr!("cli.perf.other_spans"));
	let _ = writeln!(out, "| Thread | Span | Calls | Self ms | Total ms |");
	let _ = writeln!(out, "| --- | --- | ---: | ---: | ---: |");
	{
		let mut stmt = conn.prepare(&format!(
			"SELECT {thread} AS role, target, name, sum(count), sum(self_us), sum(total_us) FROM \
			 spans WHERE thread != ?1 AND day >= ?2
			 GROUP BY role, target, name ORDER BY sum(self_us) DESC LIMIT ?3"
		))?;
		let mut rows = stmt.query(params![MAIN, since_day, OTHER_SPANS as i64])?;
		while let Some(row) = rows.next()? {
			let (thread, target, name): (String, String, String) =
				(row.get(0)?, row.get(1)?, row.get(2)?);
			let calls: i64 = row.get(3)?;
			let (own_us, total_us): (i64, i64) = (row.get(4)?, row.get(5)?);
			#[expect(clippy::cast_precision_loss, reason = "report figures")]
			let (own_ms, total_ms) = (own_us as f64 / 1000.0, total_us as f64 / 1000.0);
			let _ = writeln!(
				out,
				"| {thread} | `{target}::{name}` | {calls} | {own_ms:.1} | {total_ms:.1} |"
			);
		}
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use std::{path::Path, time::Duration};

	use stencil_trace::summary::{Frame, Stack, Summary, Thread};

	use super::*;

	#[test]
	fn a_long_digest_ends_at_a_whole_line() {
		let text = "| ü |\n| b |\n| c |\n";
		assert_eq!(&text[..fitting(text, text.len())], text);
		assert_eq!(&text[..fitting(text, text.len() - 1)], "| ü |\n| b |\n");
		// Inside `ü`: no line fits.
		assert_eq!(fitting(text, 3), 0);
	}

	#[test]
	fn busy_samples_blame_the_innermost_own_frame_and_waits_are_not_busy() {
		let names = ["main", "tern::view::style", "core::fmt::write", "memcpy", "__psynch_cvwait"];
		let summary = Summary {
			wall:    Duration::from_secs(5),
			frames:  names
				.iter()
				.map(|n| Frame { function: (*n).into(), module: "tern".into() })
				.collect(),
			threads: vec![Thread {
				name:    MAIN.to_owned(),
				samples: 20,
				busy:    12,
				spans:   Vec::new(),
				stacks:  vec![
					// main → style → fmt::write → memcpy: memcpy's self time,
					// style's blame.
					Stack { frames: vec![0, 1, 2, 3], samples: 12 },
					// Waiting.
					Stack { frames: vec![0, 4], samples: 8 },
				],
			}],
		};
		assert!(waits("__psynch_cvwait"), "the fixture's wait must be one");
		let mut store = store::Store::open(Path::new(":memory:")).unwrap();
		let now = 1_765_800_000_000;
		store.record(now, "b", &summary, None).unwrap();
		let functions = main_functions(store.conn(), &store::day(now)).unwrap();
		assert_eq!(functions.busy, 12);
		let style = functions.times["tern::view::style"];
		assert_eq!((style.own, style.attributed, style.inclusive), (0, 12, 12));
		let memcpy = functions.times["memcpy"];
		assert_eq!((memcpy.own, memcpy.attributed), (12, 0));
		assert!(!functions.times.contains_key("__psynch_cvwait"));
		assert_eq!(functions.times["main"].inclusive, 12);
	}
}

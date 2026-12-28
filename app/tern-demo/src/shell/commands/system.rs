//! Commands about the computer: time, name, running programs.

use std::time::{Duration, Instant};

use jiff::{
	Timestamp, ToSpan, Zoned,
	civil::{Date, Weekday},
	fmt::strtime,
	tz::TimeZone,
};

use super::{Command, Cx, USAGE};
use crate::shell::{
	io::Done,
	keys::Key,
	processes::{self, Process},
	screen::{Screen, fit},
	state::{HOST, USER},
};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "date",
		about:   "print the date and time",
		usage:   "[-u] [+format]",
		options: &[("-u", "In UTC."), ("+format", "As the format says: +%Y-%m-%d, +%H:%M, +%s.")],
		run:     date,
	},
	Command {
		name:    "cal",
		about:   "print a calendar",
		usage:   "[[month] year]",
		options: &[],
		run:     cal,
	},
	Command {
		name:    "sleep",
		about:   "wait",
		usage:   "seconds",
		options: &[("seconds", "May have parts, or end in m or h.")],
		run:     sleep,
	},
	Command {
		name:    "whoami",
		about:   "print your name",
		usage:   "",
		options: &[],
		run:     whoami,
	},
	Command {
		name:    "hostname",
		about:   "print the computer's name",
		usage:   "",
		options: &[],
		run:     hostname,
	},
	Command {
		name:    "uname",
		about:   "print what system this is",
		usage:   "[-amnrsv]",
		options: &[("-a", "All of it.")],
		run:     uname,
	},
	Command {
		name:    "uptime",
		about:   "say how long the computer runs",
		usage:   "",
		options: &[],
		run:     uptime,
	},
	Command {
		name:    "ps",
		about:   "list running programs",
		usage:   "",
		options: &[],
		run:     ps,
	},
	Command {
		name:    "top",
		about:   "watch running programs",
		usage:   "",
		options: &[("q", "Leave.")],
		run:     top,
	},
	Command {
		name:    "kill",
		about:   "stop a running program",
		usage:   "[-signal] pid ...",
		options: &[("-l", "List the signals.")],
		run:     kill,
	},
];

/// Signals by number, as `kill -l` lists them.
const SIGNALS: &[(i32, &str)] = &[(1, "HUP"), (2, "INT"), (3, "QUIT"), (9, "KILL"), (15, "TERM")];

fn date(cx: &mut Cx<'_>) -> Done {
	let mut format = "%a %b %e %H:%M:%S %Z %Y";
	let mut zone = TimeZone::system();
	for arg in cx.args {
		if let Some(text) = arg.strip_prefix('+') {
			format = text;
		} else if arg == "-u" {
			zone = TimeZone::UTC;
		} else {
			return cx.misused("the clock cannot be set");
		}
	}
	match strtime::format(format, &Timestamp::now().to_zoned(zone)) {
		Ok(text) => {
			write!(cx.io, "{text}\n")?;
			Ok(0)
		},
		Err(_) => cx.fail(&format!("bad format: {format}")),
	}
}

fn cal(cx: &mut Cx<'_>) -> Done {
	let today = Zoned::now().date();
	let mut numbers = Vec::new();
	for arg in cx.args {
		match arg.parse::<i16>() {
			Ok(number) if (1..=9999).contains(&number) => numbers.push(number),
			_ => return cx.fail(&format!("not a valid year {arg}")),
		}
	}
	let (year, months) = match numbers.as_slice() {
		[] => (today.year(), today.month()..=today.month()),
		[year] => (*year, 1..=12),
		[month @ 1..=12, year] => (*year, *month as i8..=*month as i8),
		_ => return cx.misused("name a month and a year"),
	};
	let months: Vec<Vec<String>> = months.map(|month| month_rows(year, month, today)).collect();
	/// Columns a month takes, and the gap after it.
	const WIDE: usize = 20;
	const GAP: usize = 2;
	let across = ((cx.io.cols() + GAP) / (WIDE + GAP)).clamp(1, 3);
	for some in months.chunks(across) {
		for row in 0..some.iter().map(Vec::len).max().unwrap_or(0) {
			let mut line = String::new();
			for month in some {
				let text = month.get(row).map_or("", String::as_str);
				line.push_str(text);
				// Today's colors take no room.
				let shown = text.replace("\x1b[7m", "").replace("\x1b[27m", "").len();
				line.push_str(&" ".repeat(WIDE + GAP - shown.min(WIDE)));
			}
			let line = if cx.io.is_screen() {
				line
			} else {
				line.replace("\x1b[7m", "").replace("\x1b[27m", "")
			};
			write!(cx.io, "{}\n", line.trim_end())?;
		}
	}
	Ok(0)
}

/// The rows of a month: its name, the weekdays, the weeks.
fn month_rows(year: i16, month: i8, today: Date) -> Vec<String> {
	let Ok(first) = Date::new(year, month, 1) else {
		return Vec::new();
	};
	let title = first.strftime("%B %Y").to_string();
	let mut rows = vec![format!("{title:^20}"), "Su Mo Tu We Th Fr Sa".to_owned()];
	let mut row = "   ".repeat(usize::from(first.weekday().to_sunday_zero_offset().unsigned_abs()));
	for day in 0..first.days_in_month() {
		let date = first.saturating_add(i64::from(day).days());
		if date == today {
			row.push_str(&format!("\x1b[7m{:>2}\x1b[27m", date.day()));
		} else {
			row.push_str(&format!("{:>2}", date.day()));
		}
		if date.weekday() == Weekday::Saturday {
			rows.push(std::mem::take(&mut row));
		} else {
			row.push(' ');
		}
	}
	rows.push(row);
	rows
}

fn sleep(cx: &mut Cx<'_>) -> Done {
	/// The longest wait: a year.
	const MOST: f64 = 365.0 * 24.0 * 3600.0;
	if cx.args.is_empty() {
		return cx.misused("say how long");
	}
	let mut seconds = 0.0;
	for arg in cx.args {
		let unit = match arg.chars().last() {
			Some('m') => 60.0,
			Some('h') => 3600.0,
			Some('d') => 24.0 * 3600.0,
			_ => 1.0,
		};
		match arg.trim_end_matches(['s', 'm', 'h', 'd']).parse::<f64>() {
			Ok(count) if count >= 0.0 => seconds += count * unit,
			_ => return cx.misused(&format!("invalid time interval: {arg}")),
		}
	}
	cx.io.sleep(Duration::from_secs_f64(seconds.min(MOST)))?;
	Ok(0)
}

fn whoami(cx: &mut Cx<'_>) -> Done {
	write!(cx.io, "{USER}\n")?;
	Ok(0)
}

fn hostname(cx: &mut Cx<'_>) -> Done {
	write!(cx.io, "{HOST}\n")?;
	Ok(0)
}

fn uname(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("amnrsv", "", &[])? else {
		return Ok(USAGE);
	};
	let parts = [
		('s', "Tern"),
		('n', HOST),
		('r', env!("CARGO_PKG_VERSION")),
		('v', "demo computer inside the app"),
		('m', std::env::consts::ARCH),
	];
	let bare = !parts.iter().any(|(flag, _)| options.has(*flag)) && !options.has('a');
	let shown: Vec<&str> = parts
		.into_iter()
		.filter(|(flag, _)| options.has(*flag) || options.has('a') || bare && *flag == 's')
		.map(|(_, text)| text)
		.collect();
	write!(cx.io, "{}\n", shown.join(" "))?;
	Ok(0)
}

/// How long since `then`, as `uptime` words it.
fn lasted(then: Instant) -> String {
	let minutes = then.elapsed().as_secs() / 60;
	match (minutes / 60 / 24, minutes / 60 % 24, minutes % 60) {
		(0, 0, 1) => "1 min".to_owned(),
		(0, 0, minutes) => format!("{minutes} mins"),
		(0, hours, minutes) => format!("{hours}:{minutes:02}"),
		(1, hours, minutes) => format!("1 day, {hours}:{minutes:02}"),
		(days, hours, minutes) => format!("{days} days, {hours}:{minutes:02}"),
	}
}

/// The line `uptime` and `top` show.
fn uptime_line() -> String {
	format!("{}  up {}, 1 user", Zoned::now().strftime("%H:%M"), lasted(processes::started()))
}

fn uptime(cx: &mut Cx<'_>) -> Done {
	write!(cx.io, "{}\n", uptime_line())?;
	Ok(0)
}

/// A running program as a row of `ps`.
fn row(pid: u32, process: &Process) -> String {
	let seconds = process.started.elapsed().as_secs();
	let elapsed = if seconds < 3600 {
		format!("{:02}:{:02}", seconds / 60, seconds % 60)
	} else {
		format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
	};
	let line = process.line.replace('\n', " ");
	format!("{pid:>5} ttys{:03} {elapsed:>8} {line}", process.place)
}

/// The names above the rows of [`row`].
const HEAD: &str = "  PID TTY      ELAPSED CMD";

fn ps(cx: &mut Cx<'_>) -> Done {
	write!(cx.io, "{HEAD}\n")?;
	for (pid, process) in processes::running() {
		write!(cx.io, "{}\n", row(pid, &process))?;
	}
	Ok(0)
}

fn top(cx: &mut Cx<'_>) -> Done {
	/// How often it looks again.
	const EVERY: Duration = Duration::from_secs(1);
	let Some(term) = cx.io.screen() else {
		return ps(cx);
	};
	let screen = Screen::enter(term);
	loop {
		let (cols, height) = screen.size();
		let running = processes::running();
		let shells = running
			.iter()
			.filter(|(_, process)| process.cancel.is_none())
			.count();
		let mut rows = vec![
			uptime_line(),
			format!("Programs: {} total, {shells} shells", running.len()),
			String::new(),
			format!("\x1b[7m{HEAD:<cols$}"),
		];
		// The newest first: what runs now matters most.
		rows.extend(
			running
				.iter()
				.rev()
				.map(|(pid, process)| row(*pid, process)),
		);
		rows.truncate(height.saturating_sub(1));
		for (i, text) in rows.iter_mut().enumerate() {
			let extra = if i == 3 { "\x1b[7m".len() } else { 0 };
			let len = fit(text, cols + extra).len();
			text.truncate(len);
		}
		screen.draw(&rows, "\x1b[2mq leaves", None);
		match term.key_within(EVERY) {
			Some(Key::Char('q' | 'Q') | Key::Ctrl('c') | Key::Escape | Key::Hangup) => return Ok(0),
			_ => cx.io.look()?,
		}
	}
}

fn kill(cx: &mut Cx<'_>) -> Done {
	/// What `kill` sends without a signal.
	const TERM: i32 = 15;
	let mut signal = TERM;
	let mut args = cx.args;
	if let [flag, rest @ ..] = args
		&& let Some(name) = flag.strip_prefix('-')
	{
		if name == "l" {
			let names: Vec<&str> = SIGNALS.iter().map(|(_, name)| *name).collect();
			write!(cx.io, "{}\n", names.join(" "))?;
			return Ok(0);
		}
		args = rest;
		let mut name = name;
		if name == "s" {
			let [value, rest @ ..] = args else {
				return cx.misused("name a signal");
			};
			name = value;
			args = rest;
		}
		let name = name.to_uppercase();
		let name = name.strip_prefix("SIG").unwrap_or(&name);
		let known = SIGNALS
			.iter()
			.find(|(number, known)| *known == name || number.to_string() == name);
		match known {
			Some((number, _)) => signal = *number,
			None => return cx.fail(&format!("unknown signal: SIG{name}")),
		}
	}
	if args.is_empty() {
		return cx.fail("not enough arguments");
	}
	let mut code = 0;
	for arg in args {
		let Ok(pid) = arg.parse::<u32>() else {
			code = cx.fail(&format!("illegal pid: {arg}"))?;
			continue;
		};
		match processes::running()
			.into_iter()
			.find(|(running, _)| *running == pid)
		{
			Some((_, Process { cancel: Some(cancel), .. })) => cancel.send(signal),
			Some(_) => {
				code = cx.fail(&format!("{pid} is a shell: `exit` or closing its tab ends it"))?;
			},
			None => code = cx.fail(&format!("kill {pid} failed: no such process"))?,
		}
	}
	Ok(code)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_month_starts_on_its_weekday() {
		let today = Date::new(2026, 12, 27).unwrap();
		let rows = month_rows(2026, 12, today);
		assert_eq!(rows[2], "       1  2  3  4  5");
		assert_eq!(rows[6], "\x1b[7m27\x1b[27m 28 29 30 31 ");
	}
}

//! How commits and dates are printed: git's named formats, `--format`
//! placeholders, colors, ref names beside a commit, and quoted paths.

use std::fmt::Write as _;

use gix::bstr::{BStr, BString, ByteSlice as _, ByteVec as _};
use jiff::{
	Timestamp,
	civil::DateTime,
	tz::{Offset, TimeZone},
};
use stencil_hash::HashMap;

use super::{
	Res, fatal,
	git::{Commit, Git, Id, Sig},
	refs::Head,
	rev::Shown,
};

/// Ends a color.
pub const RESET: &str = "\x1b[m";
/// The color of a commit's id.
pub const YELLOW: &str = "\x1b[33m";
/// The color of what was removed.
pub const RED: &str = "\x1b[31m";
/// The color of what was added.
pub const GREEN: &str = "\x1b[32m";
/// The color of a hunk's header.
pub const CYAN: &str = "\x1b[36m";
/// The color of a file's header.
pub const BOLD: &str = "\x1b[1m";

/// `text` in `color`, plain when it is empty.
pub fn paint(color: &str, text: impl std::fmt::Display) -> String {
	if color.is_empty() {
		text.to_string()
	} else {
		format!("{color}{text}{RESET}")
	}
}

/// Now, as a commit records it: seconds, and the zone as written.
pub fn now() -> (i64, i32) {
	let now = stencil_time::clock::now();
	(now.as_second(), zone_at(now))
}

/// The zone here at `at`, as written (`+0200` is 200).
fn zone_at(at: Timestamp) -> i32 {
	let minutes = stencil_time::clock::zone().to_offset(at).seconds() / 60;
	minutes / 60 * 100 + minutes % 60
}

/// Reads a date: what git writes, ISO 8601, RFC 2822, and git's words
/// (`yesterday`, `2 weeks ago`).
pub fn parse_date(text: &str) -> Option<(i64, i32)> {
	let text = text.trim();
	let raw = text.strip_prefix('@');
	let (first, rest) = raw
		.unwrap_or(text)
		.split_once(' ')
		.unwrap_or((raw.unwrap_or(text), ""));
	if (raw.is_some() || first.len() >= 9)
		&& let Ok(time) = first.parse::<i64>()
	{
		let zone = if rest.is_empty() {
			zone_at(Timestamp::from_second(time).ok()?)
		} else {
			rest.parse().ok()?
		};
		return Some((time, zone));
	}
	let here = |local: DateTime| -> Option<(i64, i32)> {
		let at = local
			.to_zoned(stencil_time::clock::zone())
			.ok()?
			.timestamp();
		Some((at.as_second(), zone_at(at)))
	};
	let words = text.to_ascii_lowercase().replace(['.', ','], " ");
	let words: Vec<&str> = words.split_whitespace().collect();
	let now = stencil_time::clock::now();
	match words.as_slice() {
		["now" | "today"] => return Some((now.as_second(), zone_at(now))),
		["yesterday"] => return Some((now.as_second() - 86_400, zone_at(now))),
		[count, unit] | [count, unit, "ago"] => {
			let count: Option<i64> = match *count {
				"a" | "an" | "one" | "last" => Some(1),
				"two" => Some(2),
				"three" => Some(3),
				count => count.parse().ok(),
			};
			let seconds = match unit.trim_end_matches('s') {
				"second" | "sec" => Some(1),
				"minute" | "min" => Some(60),
				"hour" => Some(3_600),
				"day" => Some(86_400),
				"week" => Some(7 * 86_400),
				"month" => Some(30 * 86_400),
				"year" => Some(365 * 86_400),
				_ => None,
			};
			if let (Some(count), Some(seconds)) = (count, seconds) {
				let at = now.as_second() - count.checked_mul(seconds)?;
				return Some((at, zone_at(now)));
			}
		},
		_ => {},
	}
	if let Ok(day) = text.parse::<jiff::civil::Date>() {
		let clock = now.to_zoned(stencil_time::clock::zone()).time();
		return here(day.to_datetime(clock));
	}
	for form in [
		"%Y-%m-%d %H:%M:%S %z",
		"%Y-%m-%dT%H:%M:%S%z",
		"%Y-%m-%dT%H:%M:%S%:z",
		"%Y-%m-%d %H:%M:%S%z",
		"%a, %d %b %Y %H:%M:%S %z",
		"%a %b %d %H:%M:%S %Y %z",
		"%Y-%m-%dT%H:%M:%SZ",
	] {
		if form.ends_with('Z') {
			if let Ok(at) = DateTime::strptime(form, text) {
				return Some((at.to_zoned(TimeZone::UTC).ok()?.timestamp().as_second(), 0));
			}
		} else if let Ok(parts) = jiff::fmt::strtime::parse(form, text)
			&& let (Ok(local), Some(offset)) = (parts.to_datetime(), parts.offset())
		{
			let at = offset.to_timestamp(local).ok()?.as_second();
			let minutes = offset.seconds() / 60;
			return Some((at, minutes / 60 * 100 + minutes % 60));
		}
	}
	for form in [
		"%Y-%m-%d %H:%M:%S",
		"%Y-%m-%dT%H:%M:%S",
		"%Y-%m-%d %H:%M",
		"%Y-%m-%dT%H:%M",
		"%a %b %d %H:%M:%S %Y",
	] {
		if let Ok(at) = DateTime::strptime(form, text) {
			return here(at);
		}
	}
	None
}

/// How a date is printed (`--date`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DateMode {
	/// `Thu Apr 7 15:13:13 2005 -0700`.
	Default,
	Iso,
	IsoStrict,
	Rfc,
	Short,
	Relative,
	Unix,
	Raw,
	/// A `strftime` format.
	Custom(String),
	/// Another mode in the zone here.
	Local(Box<Self>),
}

impl DateMode {
	/// Reads `--date=<text>`.
	pub fn parse(text: &str) -> Res<Self> {
		if let Some(form) = text.strip_prefix("format-local:") {
			return Ok(Self::Local(Box::new(Self::Custom(form.to_owned()))));
		}
		if let Some(form) = text.strip_prefix("format:") {
			return Ok(Self::Custom(form.to_owned()));
		}
		if let Some(mode) = text.strip_suffix("-local") {
			return Ok(Self::Local(Box::new(Self::parse(mode)?)));
		}
		Ok(match text {
			"default" | "normal" | "human" => Self::Default,
			"local" => Self::Local(Box::new(Self::Default)),
			"iso" | "iso8601" => Self::Iso,
			"iso-strict" | "iso8601-strict" => Self::IsoStrict,
			"rfc" | "rfc2822" => Self::Rfc,
			"short" => Self::Short,
			"relative" => Self::Relative,
			"unix" => Self::Unix,
			"raw" => Self::Raw,
			other => return Err(fatal(format_args!("unknown date format {other}"))),
		})
	}

	/// The date of `sig`.
	pub fn show(&self, sig: &Sig) -> String {
		self.at(sig.time, sig.offset(), false)
	}

	fn at(&self, time: i64, offset: i32, local: bool) -> String {
		let form = match self {
			Self::Local(mode) => {
				let offset = Timestamp::from_second(time)
					.map_or(0, |at| stencil_time::clock::zone().to_offset(at).seconds());
				return mode.at(time, offset, true);
			},
			Self::Relative => return relative(time),
			Self::Unix => return time.to_string(),
			Self::Raw => {
				let minutes = offset / 60;
				let sign = if minutes < 0 { '-' } else { '+' };
				let minutes = minutes.abs();
				return format!("{time} {sign}{:02}{:02}", minutes / 60, minutes % 60);
			},
			Self::Default if local => "%a %b %-d %H:%M:%S %Y",
			Self::Default => "%a %b %-d %H:%M:%S %Y %z",
			Self::Iso => "%Y-%m-%d %H:%M:%S %z",
			Self::IsoStrict if offset == 0 => "%Y-%m-%dT%H:%M:%SZ",
			Self::IsoStrict => "%Y-%m-%dT%H:%M:%S%:z",
			Self::Rfc => "%a, %-d %b %Y %H:%M:%S %z",
			Self::Short => "%Y-%m-%d",
			Self::Custom(form) => form,
		};
		let Some(at) = Timestamp::from_second(time)
			.ok()
			.zip(Offset::from_seconds(offset).ok())
			.map(|(at, offset)| at.to_zoned(TimeZone::fixed(offset)))
		else {
			return String::from("Thu Jan 1 00:00:00 1970 +0000");
		};
		jiff::fmt::strtime::format(form, &at).unwrap_or_else(|_| form.to_owned())
	}
}

/// How long ago `time` was, in git's words.
fn relative(time: i64) -> String {
	let ago =
		|count: i64, unit: &str| format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" });
	let seconds = stencil_time::clock::now().as_second() - time;
	if seconds < 0 {
		return String::from("in the future");
	}
	if seconds < 90 {
		return ago(seconds, "second");
	}
	let minutes = (seconds + 30) / 60;
	if minutes < 90 {
		return ago(minutes, "minute");
	}
	let hours = (minutes + 30) / 60;
	if hours < 36 {
		return ago(hours, "hour");
	}
	let days = (hours + 12) / 24;
	if days < 14 {
		return ago(days, "day");
	}
	if days < 70 {
		return ago((days + 3) / 7, "week");
	}
	if days < 365 {
		return ago((days + 15) / 30, "month");
	}
	if days < 1825 {
		let months = (days * 12 * 2 + 365) / (365 * 2);
		let (years, months) = (months / 12, months % 12);
		if months > 0 {
			return format!(
				"{years} year{}, {}",
				if years == 1 { "" } else { "s" },
				ago(months, "month")
			);
		}
		return ago(years, "year");
	}
	ago((days + 183) / 365, "year")
}

/// The first paragraph of `message` on one line.
pub fn subject(message: &BStr) -> BString {
	let mut subject = BString::default();
	for line in message.lines().skip_while(|line| line.trim().is_empty()) {
		let line = line.trim_end();
		if line.is_empty() {
			break;
		}
		if !subject.is_empty() {
			subject.push(b' ');
		}
		subject.extend_from_slice(line);
	}
	subject
}

/// `message` past its first paragraph and the blank lines after it.
pub fn body(message: &BStr) -> &BStr {
	let mut rest = message.as_bytes();
	let mut next = |blank: bool| {
		while !rest.is_empty() {
			let end = rest.find_byte(b'\n').map_or(rest.len(), |at| at + 1);
			if rest[..end].trim().is_empty() != blank {
				break;
			}
			rest = &rest[end..];
		}
	};
	next(true);
	next(false);
	next(true);
	rest.as_bstr()
}

/// `path` as git prints it: quoted when it holds what a terminal or a parser
/// would trip over.
pub fn quoted(git: &Git<'_>, path: &BStr) -> BString {
	quote_path(path, git.config.bool("core.quotepath", true))
}

/// [`quoted`]; `high`: bytes past ASCII count too.
pub fn quote_path(path: &BStr, high: bool) -> BString {
	let odd = |b: u8| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || high && b >= 0x80;
	if !path.iter().any(|&b| odd(b)) {
		return path.to_owned();
	}
	let mut text = BString::from("\"");
	for &b in path.iter() {
		match b {
			b'\n' => text.push_str("\\n"),
			b'\t' => text.push_str("\\t"),
			b'\r' => text.push_str("\\r"),
			7 => text.push_str("\\a"),
			8 => text.push_str("\\b"),
			11 => text.push_str("\\v"),
			12 => text.push_str("\\f"),
			b'"' => text.push_str("\\\""),
			b'\\' => text.push_str("\\\\"),
			b if odd(b) => text.push_str(format!("\\{b:03o}")),
			b => text.push(b),
		}
	}
	text.push(b'"');
	text
}

/// [`quoted`] from the directory the command runs in.
pub fn relative_path(git: &Git<'_>, path: &BStr) -> BString {
	let mut from = git.prefix.as_bytes();
	let mut to = path.as_bytes();
	if from.is_empty() {
		return quoted(git, path);
	}
	while let Some(slash) = from.find_byte(b'/')
		&& to.len() > slash
		&& to[..=slash] == from[..=slash]
	{
		to = &to[slash + 1..];
		from = &from[slash + 1..];
	}
	let mut text = BString::from("../".repeat(from.find_iter("/").count()));
	text.extend_from_slice(to);
	if text.is_empty() {
		text.push_str("./");
	}
	quoted(git, text.as_bstr())
}

/// The refs at each commit, as the log shows them.
pub struct Decorations {
	at:    HashMap<Id, Vec<(Kind, String)>>,
	/// Full names (`--decorate=full`).
	color: bool,
}

/// What a name beside a commit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	Head,
	/// `HEAD`, on the branch named.
	Current,
	Branch,
	Remote,
	Tag,
	Stash,
}

impl Kind {
	const fn color(self) -> &'static str {
		match self {
			Self::Head | Self::Current => "\x1b[1;36m",
			Self::Branch => "\x1b[1;32m",
			Self::Remote => "\x1b[1;31m",
			Self::Tag => "\x1b[1;33m",
			Self::Stash => "\x1b[1;35m",
		}
	}
}

impl Decorations {
	/// Reads every ref; `full` keeps whole names.
	pub fn new(git: &Git<'_>, full: bool, color: bool) -> Res<Self> {
		let mut at: HashMap<Id, Vec<(Kind, String)>> = HashMap::default();
		let head = git.head()?;
		let current = match &head {
			Head::Branch { name, id: Some(id) } => {
				let shown = if full {
					name
				} else {
					name.strip_prefix("refs/heads/").unwrap_or(name)
				};
				at.entry(*id)
					.or_default()
					.push((Kind::Current, shown.to_owned()));
				Some(name.clone())
			},
			Head::Branch { .. } => None,
			Head::Detached(id) => {
				at.entry(*id)
					.or_default()
					.push((Kind::Head, String::from("HEAD")));
				None
			},
		};
		for r in git.refs("refs/")?.into_iter().rev() {
			let (kind, short) = if let Some(name) = r.name.strip_prefix("refs/heads/") {
				if current.as_ref() == Some(&r.name) {
					continue;
				}
				(Kind::Branch, name)
			} else if let Some(name) = r.name.strip_prefix("refs/remotes/") {
				(Kind::Remote, name)
			} else if let Some(name) = r.name.strip_prefix("refs/tags/") {
				(Kind::Tag, name)
			} else if r.name == "refs/stash" {
				(Kind::Stash, "refs/stash")
			} else {
				continue;
			};
			let shown = if full { r.name.as_str() } else { short };
			let (_, id) = git.peel(r.id)?;
			at.entry(id).or_default().push((kind, shown.to_owned()));
		}
		Ok(Self { at, color })
	}

	/// ` (HEAD -> main, tag: v1)`, or nothing.
	pub fn wrapped(&self, id: Id) -> String {
		self.list(id, " (", ")")
	}

	/// The names of `id` between `open` and `close`; nothing without any.
	fn list(&self, id: Id, open: &str, close: &str) -> String {
		let Some(names) = self.at.get(&id) else {
			return String::new();
		};
		let paint = |color: &str, text: &str| {
			if self.color && !text.is_empty() {
				format!("{color}{text}{RESET}")
			} else {
				text.to_owned()
			}
		};
		let mut text = paint(YELLOW, open);
		for (at, (kind, name)) in names.iter().enumerate() {
			if at > 0 {
				text += &paint(YELLOW, ", ");
			}
			match kind {
				Kind::Current => {
					text += &paint(kind.color(), "HEAD");
					text += &paint(YELLOW, " -> ");
					text += &paint(Kind::Branch.color(), name);
				},
				Kind::Tag => {
					text += &paint(kind.color(), "tag: ");
					text += &paint(kind.color(), name);
				},
				_ => text += &paint(kind.color(), name),
			}
		}
		text += &paint(YELLOW, close);
		text
	}
}

/// How a commit is printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pretty {
	Oneline,
	Short,
	Medium,
	Full,
	Fuller,
	Reference,
	Raw,
	Mail,
	/// `--format=<placeholders>`; `ends`: each ends in a newline
	/// (`tformat:`) rather than standing between two.
	User {
		form: String,
		ends: bool,
	},
}

impl Pretty {
	/// Reads `--format=<text>` or `--pretty=<text>`.
	pub fn parse(git: &Git<'_>, text: &str) -> Res<Self> {
		if let Some(form) = text.strip_prefix("format:") {
			return Ok(Self::User { form: form.to_owned(), ends: false });
		}
		if let Some(form) = text.strip_prefix("tformat:") {
			return Ok(Self::User { form: form.to_owned(), ends: true });
		}
		if text.contains('%') {
			return Ok(Self::User { form: text.to_owned(), ends: true });
		}
		Ok(match text {
			"oneline" => Self::Oneline,
			"short" => Self::Short,
			"" | "medium" => Self::Medium,
			"full" => Self::Full,
			"fuller" => Self::Fuller,
			"reference" => Self::Reference,
			"raw" => Self::Raw,
			"email" | "mboxrd" => Self::Mail,
			name => match git.config.get(&format!("pretty.{name}")) {
				Some(form) if form != name => return Self::parse(git, &form.to_owned()),
				_ => return Err(fatal(format_args!("invalid --pretty format: {name}"))),
			},
		})
	}
}

/// Everything a commit's text depends on besides the commit.
pub struct Style<'g> {
	pub git:     &'g Git<'g>,
	pub pretty:  Pretty,
	/// `None`: the format's own.
	pub date:    Option<DateMode>,
	/// Ids in full, or at least so many digits.
	pub abbrev:  Option<usize>,
	/// Whether ids are shortened where the format lets them be.
	pub short:   bool,
	pub refs:    Option<Decorations>,
	pub color:   bool,
	/// `<`, `>` and `=` before commits of a symmetric range.
	pub marks:   bool,
	/// Parents after the id (`--parents`).
	pub parents: bool,
}

impl<'g> Style<'g> {
	/// The plain medium style.
	pub const fn new(git: &'g Git<'g>) -> Self {
		Self {
			git,
			pretty: Pretty::Medium,
			date: None,
			abbrev: None,
			short: false,
			refs: None,
			color: false,
			marks: false,
			parents: false,
		}
	}

	/// `id` as the style prints ids.
	fn id(&self, id: Id) -> String {
		if self.short {
			self.git.short_to(id, self.abbrev)
		} else {
			id.to_string()
		}
	}

	/// The id line's rest: mark, id, parents and refs.
	fn head(&self, shown: &Shown) -> String {
		let commit = &shown.commit;
		let mut text = String::new();
		if self.marks {
			text.push(shown.mark);
			if self.pretty != Pretty::Oneline {
				text.push(' ');
			} else if !self.short {
				// `rev-list --left-right` sets the mark against the id.
			} else {
				text.push(' ');
			}
		}
		text += &self.id(commit.id);
		if self.parents {
			for parent in &shown.parents {
				let _ = write!(text, " {}", self.id(*parent));
			}
		}
		let color = if self.color { YELLOW } else { "" };
		if self.pretty == Pretty::Oneline {
			text = paint(color, text);
		} else {
			text = paint(color, format_args!("commit {text}"));
		}
		if let Some(refs) = &self.refs {
			text += &refs.wrapped(commit.id);
		}
		text
	}

	/// The commit as printed; ends in a newline but for [`Pretty::User`]
	/// (whose lines the caller ends).
	pub fn commit(&self, shown: &Shown, reflog: Option<&ReflogName<'_>>) -> Res<Vec<u8>> {
		let commit = &*shown.commit;
		let mode = |own: DateMode| self.date.clone().unwrap_or(own);
		let mut text = Vec::new();
		match &self.pretty {
			Pretty::User { form, .. } => {
				return self.user(form, shown, reflog);
			},
			Pretty::Reference => {
				let subject = commit.subject();
				text.extend_from_slice(
					format!(
						"{} ({subject}, {})\n",
						paint(
							if self.color { YELLOW } else { "" },
							self.git.short_to(commit.id, self.abbrev)
						),
						mode(DateMode::Short).show(&commit.author)
					)
					.as_bytes(),
				);
				return Ok(text);
			},
			Pretty::Oneline => {
				text.extend_from_slice(self.head(shown).as_bytes());
				text.push(b' ');
				if let Some(reflog) = reflog {
					text
						.extend_from_slice(format!("{}: {}", reflog.selector, reflog.message).as_bytes());
				} else {
					text.extend_from_slice(&commit.subject());
				}
				text.push(b'\n');
				return Ok(text);
			},
			Pretty::Mail => {
				text.extend_from_slice(
					format!("From {} Mon Sep 17 00:00:00 2001\n", commit.id).as_bytes(),
				);
				let name = mail_name(commit.author.name.as_bstr());
				text.extend_from_slice(format!("From: {name} <{}>\n", commit.author.email).as_bytes());
				text.extend_from_slice(
					format!("Date: {}\n", DateMode::Rfc.show(&commit.author)).as_bytes(),
				);
				let subject = mail_subject(commit.subject().as_bstr());
				text.extend_from_slice(format!("Subject: [PATCH] {subject}\n").as_bytes());
				if !commit.message.is_ascii() {
					text.extend_from_slice(
						b"MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\n\
						  Content-Transfer-Encoding: 8bit\n",
					);
				}
				text.push(b'\n');
				let body = body(commit.message.as_bstr()).trim_end();
				if !body.is_empty() {
					text.extend_from_slice(body);
					text.push(b'\n');
				}
				return Ok(text);
			},
			_ => {},
		}
		text.extend_from_slice(self.head(shown).as_bytes());
		text.push(b'\n');
		if let Some(reflog) = reflog {
			text.extend_from_slice(
				format!(
					"Reflog: {} ({} <{}>)\nReflog message: {}\n",
					reflog.selector, reflog.who.name, reflog.who.email, reflog.message
				)
				.as_bytes(),
			);
		}
		if self.pretty == Pretty::Raw {
			let mut raw = format!("tree {}\n", commit.tree);
			for parent in &commit.parents {
				let _ = writeln!(raw, "parent {parent}");
			}
			let _ = write!(raw, "author {}\ncommitter {}\n", commit.author, commit.committer);
			text.extend_from_slice(raw.as_bytes());
		} else {
			if commit.parents.len() > 1 {
				let parents: Vec<String> = commit
					.parents
					.iter()
					.map(|parent| self.git.short_to(*parent, self.abbrev))
					.collect();
				text.extend_from_slice(format!("Merge: {}\n", parents.join(" ")).as_bytes());
			}
			let (a, c) = (&commit.author, &commit.committer);
			let lines = match self.pretty {
				Pretty::Short => format!("Author: {} <{}>\n", a.name, a.email),
				Pretty::Full => {
					format!("Author: {} <{}>\nCommit: {} <{}>\n", a.name, a.email, c.name, c.email)
				},
				Pretty::Fuller => format!(
					"Author:     {} <{}>\nAuthorDate: {}\nCommit:     {} <{}>\nCommitDate: {}\n",
					a.name,
					a.email,
					mode(DateMode::Default).show(a),
					c.name,
					c.email,
					mode(DateMode::Default).show(c)
				),
				_ => format!(
					"Author: {} <{}>\nDate:   {}\n",
					a.name,
					a.email,
					mode(DateMode::Default).show(a)
				),
			};
			text.extend_from_slice(lines.as_bytes());
		}
		text.push(b'\n');
		let mut any = false;
		for line in commit.message.lines() {
			let line = line.trim_end();
			if line.is_empty() {
				if !any {
					continue;
				}
				if self.pretty == Pretty::Short {
					break;
				}
			}
			any = true;
			text.extend_from_slice(b"    ");
			if self.pretty == Pretty::Raw || self.pretty == Pretty::Short {
				text.extend_from_slice(line);
			} else {
				tabs(&mut text, line);
			}
			text.push(b'\n');
		}
		// Blank lines at the end say nothing.
		text.truncate(text.trim_end().len());
		text.push(b'\n');
		Ok(text)
	}

	/// `form` with its placeholders filled in.
	fn user(&self, form: &str, shown: &Shown, reflog: Option<&ReflogName<'_>>) -> Res<Vec<u8>> {
		let commit = &*shown.commit;
		let mut text: Vec<u8> = Vec::new();
		let mut auto = false;
		// `%<(N)`: how the next placeholder is padded.
		let mut pad: Option<(char, usize, Option<&str>)> = None;
		let mut rest = form;
		while let Some(at) = rest.find('%') {
			text.extend_from_slice(rest[..at].as_bytes());
			rest = &rest[at + 1..];
			let mut filled: Vec<u8> = Vec::new();
			let Some(c) = rest.chars().next() else {
				text.push(b'%');
				break;
			};
			if matches!(c, '<' | '>')
				&& let Some((spec, after)) = rest[1..]
					.strip_prefix('(')
					.and_then(|spec| spec.split_once(')'))
			{
				let (count, cut) = spec
					.split_once(',')
					.map_or((spec, None), |(n, cut)| (n, Some(cut)));
				if let Ok(count) = count.trim().parse() {
					pad = Some((c, count, cut));
					rest = after;
					continue;
				}
			}
			// `% x`, `%+x`, `%-x`: space, newline or none before what is there.
			let (lead, name) = match c {
				' ' | '+' | '-' => (Some(c), &rest[1..]),
				_ => (None, rest),
			};
			let used = self.placeholder(name, commit, shown, reflog, &mut auto, &mut filled)?;
			if used == 0 {
				// Not a placeholder: printed as it is.
				text.push(b'%');
				continue;
			}
			rest = &name[used..];
			match lead {
				Some(' ') if !filled.is_empty() => text.push(b' '),
				Some('+') if !filled.is_empty() => text.push(b'\n'),
				Some('-') if filled.is_empty() => {
					while text.last() == Some(&b'\n') {
						text.pop();
					}
				},
				_ => {},
			}
			if let Some((side, count, cut)) = pad.take() {
				let mut value = filled.to_str_lossy().into_owned();
				let mut width = value.chars().count();
				if width > count
					&& let Some(cut) = cut
				{
					let keep = count.saturating_sub(2);
					let chars: Vec<char> = value.chars().collect();
					value = match cut {
						"ltrunc" => format!("..{}", chars[width - keep..].iter().collect::<String>()),
						"mtrunc" => format!(
							"{}..{}",
							chars[..keep / 2].iter().collect::<String>(),
							chars[width - (keep - keep / 2)..]
								.iter()
								.collect::<String>()
						),
						_ => format!("{}..", chars[..keep].iter().collect::<String>()),
					};
					width = value.chars().count();
				}
				let blank = " ".repeat(count.saturating_sub(width));
				value = if side == '<' {
					value + &blank
				} else {
					blank + &value
				};
				filled = value.into_bytes();
			}
			text.extend_from_slice(&filled);
		}
		text.extend_from_slice(rest.as_bytes());
		Ok(text)
	}

	/// Appends what the placeholder at the start of `name` stands for to
	/// `text`; how much of `name` it took (0: it is none).
	#[expect(clippy::too_many_lines, reason = "one table")]
	fn placeholder(
		&self,
		name: &str,
		commit: &Commit,
		shown: &Shown,
		reflog: Option<&ReflogName<'_>>,
		auto: &mut bool,
		text: &mut Vec<u8>,
	) -> Res<usize> {
		let git = self.git;
		let mut chars = name.chars();
		let (Some(first), second) = (chars.next(), chars.next()) else {
			return Ok(0);
		};
		let mut add = |value: &[u8]| text.extend_from_slice(value);
		let ids = |ids: &[Id], short: bool| -> String {
			ids.iter()
				.map(|id| {
					if short {
						git.short_to(*id, self.abbrev)
					} else {
						id.to_string()
					}
				})
				.collect::<Vec<_>>()
				.join(" ")
		};
		let autocolor = |auto: bool, color: &str, value: String| {
			if auto && self.color {
				paint(color, value)
			} else {
				value
			}
		};
		match first {
			'%' => add(b"%"),
			'n' => add(b"\n"),
			'x' => {
				let Some(byte) = name
					.get(1..3)
					.and_then(|hex| u8::from_str_radix(hex, 16).ok())
				else {
					return Ok(0);
				};
				add(&[byte]);
				return Ok(3);
			},
			'H' => add(autocolor(*auto, YELLOW, commit.id.to_string()).as_bytes()),
			'h' => add(autocolor(*auto, YELLOW, git.short_to(commit.id, self.abbrev)).as_bytes()),
			'T' => add(commit.tree.to_string().as_bytes()),
			't' => add(git.short_to(commit.tree, self.abbrev).as_bytes()),
			'P' => add(ids(&commit.parents, false).as_bytes()),
			'p' => add(ids(&commit.parents, true).as_bytes()),
			's' => add(&commit.subject()),
			'f' => add(slug(commit.subject().as_bstr()).as_bytes()),
			'b' => add(body(commit.message.as_bstr())),
			'B' => add(&commit.message),
			'e' | 'N' => {},
			'm' => add(&[shown.mark as u8]),
			'S' => {},
			'd' | 'D' => {
				let own;
				let refs = match &self.refs {
					Some(refs) => refs,
					None => {
						own = Decorations::new(git, false, false)?;
						&own
					},
				};
				let refs = Decorations { at: HashMap::default(), color: refs.color && *auto }
					.with(refs, commit.id);
				add(
					if first == 'd' {
						refs.wrapped(commit.id)
					} else {
						refs.list(commit.id, "", "")
					}
					.as_bytes(),
				);
			},
			'a' | 'c' => {
				let sig = if first == 'a' {
					&commit.author
				} else {
					&commit.committer
				};
				let default = || self.date.clone().unwrap_or(DateMode::Default);
				let value = match second {
					Some('n' | 'N') => sig.name.to_string(),
					Some('e' | 'E') => sig.email.to_string(),
					Some('l' | 'L') => sig
						.email
						.to_string()
						.split('@')
						.next()
						.unwrap_or_default()
						.to_owned(),
					Some('d') => default().show(sig),
					Some('D') => DateMode::Rfc.show(sig),
					Some('r') => DateMode::Relative.show(sig),
					Some('t') => sig.time.to_string(),
					Some('i') => DateMode::Iso.show(sig),
					Some('I') => DateMode::IsoStrict.show(sig),
					Some('s') => DateMode::Short.show(sig),
					Some('h') => DateMode::Default.show(sig),
					_ => return Ok(0),
				};
				add(value.as_bytes());
				return Ok(2);
			},
			'g' => {
				let Some(reflog) = reflog else {
					return Ok(if matches!(second, Some('d' | 'D' | 's' | 'n' | 'N' | 'e' | 'E')) {
						2
					} else {
						0
					});
				};
				let value = match second {
					Some('d') => reflog.selector.clone(),
					Some('D') => reflog.full.clone(),
					Some('s') => reflog.message.to_owned(),
					Some('n' | 'N') => reflog.who.name.to_string(),
					Some('e' | 'E') => reflog.who.email.to_string(),
					_ => return Ok(0),
				};
				add(value.as_bytes());
				return Ok(2);
			},
			// No signatures here.
			'G' => {
				match second {
					Some('?') => add(b"N"),
					Some('G' | 'S' | 'K' | 'F' | 'P') => {},
					Some('T') => add(b"undefined"),
					_ => return Ok(0),
				}
				return Ok(2);
			},
			'C' => {
				if let Some(spec) = name[1..].strip_prefix('(') {
					let Some(end) = spec.find(')') else {
						return Ok(0);
					};
					let mut word = &spec[..end];
					*auto = word == "auto";
					if *auto {
						return Ok(end + 3);
					}
					let mut on = self.color;
					if let Some(forced) = word.strip_prefix("always,") {
						(word, on) = (forced, true);
					} else if let Some(asked) = word.strip_prefix("auto,") {
						word = asked;
					}
					let code = color(word)
						.ok_or_else(|| fatal(format_args!("unable to parse --pretty format")))?;
					if on {
						add(code.as_bytes());
					}
					return Ok(end + 3);
				}
				for (word, code) in
					[("red", RED), ("green", GREEN), ("blue", "\x1b[34m"), ("reset", RESET)]
				{
					if name[1..].starts_with(word) {
						if self.color {
							add(code.as_bytes());
						}
						return Ok(1 + word.len());
					}
				}
				return Ok(0);
			},
			'w' => {
				let Some(end) = name[1..].strip_prefix('(').and_then(|spec| spec.find(')')) else {
					return Ok(0);
				};
				return Err(fatal(format_args!("this git does not wrap lines: %{}", &name[..end + 3])));
			},
			_ => return Ok(0),
		}
		Ok(first.len_utf8())
	}
}

impl Decorations {
	/// These settings over `other`'s names of `id`.
	fn with(mut self, other: &Self, id: Id) -> Self {
		if let Some(names) = other.at.get(&id) {
			self.at.insert(id, names.clone());
		}
		self
	}
}

/// A reflog entry beside its commit.
pub struct ReflogName<'a> {
	/// `HEAD@{0}`.
	pub selector: String,
	/// `refs/heads/main@{0}`.
	pub full:     String,
	pub message:  &'a str,
	pub who:      &'a Sig,
}

/// The escape of a color as the configuration names it (`bold red`), `None`
/// when it is none.
pub fn color(words: &str) -> Option<String> {
	const NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
	let mut codes: Vec<String> = Vec::new();
	let mut colors = 0;
	for word in words.split_whitespace() {
		let attribute = match word {
			"reset" => return Some(RESET.to_owned()),
			"normal" | "default" => {
				colors += 1;
				continue;
			},
			"bold" => Some(1),
			"dim" => Some(2),
			"italic" => Some(3),
			"ul" => Some(4),
			"blink" => Some(5),
			"reverse" => Some(7),
			"strike" => Some(9),
			"nobold" | "nodim" => Some(22),
			"noul" => Some(24),
			_ => None,
		};
		if let Some(attribute) = attribute {
			codes.push(attribute.to_string());
			continue;
		}
		let base = if colors == 0 { 30 } else { 40 };
		let (name, base) = match word.strip_prefix("bright") {
			Some(name) => (name, base + 60),
			None => (word, base),
		};
		if let Some(at) = NAMES.iter().position(|known| *known == name) {
			codes.push((base + at).to_string());
		} else if let Some(hex) = word.strip_prefix('#').filter(|hex| hex.len() == 6) {
			let rgb = u32::from_str_radix(hex, 16).ok()?;
			let lead = if colors == 0 { 38 } else { 48 };
			codes.push(format!("{lead};2;{};{};{}", rgb >> 16, rgb >> 8 & 0xff, rgb & 0xff));
		} else {
			let index: u8 = word.parse().ok()?;
			let lead = if colors == 0 { 38 } else { 48 };
			codes.push(format!("{lead};5;{index}"));
		}
		colors += 1;
	}
	Some(if codes.is_empty() {
		String::new()
	} else {
		format!("\x1b[{}m", codes.join(";"))
	})
}

/// Appends `line` with its tabs as spaces, eight to a stop.
fn tabs(text: &mut Vec<u8>, line: &[u8]) {
	let mut column = 0;
	for c in line.chars() {
		if c == '\t' {
			let count = 8 - column % 8;
			text.extend(std::iter::repeat_n(b' ', count));
			column += count;
		} else {
			text.push_char(c);
			column += 1;
		}
	}
}

/// `subject` as a file name (`%f`, `format-patch`).
pub fn slug(subject: &BStr) -> String {
	let mut name = String::new();
	let mut gap = false;
	for &b in subject.iter() {
		if b.is_ascii_alphanumeric() || b == b'.' || b == b'_' {
			if b == b'.' && name.ends_with('.') {
				continue;
			}
			if gap && !name.is_empty() {
				name.push('-');
			}
			gap = false;
			name.push(char::from(b));
		} else {
			gap = true;
		}
	}
	name.trim_end_matches(['.', '-']).to_owned()
}

/// A name in a mail header, quoted or encoded as it needs.
fn mail_name(name: &BStr) -> String {
	let text = name.to_string();
	if !text.is_ascii() {
		return encoded(&text);
	}
	if text.contains(['(', ')', '<', '>', '[', ']', ':', ';', '@', '\\', ',', '.', '"']) {
		return format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
	}
	text
}

/// A subject in a mail header, folded at 78 columns or encoded.
fn mail_subject(subject: &BStr) -> String {
	let text = subject.to_string();
	if !text.is_ascii() {
		return encoded(&text);
	}
	let mut folded = String::new();
	let mut column = "Subject: [PATCH] ".len();
	for (at, word) in text.split(' ').enumerate() {
		if at > 0 {
			if column + 1 + word.len() > 78 {
				folded.push('\n');
				column = 0;
			}
			folded.push(' ');
			column += 1;
		}
		folded.push_str(word);
		column += word.len();
	}
	folded
}

/// `text` as RFC 2047 quoted-printable words.
fn encoded(text: &str) -> String {
	const LEAD: &str = "=?UTF-8?q?";
	let mut out = String::from(LEAD);
	let mut column = LEAD.len();
	for c in text.chars() {
		let mut buffer = [0; 4];
		let bytes = c.encode_utf8(&mut buffer).as_bytes();
		let plain = c.is_ascii_alphanumeric() || "!*+-/".contains(c);
		let word = if plain {
			c.to_string()
		} else {
			bytes.iter().map(|b| format!("={b:02X}")).collect()
		};
		if column + word.len() + 2 > 76 {
			out.push_str("?=\n ");
			out.push_str(LEAD);
			column = LEAD.len() + 1;
		}
		column += word.len();
		out.push_str(&word);
	}
	out.push_str("?=");
	out
}

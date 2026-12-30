//! Carly's workspace: plain Markdown files she reads at the start of every
//! conversation and writes as she learns, as openclaw's agents do.
//!
//! - `SOUL.md`: who Carly is (persona, tone, boundaries); hers to evolve.
//! - `USER.md`: stable facts and preferences about the user; her voice reads it
//!   too, each time it starts.
//! - `MEMORY.md`: durable facts and decisions, curated and short.
//! - `memory/YYYY-MM-DD.md`: the daily notes, running context; today's and
//!   yesterday's load with the rest.
//! - `HEARTBEAT.md`: the checklist the heartbeat follows; one without a task in
//!   it (only headings, comments and blank lines) skips the beat.
//!
//! [`Workspace::ensure`] seeds the missing files from templates; nothing
//! else creates files except Carly's own writes ([`Workspace::write`]).
//! Reads and writes stay inside the workspace: a path that leaves it is an
//! error, never followed.

use std::{
	fmt::Write as _,
	fs, io,
	path::{Component, Path, PathBuf},
};

use jiff::{Zoned, civil::Date};

/// Who Carly is.
pub const SOUL: &str = "SOUL.md";
/// What Carly knows about the user.
pub const USER: &str = "USER.md";
/// Durable memory.
pub const MEMORY: &str = "MEMORY.md";
/// The heartbeat's checklist.
pub const HEARTBEAT: &str = "HEARTBEAT.md";
/// The daily notes' folder.
pub const DAILY: &str = "memory";

/// Most characters of one file a conversation starts with; the rest stays on
/// disk for `memory_get`.
pub const FILE_BUDGET: usize = 12_000;

/// Most characters of `USER.md` the realtime voice starts with: its
/// instructions stay short enough that the built-in rules still count.
pub const VOICE_BUDGET: usize = 4_000;

/// Most hits [`Workspace::search`] returns.
pub const MAX_HITS: usize = 40;

/// The files [`Workspace::ensure`] seeds, with their templates.
const SEEDS: &[(&str, &str)] = &[
	(SOUL, include_str!("../templates/SOUL.md")),
	(USER, include_str!("../templates/USER.md")),
	(MEMORY, include_str!("../templates/MEMORY.md")),
	(HEARTBEAT, include_str!("../templates/HEARTBEAT.md")),
];

/// A file Carly writes with `memory_write`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
	/// Today's daily note (appended as a timed bullet).
	Daily,
	/// `MEMORY.md`.
	Memory,
	/// `USER.md`.
	User,
	/// `SOUL.md`.
	Soul,
	/// `HEARTBEAT.md`.
	Heartbeat,
}

impl Target {
	/// The target `memory_write` names (`daily`, `MEMORY.md`, `memory`, …).
	pub fn named(name: &str) -> Option<Self> {
		Some(
			match name
				.trim()
				.trim_end_matches(".md")
				.to_ascii_lowercase()
				.as_str()
			{
				"daily" | "today" => Self::Daily,
				"memory" => Self::Memory,
				"user" => Self::User,
				"soul" => Self::Soul,
				"heartbeat" => Self::Heartbeat,
				_ => return None,
			},
		)
	}
}

/// How a write changes its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Adds the text at the end.
	Append,
	/// Replaces the whole file.
	Replace,
}

/// One line [`Workspace::search`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
	/// The file, relative to the workspace (`memory/2026-10-03.md`).
	pub path: String,
	/// Its 1-based line.
	pub line: usize,
	/// The line's text, trimmed.
	pub text: String,
}

/// The workspace folder.
#[derive(Clone, Debug)]
pub struct Workspace {
	/// Its root.
	root: PathBuf,
}

impl Workspace {
	/// The workspace at `root` (nothing is read or created yet).
	pub const fn new(root: PathBuf) -> Self {
		Self { root }
	}

	/// Its folder.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// Creates the folder and seeds every missing file from its template.
	pub fn ensure(&self) -> io::Result<()> {
		fs::create_dir_all(self.root.join(DAILY))?;
		for (name, template) in SEEDS {
			let path = self.root.join(name);
			if !path.exists() {
				fs::write(path, template)?;
			}
		}
		Ok(())
	}

	/// What a conversation starts with: who Carly is, the user, the durable
	/// memory and the daily notes of `today` and the day before, each under
	/// its heading and within [`FILE_BUDGET`]; files that are missing or
	/// empty are left out.
	pub fn bootstrap(&self, today: Date) -> String {
		let mut out = String::new();
		let yesterday = today.yesterday().ok();
		let daily = |date: Option<Date>| date.map(|d| format!("{DAILY}/{d}.md"));
		let files = [
			Some(String::from(SOUL)),
			Some(String::from(USER)),
			Some(String::from(MEMORY)),
			daily(yesterday),
			daily(Some(today)),
		];
		for name in files.into_iter().flatten() {
			let Ok(text) = fs::read_to_string(self.root.join(&name)) else {
				continue;
			};
			let text = text.trim();
			if text.is_empty() {
				continue;
			}
			let _ = writeln!(out, "<file path=\"{name}\">");
			out.push_str(clip(text, FILE_BUDGET));
			if text.len() > FILE_BUDGET {
				let _ = write!(
					out,
					"\n[… {} more characters: memory_get \"{name}\" reads the rest]",
					text.len() - clip(text, FILE_BUDGET).len()
				);
			}
			out.push_str("\n</file>\n\n");
		}
		let snippets = self.root.join("snippets");
		if let Ok(entries) = fs::read_dir(&snippets) {
			let mut files: Vec<_> = entries
				.flatten()
				.filter(|entry| entry.path().extension().is_some_and(|ext| ext == "luau"))
				.collect();
			files.sort_by_key(|entry| entry.file_name());
			if !files.is_empty() {
				out.push_str("Saved Lua snippets (available to require; never auto-run):\n");
			}
			for entry in files {
				let name = entry.file_name();
				let name = name.to_string_lossy();
				let text = fs::read_to_string(entry.path()).unwrap_or_default();
				let doc = text
					.lines()
					.next()
					.unwrap_or_default()
					.trim()
					.trim_start_matches('-')
					.trim();
				let _ = writeln!(out, "- {}: {}", name, doc.chars().take(200).collect::<String>());
			}
		}
		out.trim_end().to_owned()
	}

	/// The daily note of `date`.
	pub fn daily(&self, date: Date) -> PathBuf {
		self.root.join(DAILY).join(format!("{date}.md"))
	}

	/// Writes `text` to `target`: a daily note gets it as a bullet stamped
	/// with `now`'s time (under a heading of the day when the note is new;
	/// the notes are a log, so `mode` doesn't apply); the other files are
	/// appended to (as a paragraph of its own) or replaced. Returns the file
	/// written, relative to the workspace.
	pub fn write(&self, target: Target, text: &str, mode: Mode, now: &Zoned) -> io::Result<String> {
		let text = text.trim();
		let name = match target {
			Target::Daily => format!("{DAILY}/{}.md", now.date()),
			Target::Memory => String::from(MEMORY),
			Target::User => String::from(USER),
			Target::Soul => String::from(SOUL),
			Target::Heartbeat => String::from(HEARTBEAT),
		};
		let path = self.root.join(&name);
		if let Some(dir) = path.parent() {
			fs::create_dir_all(dir)?;
		}
		let old = match fs::read_to_string(&path) {
			Ok(old) => old,
			Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
			Err(e) => return Err(e),
		};
		let new = if target == Target::Daily {
			let mut new = if old.trim().is_empty() {
				format!("# {}\n\n", now.date())
			} else {
				with_newline(old)
			};
			let _ = writeln!(new, "- {} {}", now.strftime("%H:%M"), bullet(text));
			new
		} else if mode == Mode::Replace {
			format!("{text}\n")
		} else {
			let mut new = with_newline(old);
			if !new.is_empty() && !new.ends_with("\n\n") {
				new.push('\n');
			}
			new.push_str(text);
			new.push('\n');
			new
		};
		write_atomic(&path, &new)?;
		Ok(name)
	}

	/// Lines of the workspace's Markdown files holding every word of
	/// `query` (any case), newest daily notes first, at most `limit` (up to
	/// [`MAX_HITS`]).
	pub fn search(&self, query: &str, limit: usize) -> io::Result<Vec<Hit>> {
		let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
		if words.is_empty() {
			return Ok(Vec::new());
		}
		let mut files: Vec<String> = SEEDS.iter().map(|(name, _)| String::from(*name)).collect();
		let mut daily: Vec<String> = match fs::read_dir(self.root.join(DAILY)) {
			Ok(dir) => dir
				.filter_map(Result::ok)
				.filter_map(|entry| entry.file_name().into_string().ok())
				.filter(|name| {
					Path::new(name)
						.extension()
						.is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
				})
				.map(|name| format!("{DAILY}/{name}"))
				.collect(),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(e) => return Err(e),
		};
		daily.sort_unstable_by(|a, b| b.cmp(a));
		files.extend(daily);
		let limit = limit.clamp(1, MAX_HITS);
		let mut hits = Vec::new();
		for name in files {
			let Ok(text) = fs::read_to_string(self.root.join(&name)) else {
				continue;
			};
			for (index, line) in xutf::lines_str(&text, xutf::LineEnds::Lf).enumerate() {
				let line = line.text();
				let lower = line.to_lowercase();
				if words.iter().all(|w| lower.contains(w.as_str())) {
					hits.push(Hit { path: name.clone(), line: index + 1, text: line.trim().to_owned() });
					if hits.len() == limit {
						return Ok(hits);
					}
				}
			}
		}
		Ok(hits)
	}

	/// Lines `from` (1-based) to `from + lines - 1` of the workspace file
	/// `path`, numbered.
	///
	/// # Errors
	/// A path leaving the workspace, a missing file, or a range past its
	/// end, in words Carly can act on.
	pub fn read(&self, path: &str, from: usize, lines: usize) -> Result<String, String> {
		let file = self.inside(path)?;
		let text = fs::read_to_string(&file).map_err(|e| format!("cannot read {path}: {e}"))?;
		let from = from.max(1);
		let total = xutf::lines_str(&text, xutf::LineEnds::Lf).count();
		if total == 0 {
			return Ok(format!("{path} is empty"));
		}
		if from > total {
			return Err(format!("{path} has {total} lines"));
		}
		let mut out = String::new();
		for (index, line) in xutf::lines_str(&text, xutf::LineEnds::Lf)
			.enumerate()
			.skip(from - 1)
			.take(lines.max(1))
		{
			let _ = writeln!(out, "{:>4}  {}", index + 1, line.text());
		}
		let shown = from - 1 + lines.max(1);
		if shown < total {
			let _ = write!(out, "[… {} more lines]", total - shown);
		}
		Ok(out.trim_end().to_owned())
	}

	/// The heartbeat's checklist, absent when `HEARTBEAT.md` is missing or
	/// contains only headings, HTML comments and blank lines.
	///
	/// # Errors
	/// The file exists but cannot be read as UTF-8.
	pub fn checklist(&self) -> io::Result<Option<String>> {
		match fs::read_to_string(self.root.join(HEARTBEAT)) {
			Ok(text) => Ok(has_content(&text).then(|| text.trim().to_owned())),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error),
		}
	}

	/// What the realtime voice is told about the user: the first
	/// [`VOICE_BUDGET`] characters of `USER.md`, `None` while it holds only
	/// headings, HTML comments and blank lines.
	pub fn preferences(&self) -> Option<String> {
		let text = fs::read_to_string(self.root.join(USER)).ok()?;
		if !has_content(&text) {
			return None;
		}
		let text = text.trim();
		let end = text
			.char_indices()
			.nth(VOICE_BUDGET)
			.map_or(text.len(), |(end, _)| end);
		Some(text[..end].to_owned())
	}

	/// `path` (relative, `/`-separated) inside the workspace.
	fn inside(&self, path: &str) -> Result<PathBuf, String> {
		let relative = Path::new(path.trim());
		let normal = relative
			.components()
			.all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
		if relative.is_empty() || !normal {
			return Err(format!("{path} is not a file in Carly's workspace"));
		}
		Ok(self.root.join(relative))
	}
}

/// Whether a workspace file says anything: a line that is not blank, a
/// heading or inside an HTML comment.
fn has_content(text: &str) -> bool {
	let mut comment = false;
	for line in xutf::lines_str(text, xutf::LineEnds::Lf) {
		let mut rest = line.text().trim();
		loop {
			if comment {
				match rest.find("-->") {
					Some(end) => {
						comment = false;
						rest = rest[end + 3..].trim();
					},
					None => break,
				}
			} else if let Some(start) = rest.find("<!--") {
				if !rest[..start].trim().is_empty() {
					return true;
				}
				comment = true;
				rest = &rest[start + 4..];
			} else {
				if !rest.is_empty() && !rest.starts_with('#') {
					return true;
				}
				break;
			}
		}
	}
	false
}

/// `text` as one bullet's body: its lines joined, so a note stays one item.
fn bullet(text: &str) -> String {
	xutf::lines_str(text, xutf::LineEnds::Lf)
		.map(|line| line.text().trim())
		.filter(|l| !l.is_empty())
		.collect::<Vec<_>>()
		.join(" ")
}

/// `text` ending in a newline unless empty.
fn with_newline(mut text: String) -> String {
	if !text.is_empty() && !text.ends_with('\n') {
		text.push('\n');
	}
	text
}

/// The first `max` bytes of `text`, cut at a character boundary.
fn clip(text: &str, max: usize) -> &str {
	if text.len() <= max {
		return text;
	}
	&text[..text.floor_char_boundary(max)]
}

/// Writes `text` to `path` through a temporary file and a rename, so a
/// reader never sees half a file.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
	let tmp = path.with_extension("md.tmp");
	fs::write(&tmp, text)?;
	fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
	use jiff::civil::date;

	use super::*;

	fn at(time: &str) -> Zoned {
		format!("{time}[UTC]").parse().expect("a zoned time")
	}

	fn workspace() -> (tempfile::TempDir, Workspace) {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let ws = Workspace::new(dir.path().join("carly"));
		ws.ensure().expect("the workspace seeds");
		(dir, ws)
	}

	#[test]
	fn ensure_seeds_missing_files_and_keeps_edited_ones() {
		let (_dir, ws) = workspace();
		fs::write(ws.root().join(USER), "Prefers terse answers.\n").unwrap();
		fs::remove_file(ws.root().join(MEMORY)).unwrap();
		ws.ensure().unwrap();
		assert_eq!(fs::read_to_string(ws.root().join(USER)).unwrap(), "Prefers terse answers.\n");
		assert!(ws.root().join(MEMORY).is_file());
	}

	#[test]
	fn bootstrap_lists_snippet_docs_without_their_code() {
		let (_dir, ws) = workspace();
		let snippets = ws.root().join("snippets");
		fs::create_dir_all(&snippets).unwrap();
		fs::write(snippets.join("z.luau"), "-- Last snippet\nerror('never execute me')").unwrap();
		fs::write(snippets.join("a.luau"), "--- First snippet\nreturn 42").unwrap();
		let text = ws.bootstrap(date(2026, 10, 3));
		assert!(text.contains("- a.luau: First snippet"));
		assert!(text.contains("- z.luau: Last snippet"));
		assert!(text.find("a.luau").unwrap() < text.find("z.luau").unwrap());
		assert!(!text.contains("never execute me"));
		assert!(!text.contains("return 42"));
	}

	#[test]
	fn a_fresh_checklist_has_no_tasks_and_an_edited_one_does() {
		let (_dir, ws) = workspace();
		assert_eq!(ws.checklist().unwrap(), None);
		assert!(!has_content("# Heartbeat\n\n<!-- one\n- [ ] in a comment\n-->\n## Later\n"));
		assert!(has_content("# Heartbeat\n<!-- note --> - check the build pane\n"));
		assert!(has_content("- Tell me when the build in the `cargo` pane finishes\n"));
	}

	#[test]
	fn the_voice_gets_written_preferences_up_to_its_budget() {
		let (_dir, ws) = workspace();
		let file = ws.root().join(USER);
		assert_eq!(ws.preferences(), None, "the seeded file is only a note");
		let full = "é".repeat(VOICE_BUDGET);
		fs::write(&file, format!("{full}\n")).unwrap();
		assert_eq!(ws.preferences().unwrap(), full);
		fs::write(&file, format!("{full}é")).unwrap();
		assert_eq!(ws.preferences().unwrap(), full);
		fs::remove_file(&file).unwrap();
		assert_eq!(ws.preferences(), None);
	}

	#[test]
	fn daily_notes_start_with_the_date_and_take_stamped_bullets() {
		let (_dir, ws) = workspace();
		let now = at("2026-10-03T09:05:00");
		ws.write(Target::Daily, "Asked to watch\nthe release build", Mode::Append, &now)
			.unwrap();
		ws.write(Target::Daily, "Build passed", Mode::Replace, &at("2026-10-03T09:40:00"))
			.unwrap();
		assert_eq!(
			fs::read_to_string(ws.daily(date(2026, 10, 3))).unwrap(),
			"# 2026-10-03\n\n- 09:05 Asked to watch the release build\n- 09:40 Build passed\n"
		);
	}

	#[test]
	fn memory_appends_as_paragraphs_and_replaces_whole() {
		let (_dir, ws) = workspace();
		let now = at("2026-10-03T09:00:00");
		ws.write(Target::Memory, "Main repo: ~/work/stencil", Mode::Replace, &now)
			.unwrap();
		ws.write(Target::Memory, "Deploys go through publish.py", Mode::Append, &now)
			.unwrap();
		assert_eq!(
			fs::read_to_string(ws.root().join(MEMORY)).unwrap(),
			"Main repo: ~/work/stencil\n\nDeploys go through publish.py\n"
		);
	}

	#[test]
	fn bootstrap_loads_the_two_latest_days_and_clips_long_files() {
		let (_dir, ws) = workspace();
		let today = date(2026, 10, 3);
		fs::write(ws.daily(date(2026, 10, 1)), "too old").unwrap();
		fs::write(ws.daily(date(2026, 10, 2)), "yesterday's note").unwrap();
		fs::write(ws.daily(today), "today's note").unwrap();
		fs::write(ws.root().join(MEMORY), "x".repeat(FILE_BUDGET + 10)).unwrap();
		let boot = ws.bootstrap(today);
		assert!(boot.contains("<file path=\"memory/2026-10-02.md\">\nyesterday's note\n</file>"));
		assert!(boot.contains("today's note"));
		assert!(!boot.contains("too old"));
		assert!(boot.contains("[… 10 more characters: memory_get \"MEMORY.md\" reads the rest]"));
	}

	#[test]
	fn search_matches_every_word_newest_day_first() {
		let (_dir, ws) = workspace();
		fs::write(ws.daily(date(2026, 10, 2)), "- Deploy staging FAILED").unwrap();
		fs::write(ws.daily(date(2026, 10, 3)), "- deploy staging ok\n- deploy prod").unwrap();
		let hits = ws.search("Deploy staging", 10).unwrap();
		let found: Vec<(&str, usize)> = hits.iter().map(|h| (h.path.as_str(), h.line)).collect();
		assert_eq!(found, [("memory/2026-10-03.md", 1), ("memory/2026-10-02.md", 1)]);
		assert!(ws.search("  ", 10).unwrap().is_empty());
	}

	#[test]
	fn read_numbers_lines_and_refuses_paths_outside() {
		let (_dir, ws) = workspace();
		fs::write(ws.root().join(MEMORY), "one\ntwo\nthree\n").unwrap();
		assert_eq!(ws.read("MEMORY.md", 2, 1).unwrap(), "   2  two\n[… 1 more lines]");
		assert_eq!(ws.read("MEMORY.md", 9, 1).unwrap_err(), "MEMORY.md has 3 lines");
		for escape in ["../settings.json", "/etc/passwd", ""] {
			assert!(ws.read(escape, 1, 5).is_err(), "{escape} must stay outside");
		}
	}
}

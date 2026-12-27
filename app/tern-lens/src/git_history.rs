//! Git history lenses: `git log` and `git reflog` as commit tables (graph
//! lanes, ref chips, relative dates), `git show`/`log -p`/`log --stat` as a
//! card per commit with its diffs or stat table, `git show rev:path` as
//! code, `git stash` as a list and diffs, `git blame` as a table gutter beside
//! the lines, and `git shortlog -s` as an author bar chart.

use std::{
	cmp::Reverse,
	collections::HashSet,
	path::{Path, PathBuf},
};

use stencil_term::{Color, Lens, OutputLine};
use stencil_time::{Format, ago};

use crate::{
	Builtin, Family,
	build::{self, Align, Col, Item, MAX_ROWS, Node, NodeExt, Span, span},
	command::Command,
	git_tree::{self, StatRow},
};

/// Options of `git` itself that take a value, so `git -C dir log` finds `log`.
const GLOBAL: &[&str] = &["-C", "-c", "--git-dir", "--work-tree"];

/// Options that add per-commit file output (diffs, stats, name lists) after
/// each message.
const FILE_OUTPUT: &[&str] = &[
	"-p",
	"-u",
	"--patch",
	"--patch-with-stat",
	"--patch-with-raw",
	"--stat",
	"--numstat",
	"--shortstat",
	"--name-only",
	"--name-status",
	"--raw",
	"--summary",
	"--compact-summary",
	"--dirstat",
	"--cc",
];

/// Most commit cards a view shows; each may hold several diffs, so far fewer
/// than [`MAX_ROWS`].
const MAX_CARDS: usize = 200;

/// Most commit cards a view shows when they hold only their messages.
const MAX_MESSAGES: usize = 1000;

/// Style of an object name: git's yellow.
const SHA: &str = "warning";

/// Characters `--graph` draws its lanes with.
const LANES: &[char] = &['*', '|', '/', '\\', '_', '-', '.', ' '];
/// Incremental state for a history command, fixed when it opens.
enum HistoryState {
	/// `git log`: a card per commit (whole messages, file output), or a table
	/// for one-line commits and `--graph` lanes.
	Log { parser: LogParser, cards: bool },
	/// `git show <rev>…`: a card per commit.
	Show { parser: LogParser },
	/// `git show <rev>:<path>`: the blob (or tree listing) at `path`.
	File { path: String, lines: Vec<String> },
	/// `git reflog [show]`.
	Reflog { entries: Vec<OwnedRefEntry> },
	/// `git stash list`.
	StashList { items: Vec<Item> },
	/// `git stash show [-p]`.
	StashShow { lines: Vec<String> },
	/// `git blame <path>`.
	Blame { rows: Vec<OwnedBlameLine>, valid: bool, date_gaps: usize },
	/// `git shortlog`.
	Shortlog { lines: Vec<String> },
}

/// A history lens: parses committed output incrementally as lines arrive and
/// overlays the live `tail` on top of committed state in `view`, skipping
/// unchanged ticks via revision tracking.
struct History {
	id:      &'static str,
	state:   HistoryState,
	cwd:     Option<PathBuf>,
	/// Decorations git painted in its remote-branch color: what tells a
	/// remote `fork/main` from a local `feature/main`, which read alike.
	remotes: HashSet<String>,
	/// Uncommitted live tail lines while running.
	tail:    Vec<OutputLine>,
	status:  Option<i32>,
	/// Total committed lines delivered.
	lines:   usize,
	/// Monotonic revision bumped on every line, changed tail, or finish.
	rev:     u64,
	/// Revision `cached` was built from.
	viewed:  Option<u64>,
	/// Cached view from `viewed`.
	cached:  Option<Node>,
}

impl Lens for History {
	fn id(&self) -> &'static str {
		self.id
	}

	fn dirty(&self) -> bool {
		self.viewed != Some(self.rev)
	}

	fn line(&mut self, line: &OutputLine) {
		self.lines += 1;
		self.rev += 1;
		match &mut self.state {
			HistoryState::Log { parser, .. } | HistoryState::Show { parser } => {
				remote_refs(line, &mut self.remotes);
				parser.push(&line.text);
			},
			HistoryState::Reflog { entries } => {
				remote_refs(line, &mut self.remotes);
				if let Some(entry) = RefEntry::parse(&line.text) {
					entries.push(entry.into_owned());
				}
			},
			HistoryState::StashList { items } => {
				if items.len() < MAX_ROWS
					&& let Some(item) = stash_item(&line.text)
				{
					items.push(item);
				}
			},
			HistoryState::Blame { rows, valid, date_gaps } => {
				if *valid {
					match BlameLine::parse(&line.text, *date_gaps) {
						Some(row) => rows.push(row.into_owned()),
						None => *valid = false,
					}
				}
			},
			HistoryState::File { lines, .. }
			| HistoryState::StashShow { lines }
			| HistoryState::Shortlog { lines } => {
				lines.push(line.text.clone());
			},
		}
	}

	fn tail(&mut self, lines: Vec<OutputLine>) {
		if self.tail != lines {
			self.tail = lines;
			self.rev += 1;
		}
	}

	fn finish(&mut self, status: i32) {
		self.status = Some(status);
		self.tail.clear();
		self.rev += 1;
	}

	fn view(&mut self) -> Option<Node> {
		if self.viewed == Some(self.rev) {
			return self.cached.clone();
		}
		let _span = tracing::trace_span!("lens_parse", lens = self.id, lines = self.lines).entered();
		let now = now();
		let cwd = self.cwd.as_deref();
		let view = match &self.state {
			HistoryState::Log { parser, cards } => {
				let mut extra_remotes = HashSet::new();
				for l in &self.tail {
					remote_refs(l, &mut extra_remotes);
				}
				let overlay = (!self.tail.is_empty()).then(|| parser.overlay(&self.tail));
				let view_log = LogView {
					base:    &parser.log,
					overlay: overlay.as_ref(),
					remotes: &self.remotes,
					extra:   &extra_remotes,
				};
				if *cards {
					commit_cards(&view_log, cwd, now, true)
				} else {
					log_table(&view_log, now)
				}
			},
			HistoryState::Show { parser } => {
				let mut extra_remotes = HashSet::new();
				for l in &self.tail {
					remote_refs(l, &mut extra_remotes);
				}
				let overlay = (!self.tail.is_empty()).then(|| parser.overlay(&self.tail));
				let view_log = LogView {
					base:    &parser.log,
					overlay: overlay.as_ref(),
					remotes: &self.remotes,
					extra:   &extra_remotes,
				};
				commit_cards(&view_log, cwd, now, false)
			},
			HistoryState::File { path, lines } => {
				if self.status.is_some_and(|s| s != 0) {
					None
				} else if self.tail.is_empty() {
					blob(lines, path, cwd)
				} else {
					let all = joined_texts(lines, &self.tail);
					blob(&all, path, cwd)
				}
			},
			HistoryState::Reflog { entries } => {
				let mut extra_remotes = HashSet::new();
				let mut tail_entries = Vec::new();
				for l in &self.tail {
					remote_refs(l, &mut extra_remotes);
					if let Some(e) = RefEntry::parse(&l.text) {
						tail_entries.push(e.into_owned());
					}
				}
				reflog_rows(entries, &tail_entries, &self.remotes, &extra_remotes)
			},
			HistoryState::StashList { items } => {
				let mut out = items.clone();
				for l in &self.tail {
					if out.len() >= MAX_ROWS {
						break;
					}
					if let Some(item) = stash_item(&l.text) {
						out.push(item);
					}
				}
				(!out.is_empty()).then(|| build::list(out))
			},
			HistoryState::StashShow { lines } => {
				let files = if self.tail.is_empty() {
					files("stash", lines, cwd)
				} else {
					let all = joined_texts(lines, &self.tail);
					files("stash", &all, cwd)
				};
				(!files.is_empty()).then(|| build::col(files))
			},
			HistoryState::Blame { rows, valid, date_gaps } => {
				if *valid {
					let tail_rows: Option<Vec<OwnedBlameLine>> = self
						.tail
						.iter()
						.map(|l| BlameLine::parse(&l.text, *date_gaps).map(BlameLine::into_owned))
						.collect();
					tail_rows.and_then(|tail_rows| blame_rows(rows, &tail_rows, now))
				} else {
					None
				}
			},
			HistoryState::Shortlog { lines } => {
				if self.tail.is_empty() {
					shortlog(lines)
				} else {
					let all = joined_texts(lines, &self.tail);
					shortlog(&all)
				}
			},
		};
		self.viewed = Some(self.rev);
		if view.is_none() && self.status.is_some() {
			let failed =
				matches!(&self.state, HistoryState::File { .. }) && self.status.is_some_and(|s| s != 0);
			let reason = if failed {
				"command failed"
			} else {
				"output not recognized"
			};
			tracing::debug!(lens = self.id, lines = self.lines, reason, "lens fell back");
		}
		self.cached.clone_from(&view);
		view
	}
}

/// Concatenates committed `lines` with live `tail` texts for views that read a
/// small whole buffer.
fn joined_texts(lines: &[String], tail: &[OutputLine]) -> Vec<String> {
	let mut all = Vec::with_capacity(lines.len() + tail.len());
	all.extend_from_slice(lines);
	all.extend(tail.iter().map(|l| l.text.clone()));
	all
}

/// Git's history: commits, stashes, blame and authors.
pub const FAMILY: Family = Family {
	title_key: "families.git_history",
	lenses: &[
		Builtin {
			id:           "git.log",
			name_key:     "builtins.git_log_name",
			commands_key: "builtins.git_log_commands",
		},
		Builtin {
			id:           "git.show",
			name_key:     "builtins.git_show_name",
			commands_key: "builtins.git_show_commands",
		},
		Builtin {
			id:           "git.reflog",
			name_key:     "builtins.git_reflog_name",
			commands_key: "builtins.git_reflog_commands",
		},
		Builtin {
			id:           "git.stash",
			name_key:     "builtins.git_stash_name",
			commands_key: "builtins.git_stash_commands",
		},
		Builtin {
			id:           "git.blame",
			name_key:     "builtins.git_blame_name",
			commands_key: "builtins.git_blame_commands",
		},
		Builtin {
			id:           "git.shortlog",
			name_key:     "builtins.git_shortlog_name",
			commands_key: "builtins.git_shortlog_commands",
		},
	],
	open,
};

/// Opens `git.log`, `git.show`, `git.reflog`, `git.stash`, `git.blame` or
/// `git.shortlog` for a history command whose output keeps git's own layout (no
/// custom `--format`, no `-z`, no `--graph` beside diffs, no pager asked for).
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	if cmd.program != "git" || cmd.flag(&["-z", "--null"]) || git_tree::paged(cmd) {
		return None;
	}
	let oneline = oneline(cmd)?;
	let rest = cmd.rest(GLOBAL);
	let (id, state) = match cmd.sub(GLOBAL)? {
		"log" => {
			let graph = cmd.flag(&["--graph"]);
			let files = cmd.flag(FILE_OUTPUT);
			if graph && files {
				return None;
			}
			// Medium-family commits print whole messages, which a card
			// shows; `--graph` lanes only line up in a table.
			let cards = files || !(oneline || graph);
			("git.log", HistoryState::Log { parser: LogParser::new(oneline, graph), cards })
		},
		"show" => match blob_path(rest) {
			Some(path) => {
				("git.show", HistoryState::File { path: path.to_owned(), lines: Vec::new() })
			},
			None => ("git.show", HistoryState::Show { parser: LogParser::new(oneline, false) }),
		},
		"reflog" => {
			let action = rest
				.iter()
				.find(|a| !a.starts_with('-'))
				.map(String::as_str);
			if matches!(action, Some("expire" | "delete" | "exists" | "drop"))
				|| (has_format(cmd) && !oneline)
			{
				return None;
			}
			("git.reflog", HistoryState::Reflog { entries: Vec::new() })
		},
		"stash" => match rest.first().map(String::as_str) {
			Some("list") if !has_format(cmd) && !cmd.flag(FILE_OUTPUT) => {
				("git.stash", HistoryState::StashList { items: Vec::new() })
			},
			Some("show") => ("git.stash", HistoryState::StashShow { lines: Vec::new() }),
			_ => return None,
		},
		"blame" => {
			let porcelain =
				["-p", "--porcelain", "--line-porcelain", "--incremental", "-s", "-t", "--score-debug"];
			if cmd.flag(&porcelain) || rest.iter().any(|a| a == "-c") {
				return None;
			}
			let date_gaps = cmd
				.value(&["--date"])
				.and_then(|s| {
					s.strip_prefix("format:")
						.or_else(|| s.strip_prefix("format-local:"))
				})
				.map_or(0, |fmt| fmt.split_whitespace().count().saturating_sub(1));
			("git.blame", HistoryState::Blame { rows: Vec::new(), valid: true, date_gaps })
		},
		"shortlog" => {
			if has_format(cmd) {
				return None;
			}
			("git.shortlog", HistoryState::Shortlog { lines: Vec::new() })
		},
		_ => return None,
	};
	Some(Box::new(History {
		id,
		state,
		cwd: cmd.cwd.map(Path::to_path_buf),
		remotes: HashSet::new(),
		tail: Vec::new(),
		status: None,
		lines: 0,
		rev: 0,
		viewed: None,
		cached: None,
	}))
}
/// Whether commits print one per line (`--oneline`, `--pretty=oneline`), or
/// `None` for a format the lenses can't read (`--format=%h`,
/// `--pretty=format:…`, `email`, `raw`, …). The last format option wins, as in
/// git.
fn oneline(cmd: &Command<'_>) -> Option<bool> {
	let mut oneline = false;
	for arg in &cmd.args {
		let name = match arg.as_str() {
			"--oneline" => "oneline",
			"--pretty" => "medium",
			arg => match arg
				.strip_prefix("--pretty=")
				.or_else(|| arg.strip_prefix("--format="))
			{
				Some(name) => name,
				None => continue,
			},
		};
		oneline = match name {
			"oneline" => true,
			"short" | "medium" | "full" | "fuller" => false,
			_ => return None,
		};
	}
	Some(oneline)
}

/// Whether any commit format option was given.
fn has_format(cmd: &Command<'_>) -> bool {
	cmd.args
		.iter()
		.any(|a| a == "--oneline" || a.starts_with("--pretty") || a.starts_with("--format"))
}

/// The `path` of a `git show <rev>:<path>` argument (empty for the root tree).
fn blob_path(rest: &[String]) -> Option<&str> {
	rest
		.iter()
		.take_while(|a| *a != "--")
		.filter(|a| !a.starts_with('-'))
		.find_map(|a| a.split_once(':').map(|(_, path)| path))
}

/// A ref decoration: `HEAD -> main`, `origin/main`, `tag: v1.0`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ref {
	/// `HEAD`, pointing at the named branch (`HEAD` itself when detached).
	Head(String),
	/// A local branch.
	Branch(String),
	/// A remote-tracking branch.
	Remote(String),
	/// A tag.
	Tag(String),
	/// Anything else (`grafted`, `refs/stash`, `replaced`).
	Other(String),
}

impl Ref {
	/// Reads the refs inside a decoration's parentheses.
	fn parse_list(inner: &str) -> Vec<Self> {
		inner
			.split(", ")
			.map(str::trim)
			.filter(|r| !r.is_empty())
			.map(Self::parse)
			.collect()
	}

	/// Reads one decoration entry.
	fn parse(name: &str) -> Self {
		if let Some(tag) = name.strip_prefix("tag: ") {
			return Self::Tag(tag.to_owned());
		}
		if let Some(branch) = name.strip_prefix("HEAD -> ") {
			return Self::Head(branch.to_owned());
		}
		if name == "HEAD" {
			return Self::Head(name.to_owned());
		}
		let remote = ["origin/", "upstream/", "refs/remotes/"]
			.iter()
			.any(|p| name.starts_with(p))
			|| name.ends_with("/HEAD");
		if remote {
			Self::Remote(name.to_owned())
		} else if name.contains(' ') || name.starts_with("refs/") || name == "grafted" {
			Self::Other(name.to_owned())
		} else {
			Self::Branch(name.to_owned())
		}
	}

	/// The ref as a chip span, in the colors git decorates with: `HEAD` cyan,
	/// branches green, remote branches red, tags yellow.
	fn chip(&self) -> Span {
		match self {
			Self::Head(branch) if branch == "HEAD" => {
				span(stencil_i18n::tr!("git_history.head"), "mark info strong")
			},
			Self::Head(branch) => {
				span(stencil_i18n::tr!("git_history.head_2", branch = branch), "mark info strong")
			},
			Self::Branch(name) => span(name.clone(), "mark success"),
			Self::Remote(name) => span(name.clone(), "mark error"),
			Self::Tag(name) => span(name.clone(), "mark warning"),
			Self::Other(name) => span(name.clone(), "mark muted"),
		}
	}

	/// Like [`Self::chip`], painting local-looking branches that git colored red
	/// (`remotes` or `extra`) as remote branches.
	fn chip_with(&self, remotes: &HashSet<String>, extra: &HashSet<String>) -> Span {
		match self {
			Self::Branch(name) if remotes.contains(name.as_str()) || extra.contains(name.as_str()) => {
				span(name.clone(), "mark error")
			},
			_ => self.chip(),
		}
	}
}
/// Adds the decorations `line` paints in git's remote-branch color (red) to
/// `remotes`. Decorations follow the object name in parentheses; a red line
/// of a diff starts red, so it adds nothing.
fn remote_refs(line: &OutputLine, remotes: &mut HashSet<String>) {
	let Some(open) = line.text.find(" (") else {
		return;
	};
	for (range, pen) in &line.styles {
		if range.start > open
			&& matches!(pen.fg, Color::Indexed(1 | 9))
			&& let Some(name) = line.text.get(range.clone())
			&& !name.is_empty()
			&& !remotes.contains(name)
		{
			remotes.insert(name.to_owned());
		}
	}
}

/// `refs` as chips, each preceded by a space.
fn chips(refs: &[Ref], remotes: &HashSet<String>, extra: &HashSet<String>) -> Vec<Span> {
	refs
		.iter()
		.flat_map(|r| [span(" ", ""), r.chip_with(remotes, extra)])
		.collect()
}

/// Splits a leading `(refs)` decoration off `s`: the refs and what follows.
fn decorations(s: &str) -> (Vec<Ref>, &str) {
	s.strip_prefix('(')
		.and_then(|s| s.split_once(')'))
		.map_or((Vec::new(), s), |(inner, rest)| (Ref::parse_list(inner), rest.trim_start()))
}

/// Whether `s` is an abbreviated (7+ digits, git's default) or full object
/// name.
fn is_sha(s: &str) -> bool {
	(7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first 8 characters of a full object name; abbreviated names as git
/// printed them.
fn short(sha: &str) -> &str {
	if sha.len() > 12 { &sha[..8] } else { sha }
}

/// One commit of `log`/`show` output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Commit {
	/// The `--graph` lanes left of the commit's row, trailing blanks trimmed.
	graph:   String,
	sha:     String,
	refs:    Vec<Ref>,
	/// Parents from the `Merge:` header.
	merge:   Vec<String>,
	author:  String,
	date:    String,
	/// Message lines, indentation removed.
	message: Vec<String>,
	/// Lines after the message: diffs, stats, name lists.
	files:   Vec<String>,
}

impl Commit {
	/// The first non-blank message line.
	fn subject(&self) -> &str {
		self
			.message
			.iter()
			.map(|l| l.trim())
			.find(|l| !l.is_empty())
			.unwrap_or_default()
	}

	/// The message after the subject, blank lines around it trimmed.
	fn body(&self) -> String {
		let start = self
			.message
			.iter()
			.position(|l| !l.trim().is_empty())
			.map_or(self.message.len(), |i| i + 1);
		self.message[start..]
			.join("\n")
			.trim_matches('\n')
			.trim_end()
			.to_owned()
	}

	/// The author's name without the `<email>`.
	fn author_name(&self) -> &str {
		self
			.author
			.split_once(" <")
			.map_or(self.author.as_str(), |(name, _)| name)
	}
}

/// A row of `log` output: a commit, or a `--graph` line that only draws lanes
/// (`|\`, `|/`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
	Commit(Commit),
	Lanes(String),
}

/// Parsed `log`/`show` output.
#[derive(Debug, Default)]
struct Log {
	entries: Vec<Entry>,
	/// Lines before the first commit (a tag's header and message in `git show
	/// v1.0`).
	pre:     Vec<String>,
}

impl Log {
	/// The commits, in output order.
	#[cfg(test)]
	fn commits(&self) -> impl Iterator<Item = &Commit> {
		self.entries.iter().filter_map(|e| match e {
			Entry::Commit(c) => Some(c),
			Entry::Lanes(_) => None,
		})
	}
}

/// Where the medium-format reader is inside a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
	Header,
	Message,
	Files,
}

/// Sink for [`LogCursor::feed`]: either committed [`Log`] storage or an
/// ephemeral [`LogOverlay`] for the live tail.
trait LogSink {
	/// Current number of entries in the stream.
	fn entries_len(&self) -> usize;
	/// Appends a new commit or lane-only row.
	fn push_entry(&mut self, entry: Entry);
	/// Mutable handle to the commit at `idx`, cloning at most one committed
	/// commit into an overlay when needed.
	fn commit_mut(&mut self, idx: usize) -> Option<&mut Commit>;
	/// Appends a pre-commit line (such as a tag header in `git show`).
	fn push_pre(&mut self, line: String);
}

impl LogSink for Log {
	fn entries_len(&self) -> usize {
		self.entries.len()
	}

	fn push_entry(&mut self, entry: Entry) {
		self.entries.push(entry);
	}

	fn commit_mut(&mut self, idx: usize) -> Option<&mut Commit> {
		match self.entries.get_mut(idx) {
			Some(Entry::Commit(commit)) => Some(commit),
			_ => None,
		}
	}

	fn push_pre(&mut self, line: String) {
		self.pre.push(line);
	}
}

/// Ephemeral overlay holding changes from uncommitted `tail` lines on top of a
/// committed [`Log`], cloning at most the single in-progress commit.
struct LogOverlay<'a> {
	base:    &'a Log,
	updated: Option<(usize, Entry)>,
	extra:   Vec<Entry>,
	pre:     Vec<String>,
}

impl LogSink for LogOverlay<'_> {
	fn entries_len(&self) -> usize {
		self.base.entries.len() + self.extra.len()
	}

	fn push_entry(&mut self, entry: Entry) {
		self.extra.push(entry);
	}

	fn commit_mut(&mut self, idx: usize) -> Option<&mut Commit> {
		if let Some(rel) = idx.checked_sub(self.base.entries.len()) {
			return match self.extra.get_mut(rel) {
				Some(Entry::Commit(commit)) => Some(commit),
				_ => None,
			};
		}
		if self.updated.as_ref().is_none_or(|(at, _)| *at != idx) {
			let entry = self.base.entries.get(idx)?.clone();
			self.updated = Some((idx, entry));
		}
		match &mut self.updated.as_mut()?.1 {
			Entry::Commit(commit) => Some(commit),
			_ => None,
		}
	}

	fn push_pre(&mut self, line: String) {
		self.pre.push(line);
	}
}

/// Parser cursor for one `git log` / `git show` stream.
#[derive(Clone, Copy, Debug)]
struct LogCursor {
	oneline: bool,
	graph:   bool,
	part:    Part,
	width:   usize,
	current: Option<usize>,
}

impl LogCursor {
	/// Feeds one logical output line into `sink`.
	fn feed(&mut self, text: &str, sink: &mut impl LogSink) {
		let run = if self.graph {
			text.len() - text.trim_start_matches(LANES).len()
		} else {
			0
		};
		let (lanes, rest) = text.split_at(run);
		let head = if self.graph && !lanes.contains('*') {
			None
		} else if self.oneline {
			oneline_commit(rest)
		} else {
			medium_commit(rest)
		};
		if let Some(mut commit) = head {
			self.width = run;
			lanes.trim_end().clone_into(&mut commit.graph);
			self.current = Some(sink.entries_len());
			sink.push_entry(Entry::Commit(commit));
			self.part = if self.oneline {
				Part::Files
			} else {
				Part::Header
			};
			return;
		}
		if self.graph && rest.is_empty() && lanes.contains(['/', '\\', '_']) {
			sink.push_entry(Entry::Lanes(lanes.trim_end().to_owned()));
			return;
		}
		let Some(commit) = self.current.and_then(|i| sink.commit_mut(i)) else {
			sink.push_pre(text.to_owned());
			return;
		};
		let rest = &text[run.min(self.width)..];
		match self.part {
			Part::Header if rest.trim().is_empty() => self.part = Part::Message,
			Part::Header => {
				if let Some((key, value)) = rest.split_once(':') {
					let value = value.trim();
					match key {
						"Merge" => commit.merge = value.split_whitespace().map(str::to_owned).collect(),
						"Author" => value.clone_into(&mut commit.author),
						"Date" | "AuthorDate" => value.clone_into(&mut commit.date),
						_ => {},
					}
				}
			},
			Part::Message if self.graph || rest.is_empty() || rest.starts_with("    ") => {
				let line = rest
					.strip_prefix("    ")
					.unwrap_or_else(|| rest.trim_start());
				commit.message.push(line.to_owned());
			},
			Part::Message | Part::Files => {
				self.part = Part::Files;
				commit.files.push(text.to_owned());
			},
		}
	}
}

/// Incremental `git log` / `git show` parser accumulating commits in O(1)
/// amortized per line.
#[derive(Debug)]
struct LogParser {
	cursor:       LogCursor,
	log:          Log,
	#[cfg(test)]
	parsed_lines: usize,
}

impl LogParser {
	/// Empty parser for a log or show stream.
	fn new(oneline: bool, graph: bool) -> Self {
		Self {
			cursor: LogCursor { oneline, graph, part: Part::Header, width: 0, current: None },
			log: Log::default(),
			#[cfg(test)]
			parsed_lines: 0,
		}
	}

	/// Parses one committed line into the log.
	fn push(&mut self, text: &str) {
		#[cfg(test)]
		{
			self.parsed_lines += 1;
		}
		self.cursor.feed(text, &mut self.log);
	}

	/// Parses uncommitted `tail` lines into an ephemeral overlay without
	/// mutating committed state.
	fn overlay(&self, tail: &[OutputLine]) -> LogOverlay<'_> {
		let mut cursor = self.cursor;
		let mut overlay =
			LogOverlay { base: &self.log, updated: None, extra: Vec::new(), pre: Vec::new() };
		for line in tail {
			cursor.feed(&line.text, &mut overlay);
		}
		overlay
	}
}

/// Borrowed view over a committed [`Log`] plus an optional live [`LogOverlay`].
struct LogView<'a> {
	base:    &'a Log,
	overlay: Option<&'a LogOverlay<'a>>,
	remotes: &'a HashSet<String>,
	extra:   &'a HashSet<String>,
}

impl LogView<'_> {
	/// Total entries across committed state and overlay.
	fn entry_count(&self) -> usize {
		self.base.entries.len() + self.overlay.map_or(0, |o| o.extra.len())
	}

	/// Every entry in output order, substituting the overlay's updated copy if
	/// the tail continued the last committed commit.
	fn entries(&self) -> impl Iterator<Item = &Entry> {
		let updated = self.overlay.and_then(|o| o.updated.as_ref());
		let base = self
			.base
			.entries
			.iter()
			.enumerate()
			.map(move |(i, entry)| match updated {
				Some((at, u)) if *at == i => u,
				_ => entry,
			});
		let extra = self.overlay.into_iter().flat_map(|o| o.extra.iter());
		base.chain(extra)
	}

	/// The commits in output order.
	fn commits(&self) -> impl Iterator<Item = &Commit> {
		self.entries().filter_map(|e| match e {
			Entry::Commit(c) => Some(c),
			Entry::Lanes(_) => None,
		})
	}

	/// Pre-commit lines joined with `\n`.
	fn pre_joined(&self) -> String {
		let extra = self.overlay.map_or(&[][..], |o| o.pre.as_slice());
		if extra.is_empty() {
			return self.base.pre.join("\n");
		}
		let mut out = self.base.pre.join("\n");
		for line in extra {
			if !out.is_empty() {
				out.push('\n');
			}
			out.push_str(line);
		}
		out
	}
}

/// Reads `log`/`show` output: commits in the medium family (`commit <sha>`,
/// `Merge:`, `Author:`, `Date:`, a blank line, the indented message, then file
/// output) or one per line (`--oneline`, file output following), with `--graph`
/// lanes split off every line.
#[cfg(test)]
fn history(lines: &[String], oneline: bool, graph: bool) -> Log {
	let mut parser = LogParser::new(oneline, graph);
	for text in lines {
		parser.push(text);
	}
	parser.log
}

/// A `commit <sha> [(refs)]` header.
fn medium_commit(line: &str) -> Option<Commit> {
	let rest = line.strip_prefix("commit ")?;
	let (sha, rest) = rest.split_once(' ').unwrap_or((rest, ""));
	if !is_sha(sha) {
		return None;
	}
	let (refs, _) = decorations(rest.trim());
	Some(Commit { sha: sha.to_owned(), refs, ..Commit::default() })
}

/// A `<sha> [(refs)] <subject>` line.
fn oneline_commit(line: &str) -> Option<Commit> {
	let (sha, rest) = line.split_once(' ').unwrap_or((line, ""));
	if !is_sha(sha) {
		return None;
	}
	let (refs, subject) = decorations(rest);
	Some(Commit {
		sha: sha.to_owned(),
		refs,
		message: vec![subject.to_owned()],
		..Commit::default()
	})
}

/// The commit table of `git log`: graph lanes (with `--graph`), sha, subject
/// with ref chips, author and relative date (when the format prints them).
fn log_table(log: &LogView<'_>, now: i64) -> Option<Node> {
	log.commits().next()?;
	let graph = log
		.entries()
		.any(|e| !matches!(e, Entry::Commit(c) if c.graph.is_empty()));
	let authors = log.commits().any(|c| !c.author.is_empty());
	let dates = log.commits().any(|c| !c.date.is_empty());
	let mut cols = Vec::new();
	if graph {
		cols.push(Col { priority: 6, ..Col::new("graph", "") });
	}
	cols.push(Col { priority: 8, ..Col::new("sha", stencil_i18n::tr!("git_history.commit")) });
	cols.push(Col {
		priority: 10,
		grow: 1.0,
		..Col::new("subject", stencil_i18n::tr!("git_history.subject"))
	});
	if authors {
		cols.push(Col { priority: 2, ..Col::new("author", stencil_i18n::tr!("git_history.author")) });
	}
	if dates {
		cols.push(Col {
			priority: 1,
			align: Align::End,
			..Col::new("date", stencil_i18n::tr!("git_history.date"))
		});
	}
	let rows = log
		.entries()
		.take(MAX_ROWS)
		.map(|entry| {
			let mut row = Vec::with_capacity(cols.len());
			let commit = match entry {
				Entry::Commit(c) => c,
				Entry::Lanes(lanes) => {
					row.push(vec![span(lanes.clone(), "mono muted")]);
					row.resize(cols.len(), Vec::new());
					return row;
				},
			};
			if graph {
				row.push(vec![span(commit.graph.clone(), "mono muted")]);
			}
			row.push(vec![span(short(&commit.sha), SHA)]);
			let tone = if commit.merge.is_empty() { "" } else { "muted" };
			let mut subject = vec![span(commit.subject(), tone)];
			subject.extend(chips(&commit.refs, log.remotes, log.extra));
			row.push(subject);
			if authors {
				row.push(vec![span(commit.author_name(), "muted")]);
			}
			if dates {
				row.push(vec![span(when(&commit.date, now), "muted")]);
			}
			row
		})
		.collect();
	Some(with_overflow(build::table(cols, rows), log.entry_count()))
}

/// `node`, followed by an overflow line when `total` exceeds what a view shows.
fn with_overflow(node: Node, total: usize) -> Node {
	if total > MAX_ROWS {
		build::col(vec![node, build::overflow(total - MAX_ROWS)])
	} else {
		node
	}
}

/// A bare card per commit (`log`, `show`): sha, subject and refs in the head;
/// author, date and parents as kv (on one line when `inline`, as a log reads);
/// the message body as markdown; then the commit's diffs or stats.
fn commit_cards(log: &LogView<'_>, cwd: Option<&Path>, now: i64, inline: bool) -> Option<Node> {
	let total = log.commits().count();
	if total == 0 {
		return None;
	}
	let cap = if log.commits().any(|c| !c.files.is_empty()) {
		MAX_CARDS
	} else {
		MAX_MESSAGES
	};
	let mut nodes = Vec::new();
	let pre = log.pre_joined();
	if !pre.trim().is_empty() {
		nodes.push(build::text(vec![span(pre.trim_end(), "muted")]).prop("wrap", true));
	}
	let mut author: Option<&str> = None;
	nodes.extend(log.commits().take(cap).map(|c| {
		// An author repeated from the card above goes without saying.
		let same = author == Some(c.author.as_str());
		author = Some(c.author.as_str());
		commit_card(c, log.remotes, log.extra, cwd, now, inline, same)
	}));
	if total > cap {
		nodes.push(build::overflow(total - cap));
	}
	Some(build::col(nodes))
}

/// One commit as a bare card, its kv on one line when `inline`, without its
/// author when `same_author` (the card above has the same one).
fn commit_card(
	commit: &Commit,
	remotes: &HashSet<String>,
	extra: &HashSet<String>,
	cwd: Option<&Path>,
	now: i64,
	inline: bool,
	same_author: bool,
) -> Node {
	let mut head =
		vec![span(short(&commit.sha), SHA), span(" ", ""), span(commit.subject(), "strong")];
	head.extend(chips(&commit.refs, remotes, extra));
	let mut meta = Vec::new();
	if !commit.author.is_empty() && !same_author {
		meta.push((vec![span(stencil_i18n::tr!("git_history.author"), "")], vec![span(
			commit.author.clone(),
			"",
		)]));
	}
	if !commit.date.is_empty() {
		// The relative age; the absolute date is its tooltip.
		let ago = when(&commit.date, now);
		let date = if ago == commit.date {
			vec![span(commit.date.clone(), "")]
		} else {
			let mut rel = span(ago, "");
			rel["title"] = serde_json::Value::String(commit.date.clone());
			vec![rel]
		};
		meta.push((vec![span(stencil_i18n::tr!("git_history.date"), "")], date));
	}
	if !commit.merge.is_empty() {
		let parents = commit
			.merge
			.iter()
			.flat_map(|p| [span(p.clone(), ""), span(" ", "")])
			.collect();
		meta.push((vec![span(stencil_i18n::tr!("git_history.merge"), "")], parents));
	}
	let mut children = Vec::new();
	if !meta.is_empty() {
		let kv = build::kv(meta);
		children.push(if inline {
			kv.prop("layout", "inline")
		} else {
			kv
		});
	}
	let body = commit.body();
	if !body.is_empty() {
		children.push(build::md(body));
	}
	children.extend(files(&commit.sha, &commit.files, cwd));
	build::card(head, children)
		.prop("variant", "bare")
		.key(commit.sha.clone())
}

/// File output of a commit or stash: stat lines as one table with change
/// meters, name lists as a list, summary lines muted, and its patch as a card
/// per file ([`git_tree::FileDiff::card`]) keyed `key:path`.
fn files(key: &str, lines: &[String], cwd: Option<&Path>) -> Vec<Node> {
	let start = lines
		.iter()
		.position(|l| is_diff_header(l))
		.unwrap_or(lines.len());
	let (pre, diffs) = lines.split_at(start);
	let mut stats = Vec::new();
	let mut items = Vec::new();
	let mut notes = Vec::new();
	for line in pre
		.iter()
		.map(|l| l.trim_end())
		.filter(|l| !l.trim().is_empty())
	{
		if let Some(stat) = stat(line) {
			stats.push(stat);
		} else if let Some(item) = name_status(line, cwd) {
			items.push(item);
		} else if line.starts_with(' ') {
			notes.push(line.trim());
		} else {
			let path = git_tree::unquote(line);
			items.push(Item { label: vec![path_span(&path, cwd)], ..Item::default() });
		}
	}
	let mut nodes = Vec::new();
	if !stats.is_empty() {
		nodes.extend(git_tree::stat_table(&stats, cwd));
	}
	if !items.is_empty() {
		nodes.push(build::list(items));
	}
	if !notes.is_empty() {
		nodes.push(build::text(vec![span(notes.join("\n"), "muted")]));
	}
	// The blank line before a log's next commit is no line of the last hunk.
	let end = diffs
		.iter()
		.rposition(|l| !l.is_empty())
		.map_or(0, |i| i + 1);
	nodes.extend(
		git_tree::patch_files(diffs[..end].iter().map(String::as_str))
			.iter()
			.map(|f| f.card(Some(key), cwd)),
	);
	nodes
}

/// Whether `line` starts a file's diff.
fn is_diff_header(line: &str) -> bool {
	["diff --git ", "diff --cc ", "diff --combined "]
		.iter()
		.any(|p| line.starts_with(p))
}

/// A `path` span: a link unless it's a stat's shortened (`.../x`) or rename (`a
/// => b`) form.
fn path_span(path: &str, cwd: Option<&Path>) -> Span {
	if path.starts_with("...") || path.contains(" => ") {
		span(path, "path")
	} else {
		build::path(path, cwd)
	}
}

/// A `--name-status` line (`M  path`, `R100  old  new`; the tabs arrive as
/// spaces) as a list item with its status letter.
fn name_status(line: &str, cwd: Option<&Path>) -> Option<Item> {
	let (status, paths) = line.split_once(char::is_whitespace)?;
	let letter = status.chars().next()?;
	if !"ACDMRTUXB".contains(letter) || !status[1..].bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let tone = match letter {
		'A' => "success",
		'D' => "error",
		'R' | 'C' => "info",
		'U' => "warning",
		_ => "accent",
	};
	let paths = paths.trim();
	let path = match letter {
		'R' | 'C' if paths.contains('"') => git_tree::renamed(paths, " ").0,
		'R' | 'C' => paths
			.rsplit(char::is_whitespace)
			.next()
			.unwrap_or(paths)
			.to_owned(),
		_ => git_tree::unquote(paths),
	};
	Some(Item {
		label: vec![path_span(&path, cwd)],
		value: vec![span(letter.to_string(), tone)],
		..Item::default()
	})
}

/// A `--stat` (` path | 12 +++--`) or `--numstat` (`12  3  path`, exact counts)
/// line, or `None` when `line` isn't one.
fn stat(line: &str) -> Option<StatRow> {
	if line.contains(" | ") {
		return git_tree::stat_row(line);
	}
	let mut words = line.split_whitespace();
	let (ins, del) = (words.next()?, words.next()?);
	let count = |s: &str| {
		if s == "-" {
			Some(0)
		} else {
			s.parse::<usize>().ok()
		}
	};
	let (added, removed) = (count(ins)?, count(del)?);
	let path = line.trim_start()[ins.len()..].trim_start()[del.len()..].trim();
	if path.is_empty() {
		return None;
	}
	let (path, from) = git_tree::stat_path(path);
	if ins == "-" {
		return Some(StatRow {
			path,
			from,
			count: None,
			ins: 0,
			del: 0,
			note: Some("binary".into()),
		});
	}
	Some(StatRow { path, from, count: Some(added + removed), ins: added, del: removed, note: None })
}

/// `git show <rev>:<path>`: a tree listing as a path list, a blob as code
/// highlighted by its path.
fn blob(lines: &[String], path: &str, cwd: Option<&Path>) -> Option<Node> {
	let first = lines.first()?;
	if first.starts_with("tree ") && lines.get(1).is_some_and(|l| l.is_empty()) {
		let dir = path.trim_end_matches('/');
		let items = lines[2..]
			.iter()
			.filter(|l| !l.is_empty())
			.take(MAX_ROWS)
			.map(|name| {
				let full = if dir.is_empty() {
					name.clone()
				} else {
					format!("{dir}/{name}")
				};
				Item { label: vec![path_span(&full, cwd)], ..Item::default() }
			})
			.collect();
		return Some(with_overflow(build::list(items), lines.len() - 2));
	}
	let shown = &lines[..lines.len().min(MAX_ROWS)];
	let code = build::code(shown.join("\n"), None, Some(1)).prop("path", path);
	Some(with_overflow(code, lines.len()))
}

/// One `git reflog` line: `<sha> [(refs)] <selector>: <action>: <message>`.
#[derive(Debug, PartialEq, Eq)]
struct RefEntry<'a> {
	sha:      &'a str,
	refs:     Vec<Ref>,
	selector: &'a str,
	action:   &'a str,
	message:  &'a str,
}

impl<'a> RefEntry<'a> {
	/// Reads a reflog line, or `None` when `line` isn't one.
	fn parse(line: &'a str) -> Option<Self> {
		let (sha, rest) = line.split_once(' ')?;
		if !is_sha(sha) {
			return None;
		}
		let (refs, rest) = decorations(rest);
		let (selector, rest) = rest
			.split_once(": ")
			.or_else(|| rest.strip_suffix(':').map(|s| (s, "")))?;
		if !selector.contains("@{") {
			return None;
		}
		let (action, message) = rest.split_once(": ").unwrap_or((rest, ""));
		Some(Self { sha, refs, selector, action, message })
	}

	/// Converts this borrowed reflog entry into owned storage for incremental
	/// accumulation.
	fn into_owned(self) -> OwnedRefEntry {
		OwnedRefEntry {
			sha:      self.sha.to_owned(),
			refs:     self.refs,
			selector: self.selector.to_owned(),
			action:   self.action.to_owned(),
			message:  self.message.to_owned(),
		}
	}

	/// The action's tone: new commits succeed, resets are destructive, rebases
	/// rewrite, checkouts move.
	#[cfg(test)]
	fn tone(&self) -> &'static str {
		action_tone(self.action)
	}
}

/// Owned form of [`RefEntry`] stored incrementally as lines arrive.
struct OwnedRefEntry {
	sha:      String,
	refs:     Vec<Ref>,
	selector: String,
	action:   String,
	message:  String,
}

impl OwnedRefEntry {
	/// The action's tone: new commits succeed, resets are destructive, rebases
	/// rewrite, checkouts move.
	fn tone(&self) -> &'static str {
		action_tone(&self.action)
	}
}

/// The action's tone: new commits succeed, resets are destructive, rebases
/// rewrite, checkouts move.
fn action_tone(action: &str) -> &'static str {
	match action.split([' ', ':']).next().unwrap_or_default() {
		"commit" | "initial" => "success",
		"checkout" | "switch" | "branch" | "clone" => "info",
		"rebase" | "cherry-pick" | "revert" => "warning",
		"reset" => "error",
		"merge" | "pull" | "fetch" => "accent",
		_ => "muted",
	}
}

/// The reflog as a table: sha, selector, action chip, message; branches git
/// painted as remote ones read as `remotes` or `extra`.
fn reflog_rows(
	committed: &[OwnedRefEntry],
	tail: &[OwnedRefEntry],
	remotes: &HashSet<String>,
	extra: &HashSet<String>,
) -> Option<Node> {
	let total = committed.len() + tail.len();
	if total == 0 {
		return None;
	}
	let cols = vec![
		Col { priority: 8, ..Col::new("sha", stencil_i18n::tr!("git_history.commit")) },
		Col { priority: 6, ..Col::new("selector", stencil_i18n::tr!("git_history.ref")) },
		Col { priority: 7, ..Col::new("action", stencil_i18n::tr!("git_history.action")) },
		Col {
			priority: 10,
			grow: 1.0,
			..Col::new("message", stencil_i18n::tr!("git_history.message"))
		},
	];
	let rows = committed
		.iter()
		.chain(tail)
		.take(MAX_ROWS)
		.map(|e| {
			let mut message = vec![span(e.message.as_str(), "")];
			message.extend(chips(&e.refs, remotes, extra));
			let action = if e.action.is_empty() {
				Vec::new()
			} else {
				vec![span(e.action.as_str(), &format!("mark {}", e.tone()))]
			};
			vec![vec![span(e.sha.as_str(), SHA)], vec![span(e.selector.as_str(), "")], action, message]
		})
		.collect();
	Some(with_overflow(build::table(cols, rows), total))
}

/// Parses one `git stash list` line into a list item.
fn stash_item(line: &str) -> Option<Item> {
	let (selector, rest) = line.split_once(": ")?;
	if !selector.contains("@{") {
		return None;
	}
	let (label, detail) = if let Some(rest) = rest.strip_prefix("WIP on ") {
		let (branch, commit) = rest.split_once(": ").unwrap_or((rest, ""));
		let (sha, subject) = commit
			.split_once(' ')
			.filter(|(s, _)| is_sha(s))
			.unwrap_or(("", commit));
		let mut detail =
			vec![span(stencil_i18n::tr!("git_history.wip_on", branch = branch), "muted")];
		if !sha.is_empty() {
			detail.push(span(" · ", "muted"));
			detail.push(span(sha, "muted"));
		}
		(subject, detail)
	} else if let Some(rest) = rest.strip_prefix("On ") {
		let (branch, message) = rest.split_once(": ").unwrap_or(("", rest));
		(message, vec![span(stencil_i18n::tr!("git_history.on", branch = branch), "muted")])
	} else {
		(rest, Vec::new())
	};
	Some(Item {
		label: vec![span(label, "")],
		detail,
		value: vec![span(selector, "muted")],
		..Item::default()
	})
}

/// One line of default `git blame` output: `[^]<sha> [path] [orig] (<author>
/// <date> <line>) <code>`.
#[derive(Debug, PartialEq, Eq)]
struct BlameLine<'a> {
	sha:      &'a str,
	/// A `^sha` boundary commit: the line predates the blamed range.
	boundary: bool,
	author:   &'a str,
	date:     &'a str,
	line:     u32,
	code:     &'a str,
}

fn all_digits(b: &[u8]) -> bool {
	!b.is_empty() && b.iter().all(u8::is_ascii_digit)
}

fn is_tz(b: &[u8]) -> bool {
	b == b"Z"
		|| (b.len() == 5 && matches!(b[0], b'+' | b'-') && all_digits(&b[1..]))
		|| (b.len() == 6
			&& matches!(b[0], b'+' | b'-')
			&& all_digits(&b[1..3])
			&& b[3] == b':'
			&& all_digits(&b[4..6]))
}

fn is_clock(b: &[u8]) -> bool {
	b.len() == 8
		&& b[2] == b':'
		&& b[5] == b':'
		&& all_digits(&b[..2])
		&& all_digits(&b[3..5])
		&& all_digits(&b[6..8])
}

/// `Thu Dec 24 16:51:31 2026` with optional zone (`--date=default` / `local`).
fn is_ctime(s: &str) -> bool {
	let mut it = s.split(' ');
	let (Some(wd), Some(mon), Some(day), Some(cl), Some(year), z) =
		(it.next(), it.next(), it.next(), it.next(), it.next(), it.next())
	else {
		return false;
	};
	if it.next().is_some()
		|| wd.len() != 3
		|| !wd.bytes().all(|b| b.is_ascii_alphabetic())
		|| mon.len() != 3
		|| !mon.bytes().all(|b| b.is_ascii_alphabetic())
		|| !(1..=2).contains(&day.len())
		|| !all_digits(day.as_bytes())
		|| !is_clock(cl.as_bytes())
		|| year.len() != 4
		|| !all_digits(year.as_bytes())
	{
		return false;
	}
	z.is_none_or(|z| is_tz(z.as_bytes()))
}

/// A whole git blame date field (`--date=` iso/default including `YYYY/MM/DD`,
/// short, raw, unix, ctime, relative including multi-unit `1 year, 2 months
/// ago`, or rfc).
fn is_blame_date(s: &str) -> bool {
	let b = s.as_bytes();
	let iso_day = b.len() >= 10
		&& b[4] == b[7]
		&& matches!(b[4], b'-' | b'/')
		&& all_digits(&b[..4])
		&& all_digits(&b[5..7])
		&& all_digits(&b[8..10]);
	if iso_day {
		if b.len() == 10 {
			return true;
		}
		if b[10] == b' ' {
			let rest = &b[11..];
			return is_clock(rest)
				|| (rest.len() == 14 && is_clock(&rest[..8]) && rest[8] == b' ' && is_tz(&rest[9..]));
		}
		if b[10] == b'T' {
			let rest = &b[11..];
			return is_clock(rest) || (rest.len() > 8 && is_clock(&rest[..8]) && is_tz(&rest[8..]));
		}
		return false;
	}
	if let Some(rel) = s.strip_suffix(" ago") {
		return rel.split(", ").all(|part| {
			part.split_once(' ').is_some_and(|(n, unit)| {
				all_digits(n.as_bytes())
					&& !unit.is_empty()
					&& unit.bytes().all(|b| b.is_ascii_alphabetic())
			})
		});
	}
	if is_ctime(s) || all_digits(b) {
		return true;
	}
	if let Some((n, z)) = s.split_once(' ')
		&& all_digits(n.as_bytes())
		&& is_tz(z.as_bytes())
	{
		return true;
	}
	// `--date=rfc`: `Thu, 24 Dec 2026 15:27:07 +0800`.
	if let Some((day_name, rest)) = s.split_once(", ")
		&& day_name.len() == 3
		&& day_name.bytes().all(|b| b.is_ascii_alphabetic())
	{
		let mut it = rest.split(' ');
		if let (Some(d), Some(m), Some(y), Some(cl), Some(z)) =
			(it.next(), it.next(), it.next(), it.next(), it.next())
		{
			return it.next().is_none()
				&& (1..=2).contains(&d.len())
				&& all_digits(d.as_bytes())
				&& m.len() == 3
				&& m.bytes().all(|b| b.is_ascii_alphabetic())
				&& y.len() == 4
				&& all_digits(y.as_bytes())
				&& is_clock(cl.as_bytes())
				&& is_tz(z.as_bytes());
		}
	}
	false
}

impl<'a> BlameLine<'a> {
	/// Reads a blame line, or `None` when `text` isn't one.
	fn parse(text: &'a str, date_gaps: usize) -> Option<Self> {
		let (sha, rest) = text.split_once(' ')?;
		let (boundary, sha) = sha.strip_prefix('^').map_or((false, sha), |s| (true, s));
		if !is_sha(sha) {
			return None;
		}
		let inner = &rest[rest.find('(')? + 1..];
		let mut from = 0;
		let (meta, number, code) = loop {
			let close = from + inner[from..].find(')')?;
			let head = &inner[..close];
			let meta = head.trim_end_matches(|c: char| c.is_ascii_digit());
			if meta.len() < head.len() && meta.ends_with(' ') {
				break (meta.trim(), &head[meta.len()..], &inner[close + 1..]);
			}
			from = close + 1;
		};
		// The longest built-in dates (ctime and RFC) span six words. Look
		// for the longest match there, never inside a custom format's last
		// words: the year in `%d %b %Y` is not a Unix timestamp.
		let (author, date) = meta
			.rmatch_indices(' ')
			.filter(|(i, _)| !meta[i + 1..].starts_with(' '))
			.take(6)
			.skip(date_gaps)
			.filter(|(i, _)| is_blame_date(&meta[i + 1..]))
			.last()
			// Custom `--date=format:` / `--date=human` shapes outside `is_blame_date`
			// keep the previous first-space-before-a-digit boundary.
			.or_else(|| {
				meta
					.match_indices(' ')
					.find(|(i, _)| meta[i + 1..].starts_with(|c: char| c.is_ascii_digit()))
			})
			.map_or((meta, ""), |(i, _)| (meta[..i].trim_end(), &meta[i + 1..]));
		Some(Self {
			sha,
			boundary,
			author,
			date,
			line: number.parse().ok()?,
			code: code.strip_prefix(' ').unwrap_or(code),
		})
	}

	/// Converts this borrowed blame line into owned storage for incremental
	/// accumulation.
	fn into_owned(self) -> OwnedBlameLine {
		OwnedBlameLine {
			sha:      self.sha.to_owned(),
			boundary: self.boundary,
			author:   self.author.to_owned(),
			date:     self.date.to_owned(),
			line:     self.line,
			code:     self.code.to_owned(),
		}
	}
}

/// Owned form of [`BlameLine`] stored incrementally as lines arrive.
struct OwnedBlameLine {
	sha:      String,
	boundary: bool,
	author:   String,
	date:     String,
	line:     u32,
	code:     String,
}

/// `git blame` as a table: the commit (sha and author) and its age on the first
/// line of each run of lines from the same commit, the line number, and the
/// code.
fn blame_rows(committed: &[OwnedBlameLine], tail: &[OwnedBlameLine], now: i64) -> Option<Node> {
	let total = committed.len() + tail.len();
	if total == 0 {
		return None;
	}
	let cols = vec![
		Col { priority: 6, ..Col::new("commit", stencil_i18n::tr!("git_history.commit")) },
		Col {
			priority: 4,
			align: Align::End,
			..Col::new("age", stencil_i18n::tr!("git_history.age"))
		},
		Col {
			priority: 8,
			align: Align::End,
			..Col::new("line", stencil_i18n::tr!("git_history.line"))
		},
		Col { priority: 10, grow: 1.0, ..Col::new("code", "") },
	];
	let mut prev_sha: Option<&str> = None;
	let rows = committed
		.iter()
		.chain(tail)
		.take(MAX_ROWS)
		.map(|b| {
			let first = prev_sha != Some(b.sha.as_str());
			prev_sha = Some(b.sha.as_str());
			let (commit, age) = if first {
				let sha = if b.boundary {
					format!("^{}", short(&b.sha))
				} else {
					short(&b.sha).to_owned()
				};
				let commit = vec![span(sha, "muted"), span(" ", ""), span(b.author.as_str(), "")];
				let age = match epoch(&b.date) {
					Some(t) => span(ago(now, t, Format::COMPACT), age_tone(now - t)),
					None => span(b.date.as_str(), "muted"),
				};
				(commit, vec![age])
			} else {
				(Vec::new(), Vec::new())
			};
			vec![commit, age, vec![span(b.line.to_string(), "num muted")], vec![span(
				b.code.as_str(),
				"mono",
			)]]
		})
		.collect();
	Some(with_overflow(build::table(cols, rows), total))
}

/// Style of an age: this week's changes stand out, older ones fade.
const fn age_tone(secs: i64) -> &'static str {
	const DAY: i64 = 86_400;
	match secs {
		s if s < 7 * DAY => "accent",
		s if s < 30 * DAY => "info",
		s if s < 365 * DAY => "",
		_ => "muted",
	}
}

/// `git shortlog`: with `-s`, an author bar chart and a count table; otherwise
/// a section per author listing the subjects.
fn shortlog(lines: &[String]) -> Option<Node> {
	let counts: Option<Vec<(&str, u64)>> = lines
		.iter()
		.filter(|l| !l.trim().is_empty())
		.map(|l| {
			let (count, name) = l.trim_start().split_once(char::is_whitespace)?;
			Some((name.trim(), count.parse().ok()?))
		})
		.collect();
	match counts {
		Some(counts) if !counts.is_empty() => Some(author_counts(&counts)),
		_ => author_groups(lines),
	}
}

/// Authors that make the bar chart (the rest stay in the table).
const MAX_BARS: usize = 20;

/// `shortlog -s` counts as bars and a table with each author's share.
fn author_counts(counts: &[(&str, u64)]) -> Node {
	let total = counts.iter().map(|(_, n)| n).sum::<u64>().max(1) as f64;
	let name = |author: &str| {
		author
			.split_once(" <")
			.map_or(author, |(name, _)| name)
			.to_owned()
	};
	let mut top = counts.to_vec();
	top.sort_by_key(|&(_, n)| Reverse(n));
	let bars = build::bars(
		top.iter()
			.take(MAX_BARS)
			.map(|&(a, n)| (name(a), n as f64))
			.collect(),
	);
	let cols = vec![
		Col {
			priority: 10,
			grow: 1.0,
			..Col::new("author", stencil_i18n::tr!("git_history.author"))
		},
		Col {
			priority: 8,
			align: Align::End,
			..Col::new("commits", stencil_i18n::tr!("git_history.commits"))
		},
		Col {
			priority: 4,
			align: Align::End,
			..Col::new("share", stencil_i18n::tr!("git_history.share"))
		},
	];
	let rows = counts
		.iter()
		.take(MAX_ROWS)
		.map(|&(author, n)| {
			let mut who = vec![span(name(author), "")];
			if let Some((_, email)) = author.split_once(" <") {
				who.push(span(format!(" <{email}"), "muted"));
			}
			let share = format!("{:.1}%", n as f64 * 100.0 / total);
			vec![who, vec![span(n.to_string(), "num")], vec![span(share, "num muted")]]
		})
		.collect();
	build::col(vec![bars, with_overflow(build::table(cols, rows), counts.len())])
}

/// Default `shortlog` output (`Author (N):` then indented subjects) as a
/// section per author.
fn author_groups(lines: &[String]) -> Option<Node> {
	let mut sections: Vec<(Vec<Span>, Vec<Item>)> = Vec::new();
	for line in lines {
		if let Some(subject) = line.strip_prefix(' ') {
			let (_, items) = sections.last_mut()?;
			items.push(Item { label: vec![span(subject.trim(), "")], ..Item::default() });
		} else if let Some(head) = line.strip_suffix("):") {
			let (author, count) = head.rsplit_once(" (")?;
			sections.push((
				vec![span(author, "strong"), span(format!("  {count}"), "num muted")],
				Vec::new(),
			));
		} else if !line.is_empty() {
			return None;
		}
	}
	if sections.is_empty() {
		return None;
	}
	let nodes = sections
		.into_iter()
		.take(MAX_CARDS)
		.map(|(head, items)| build::section(head, vec![build::list(items)]))
		.collect();
	Some(build::col(nodes))
}

/// `date` as a relative age (`3 days ago`), unchanged when it already is one or
/// can't be read.
fn when(date: &str, now: i64) -> String {
	match epoch(date) {
		Some(t) if !date.ends_with(" ago") => ago(now, t, Format::PROSE),
		_ => date.to_owned(),
	}
}

/// Seconds since the Unix epoch now ([`stencil_time::clock::now`]: pinned in
/// headless runs; the web build's jiff reads the browser's clock).
fn now() -> i64 {
	stencil_time::clock::now().as_second()
}

/// Seconds since the Unix epoch of a date as git prints it (default `Wed Sep 30
/// 00:27:48 2026 +0200`, `iso`, `iso-strict`, `rfc`, `short`), or `None`
/// without a year, month and day.
fn epoch(date: &str) -> Option<i64> {
	const MONTHS: [&str; 12] =
		["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
	let (mut year, mut month, mut day) = (None, None, None);
	let (mut clock, mut zone) = (0, 0);
	for word in date.split([' ', ',', 'T']).filter(|w| !w.is_empty()) {
		let digits = |s: &str| {
			s.parse::<i64>()
				.ok()
				.filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
		};
		if let [y, m, d] = word.split('-').collect::<Vec<_>>()[..]
			&& y.len() == 4
		{
			(year, month, day) = (digits(y), digits(m), digits(d));
		} else if word.starts_with(|c: char| c.is_ascii_digit()) && word.contains(':') {
			let word = word.strip_suffix('Z').unwrap_or(word);
			let split = word.find(['+', '-']).unwrap_or(word.len());
			let mut hms = word[..split].split(':').map(digits);
			clock = hms.next()?? * 3_600
				+ hms.next().flatten().unwrap_or(0) * 60
				+ hms.next().flatten().unwrap_or(0);
			zone = offset(&word[split..]).unwrap_or(0);
		} else if word.starts_with(['+', '-']) {
			zone = offset(word)?;
		} else if let Some(m) = MONTHS
			.iter()
			.position(|m| word.get(..3).is_some_and(|w| w.eq_ignore_ascii_case(m)))
		{
			month = Some(m as i64 + 1);
		} else if let Some(n) = digits(word) {
			if word.len() == 4 {
				year = Some(n);
			} else {
				day = Some(n);
			}
		}
	}
	Some(days(year?, month?, day?) * 86_400 + clock - zone)
}

/// A `+0200`/`-07:00` zone as seconds east of UTC.
fn offset(zone: &str) -> Option<i64> {
	let sign = match zone.as_bytes().first()? {
		b'+' => 1,
		b'-' => -1,
		_ => return None,
	};
	let hhmm: String = zone[1..].chars().filter(|c| *c != ':').collect();
	if hhmm.len() != 4 || !hhmm.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let n: i64 = hhmm.parse().ok()?;
	Some(sign * (n / 100 * 3_600 + n % 100 * 60))
}

/// Days from 1970-01-01 to a proleptic Gregorian date.
const fn days(year: i64, month: i64, day: i64) -> i64 {
	let year = if month <= 2 { year - 1 } else { year };
	let era = year.div_euclid(400);
	let yoe = year - era * 400;
	let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
	let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
	era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
	use serde_json::Value;
	use stencil_term::Invocation;

	use super::*;
	use crate::testing;

	const LOG_MEDIUM: &str = include_str!("../tests/fixtures/git_history/log_medium.txt");
	const LOG_MERGE: &str = include_str!("../tests/fixtures/git_history/log_merge.txt");
	const LOG_GRAPH: &str = include_str!("../tests/fixtures/git_history/log_graph.txt");
	const LOG_ONELINE: &str = include_str!("../tests/fixtures/git_history/log_oneline.txt");
	const LOG_DECORATE: &str = include_str!("../tests/fixtures/git_history/log_decorate.txt");
	const LOG_ONELINE_DECORATE: &str =
		include_str!("../tests/fixtures/git_history/log_oneline_decorate.txt");
	const LOG_PATCH: &str = include_str!("../tests/fixtures/git_history/log_patch.txt");
	const LOG_STAT: &str = include_str!("../tests/fixtures/git_history/log_stat.txt");
	const SHOW_STAT: &str = include_str!("../tests/fixtures/git_history/show_stat.txt");
	const SHOW_PATCH: &str = include_str!("../tests/fixtures/git_history/show_patch.txt");
	const SHOW_FILE: &str = include_str!("../tests/fixtures/git_history/show_file.txt");
	const REFLOG: &str = include_str!("../tests/fixtures/git_history/reflog.txt");
	const STASH_LIST: &str = include_str!("../tests/fixtures/git_history/stash_list.txt");
	const STASH_SHOW: &str = include_str!("../tests/fixtures/git_history/stash_show.txt");
	const STASH_SHOW_P: &str = include_str!("../tests/fixtures/git_history/stash_show_p.txt");
	const BLAME: &str = include_str!("../tests/fixtures/git_history/blame.txt");
	const SHORTLOG: &str = include_str!("../tests/fixtures/git_history/shortlog.txt");

	fn lens(line: &str) -> Option<Box<dyn Lens>> {
		let run = Invocation { line, typed: line, cwd: Some(Path::new("/work/stencil")) };
		open(&Command::parse(&run)?)
	}

	fn view(line: &str, output: &str) -> Node {
		testing::view(lens(line).expect("recognized"), output, 0).expect("a view")
	}

	/// Output text as the lens receives it.
	fn texts(output: &str) -> Vec<String> {
		testing::lines(output).into_iter().map(|l| l.text).collect()
	}

	fn rows(node: &Node) -> &Vec<Value> {
		let table = testing::find(node, "table")[0];
		table["p"]["rows"].as_array().expect("rows")
	}

	fn cell(row: &Value, col: &str) -> String {
		row["cells"][col]
			.as_array()
			.map_or_default(|spans| spans.iter().filter_map(|s| s["t"].as_str()).collect())
	}

	fn styles(row: &Value, col: &str) -> Vec<String> {
		row["cells"][col]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s["s"].as_str().map(str::to_owned))
			.collect()
	}

	/// A card's styled head spans as (text, style).
	fn head(card: &Value) -> Vec<(&str, &str)> {
		card["p"]["head"]
			.as_array()
			.expect("head")
			.iter()
			.filter_map(|s| Some((s["t"].as_str()?, s["s"].as_str()?)))
			.collect()
	}

	/// The message body a card shows, if any.
	fn body(card: &Value) -> Option<&str> {
		testing::find(card, "md").first()?["p"]["text"].as_str()
	}

	#[test]
	fn recognizes_history_commands_and_ids() {
		for (line, id) in [
			("git log", "git.log"),
			("git -C /tmp --no-pager log --oneline --graph --decorate", "git.log"),
			("git log --pretty=fuller -n 3", "git.log"),
			("git log -p -n 2", "git.log"),
			("git --no-pager log", "git.log"),
			("git show HEAD --stat", "git.show"),
			("git show HEAD:Cargo.toml", "git.show"),
			("git reflog", "git.reflog"),
			("git reflog show main", "git.reflog"),
			("git stash list", "git.stash"),
			("git stash show -p stash@{1}", "git.stash"),
			("git blame -L 1,40 Cargo.toml", "git.blame"),
			("git shortlog -sn", "git.shortlog"),
		] {
			assert_eq!(lens(line).map(|l| l.id().to_owned()).as_deref(), Some(id), "{line}");
		}
	}

	#[test]
	fn declines_custom_formats_nul_output_and_graph_beside_diffs() {
		for line in [
			"git log --format=%h",
			"git log --pretty=format:%h%x09%s",
			"git log --pretty=tformat:%H",
			"git log --pretty=email",
			"git log --oneline --format=%s",
			"git log --graph -p",
			"git log --graph --stat",
			"git log -z",
			"git show --format=%B HEAD",
			"git stash",
			"git stash pop",
			"git stash list --format=%gd",
			"git reflog expire --all",
			"git blame --porcelain Cargo.toml",
			"git blame -s Cargo.toml",
			"git shortlog --format=%h",
			"git status",
			"git -p log",
			"git --paginate log --oneline",
			"git -C /tmp -p show HEAD",
		] {
			assert!(lens(line).is_none(), "{line}");
		}
		// Asked for, the pager owns the terminal for every git lens.
		for line in ["git -p diff", "git --paginate status", "git -p grep fn"] {
			assert!(testing::recognize(line).is_none(), "{line}");
		}
		assert_eq!(testing::recognize("git diff").as_deref(), Some("git.diff"));
		assert!(lens("git log --format=oneline").is_some(), "a named format is still readable");
	}

	#[test]
	fn log_medium_is_a_card_per_commit_with_its_whole_message() {
		let node = view("git log -n 20", LOG_MEDIUM);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 20);
		assert!(testing::find(&node, "table").is_empty());
		let head = head(cards[0]);
		assert_eq!(head[0], ("2d8aedcd", SHA));
		assert_eq!(
			head[1],
			("feat(daemon): implemented client-side error reporting and network retries", "strong")
		);
		assert_eq!(&head[2..], [
			("HEAD → main", "mark info strong"),
			("origin/main", "mark error"),
			("origin/HEAD", "mark error")
		]);
		let meta = testing::find(cards[0], "kv")[0];
		assert_eq!(meta["p"]["layout"], "inline", "a log's author and date share a line");
		let meta = meta.to_string();
		// The absolute date shows, or is the relative age's tooltip.
		assert!(meta.contains("can1357 <me@can.ac>") && meta.contains("Sep 30"), "{meta}");
		let body = body(cards[0]).expect("a body");
		assert!(body.starts_with("- Introduced a `client-errors` channel"), "{body}");
		assert_eq!(body.lines().count(), 4, "{body}");
	}

	#[test]
	fn log_decorations_take_git_colors_and_bodies_keep_their_paragraphs() {
		let node = view("git log --decorate", LOG_DECORATE);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 4);
		let chips = |card| -> Vec<(&str, &str)> {
			head(card)
				.into_iter()
				.filter(|(_, s)| s.starts_with("mark"))
				.collect()
		};
		assert_eq!(chips(cards[0]), [
			("HEAD → main", "mark info strong"),
			("v0.5.1", "mark warning")
		]);
		assert_eq!(chips(cards[1]), [("origin/main", "mark error"), ("origin/HEAD", "mark error")]);
		// `fork/feature/pager` reads like the local `feature/pager`: git's red
		// tells it is a remote one.
		assert_eq!(chips(cards[2]), [
			("v0.5.0", "mark warning"),
			("fork/feature/pager", "mark error"),
			("feature/pager", "mark success")
		]);
		assert!(chips(cards[3]).is_empty());
		assert_eq!(head(cards[3])[0], ("d899967b", SHA));
		assert_eq!(
			body(cards[1]),
			Some(
				"Refs read as git paints them: HEAD cyan, branches green,\nremotes red and tags \
				 yellow."
			)
		);
		assert_eq!(
			body(cards[2]),
			Some(
				"PageUp and PageDown now page the scrollback at a prompt.\nA running program still \
				 gets them.\n\n- kept Shift+PageUp\n- documented the opt-out"
			)
		);
		assert_eq!(body(cards[0]), None, "a subject alone has no body");
	}

	#[test]
	fn oneline_decorations_take_git_colors() {
		let node = view("git log --oneline --decorate", LOG_ONELINE_DECORATE);
		let rows = rows(&node);
		assert_eq!(rows.len(), 4);
		assert_eq!(cell(&rows[0], "sha"), "b62f51a");
		assert_eq!(styles(&rows[0], "sha"), [SHA]);
		assert_eq!(cell(&rows[0], "subject"), "docs: explain paging HEAD → main v0.5.1");
		assert_eq!(styles(&rows[0], "subject"), ["mark info strong", "mark warning"]);
		assert_eq!(
			cell(&rows[2], "subject"),
			"feat(term): read scrollback pages v0.5.0 fork/feature/pager feature/pager"
		);
		assert_eq!(styles(&rows[2], "subject"), ["mark warning", "mark error", "mark success"]);
		assert!(styles(&rows[3], "subject").is_empty());
	}

	#[test]
	fn merge_commits_keep_their_parents_and_full_message() {
		let log = history(&texts(LOG_MERGE), false, false);
		let commits: Vec<&Commit> = log.commits().collect();
		assert_eq!(commits.len(), 3);
		assert_eq!(commits[0].merge, ["49eaf1ae", "64d6c0af"]);
		assert_eq!(commits[0].subject(), "feat(canvas): merged wgpu canvas prototype with history");
		assert!(
			commits[0]
				.body()
				.starts_with("git-subtree-dir: crates/canvas")
		);
		assert_eq!(commits[1].merge, ["dbd9586d", "e78ac22b"]);
		assert!(commits[2].merge.is_empty());
		assert!(commits.iter().all(|c| c.files.is_empty()));
		let node = view("git log -n 3 910b12e1", LOG_MERGE);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 3);
		let meta = testing::find(cards[0], "kv")[0].to_string();
		assert!(meta.contains("Merge") && meta.contains("64d6c0af"), "{meta}");
		assert!(body(cards[0]).is_some_and(|b| b.starts_with("git-subtree-dir: crates/canvas")));
		assert!(
			!testing::find(cards[2], "kv")[0]
				.to_string()
				.contains("Merge")
		);
	}

	#[test]
	fn graph_keeps_lanes_per_row_and_lane_only_rows() {
		let node = view("git log --oneline --graph --decorate -n 20", LOG_GRAPH);
		let rows = rows(&node);
		assert_eq!(rows.len(), 22);
		let graphs: Vec<String> = rows.iter().take(4).map(|r| cell(r, "graph")).collect();
		assert_eq!(graphs, ["*", "|\\", "| *", "*"]);
		assert_eq!(cell(&rows[1], "sha"), "");
		assert_eq!(cell(&rows[2], "sha"), "64d6c0af");
		assert_eq!(cell(&rows[2], "subject"), "Initial commit");
		assert!(rows[0]["cells"].get("author").is_none());
	}

	#[test]
	fn graph_in_medium_format_strips_lanes_but_keeps_message_indentation() {
		let lines: Vec<String> = [
			"*   commit 910b12e10a89f06e493d84f3baf3fa8fe7eded6f",
			"|\\  Merge: 49eaf1ae 64d6c0af",
			"| | Author: can1357 <me@can.ac>",
			"| | Date:   Sat Aug 22 03:41:15 2026 +0200",
			"| |",
			"| |     merged canvas",
			"| |",
			"| |     - kept history",
			"| |",
			"| * commit 64d6c0af10a7751626e729b69c3a8dec4109aa0d",
			"|   Author: can1357 <me@can.ac>",
			"|",
			"|       Initial commit",
			"|/",
		]
		.map(str::to_owned)
		.to_vec();
		let log = history(&lines, false, true);
		let commits: Vec<&Commit> = log.commits().collect();
		assert_eq!(commits.len(), 2);
		assert_eq!(commits[0].graph, "*");
		assert_eq!(commits[0].merge.len(), 2);
		assert_eq!(commits[0].body(), "- kept history");
		assert_eq!(commits[1].graph, "| *");
		assert_eq!(commits[1].subject(), "Initial commit");
		assert_eq!(log.entries.last(), Some(&Entry::Lanes("|/".to_owned())));
	}

	#[test]
	fn oneline_reads_decorations_and_leaves_parenthesized_subjects_alone() {
		let node = view("git log --oneline -n 20", LOG_ONELINE);
		let rows = rows(&node);
		assert_eq!(rows.len(), 20);
		assert!(cell(&rows[0], "subject").contains("origin/HEAD"));
		assert!(rows[0]["cells"].get("date").is_none());
		let commit = oneline_commit("abc1234 (tag: v1.0, feat/x, upstream/main) fix (again)")
			.expect("a commit");
		assert_eq!(commit.refs, [
			Ref::Tag("v1.0".to_owned()),
			Ref::Branch("feat/x".to_owned()),
			Ref::Remote("upstream/main".to_owned())
		]);
		assert_eq!(commit.subject(), "fix (again)");
		assert!(oneline_commit("not-a-sha subject").is_none());
	}

	/// A card's head as text.
	fn head_text(card: &Node) -> String {
		card["p"]["head"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s["t"].as_str())
			.collect()
	}

	#[test]
	fn patch_log_is_a_card_per_commit_with_a_card_per_file_naming_it() {
		let node = view("git log -p -n 2", LOG_PATCH);
		let cards = testing::find(&node, "card");
		assert!(cards.iter().all(|c| c["p"]["variant"] == "bare"));
		// The native diff draws no header: the card around it names the file.
		let (commits, files): (Vec<&Node>, Vec<&Node>) = cards
			.into_iter()
			.partition(|c| testing::find(c, "card").len() > 1);
		assert_eq!(commits.len(), 2);
		let heads: Vec<String> = files.iter().map(|f| head_text(f)).collect();
		assert_eq!(heads, [
			"modified ARCHITECTURE.md  +4 −4",
			"deleted crates/ui/bindgen/.cargo/config.toml  +0 −4",
			"deleted crates/canvas/examples/gpu-editor/.cargo/config.toml  +0 −4",
		]);
		assert!(files.iter().all(|f| testing::find(f, "diff").len() == 1));
		assert_eq!(testing::find(&node, "md").len(), 2);
	}

	#[test]
	fn stat_log_shows_a_stat_table_per_commit_scaled_to_its_largest_change() {
		let node = view("git log --stat -n 3", LOG_STAT);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 3);
		// ARCHITECTURE.md: 8 changes, 4 each way (the graph's `++++----`, not
		// repeated as text).
		let plan = rows(cards[0]);
		assert_eq!(cell(&plan[0], "count"), "+4 −4");
		assert_eq!(bar_parts(&plan[0]), [0.5, 0.5]);
		let configs = rows(cards[1]);
		assert_eq!(configs.len(), 2, "one table holds the commit's files");
		assert!(configs.iter().all(|r| bar_parts(r) == [0.0, 1.0]));
		let api = stat(" web/relay/ui/src/api.ts             | 51 ++++++++++---").expect("stat");
		assert_eq!(
			(api.path.as_str(), api.count, api.ins, api.del),
			("web/relay/ui/src/api.ts", Some(51), 39, 12)
		);
		let binary = stat(" logo.png | Bin 0 -> 1234 bytes").expect("binary stat");
		assert_eq!((binary.count, binary.note.as_deref()), (None, Some("Bin 0 -> 1234 bytes")));
		let numstat = stat("12\t3\tsrc/{a => b}/lib.rs").expect("numstat");
		assert_eq!(
			(numstat.path.as_str(), numstat.from.as_deref()),
			("src/b/lib.rs", Some("src/a/lib.rs"))
		);
		assert_eq!(
			(numstat.count, numstat.ins, numstat.del),
			(Some(15), 12, 3),
			"numstat counts are exact"
		);
		assert!(stat(" 9 files changed, 171 insertions(+), 32 deletions(-)").is_none());
	}

	/// The insertion and deletion shares of a stat row's meter.
	fn bar_parts(row: &Value) -> Vec<f64> {
		row["cells"]["bar"]["meter"]["parts"]
			.as_array()
			.expect("parts")
			.iter()
			.filter_map(|p| p["value"].as_f64())
			.collect()
	}

	#[test]
	fn show_is_a_commit_card_with_meta_message_and_files() {
		let node = view("git show HEAD --stat", SHOW_STAT);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 1);
		assert_eq!(rows(cards[0]).len(), 9);
		assert!(
			rows(cards[0])
				.iter()
				.all(|r| r["cells"]["bar"]["meter"].is_object())
		);
		assert_eq!(testing::find(&node, "kv").len(), 1);
		let md = testing::find(&node, "md");
		assert!(
			md[0]["p"]["text"]
				.as_str()
				.expect("md")
				.starts_with("- Introduced a `client-errors` channel")
		);
		let note = testing::find(&node, "text");
		assert!(
			note
				.iter()
				.any(|t| t.to_string().contains("9 files changed"))
		);

		let node = view("git show 179e3174", SHOW_PATCH);
		let cards = testing::find(&node, "card");
		assert_eq!(cards.len(), 2);
		assert_eq!(head_text(cards[1]), "modified rust-toolchain.toml  +1 −1");
		assert_eq!(testing::find(cards[1], "diff").len(), 1);
	}

	#[test]
	fn commit_name_lists_link_the_files_git_quotes() {
		let commit = "commit 39857c8d39857c8d39857c8d39857c8d39857c8d\nAuthor: A <a@b.c>\nDate:   \
		              Mon Dec 21 10:00:00 2026 +0000\n\n    subject\n\n";
		for (flag, files, expected) in [
			("--name-only", r#""caf\303\251.txt""#, "caf%C3%A9.txt"),
			("--name-status", "A\t\"caf\\303\\251.txt\"", "caf%C3%A9.txt"),
			("--name-status", "R100\told notes.txt\t\"n\\303\\251 w.txt\"", "n%C3%A9%20w.txt"),
			("--name-status", "R100\t\"n\\303\\251 w.txt\"\tnew notes.txt", "new%20notes.txt"),
		] {
			let node = view(&format!("git show {flag}"), &format!("{commit}{files}\n"));
			let items = testing::find(&node, "item");
			assert_eq!(items.len(), 1, "{files}");
			assert_eq!(
				items[0]["p"]["label"][0]["href"],
				format!("file:///work/stencil/{expected}"),
				"{files}"
			);
		}
	}

	#[test]
	fn show_rev_path_is_code_named_by_its_path_and_fails_quietly() {
		let node = view("git show HEAD:rust-toolchain.toml", SHOW_FILE);
		let code = testing::find(&node, "code");
		assert_eq!(code[0]["p"]["path"], "rust-toolchain.toml");
		assert!(
			code[0]["p"]["text"]
				.as_str()
				.expect("text")
				.starts_with("[toolchain]\nchannel")
		);
		let failed = lens("git show HEAD:missing.rs").expect("recognized");
		assert!(
			testing::view(failed, "fatal: path 'missing.rs' does not exist in 'HEAD'\n", 128)
				.is_none()
		);
		let tree = view("git show HEAD:crates/", "tree HEAD:crates/\n\nlens/\nterm/\n");
		let items = testing::find(&tree, "item");
		assert_eq!(items.len(), 2);
		assert_eq!(items[1]["p"]["label"][0]["t"], "crates/term/");
	}

	#[test]
	fn reflog_rows_carry_selector_and_toned_action() {
		let node = view("git reflog -n 20", REFLOG);
		let rows = rows(&node);
		assert_eq!(rows.len(), 20);
		assert_eq!(cell(&rows[0], "selector"), "HEAD@{0}");
		assert!(cell(&rows[0], "message").contains("HEAD → main"));
		assert_eq!(cell(&rows[2], "action"), "");
		assert_eq!(cell(&rows[5], "action"), "reset");
		assert_eq!(styles(&rows[5], "action"), ["mark error"]);
		assert_eq!(cell(&rows[6], "action"), "commit (amend)");
		assert_eq!(styles(&rows[6], "action"), ["mark success"]);
		let merge = RefEntry::parse("abc1234 HEAD@{3}: merge feat: Fast-forward").expect("entry");
		assert_eq!(
			(merge.action, merge.message, merge.tone()),
			("merge feat", "Fast-forward", "accent")
		);
		assert!(RefEntry::parse("abc1234 not a reflog line").is_none());
	}

	#[test]
	fn stash_list_and_show() {
		let node = view("git stash list", STASH_LIST);
		let items = testing::find(&node, "item");
		assert_eq!(items.len(), 3);
		assert_eq!(
			items[0]["p"]["label"][0]["t"],
			"feat(daemon): implemented client-side error reporting and network retries"
		);
		assert!(items[0]["p"]["detail"].to_string().contains("2d8aedcd"));
		assert_eq!(items[1]["p"]["label"][0]["t"], "lens experiments");
		assert_eq!(items[1]["p"]["detail"][0]["t"], "on feat/lenses");
		assert_eq!(items[2]["p"]["value"][0]["t"], "stash@{2}");

		let node = view("git stash show", STASH_SHOW);
		assert_eq!(rows(&node).len(), 2);
		assert!(
			rows(&node)
				.iter()
				.all(|r| r["cells"]["bar"]["meter"].is_object())
		);
		let node = view("git stash show -p", STASH_SHOW_P);
		let diffs = testing::find(&node, "diff");
		assert_eq!(diffs.len(), 2);
		assert_eq!(diffs[1]["p"]["path"], "notes/lenses.txt");
	}

	#[test]
	fn blame_groups_runs_of_one_commit() {
		let node = view("git blame -L 1,40 Cargo.toml", BLAME);
		let rows = rows(&node);
		assert_eq!(rows.len(), 40);
		let starts: Vec<usize> = rows
			.iter()
			.enumerate()
			.filter(|(_, r)| !cell(r, "commit").is_empty())
			.map(|(i, _)| i)
			.collect();
		assert_eq!(&starts[..3], [0, 2, 5]);
		assert_eq!(cell(&rows[0], "commit"), "a2cbd77f4 can1357");
		assert!(cell(&rows[1], "age").is_empty());
		assert_eq!(cell(&rows[39], "line"), "40");
		assert_eq!(
			cell(&rows[2], "code"),
			"# Patched third-party sources (see `[patch.crates-io]`) and the repo's standalone"
		);
	}

	#[test]
	fn blame_reads_boundaries_emails_relative_dates_and_parens_in_code() {
		let text = "^a2cbd77 (<me@can.ac> 2026-09-28 07:48:33 +0200 12) fn main() { (1) }";
		let line = BlameLine::parse(text, 0).expect("blame");
		assert!(line.boundary);
		assert_eq!(
			(line.sha, line.author, line.line, line.code),
			("a2cbd77", "<me@can.ac>", 12, "fn main() { (1) }")
		);
		let relative =
			BlameLine::parse("a2cbd77f4 native/Cargo.toml (can1357 2 days ago             2) x", 0)
				.expect("blame");
		assert_eq!((relative.author, relative.date, relative.line), ("can1357", "2 days ago", 2));
		assert!(BlameLine::parse("a2cbd77f4 native/Cargo.toml 1) [workspace]", 0).is_none());
		let failed = lens("git blame Cargo.toml").expect("recognized");
		assert!(testing::view(failed, "fatal: no such path 'x' in HEAD\n", 128).is_none());
	}

	#[test]
	fn shortlog_summary_is_bars_and_a_share_table() {
		let node = view("git shortlog -sn HEAD", SHORTLOG);
		let chart = testing::find(&node, "chart");
		assert_eq!(chart[0]["p"]["series"].as_array().map(Vec::len), Some(3));
		let rows = rows(&node);
		assert_eq!(rows.len(), 3);
		assert_eq!(cell(&rows[0], "author"), "can1357");
		assert_eq!(cell(&rows[0], "commits"), "626");
		assert_eq!(cell(&rows[0], "share"), "99.4%");
		let grouped = view(
			"git shortlog",
			"can1357 (2):\n      feat: a\n      fix: b\n\nhubot (1):\n      docs: c\n",
		);
		let sections = testing::find(&grouped, "section");
		assert_eq!(sections.len(), 2);
		assert_eq!(testing::find(sections[0], "item").len(), 2);
	}

	#[test]
	fn dates_in_git_formats_share_one_instant() {
		let instant = epoch("Wed Sep 30 00:27:48 2026 +0200");
		assert!(instant.is_some());
		for date in [
			"2026-09-30 00:27:48 +0200",
			"2026-09-30T00:27:48+02:00",
			"Wed, 30 Sep 2026 00:27:48 +0200",
			"2026-09-29 22:27:48 +0000",
		] {
			assert_eq!(epoch(date), instant, "{date}");
		}
		assert_eq!(epoch("1970-01-02"), Some(86_400));
		assert_eq!(epoch("2 days ago"), None);
		assert_eq!(when("2 days ago", 0), "2 days ago");
	}

	#[test]
	fn streaming_matches_batch_and_parses_each_line_once() {
		for (cmd, fixture) in [
			("git log -n 20", LOG_MEDIUM),
			("git log --decorate", LOG_DECORATE),
			("git log --oneline --graph --decorate -n 20", LOG_GRAPH),
			("git log -p -n 2", LOG_PATCH),
			("git reflog -n 20", REFLOG),
			("git stash list", STASH_LIST),
			("git blame -L 1,40 Cargo.toml", BLAME),
		] {
			let all = testing::lines(fixture);
			let batch = view(cmd, fixture);
			let mut streamed = lens(cmd).expect("recognized");
			for (i, line) in all.iter().enumerate() {
				streamed.line(line);
				// Feed a live tail window of upcoming lines and render on every
				// tick.
				let tail = all[i + 1..(i + 4).min(all.len())].to_vec();
				streamed.tail(tail);
				let _ = streamed.view();
			}
			streamed.finish(0);
			assert_eq!(streamed.view().expect("streamed view"), batch, "{cmd}");
		}

		// Verify LogParser parses every committed line once regardless of live
		// ticks.
		let mut parser = LogParser::new(false, false);
		let all = testing::lines(LOG_MEDIUM);
		for (i, line) in all.iter().enumerate() {
			parser.push(&line.text);
			let _ = parser.overlay(&all[i + 1..(i + 3).min(all.len())]);
		}
		assert_eq!(parser.parsed_lines, all.len());
	}

	#[test]
	fn history_dirty_tracks_lines_and_tail() {
		let mut h = lens("git log --oneline").expect("recognized");
		let lines = testing::lines(LOG_ONELINE);
		assert!(h.dirty());
		h.line(&lines[0]);
		let first = h.view();
		assert!(!h.dirty());
		h.tail(Vec::new());
		assert!(!h.dirty());
		assert_eq!(h.view(), first);
		h.tail(vec![lines[1].clone()]);
		assert!(h.dirty());
		let with_tail = h.view();
		assert_ne!(with_tail, first);
		assert!(!h.dirty());
		h.tail(vec![lines[1].clone()]);
		assert!(!h.dirty());
	}

	#[test]
	fn live_log_view_substitutes_tail_continuation() {
		let commit1 = "commit 2222222222222222222222222222222222222222\nAuthor: A <a@b.c>\nDate:   \
		               Mon Dec 21 10:00:00 2026 +0000\n\n    first subject\n\n";
		let header2 = "commit 1111111111111111111111111111111111111111\nAuthor: B <b@b.c>\nDate:   \
		               Mon Dec 21 11:00:00 2026 +0000\n\n    second subject\n";
		// Each case's tail continues the last committed commit (its next
		// `--name-status` file line, or a body paragraph after a blank line).
		let cases = [
			(
				"git log --name-status",
				format!("{commit1}{header2}\n"),
				"M\tfirst_tail.rs\n",
				"first_tail.rs",
				"M\tsecond_tail.rs\n",
				"second_tail.rs",
			),
			(
				"git log",
				format!("{commit1}{header2}"),
				"\n    tail-only body paragraph\n",
				"tail-only body paragraph",
				"\n    replacement tail paragraph\n",
				"replacement tail paragraph",
			),
		];
		for (cmd, committed_raw, tail_raw, tail_marker, tail2_raw, tail2_marker) in cases {
			let committed_lines = testing::lines(&committed_raw);
			let tail_lines = testing::lines(tail_raw);
			let all_raw = format!("{committed_raw}{tail_raw}");
			let mut all_lines = committed_lines.clone();
			all_lines.extend(tail_lines.iter().cloned());
			assert_eq!(testing::lines(&all_raw), all_lines);
			let batch = testing::view(lens(cmd).expect("recognized"), &all_raw, 0).expect("batch");

			let mut l = lens(cmd).expect("recognized");
			for line in &committed_lines {
				l.line(line);
			}
			l.tail(tail_lines.clone());
			assert!(l.dirty());
			let live = l.view().expect("live view");
			assert!(live.to_string().contains(tail_marker), "{cmd}: {live}");
			assert_eq!(live, batch, "{cmd}: live view must match batch with tail");

			// Replacing `tail` must refresh the cached live view.
			let tail2_lines = testing::lines(tail2_raw);
			l.tail(tail2_lines);
			assert!(l.dirty());
			let live2 = l.view().expect("live view after tail replacement");
			assert!(live2.to_string().contains(tail2_marker), "{cmd}: {live2}");
			assert!(!live2.to_string().contains(tail_marker), "{cmd}: old tail still present");
			let batch2 = testing::view(
				lens(cmd).expect("recognized"),
				&format!("{committed_raw}{tail2_raw}"),
				0,
			)
			.expect("batch2");
			assert_eq!(live2, batch2, "{cmd}: replaced tail must match batch");

			// Once those lines arrive via `line` and `tail` clears, nothing
			// from the tail is duplicated.
			for line in &tail_lines {
				l.line(line);
			}
			l.tail(Vec::new());
			assert_eq!(l.view(), Some(batch.clone()), "{cmd}: after committing tail lines");
			l.finish(0);
			assert_eq!(l.view(), Some(batch), "{cmd}: after finish");
		}
	}

	#[test]
	fn blame_numeric_author_parse_keeps_date() {
		let cases = [
			(
				"510ab76 src/old name.txt (Studio 54 Films 2026-12-24 15:27:07 +0800 1) line1",
				"Studio 54 Films",
				"2026-12-24 15:27:07 +0800",
				1,
			),
			(
				"510ab76 src/old name.txt (Studio 54 Films 1 second ago           1) line1",
				"Studio 54 Films",
				"1 second ago",
				1,
			),
			(
				"510ab76 src/old name.txt (Studio 54 Films 3 months ago           2) line2",
				"Studio 54 Films",
				"3 months ago",
				2,
			),
			(
				"510ab76 src/old name.txt (Studio 54 Films 1766544427 3) line3",
				"Studio 54 Films",
				"1766544427",
				3,
			),
			("510ab76 src/old name.txt (<a@b> 2 days ago 4) four", "<a@b>", "2 days ago", 4),
			(
				"510ab76 src/old name.txt (can1357 2026-09-28 07:48:33 +0200 5) five",
				"can1357",
				"2026-09-28 07:48:33 +0200",
				5,
			),
			(
				"4e54660 src/a.txt (Studio 54 Films 2026-12-24T07:27:07Z 1) x",
				"Studio 54 Films",
				"2026-12-24T07:27:07Z",
				1,
			),
		];
		for (text, author, date, number) in cases {
			let line = BlameLine::parse(text, 0).expect("blame line");
			assert_eq!((line.author, line.date, line.line), (author, date, number), "{text}");
		}
		assert!(epoch("2026-12-24 15:27:07 +0800").is_some());
		let z_epoch = epoch("2026-12-24T07:27:07Z");
		assert!(z_epoch.is_some());
		assert_eq!(z_epoch, epoch("2026-12-24T07:27:07+0000"));
	}

	#[test]
	fn blame_numeric_author_view_keeps_full_name() {
		let blame = "510ab7600123456789abcdef0123456789abcdef src/old name.txt (Studio 54 Films \
		             2026-12-24 15:27:07 +0800 1) line1\n510ab7600123456789abcdef0123456789abcdef \
		             src/old name.txt (Studio 54 Films 2026-12-24 15:27:07 +0800 2) \
		             line2\n9f8e7d620123456789abcdef0123456789abcdef src/old name.txt (Studio 54 \
		             Films 1 second ago           3) line3\n";
		let node = view("git blame src/old name.txt", blame);
		let blame_rows = rows(&node);
		assert_eq!(blame_rows.len(), 3);
		assert!(
			cell(&blame_rows[0], "commit").contains("Studio 54 Films"),
			"{}",
			cell(&blame_rows[0], "commit")
		);
		let age = cell(&blame_rows[0], "age");
		assert!(!age.is_empty() && !age.contains("Films") && !age.contains("2026-12-24"), "{age}");
		assert!(cell(&blame_rows[1], "commit").is_empty());
		assert_eq!(cell(&blame_rows[2], "commit"), "9f8e7d62 Studio 54 Films");
		assert_eq!(cell(&blame_rows[2], "age"), "1 second ago");

		let z_blame = "510ab7600123456789abcdef0123456789abcdef src/a.txt (Studio 54 Films \
		               2026-12-24T07:27:07Z 1) x\n";
		let node = view("git blame --date=iso-strict src/a.txt", z_blame);
		let rows = rows(&node);
		assert_eq!(rows.len(), 1);
		assert!(cell(&rows[0], "commit").contains("Studio 54 Films"), "{}", cell(&rows[0], "commit"));
		let age = cell(&rows[0], "age");
		assert!(!age.is_empty() && !age.contains("Films"), "{age}");
		assert_ne!(age, "2026-12-24T07:27:07Z", "Z date should parse to an epoch age");
	}

	#[test]
	fn blame_multiline_and_raw_dates_keep_full_author() {
		let cases = [
			(
				"510ab76 src/old name.txt (Alice 1 year, 2 months ago 1) line1",
				"Alice",
				"1 year, 2 months ago",
				1,
			),
			(
				"510ab76 src/old name.txt (Studio 54 Films 1 year, 2 months ago 2) x",
				"Studio 54 Films",
				"1 year, 2 months ago",
				2,
			),
			("510ab76 src/old name.txt (Alice 1760925600 +0800 3) x", "Alice", "1760925600 +0800", 3),
			(
				"510ab76 src/old name.txt (Studio 54 Films 1760925600 +0800 4) x",
				"Studio 54 Films",
				"1760925600 +0800",
				4,
			),
			("510ab76 src/old name.txt (Alice 2026-12-24 5) x", "Alice", "2026-12-24", 5),
			(
				"510ab76 src/old name.txt (Alice 2026-12-24T15:27:07+08:00 6) x",
				"Alice",
				"2026-12-24T15:27:07+08:00",
				6,
			),
			(
				"510ab76 src/old name.txt (Alice Thu, 24 Dec 2026 15:27:07 +0800 7) x",
				"Alice",
				"Thu, 24 Dec 2026 15:27:07 +0800",
				7,
			),
		];
		for (text, author, date, number) in cases {
			let line = BlameLine::parse(text, 0).expect("blame line");
			assert_eq!((line.author, line.date, line.line), (author, date, number), "{text}");
		}

		let blame = "510ab7600123456789abcdef0123456789abcdef src/old name.txt (Alice 1 year, 2 \
		             months ago 1) line1\n";
		let node = view("git blame src/old name.txt", blame);
		let rows = rows(&node);
		assert_eq!(rows.len(), 1);
		let commit = cell(&rows[0], "commit");
		assert!(commit.ends_with(" Alice"), "{commit}");
		assert_eq!(cell(&rows[0], "age"), "1 year, 2 months ago");
	}

	#[test]
	fn blame_slash_ctime_and_custom_dates_keep_author_and_date() {
		let cases = [
			("c84588c src/a.txt (Alice 2026/12/24 1) x", "Alice", "2026/12/24", 1),
			("c84588c src/a.txt (Studio 54 Films 2026/12/24 2) x", "Studio 54 Films", "2026/12/24", 2),
			("4e54660 src/a.txt (Alice 24.12.2026 4) line", "Alice", "24.12.2026", 4),
			(
				"4e54660 src/a.txt (Studio 54 Films Thu Dec 24 16:51:31 2026 +0800 5) x",
				"Studio 54 Films",
				"Thu Dec 24 16:51:31 2026 +0800",
				5,
			),
			(
				"4e54660 src/a.txt (Alice Thu Dec 24 16:51:31 2026 6) x",
				"Alice",
				"Thu Dec 24 16:51:31 2026",
				6,
			),
		];
		for (text, author, date, number) in cases {
			let line = BlameLine::parse(text, 0).expect("blame line");
			assert_eq!((line.author, line.date, line.line), (author, date, number), "{text}");
		}

		let blame = "c84588c0123456789abcdef0123456789abcdef src/a.txt (Alice 2026/12/24 1) line 0\n";
		let node = view("git blame --date=format:%Y/%m/%d src/a.txt", blame);
		let rows = rows(&node);
		assert_eq!(rows.len(), 1);
		let commit = cell(&rows[0], "commit");
		assert!(commit.ends_with(" Alice"), "{commit}");
		assert_eq!(cell(&rows[0], "age"), "2026/12/24");
	}

	#[test]
	fn blame_keeps_a_custom_dates_numeric_suffix_in_the_age_column() {
		let cmd = "git blame --date='format:%Y %m %d' src/a.txt";
		let output = "c84588c (Alice 2026 12 24 1) x\n";
		let node = view(cmd, output);
		let row = &rows(&node)[0];
		assert_eq!(cell(row, "commit"), "c84588c Alice");
		assert_eq!(cell(row, "age"), "2026 12 24");

		let mut live = lens(cmd).expect("recognized");
		live.tail(testing::lines(output));
		assert_eq!(live.view(), Some(node));
	}

	#[test]
	fn age_tones_follow_recency() {
		assert_eq!(age_tone(86_400), "accent");
		assert_eq!(age_tone(800 * 86_400), "muted");
	}
}

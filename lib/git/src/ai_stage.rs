//! AI-assisted selective staging ("what should we stage?"), ported from
//! `omp git`'s `ai-stage.ts`.
//!
//! Every unit of unstaged change — each hunk of a tracked text file, each
//! untracked file, each binary file — is one independent judgment against
//! the user's instruction, with the whole changed-path list as contrast,
//! fanned out over at most [`CONCURRENCY`] requests at once. A unit whose
//! "part of it" probability reaches [`STAGE_THRESHOLD`] is accepted. The
//! strongest accepted units then face one verification pick with an
//! explicit "none of these" answer: when "none" reaches [`NONE_THRESHOLD`]
//! nothing is staged (per-unit scores have no null hypothesis). Last, since
//! a unit judged alone shows no dependency, each rejected unit sharing names
//! with accepted ones is judged against those ([`needs`]): one they need
//! (the import of a name they use, a caller of a function whose signature
//! they change) is accepted when "needed" reaches [`NEEDED_THRESHOLD`].
//! Accepted hunks are staged by their lines (a partial patch applied to the
//! index, `git apply --cached` semantics); accepted untracked and binary
//! files are staged whole — together one [`Op::StageSelection`].
//!
//! The units are read where the repository is ([`Job::StageUnits`]); the
//! judge is omp asked through a [`Gateway`] for level probabilities as JSON
//! ([`Judge`], a state machine the window steps as answers arrive);
//! [`parse_level`] reads them.
//!
//! [`Job::StageUnits`]: crate::worker::Job::StageUnits

use std::fmt::Write as _;
#[cfg(native)]
use std::{io::Read as _, path::Path};

use serde_json::{Value, json};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;

#[cfg(native)]
use crate::{Repo, lines};
use crate::{
	ai::{self, Ai, Gateway},
	model::{FileHunks, LineSel},
	ops::Op,
	worker::Units,
};

/// Judgments in flight at once.
pub const CONCURRENCY: usize = 16;
/// Head-truncation bound for a unit's change text (characters).
const UNIT_CHARS: usize = 2400;
/// "Part of it" probability at or above which a unit is staged: genuine
/// matches score ≥ 0.7, same-area noise settles around 0.5–0.65.
pub const STAGE_THRESHOLD: f64 = 0.6;
/// Highest-scoring accepted units shown together in the verification pick.
const VERIFY_CANDIDATES: usize = 8;
/// Per-candidate change text bound in the verification pick.
const VERIFY_CHARS: usize = 600;
/// "None of these" probability at or above which nothing is staged.
pub const NONE_THRESHOLD: f64 = 0.5;
/// "Needed" probability at or above which a rejected unit joins the accepted
/// ones: imports and callers they need score ≥ 0.95, unrelated work sharing
/// names with them ≤ 0.05.
pub const NEEDED_THRESHOLD: f64 = 0.6;

/// What one unit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UnitKind {
	/// One hunk of a modified file (its `+`/`-` lines).
	Hunk,
	/// The removed lines of a file being deleted.
	DeletedFile,
	/// The head of an untracked file.
	NewFile,
	/// A binary file (path only).
	Binary,
}

impl UnitKind {
	/// The name the judge sees.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Hunk => "hunk",
			Self::DeletedFile => "deleted file",
			Self::NewFile => "new file",
			Self::Binary => "binary",
		}
	}
}

/// One independently judged piece of the working tree.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unit {
	/// The file.
	pub path:      String,
	/// A hunk's changed lines (staged by line); `None` for units staged
	/// whole.
	pub lines:     Option<Vec<LineSel>>,
	/// Untracked (whole-file units only).
	pub untracked: bool,
	/// What it is.
	pub kind:      UnitKind,
	/// Bounded `+`/`−` lines or untracked-file head; `None` for binaries.
	pub change:    Option<String>,
}

/// What a run staged, for the status line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
	/// Files with at least one accepted unit.
	pub matched_files: usize,
	/// Files considered.
	pub total_files:   usize,
	/// Accepted hunks.
	pub staged_hunks:  usize,
	/// Hunks considered.
	pub total_hunks:   usize,
	/// Accepted untracked and binary files.
	pub whole_files:   usize,
}

impl Outcome {
	/// Whether anything was accepted.
	pub const fn any(&self) -> bool {
		self.staged_hunks > 0 || self.whole_files > 0
	}

	/// `Staged 2 of 9 hunks + 1 whole file (2/5 files matched)`, or
	/// `No changes matched "…"`.
	pub fn message(&self, instruction: &str) -> String {
		let staged = self.staged_hunks;
		let hunks = self.total_hunks;
		let whole = self.whole_files;
		let matched = self.matched_files;
		let total = self.total_files;
		match (staged > 0, whole > 0) {
			(false, false) => tr!("ai-stage.no-match", instruction = instruction.trim()),
			(true, false) => tr!(
				"ai-stage.hunks-staged",
				staged = staged,
				hunks = hunks,
				matched = matched,
				total = total
			),
			(false, true) => {
				tr!("ai-stage.files-staged", whole = whole, matched = matched, total = total)
			},
			(true, true) => tr!(
				"ai-stage.hunks-and-files-staged",
				staged = staged,
				hunks = hunks,
				whole = whole,
				matched = matched,
				total = total
			),
		}
	}
}

/// The decision of a run: the op that stages the accepted units (`None`
/// when nothing matched) and the counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
	/// What stages the accepted units.
	pub op:      Option<Op>,
	/// Counts for the status line.
	pub outcome: Outcome,
}

/// `text` head-truncated to `limit` characters with an ellipsis line.
pub fn bound(text: &str, limit: usize) -> String {
	match text.char_indices().nth(limit) {
		Some((cut, _)) => format!("{}\n…", &text[..cut]),
		None => text.to_owned(),
	}
}

/// The units of the tracked files' hunks (in order) followed by the
/// untracked files (`None` head: binary or unreadable), and every path.
pub fn units(
	tracked: Vec<FileHunks>,
	untracked: Vec<(String, Option<String>)>,
) -> (Vec<Unit>, Vec<String>) {
	let mut out = Vec::new();
	let mut paths = Vec::new();
	for file in tracked {
		paths.push(file.path.clone());
		if file.binary {
			out.push(Unit {
				path:      file.path,
				lines:     None,
				untracked: false,
				kind:      UnitKind::Binary,
				change:    None,
			});
			continue;
		}
		let kind = if file.deleted {
			UnitKind::DeletedFile
		} else {
			UnitKind::Hunk
		};
		for hunk in file.hunks {
			out.push(Unit {
				path: file.path.clone(),
				lines: Some(hunk.lines),
				untracked: false,
				kind,
				change: Some(bound(&hunk.change, UNIT_CHARS)),
			});
		}
	}
	for (path, head) in untracked {
		paths.push(path.clone());
		let kind = if head.is_some() {
			UnitKind::NewFile
		} else {
			UnitKind::Binary
		};
		out.push(Unit { path, lines: None, untracked: true, kind, change: head });
	}
	(out, paths)
}

#[cfg(native)]
/// The head of an untracked file as text (`…` marks a longer file);
/// `None` when it is binary (a NUL) or unreadable. A symlink reads as its
/// target path, like git stores it, so no content from outside the
/// repository gets in.
pub fn read_head(path: &Path) -> Option<String> {
	if std::fs::symlink_metadata(path).ok()?.is_symlink() {
		let target = std::fs::read_link(path).ok()?;
		return Some(bound(&target.to_string_lossy(), UNIT_CHARS));
	}
	let mut file = std::fs::File::open(path).ok()?;
	let size = file.metadata().ok()?.len();
	let mut bytes = Vec::new();
	// Four bytes per character bounds the UTF-8 head generously.
	file
		.by_ref()
		.take(UNIT_CHARS as u64 * 4)
		.read_to_end(&mut bytes)
		.ok()?;
	if bytes.contains(&0) {
		return None;
	}
	let text = String::from_utf8_lossy(&bytes);
	let head = bound(&text, UNIT_CHARS);
	let cut = head.len() != text.len() || size > bytes.len() as u64;
	Some(if cut && !head.ends_with('…') {
		format!("{head}\n…")
	} else {
		head
	})
}

#[cfg(native)]
/// The units of `repo`'s unstaged changes to the `tracked` paths (their
/// hunks) and the `untracked` files (their heads) ([`Job::StageUnits`]).
///
/// [`Job::StageUnits`]: crate::worker::Job::StageUnits
pub fn read_units(repo: &Repo, tracked: &[String], untracked: &[String]) -> Result<Units, String> {
	let hunks = lines::unstaged_hunks(repo, tracked).map_err(|e| e.to_string())?;
	let heads = untracked
		.iter()
		.map(|path| {
			let head = repo.abs(path).ok().and_then(|abs| read_head(&abs));
			(path.clone(), head)
		})
		.collect();
	let (units, paths) = units(hunks, heads);
	Ok(Units { units, paths })
}

/// System message of a unit judgment.
const UNIT_SYSTEM: &str = "You judge which working-tree changes belong to a git commit the user \
                           described. Reply with one JSON object and nothing else.";

/// The level descriptions of a unit judgment.
const LEVELS: [(&str, &str); 3] = [
	("unrelated", "Unrelated: different work that happens to be in the same tree."),
	(
		"tangential",
		"Tangential: same file, area, or vocabulary, but the user's words do not actually describe \
		 this particular change.",
	),
	(
		"part_of_it",
		"Part of it: the user's words describe this particular change (its content, its kind of \
		 edit, or this file by name).",
	),
];

/// The level descriptions of a "needed" judgment.
const NEEDED_LEVELS: [(&str, &str); 2] = [
	(
		"separate",
		"Separate: other work that happens to be in the same tree; the staged changes are complete \
		 without it.",
	),
	(
		"needed",
		"Needed: the staged changes depend on it or it completes them (it imports, declares, \
		 renames or adjusts something they use or change, such as a caller of a function whose \
		 signature they change, or it finishes the same edit), so committing them without it leaves \
		 the code broken or half-done.",
	),
];

/// `question`, its `levels`, `state`, and the reply format: each level's
/// probability.
fn level_prompt(question: &str, levels: &[(&str, &str)], state: &Value) -> String {
	let mut text = format!("{question}\n\nLevels:\n");
	for (key, meaning) in levels {
		let _ = writeln!(text, "- `{key}`: {meaning}");
	}
	let keys: Vec<String> = levels
		.iter()
		.map(|(key, _)| format!("\"{key}\": 0.0"))
		.collect();
	let _ = write!(
		text,
		"\nState:\n```json\n{state:#}\n```\n\nReply with the probability of each level, summing to \
		 1: {{{}}}.",
		keys.join(", ")
	);
	text
}

/// The user message judging `unit` against `instruction`.
pub fn unit_prompt(instruction: &str, all_paths: &[String], unit: &Unit) -> String {
	let mut state = json!({
		"instruction": instruction,
		"all_changed_files": all_paths,
		"path": unit.path,
		"kind": unit.kind.label(),
	});
	if let Some(change) = &unit.change {
		state["change"] = Value::from(change.as_str());
	}
	level_prompt(
		"The user is staging a git commit out of a working tree with many unrelated changes and \
		 described which changes they want. `all_changed_files` lists every changed path for \
		 contrast; the state then shows one unit of change: its `path`, its `kind` (`hunk`: the \
		 added + and removed − lines of one hunk of a modified file; `deleted file`: the head of \
		 the removed − lines of a file being deleted; `new file`: the head of an untracked file; \
		 `binary`: path only), and `change`. How much does this unit belong to what the user \
		 described?",
		&LEVELS,
		&state,
	)
}

/// The user message asking whether `unit` must be staged with the `staged`
/// units.
pub fn needed_prompt(instruction: &str, staged: &[&Unit], unit: &Unit) -> String {
	let staged: Vec<Value> = staged
		.iter()
		.map(|staged| {
			let change = staged.change.as_deref().unwrap_or_default();
			json!({ "path": staged.path, "change": bound(change, VERIFY_CHARS) })
		})
		.collect();
	let mut state = json!({
		"instruction": instruction,
		"staged": staged,
		"path": unit.path,
		"kind": unit.kind.label(),
	});
	if let Some(change) = &unit.change {
		state["change"] = Value::from(change.as_str());
	}
	level_prompt(
		"The user is staging a git commit and described which changes they want. The `staged` \
		 changes were judged to be that change; the unit at `path` (its `kind` and `change`) was \
		 not. Does it have to be staged together with them?",
		&NEEDED_LEVELS,
		&state,
	)
}

/// The user message of the verification pick over `candidates` (keys
/// `c0`, `c1`, … and `none`).
pub fn verify_prompt(instruction: &str, candidates: &[&Unit]) -> String {
	let listed: Vec<Value> = candidates
		.iter()
		.enumerate()
		.map(|(at, unit)| {
			let mut c =
				json!({ "key": format!("c{at}"), "path": unit.path, "kind": unit.kind.label() });
			if let Some(change) = &unit.change {
				c["change"] = Value::from(bound(change, VERIFY_CHARS));
			}
			c
		})
		.collect();
	let state = json!({ "instruction": instruction, "candidates": listed });
	let keys: Vec<String> = (0..candidates.len())
		.map(|at| format!("\"c{at}\": 0.0"))
		.collect();
	format!(
		"The user is staging a git commit and described which changes they want. `candidates` are \
		 the changed units in the tree that scored highest for that description, each with its \
		 path, kind, and changed lines. Which candidate is most clearly the change the user \
		 described — or is none of them actually it? `none`: none of the candidates is the change \
		 the user described; they only share an area or vocabulary with \
		 it.\n\nState:\n```json\n{state:#}\n```\n\nReply with the probability of each answer, \
		 summing to 1: {{{}, \"none\": 0.0}}.",
		keys.join(", ")
	)
}

/// The probability of `key` in a reply of level probabilities.
///
/// The probabilities are normalized over the numeric values; a nested
/// `probabilities` object and `key` spelled with spaces are accepted, and a
/// bare `{"level": key}` or `{"answer": key}` counts as certainty. `None` when
/// the reply holds no usable answer.
pub fn parse_level(reply: &str, key: &str) -> Option<f64> {
	let object = ai::json_object(ai::strip_fences(reply))?;
	let nested = object
		.get("probabilities")
		.and_then(Value::as_object)
		.cloned();
	let object = nested.unwrap_or(object);
	let normal = |k: &str| k.trim().to_lowercase().replace([' ', '-'], "_");
	let named = ["level", "answer", "choice", "confidence"];
	let numbers: Vec<(String, f64)> = object
		.iter()
		.filter_map(|(k, v)| v.as_f64().map(|p| (normal(k), p.max(0.0))))
		.filter(|(k, _)| !named.contains(&k.as_str()))
		.collect();
	let total: f64 = numbers.iter().map(|(_, p)| p).sum();
	if total > 0.0 {
		let p = numbers
			.iter()
			.find(|(k, _)| *k == key)
			.map_or_default(|(_, p)| *p);
		return Some((p / total).clamp(0.0, 1.0));
	}
	["level", "answer", "choice"]
		.iter()
		.find_map(|name| object.get(*name).and_then(Value::as_str))
		.map(|answer| if normal(answer) == key { 1.0 } else { 0.0 })
}

/// Per-unit scores from settled judgments: a failed one scores 0 so one
/// flaky request cannot sink the run — unless every one failed, which
/// means the endpoint is broken and the first error surfaces.
pub fn verdicts(results: Vec<Result<f64, String>>) -> Result<Vec<f64>, String> {
	if let Some(Err(first)) = results.first()
		&& results.iter().all(Result::is_err)
	{
		return Err(first.clone());
	}
	Ok(results.into_iter().map(|r| r.unwrap_or(0.0)).collect())
}

/// The indices of the verification candidates: accepted units by score,
/// best first, at most [`VERIFY_CANDIDATES`].
pub fn candidates(scores: &[f64]) -> Vec<usize> {
	let mut ranked: Vec<usize> = (0..scores.len())
		.filter(|&i| scores[i] >= STAGE_THRESHOLD)
		.collect();
	ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
	ranked.truncate(VERIFY_CANDIDATES);
	ranked
}

/// Which units `scores` accept: those at or above [`STAGE_THRESHOLD`], or
/// none once the verification's `none` probability reaches
/// [`NONE_THRESHOLD`].
pub fn accepted(scores: &[f64], none: f64) -> Vec<bool> {
	let rejected = none >= NONE_THRESHOLD;
	scores
		.iter()
		.map(|&score| !rejected && score >= STAGE_THRESHOLD)
		.collect()
}

/// The names (identifier-like words) in `text`.
fn names(text: &str) -> HashSet<&str> {
	text
		.split(|c: char| !(c.is_alphanumeric() || c == '_'))
		.filter(|word| word.len() > 1 && !word.starts_with(|c: char| c.is_ascii_digit()))
		.collect()
}

/// The "needed" wave's questions, in order.
///
/// Each rejected unit with text that shares a name with an accepted one,
/// with up to [`VERIFY_CANDIDATES`] accepted units sharing the most with it
/// (in unit order). A name counts by its rarity across the units, so one
/// every unit holds counts nothing.
pub fn needs(units: &[Unit], accepted: &[bool]) -> Vec<(usize, Vec<usize>)> {
	let names: Vec<HashSet<&str>> = units
		.iter()
		.map(|unit| unit.change.as_deref().map_or_default(names))
		.collect();
	let mut holders: HashMap<&str, usize> = HashMap::default();
	for name in names.iter().flatten() {
		*holders.entry(name).or_default() += 1;
	}
	let rarity = |name: &&str| (units.len() as f64 / holders[name] as f64).ln();
	let (staged, rejected): (Vec<usize>, Vec<usize>) = (0..units.len())
		.filter(|&at| !names[at].is_empty())
		.partition(|&at| accepted[at]);
	rejected
		.into_iter()
		.filter_map(|at| {
			let mut near: Vec<(f64, usize)> = staged
				.iter()
				.map(|&other| (names[at].intersection(&names[other]).map(rarity).sum(), other))
				.filter(|&(shared, _)| shared > 0.0)
				.collect();
			if near.is_empty() {
				return None;
			}
			near.sort_by(|a, b| b.0.total_cmp(&a.0));
			let mut context: Vec<usize> = near
				.into_iter()
				.take(VERIFY_CANDIDATES)
				.map(|(_, other)| other)
				.collect();
			context.sort_unstable();
			Some((at, context))
		})
		.collect()
}

/// The plan staging the `accepted` units.
pub fn decide(units: &[Unit], total_files: usize, accepted: &[bool]) -> Plan {
	let mut outcome = Outcome {
		total_files,
		total_hunks: units.iter().filter(|u| u.lines.is_some()).count(),
		..Outcome::default()
	};
	let mut lines: Vec<(String, Vec<LineSel>)> = Vec::new();
	let mut files = Vec::new();
	let mut matched: Vec<&str> = Vec::new();
	for (unit, &accepted) in units.iter().zip(accepted) {
		if !accepted {
			continue;
		}
		if !matched.contains(&unit.path.as_str()) {
			matched.push(&unit.path);
		}
		if let Some(picks) = &unit.lines {
			outcome.staged_hunks += 1;
			match lines.iter_mut().find(|(p, _)| *p == unit.path) {
				Some((_, all)) => all.extend_from_slice(picks),
				None => lines.push((unit.path.clone(), picks.clone())),
			}
		} else {
			outcome.whole_files += 1;
			files.push(unit.path.clone());
		}
	}
	outcome.matched_files = matched.len();
	let op = outcome.any().then_some(Op::StageSelection { lines, files });
	Plan { op, outcome }
}

/// What a judgment ticket in flight waits for.
#[derive(Clone, Copy, Debug)]
enum Slot {
	/// The current wave's judgment at this position.
	Wave(usize),
	/// The verification pick.
	Verify,
}

/// One AI staging run's judgments, decided into a [`Plan`].
///
/// Posts up to [`CONCURRENCY`] judgments at once through a [`Gateway`] in
/// two waves around the verification pick: whether each unit is part of the
/// described change, then whether the accepted units need each rejected one
/// that shares names with them ([`needs`]). It starts no thread: the window
/// steps it with the answers that arrived.
#[derive(Debug)]
pub struct Judge {
	/// What the user asked to stage.
	instruction: String,
	/// The model and deadline asked.
	ai:          Ai,
	/// The units judged.
	units:       Vec<Unit>,
	/// Every changed path (contrast for the judge).
	paths:       Vec<String>,
	/// The units the current wave judges.
	wave:        Vec<usize>,
	/// The next position of `wave` to post.
	next:        usize,
	/// Tickets in flight.
	in_flight:   HashMap<u64, Slot>,
	/// Each wave judgment's settled probability.
	results:     Vec<Option<Result<f64, String>>>,
	/// Wave judgments settled so far.
	settled:     usize,
	/// The units' scores while the verification pick is out.
	scores:      Option<Vec<f64>>,
	/// The "needed" wave's state while it judges.
	needed:      Option<Needed>,
	/// The latest progress line.
	progress:    String,
}

/// What the "needed" wave judges against.
#[derive(Debug)]
struct Needed {
	/// The units accepted so far.
	accepted: Vec<bool>,
	/// Per wave position, the accepted units shown as what may need it.
	context:  Vec<Vec<usize>>,
}

impl Judge {
	/// Judges `units` against `instruction`, asking `ai`'s model.
	pub fn new(instruction: String, ai: Ai, units: Units) -> Self {
		let Units { units, paths } = units;
		let wave = (0..units.len()).collect();
		let mut judge = Self {
			instruction,
			ai,
			units,
			paths,
			wave: Vec::new(),
			next: 0,
			in_flight: HashMap::default(),
			results: Vec::new(),
			settled: 0,
			scores: None,
			needed: None,
			progress: String::new(),
		};
		judge.start(wave);
		judge
	}

	/// Starts the wave judging the units at `wave`.
	fn start(&mut self, wave: Vec<usize>) {
		self.results = vec![None; wave.len()];
		self.wave = wave;
		self.next = 0;
		self.settled = 0;
		self.progress = tr!("ai-stage.judging", settled = 0, total = self.wave.len());
	}

	/// Takes its answers out of `answers`, then posts up to [`CONCURRENCY`]
	/// judgments through `gateway` (numbered from `tickets` on), then the
	/// verification; `Some` once decided.
	pub fn step(
		&mut self,
		gateway: &dyn Gateway,
		tickets: &mut u64,
		answers: &mut Vec<(u64, Result<Value, String>)>,
	) -> Option<Result<Plan, String>> {
		let mine: Vec<_> = answers
			.extract_if(.., |(ticket, _)| self.in_flight.contains_key(ticket))
			.collect();
		for (ticket, answer) in mine {
			match self.in_flight.remove(&ticket) {
				Some(Slot::Wave(at)) => {
					let key = if self.needed.is_some() {
						"needed"
					} else {
						"part_of_it"
					};
					let score = ai::content(answer).and_then(|reply| {
						parse_level(&reply, key).ok_or_else(|| tr!("ai-stage.unreadable").into_owned())
					});
					self.results[at] = Some(score);
					self.settled += 1;
				},
				Some(Slot::Verify) => {
					if let Some(decided) = self.verified(answer) {
						return Some(decided);
					}
				},
				None => {},
			}
		}
		if self.scores.is_some() {
			return None;
		}
		let total = self.wave.len();
		while self.next < total && self.in_flight.len() < CONCURRENCY {
			let at = self.next;
			self.next += 1;
			let prompt = self.prompt(at);
			let ticket = take_ticket(tickets);
			self
				.ai
				.post(gateway, ticket, &self.ai.chat(UNIT_SYSTEM, &prompt));
			self.in_flight.insert(ticket, Slot::Wave(at));
		}
		self.progress = tr!("ai-stage.judging", settled = self.settled, total = total);
		if self.settled < total {
			return None;
		}
		let results = self
			.results
			.iter_mut()
			.map(|r| {
				r.take()
					.unwrap_or_else(|| Err(tr!("ai-stage.not-judged").into_owned()))
			})
			.collect();
		let scores = match verdicts(results) {
			Ok(scores) => scores,
			Err(error) => return Some(Err(error)),
		};
		if let Some(Needed { mut accepted, .. }) = self.needed.take() {
			for (&at, score) in self.wave.iter().zip(scores) {
				accepted[at] |= score >= NEEDED_THRESHOLD;
			}
			return Some(Ok(decide(&self.units, self.paths.len(), &accepted)));
		}
		let ranked = candidates(&scores);
		if ranked.is_empty() {
			let accepted = vec![false; scores.len()];
			return Some(Ok(decide(&self.units, self.paths.len(), &accepted)));
		}
		let picked: Vec<&Unit> = ranked.iter().map(|&at| &self.units[at]).collect();
		let prompt = verify_prompt(&self.instruction, &picked);
		let ticket = take_ticket(tickets);
		self
			.ai
			.post(gateway, ticket, &self.ai.chat(UNIT_SYSTEM, &prompt));
		self.in_flight.insert(ticket, Slot::Verify);
		self.scores = Some(scores);
		self.progress = tr!("ai-stage.verifying").into_owned();
		None
	}

	/// The current wave's question at position `at`.
	fn prompt(&self, at: usize) -> String {
		let unit = &self.units[self.wave[at]];
		match &self.needed {
			Some(needed) => {
				let staged: Vec<&Unit> = needed.context[at].iter().map(|&i| &self.units[i]).collect();
				needed_prompt(&self.instruction, &staged, unit)
			},
			None => unit_prompt(&self.instruction, &self.paths, unit),
		}
	}

	/// Takes the verification's answer: the plan when it rejected every unit
	/// or no rejected unit shares a name with an accepted one, else `None` as
	/// the "needed" wave starts. An unreadable pick keeps the per-unit
	/// decisions; a failed one fails the run.
	fn verified(&mut self, answer: Result<Value, String>) -> Option<Result<Plan, String>> {
		let reply = match ai::content(answer) {
			Ok(reply) => reply,
			Err(error) => return Some(Err(error)),
		};
		let none = parse_level(&reply, "none").unwrap_or(0.0);
		let accepted = accepted(&self.scores.take().unwrap_or_default(), none);
		let (wave, context): (Vec<usize>, Vec<Vec<usize>>) =
			needs(&self.units, &accepted).into_iter().unzip();
		if wave.is_empty() {
			return Some(Ok(decide(&self.units, self.paths.len(), &accepted)));
		}
		self.needed = Some(Needed { accepted, context });
		self.start(wave);
		None
	}

	/// The latest progress line.
	pub fn progress(&self) -> &str {
		&self.progress
	}

	/// The tickets still in flight (to cancel when it is dropped early).
	pub fn tickets(&self) -> impl Iterator<Item = u64> + '_ {
		self.in_flight.keys().copied()
	}
}

/// The next ticket of `tickets`.
const fn take_ticket(tickets: &mut u64) -> u64 {
	let ticket = *tickets;
	*tickets += 1;
	ticket
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::HunkLines;

	fn hunk(change: &str, new: u32) -> HunkLines {
		HunkLines {
			lines:  vec![LineSel { old: None, new: Some(new), text: None }],
			change: change.to_owned(),
		}
	}

	fn tree() -> (Vec<Unit>, Vec<String>) {
		let tracked = vec![
			FileHunks {
				path:    String::from("src/login.rs"),
				binary:  false,
				deleted: false,
				hunks:   vec![hunk("+redirect(next_url)", 3), hunk("+let next_url = home();", 40)],
			},
			FileHunks {
				path:    String::from("logo.png"),
				binary:  true,
				deleted: false,
				hunks:   Vec::new(),
			},
			FileHunks {
				path:    String::from("old.rs"),
				binary:  false,
				deleted: true,
				hunks:   vec![HunkLines {
					lines:  vec![LineSel { old: Some(1), new: None, text: None }],
					change: String::from("-fn old() {}"),
				}],
			},
		];
		let untracked = vec![
			(String::from("notes.md"), Some(String::from("# Notes"))),
			(String::from("blob"), None),
		];
		units(tracked, untracked)
	}

	#[test]
	fn units_cover_hunks_binaries_deletions_and_untracked_files() {
		let (units, paths) = tree();
		let kinds: Vec<(&str, UnitKind, bool)> = units
			.iter()
			.map(|u| (u.path.as_str(), u.kind, u.lines.is_some()))
			.collect();
		assert_eq!(kinds, [
			("src/login.rs", UnitKind::Hunk, true),
			("src/login.rs", UnitKind::Hunk, true),
			("logo.png", UnitKind::Binary, false),
			("old.rs", UnitKind::DeletedFile, true),
			("notes.md", UnitKind::NewFile, false),
			("blob", UnitKind::Binary, false),
		]);
		assert_eq!(paths, ["src/login.rs", "logo.png", "old.rs", "notes.md", "blob"]);
		assert!(units[5].untracked && !units[2].untracked);
	}

	/// Whether `p` is within rounding of `expected`.
	fn near(p: Option<f64>, expected: f64) -> bool {
		p.is_some_and(|p| (p - expected).abs() < 1e-9)
	}

	#[test]
	fn replies_parse_as_normalized_level_probabilities() {
		let reply = "```json\n{\"unrelated\": 0.1, \"tangential\": 0.2, \"part_of_it\": 0.7}\n```";
		assert!(near(parse_level(reply, "part_of_it"), 0.7));
		// Unnormalized, spaced keys, nested under `probabilities`, prose around.
		let spaced = "Sure! {\"probabilities\": {\"Unrelated\": 1, \"Part of it\": 3}}";
		assert!(near(parse_level(spaced, "part_of_it"), 0.75));
		assert!(near(parse_level("{\"level\": \"part of it\"}", "part_of_it"), 1.0));
		assert!(near(parse_level("{\"answer\": \"c1\"}", "none"), 0.0));
		assert!(near(parse_level("{\"c0\": 0.2, \"none\": 0.8}", "none"), 0.8));
		assert_eq!(parse_level("no idea", "part_of_it"), None);
		assert_eq!(parse_level("{\"level\": 2}", "part_of_it"), None);
	}

	#[test]
	fn threshold_and_verification_decide_what_stages() {
		let (units, paths) = tree();
		let scores = [0.9, 0.59, 0.61, 0.2, 0.8, 0.0];
		let plan = decide(&units, paths.len(), &accepted(&scores, 0.1));
		assert_eq!(plan.outcome, Outcome {
			matched_files: 3,
			total_files:   5,
			staged_hunks:  1,
			total_hunks:   3,
			whole_files:   2,
		});
		assert_eq!(
			plan.op,
			Some(Op::StageSelection {
				lines: vec![(String::from("src/login.rs"), vec![LineSel {
					old:  None,
					new:  Some(3),
					text: None,
				}])],
				files: vec![String::from("logo.png"), String::from("notes.md")],
			})
		);
		assert_eq!(
			plan.outcome.message("login"),
			"Staged 1 of 3 hunks + 2 whole files (3/5 files matched)"
		);
		// Verification answering "none" stages nothing.
		let rejected = decide(&units, paths.len(), &accepted(&scores, 0.5));
		assert_eq!(rejected.op, None);
		assert_eq!(rejected.outcome.message(" login "), "No changes matched \u{201c}login\u{201d}");
		// Candidates are the accepted units, best first.
		assert_eq!(candidates(&scores), [0, 4, 2]);
		// The "needed" wave asks about rejected units sharing a name with
		// accepted ones: `src/login.rs`'s second hunk (`next_url`) against the
		// first, not the deletion of `old.rs`.
		assert_eq!(needs(&units, &accepted(&scores, 0.1)), [(1, vec![0])]);
		assert!(needs(&units, &accepted(&scores, 0.5)).is_empty());
	}

	#[test]
	fn one_failed_judgment_scores_zero_but_all_failing_surfaces() {
		let mixed = vec![Ok(0.8), Err(String::from("timeout"))];
		assert_eq!(verdicts(mixed), Ok(vec![0.8, 0.0]));
		let broken = vec![Err(String::from("401")), Err(String::from("401 again"))];
		assert_eq!(verdicts(broken), Err(String::from("401")));
		assert_eq!(verdicts(Vec::new()), Ok(Vec::new()));
	}

	/// A gateway answering every post from a script by the prompt: the
	/// `+redirect(next_url)` hunk and `notes.md` are part of it, the rest
	/// not; the verification says "c0"; what the staged redirect is shown
	/// with is needed.
	#[derive(Default)]
	struct Scripted {
		/// Answers not drained yet.
		answers: std::cell::RefCell<Vec<(u64, Result<Value, String>)>>,
		/// Most posts in flight at once.
		posted:  std::cell::Cell<usize>,
	}

	impl Gateway for Scripted {
		fn post(&self, ticket: u64, path: &str, body: &Value, _: std::time::Duration) {
			assert_eq!(path, ai::CHAT_PATH);
			let user = body["messages"][1]["content"].as_str().unwrap_or_default();
			let reply = if user.contains("`candidates`") {
				"{\"c0\": 0.9, \"none\": 0.1}"
			} else if user.contains("`staged`") && user.contains("+redirect(next_url)") {
				"{\"separate\": 0.1, \"needed\": 0.9}"
			} else if user.contains("\"change\": \"+redirect(next_url)\"")
				|| user.contains("\"path\": \"notes.md\"")
			{
				"{\"unrelated\": 0.1, \"tangential\": 0.1, \"part_of_it\": 0.8}"
			} else {
				"{\"unrelated\": 0.9, \"tangential\": 0.1, \"part_of_it\": 0.0}"
			};
			let answer = json!({ "choices": [{ "message": { "content": reply } }] });
			self.answers.borrow_mut().push((ticket, Ok(answer)));
			self.posted.update(|n| n + 1);
		}

		fn cancel(&self, _: u64) {}

		fn drain(&self) -> Vec<(u64, Result<Value, String>)> {
			std::mem::take(&mut *self.answers.borrow_mut())
		}
	}

	#[test]
	fn a_scripted_gateway_drives_the_judge_to_a_plan() {
		let (units, paths) = tree();
		let gateway = Scripted::default();
		let mut judge = Judge::new(String::from("login"), Ai::new(""), Units { units, paths });
		let mut tickets = 1;
		let mut answers = Vec::new();
		let mut plan = None;
		for _ in 0..10 {
			if let Some(decided) = judge.step(&gateway, &mut tickets, &mut answers) {
				plan = Some(decided);
				break;
			}
			answers = gateway.drain();
		}
		let plan = plan.expect("decided").expect("planned");
		// Six units judged, one verification, then the `next_url` declaration
		// the accepted redirect uses judged needed; `old.rs` shares no name.
		assert_eq!(gateway.posted.get(), 8);
		assert_eq!(tickets, 9);
		assert_eq!(plan.outcome.staged_hunks, 2);
		assert_eq!(plan.outcome.whole_files, 1);
		assert_eq!(
			plan.op,
			Some(Op::StageSelection {
				lines: vec![(String::from("src/login.rs"), vec![
					LineSel { old: None, new: Some(3), text: None },
					LineSel { old: None, new: Some(40), text: None },
				])],
				files: vec![String::from("notes.md")],
			})
		);
		assert_eq!(judge.tickets().count(), 0);
	}

	#[test]
	fn bound_cuts_long_text_with_an_ellipsis_line() {
		assert_eq!(bound("abc", 5), "abc");
		assert_eq!(bound("abcdef", 3), "abc\n…");
	}
}

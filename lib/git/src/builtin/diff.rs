//! Diffs: which files differ and how, renames among them, and every form
//! git prints them in.

use std::{fmt::Write as _, io::Write as _};

use gix::{
	bstr::{BStr, BString, ByteSlice as _, ByteVec as _},
	diff::blob::Algorithm,
};
use stencil_hash::HashMap;

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	config, fatal,
	format::{self, BOLD, CYAN, GREEN, RED, RESET, paint},
	git::{EXEC, FILE, Git, Id, LINK, MODULE, Node, Tree},
	index::Index,
	quiet,
	rev::{self, Range},
	text::{self, Space},
	worktree::{Paths, Work},
};

/// A score of two files that hold the same.
const MAX_SCORE: u64 = 60_000;

/// Past this many deleted times added files, renames are looked for only
/// among files that kept their content (git's own limit).
const RENAME_LIMIT: usize = 1000;

/// A file that differs between the two sides of a diff.
#[derive(Clone, Debug)]
pub struct Pair {
	/// `A`dded, `D`eleted, `M`odified, `R`enamed, `T`ype changed.
	pub status:   char,
	pub old:      Option<Node>,
	pub new:      Option<Node>,
	pub old_path: BString,
	pub new_path: BString,
	/// How alike a renamed file is, of [`MAX_SCORE`].
	pub score:    u64,
}

impl Pair {
	/// The path it is listed under.
	pub fn path(&self) -> &BStr {
		if self.status == 'D' {
			self.old_path.as_bstr()
		} else {
			self.new_path.as_bstr()
		}
	}

	/// How alike the sides are, in percent.
	const fn percent(&self) -> u64 {
		self.score * 100 / MAX_SCORE
	}
}

/// Files on disk, as they would be committed.
pub trait Files {
	/// The mode and content of the file at `path`; `known`: its mode in the
	/// index.
	fn file(&self, path: &BStr, known: Option<u32>) -> Res<Option<(u32, Vec<u8>)>>;
}

impl Files for Work<'_> {
	fn file(&self, path: &BStr, known: Option<u32>) -> Res<Option<(u32, Vec<u8>)>> {
		self.read(path, known)
	}
}

/// Where the content of a diff's files is read.
pub struct Sides<'g> {
	pub git:  &'g Git<'g>,
	/// The new side is the worktree's.
	pub work: Option<&'g (dyn Files + 'g)>,
	/// The two files themselves, when they are in no tree.
	pub held: Option<[Vec<u8>; 2]>,
}

impl<'g> Sides<'g> {
	/// Both sides in the repository.
	pub const fn stored(git: &'g Git<'g>) -> Self {
		Self { git, work: None, held: None }
	}

	/// The new side in the worktree.
	pub const fn on_disk(git: &'g Git<'g>, work: &'g (dyn Files + 'g)) -> Self {
		Self { git, work: Some(work), held: None }
	}
}

impl Sides<'_> {
	/// The content of one side of a file; `new`: which.
	fn content(&self, node: Option<Node>, path: &BStr, new: bool) -> Res<Vec<u8>> {
		let Some(node) = node else {
			return Ok(Vec::new());
		};
		if node.mode == MODULE {
			return Ok(format!("Subproject commit {}\n", node.id).into_bytes());
		}
		if let Some(held) = &self.held {
			return Ok(held[usize::from(new)].clone());
		}
		if let Some(work) = self.work.filter(|_| new) {
			return Ok(work
				.file(path, Some(node.mode))?
				.map_or_default(|(_, data)| data));
		}
		self.git.blob(node.id)
	}
}

/// The files of `gone` and `came` (what differs of two trees) side by side,
/// renames detected where asked.
pub fn pairs(git: &Git<'_>, gone: Tree, came: Tree, renames: bool) -> Res<Vec<Pair>> {
	Sides::stored(git).pairs(gone, came, renames.then_some(MAX_SCORE / 2))
}

impl Sides<'_> {
	/// [`pairs`]; `renames`: the least score that makes one.
	pub fn pairs(&self, gone: Tree, mut came: Tree, renames: Option<u64>) -> Res<Vec<Pair>> {
		let mut pairs = Vec::new();
		for (path, old) in gone {
			let new = came.remove(&path);
			let status = match new {
				None => 'D',
				Some(new) if new.mode >> 12 != old.mode >> 12 => 'T',
				Some(_) => 'M',
			};
			pairs.push(Pair {
				status,
				old: Some(old),
				new,
				old_path: path.clone(),
				new_path: path,
				score: 0,
			});
		}
		pairs.extend(came.into_iter().map(|(path, new)| Pair {
			status:   'A',
			old:      None,
			new:      Some(new),
			old_path: path.clone(),
			new_path: path,
			score:    0,
		}));
		if let Some(least) = renames {
			self.renames(&mut pairs, least)?;
		}
		pairs.sort_by(|a, b| a.path().cmp(b.path()));
		Ok(pairs)
	}

	/// Turns deletions and additions of like files into renames.
	fn renames(&self, pairs: &mut Vec<Pair>, least: u64) -> Res {
		let regular = |node: Option<Node>| node.is_some_and(|node| node.mode != MODULE);
		let mut from: Vec<usize> = Vec::new();
		let mut to: Vec<usize> = Vec::new();
		pairs.sort_by(|a, b| a.path().cmp(b.path()));
		for (at, pair) in pairs.iter().enumerate() {
			match pair.status {
				'D' if regular(pair.old) => from.push(at),
				'A' if regular(pair.new) => to.push(at),
				_ => {},
			}
		}
		if from.is_empty() || to.is_empty() {
			return Ok(());
		}
		let base = |path: &BStr| -> BString {
			path[path.rfind_byte(b'/').map_or(0, |slash| slash + 1)..].into()
		};
		// Each new file's old one, and how alike they are.
		let mut found: HashMap<usize, (usize, u64)> = HashMap::default();
		let mut used: Vec<bool> = vec![false; pairs.len()];
		let kind = |node: Option<Node>| node.map(|node| node.mode >> 12);
		for &new in &to {
			let same = |old: &&usize| {
				!used[**old]
					&& pairs[**old].old.map(|node| node.id) == pairs[new].new.map(|node| node.id)
					&& kind(pairs[**old].old) == kind(pairs[new].new)
			};
			let name = base(pairs[new].path());
			let best = from
				.iter()
				.filter(same)
				.find(|old| base(pairs[**old].path()) == name)
				.or_else(|| from.iter().find(same));
			if let Some(&old) = best {
				used[old] = true;
				found.insert(new, (old, MAX_SCORE));
			}
		}
		from.retain(|old| !used[*old]);
		to.retain(|new| !found.contains_key(new));
		if !from.is_empty() && !to.is_empty() && from.len() * to.len() <= RENAME_LIMIT * RENAME_LIMIT
		{
			let old: Vec<Spans> = from
				.iter()
				.map(|&at| {
					let pair = &pairs[at];
					Ok(Spans::new(&self.content(pair.old, pair.old_path.as_bstr(), false)?))
				})
				.collect::<Res<_>>()?;
			let new: Vec<Spans> = to
				.iter()
				.map(|&at| {
					let pair = &pairs[at];
					Ok(Spans::new(&self.content(pair.new, pair.new_path.as_bstr(), true)?))
				})
				.collect::<Res<_>>()?;
			// A name only one file on each side has is tried first, with a
			// higher bar.
			let only = |list: &[usize], name: &BString| {
				let mut at = (0..list.len()).filter(|&at| base(pairs[list[at]].path()) == *name);
				at.next().filter(|_| at.next().is_none())
			};
			for b in 0..to.len() {
				let name = base(pairs[to[b]].path());
				if only(&to, &name) != Some(b) {
					continue;
				}
				if let Some(a) = only(&from, &name)
					&& !used[from[a]]
					&& kind(pairs[from[a]].old) == kind(pairs[to[b]].new)
				{
					let score = old[a].score(&new[b]);
					if score >= least + (MAX_SCORE - least) / 2 {
						used[from[a]] = true;
						found.insert(to[b], (from[a], score));
					}
				}
			}
			let mut scores: Vec<(u64, bool, usize, usize)> = Vec::new();
			for (b, &new_at) in to.iter().enumerate() {
				if found.contains_key(&new_at) {
					continue;
				}
				for (a, &old_at) in from.iter().enumerate() {
					if used[old_at] || kind(pairs[old_at].old) != kind(pairs[new_at].new) {
						continue;
					}
					let score = old[a].score(&new[b]);
					if score >= least {
						let named = base(pairs[old_at].path()) == base(pairs[new_at].path());
						scores.push((score, named, old_at, new_at));
					}
				}
			}
			scores.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
			for (score, _, old_at, new_at) in scores {
				if !used[old_at] && !found.contains_key(&new_at) {
					used[old_at] = true;
					found.insert(new_at, (old_at, score));
				}
			}
		}
		for (&new, &(old, score)) in &found {
			let (node, path) = (pairs[old].old, pairs[old].old_path.clone());
			let pair = &mut pairs[new];
			pair.status = 'R';
			pair.old = node;
			pair.old_path = path;
			pair.score = score;
		}
		let mut at = 0;
		pairs.retain(|_| {
			at += 1;
			!used[at - 1]
		});
		Ok(())
	}
}

/// A file cut in lines (long ones in pieces), each piece as a hash and how
/// many bytes have it: how git measures likeness.
struct Spans {
	size:  u64,
	/// By hash.
	bytes: Vec<(u32, u64)>,
}

impl Spans {
	fn new(data: &[u8]) -> Self {
		let text = !text::is_binary(data);
		let mut spans: HashMap<u32, u64> = HashMap::default();
		let (mut a, mut b, mut count) = (0_u32, 0_u32, 0_u64);
		let mut add = |a: u32, b: u32, count: u64| {
			let hash = a.wrapping_add(b.wrapping_mul(0x61)) % 107_927;
			*spans.entry(hash).or_default() += count;
		};
		for (at, &c) in data.iter().enumerate() {
			if text && c == b'\r' && data.get(at + 1) == Some(&b'\n') {
				continue;
			}
			let old = a;
			a = (a << 7) ^ (b >> 25);
			b = (b << 7) ^ (old >> 25);
			a = a.wrapping_add(u32::from(c));
			count += 1;
			if count < 64 && c != b'\n' {
				continue;
			}
			add(a, b, count);
			(a, b, count) = (0, 0, 0);
		}
		if count > 0 {
			add(a, b, count);
		}
		let mut bytes: Vec<(u32, u64)> = spans.into_iter().collect();
		bytes.sort_unstable();
		Self { size: data.len() as u64, bytes }
	}

	/// How much of this file is in `new`, of [`MAX_SCORE`].
	fn score(&self, new: &Self) -> u64 {
		let largest = self.size.max(new.size);
		if largest == 0 {
			return 0;
		}
		let (mut a, mut b, mut kept) = (0, 0, 0);
		while let (Some(old), Some(new)) = (self.bytes.get(a), new.bytes.get(b)) {
			match old.0.cmp(&new.0) {
				std::cmp::Ordering::Less => a += 1,
				std::cmp::Ordering::Greater => b += 1,
				std::cmp::Ordering::Equal => {
					kept += old.1.min(new.1);
					a += 1;
					b += 1;
				},
			}
		}
		kept * MAX_SCORE / largest
	}
}

/// How a diff is computed and printed.
#[derive(Clone, Debug)]
#[expect(clippy::struct_excessive_bools, reason = "git's own switches")]
pub struct Options {
	pub patch:       bool,
	pub stat:        bool,
	pub shortstat:   bool,
	pub numstat:     bool,
	pub summary:     bool,
	pub raw:         bool,
	pub name_only:   bool,
	pub name_status: bool,
	/// `-s`: nothing at all.
	pub silent:      bool,
	/// NUL instead of newlines and quoting.
	pub nul:         bool,
	/// Binary changes in full.
	pub binary:      bool,
	pub full_index:  bool,
	/// Binary files as text.
	pub text:        bool,
	pub context:     usize,
	pub gap:         usize,
	pub space:       Space,
	pub algorithm:   Algorithm,
	/// The least score of a rename; `None`: not looked for.
	pub renames:     Option<u64>,
	pub reverse:     bool,
	/// `None`: as configured.
	pub asked_color: Option<bool>,
	pub color:       bool,
	pub prefixes:    (String, String),
	pub abbrev:      Option<usize>,
	pub exit_code:   bool,
	/// Which statuses to show, and which not.
	pub filter:      Option<String>,
	pub width:       usize,
	/// Merges against every parent at once (`--cc`), against the first, or
	/// not at all.
	pub merges:      Merges,
	/// From this directory only, paths relative to it.
	pub relative:    Option<String>,
}

/// How a merge's changes show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merges {
	None,
	First,
	Combined,
	Each,
}

impl Options {
	/// The settings of a command a person types.
	pub fn new(git: &Git<'_>) -> Self {
		let mut options = Self::plain();
		options.renames = match git.config.get("diff.renames") {
			Some(value) if !config::is_true(value) && !value.starts_with("cop") => None,
			_ => Some(MAX_SCORE / 2),
		};
		if let Some(context) = git.config.get("diff.context").and_then(|n| n.parse().ok()) {
			options.context = context;
		}
		if git.config.bool("diff.noprefix", false) {
			options.prefixes = (String::new(), String::new());
		}
		if let Some(name) = git.config.get("diff.algorithm") {
			options.algorithm = algorithm(name).unwrap_or(Algorithm::Myers);
		}
		if let Some(width) = git.var("COLUMNS").and_then(|n| n.parse().ok()) {
			options.width = width;
		}
		options
	}

	/// The settings of a command programs read.
	pub fn plain() -> Self {
		Self {
			patch:       false,
			stat:        false,
			shortstat:   false,
			numstat:     false,
			summary:     false,
			raw:         false,
			name_only:   false,
			name_status: false,
			silent:      false,
			nul:         false,
			binary:      false,
			full_index:  false,
			text:        false,
			context:     3,
			gap:         0,
			space:       Space::Exact,
			algorithm:   Algorithm::Myers,
			renames:     None,
			reverse:     false,
			asked_color: None,
			color:       false,
			prefixes:    (String::from("a/"), String::from("b/")),
			abbrev:      None,
			exit_code:   false,
			filter:      None,
			width:       80,
			merges:      Merges::Combined,
			relative:    None,
		}
	}

	/// Whether any form of output was asked for.
	pub const fn any(&self) -> bool {
		self.patch
			|| self.stat
			|| self.shortstat
			|| self.numstat
			|| self.summary
			|| self.raw
			|| self.name_only
			|| self.name_status
	}

	/// Reads a diff option; whether it was one.
	#[expect(clippy::too_many_lines, reason = "one table")]
	pub fn option(&mut self, arg: Arg<'_>, args: &mut Args<'_>) -> Res<bool> {
		let percent = |text: Option<&str>| -> Res<u64> {
			let Some(text) = text else {
				return Ok(MAX_SCORE / 2);
			};
			let digits = text.trim_end_matches('%');
			let n: u64 = digits
				.parse()
				.map_err(|_| fatal(format_args!("invalid argument to find-renames: {text}")))?;
			Ok(if text.ends_with('%') {
				n.min(100) * MAX_SCORE / 100
			} else {
				// `-M5` is a half, `-M05` a twentieth.
				let scale = 10_u64.pow(digits.len().min(9) as u32);
				(n * MAX_SCORE / scale).min(MAX_SCORE)
			})
		};
		match arg {
			Arg::Short('p' | 'u') | Arg::Long("patch") => self.patch = true,
			Arg::Short('s') | Arg::Long("no-patch") => {
				self.patch = false;
				self.silent = true;
			},
			Arg::Short('U') | Arg::Long("unified") => {
				self.context = args.number()?;
				self.patch = true;
			},
			Arg::Long("inter-hunk-context") => self.gap = args.number()?,
			Arg::Long("stat") => {
				self.stat = true;
				if let Some(width) = args.attached() {
					self.width = width
						.split(',')
						.next()
						.and_then(|width| width.parse().ok())
						.unwrap_or(self.width);
				}
			},
			Arg::Long("shortstat") => self.shortstat = true,
			Arg::Long("numstat") => self.numstat = true,
			Arg::Long("summary") => self.summary = true,
			Arg::Long("compact-summary") => {
				self.stat = true;
				self.summary = true;
			},
			Arg::Long("patch-with-stat") => {
				self.stat = true;
				self.patch = true;
			},
			Arg::Long("raw") => self.raw = true,
			Arg::Long("name-only") => self.name_only = true,
			Arg::Long("name-status") => self.name_status = true,
			Arg::Short('z') => self.nul = true,
			Arg::Long("binary") => {
				self.binary = true;
				self.patch = true;
			},
			Arg::Long("full-index") => self.full_index = true,
			Arg::Short('a') | Arg::Long("text") => self.text = true,
			Arg::Short('M') | Arg::Long("find-renames") => {
				self.renames = Some(percent(args.attached())?);
			},
			Arg::Short('C') | Arg::Long("find-copies" | "find-copies-harder") => {
				return Err(args.refused("this git finds renames, not copies (-M)"));
			},
			Arg::Long("no-renames") => self.renames = None,
			Arg::Short('w') | Arg::Long("ignore-all-space") => self.space = Space::All,
			Arg::Short('b') | Arg::Long("ignore-space-change") => self.space = Space::Amount,
			Arg::Long("ignore-space-at-eol" | "ignore-cr-at-eol") => self.space = Space::End,
			Arg::Short('R') => self.reverse = true,
			Arg::Long("minimal") => self.algorithm = Algorithm::MyersMinimal,
			Arg::Long("histogram" | "patience") => self.algorithm = Algorithm::Histogram,
			Arg::Long("diff-algorithm") => {
				let name = args.value()?;
				self.algorithm = algorithm(name).ok_or_else(|| {
					fatal(
						"option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \
						 \"histogram\"",
					)
				})?;
			},
			Arg::Long("color") => {
				self.asked_color = Some(args.attached().is_none_or(|when| when == "always"));
			},
			Arg::Long("no-color") => self.asked_color = Some(false),
			Arg::Long("color-moved" | "color-words" | "word-diff" | "word-diff-regex") => {
				if args.attached() != Some("no") {
					return Err(args.refused("this git shows whole lines only"));
				}
			},
			Arg::Long(
				"no-ext-diff"
				| "no-textconv"
				| "no-indent-heuristic"
				| "indent-heuristic"
				| "no-color-moved"
				| "ita-invisible-in-index"
				| "ita-visible-in-index",
			) => {},
			Arg::Long("ext-diff" | "textconv") => {
				return Err(args.refused("this git starts no programs"));
			},
			Arg::Long("src-prefix") => args.value()?.clone_into(&mut self.prefixes.0),
			Arg::Long("dst-prefix") => args.value()?.clone_into(&mut self.prefixes.1),
			Arg::Long("no-prefix") => self.prefixes = (String::new(), String::new()),
			Arg::Long("default-prefix") => {
				self.prefixes = (String::from("a/"), String::from("b/"));
			},
			Arg::Long("abbrev") => {
				self.abbrev = args.attached().and_then(|len| len.parse().ok());
			},
			Arg::Long("exit-code") => self.exit_code = true,
			Arg::Long("diff-filter") => self.filter = Some(args.value()?.to_owned()),
			Arg::Long("cc" | "dense-combined-merges") => {
				self.merges = Merges::Combined;
				self.patch |= !self.any();
			},
			Arg::Long("diff-merges") => {
				self.merges = match args.value()? {
					"off" | "none" => Merges::None,
					"first-parent" | "1" => Merges::First,
					"on" | "separate" | "m" => Merges::Each,
					"cc" | "dense-combined" => Merges::Combined,
					other => {
						return Err(fatal(format_args!("invalid value for '--diff-merges': '{other}'")));
					},
				};
			},
			Arg::Long("no-diff-merges") => self.merges = Merges::None,
			Arg::Long("relative") => {
				self.relative = Some(args.attached().unwrap_or("").to_owned());
			},
			_ => return Ok(false),
		}
		Ok(true)
	}

	/// Whether `pair` passes `--diff-filter`.
	fn passes(&self, pair: &Pair) -> bool {
		let Some(filter) = &self.filter else {
			return true;
		};
		if filter.contains(pair.status.to_ascii_lowercase()) {
			return false;
		}
		!filter.contains(|c: char| c.is_ascii_uppercase()) || filter.contains(pair.status)
	}
}

fn algorithm(name: &str) -> Option<Algorithm> {
	Some(match name {
		"myers" | "default" => Algorithm::Myers,
		"minimal" => Algorithm::MyersMinimal,
		"histogram" | "patience" => Algorithm::Histogram,
		_ => return None,
	})
}

/// How many lines a file gained and lost.
#[derive(Clone, Copy, Debug, Default)]
struct Counts {
	added:   usize,
	removed: usize,
	/// Not counted: the sizes of a binary file.
	binary:  Option<(usize, usize)>,
}

/// A diff being printed.
struct Printer<'p, 'g> {
	sides:   &'p Sides<'g>,
	options: &'p Options,
	out:     Vec<u8>,
}

impl Sides<'_> {
	/// `pairs` in every form `options` asks for.
	pub fn print(&self, mut pairs: Vec<Pair>, options: &Options) -> Res<Vec<u8>> {
		if options.reverse {
			for pair in &mut pairs {
				std::mem::swap(&mut pair.old, &mut pair.new);
				std::mem::swap(&mut pair.old_path, &mut pair.new_path);
				pair.status = match pair.status {
					'A' => 'D',
					'D' => 'A',
					status => status,
				};
			}
			pairs.sort_by(|a, b| a.path().cmp(b.path()));
		}
		pairs.retain(|pair| options.passes(pair));
		let mut printer = Printer { sides: self, options, out: Vec::new() };
		printer.all(&pairs)?;
		Ok(printer.out)
	}
}

impl Printer<'_, '_> {
	const fn git(&self) -> &Git<'_> {
		self.sides.git
	}

	fn content(&self, pair: &Pair, new: bool) -> Res<Vec<u8>> {
		// Reversed, the worktree's file is on the old side.
		let work = new != self.options.reverse;
		if new {
			self.sides.content(pair.new, pair.new_path.as_bstr(), work)
		} else {
			self.sides.content(pair.old, pair.old_path.as_bstr(), work)
		}
	}

	/// `path` for a line of a listing.
	fn name(&self, path: &BStr) -> BString {
		if self.options.nul {
			path.to_owned()
		} else {
			format::quoted(self.git(), path)
		}
	}

	fn all(&mut self, pairs: &[Pair]) -> Res {
		let options = self.options;
		if options.silent && !options.any() || pairs.is_empty() {
			return Ok(());
		}
		let end = if options.nul { b'\0' } else { b'\n' };
		let between = if options.nul { b'\0' } else { b'\t' };
		if options.raw || options.name_status || options.name_only {
			for pair in pairs {
				if options.raw {
					let mode = |node: Option<Node>| node.map_or(0, |node| node.mode);
					let git = self.git();
					let id = |node: Option<Node>, work: bool| {
						let id = node
							.filter(|node| !work || node.mode == MODULE)
							.map_or_else(|| git.null(), |node| node.id);
						match options.abbrev {
							Some(len) => git.short_to(id, Some(len)),
							None if options.full_index => id.to_string(),
							None => git.short(id),
						}
					};
					let work = self.sides.work.is_some();
					let text = format!(
						":{:06o} {:06o} {} {} ",
						mode(pair.old),
						mode(pair.new),
						id(pair.old, work && options.reverse),
						id(pair.new, work && !options.reverse),
					);
					self.out.extend_from_slice(text.as_bytes());
				}
				if options.raw || options.name_status {
					self.out.push(pair.status as u8);
					if pair.status == 'R' {
						let _ = write!(self.out, "{:03}", pair.percent());
					}
					self.out.push(between);
					if pair.status == 'R' {
						let name = self.name(pair.old_path.as_bstr());
						self.out.extend_from_slice(&name);
						self.out.push(between);
					}
				}
				let name = self.name(pair.path());
				self.out.extend_from_slice(&name);
				self.out.push(end);
			}
		}
		if options.numstat || options.stat || options.shortstat {
			let counts: Vec<Counts> = pairs
				.iter()
				.map(|pair| self.counts(pair))
				.collect::<Res<_>>()?;
			// Space alone changed: not a change under -w.
			let shown: Vec<(&Pair, Counts)> = pairs
				.iter()
				.zip(counts)
				.filter(|(pair, counts)| {
					options.space == Space::Exact
						|| counts.added + counts.removed > 0
						|| counts.binary.is_some()
						|| pair.status != 'M'
				})
				.collect();
			if options.numstat {
				self.numstat(&shown);
			}
			if options.stat {
				self.stat(&shown);
			}
			if options.shortstat && !options.stat || options.stat {
				self.total(&shown);
			}
		}
		if options.summary {
			self.summary(pairs);
		}
		if options.patch {
			if !self.out.is_empty() {
				self.out.push(b'\n');
			}
			for pair in pairs {
				self.patch(pair)?;
			}
		}
		Ok(())
	}

	fn counts(&self, pair: &Pair) -> Res<Counts> {
		if pair.status == 'R' && pair.score == MAX_SCORE
			|| pair.old.map(|n| n.id) == pair.new.map(|n| n.id)
		{
			let binary = !self.options.text && text::is_binary(&self.content(pair, true)?);
			return Ok(Counts { binary: binary.then_some((0, 0)), ..Counts::default() });
		}
		let (old, new) = (self.content(pair, false)?, self.content(pair, true)?);
		if !self.options.text && (text::is_binary(&old) || text::is_binary(&new)) {
			return Ok(Counts { binary: Some((old.len(), new.len())), ..Counts::default() });
		}
		let changes = text::changes(
			&text::lines(&old),
			&text::lines(&new),
			self.options.space,
			self.options.algorithm,
		);
		Ok(changes
			.iter()
			.fold(Counts::default(), |sum, (old, new)| Counts {
				added:   sum.added + new.len(),
				removed: sum.removed + old.len(),
				binary:  None,
			}))
	}

	fn numstat(&mut self, shown: &[(&Pair, Counts)]) {
		for (pair, counts) in shown {
			let text = if counts.binary.is_some() {
				String::from("-\t-\t")
			} else {
				format!("{}\t{}\t", counts.added, counts.removed)
			};
			self.out.extend_from_slice(text.as_bytes());
			if self.options.nul {
				if pair.status == 'R' {
					self.out.push(0);
					self.out.extend_from_slice(&pair.old_path);
					self.out.push(0);
				}
				self.out.extend_from_slice(pair.path());
				self.out.push(0);
			} else {
				let name = self.moved(pair);
				self.out.extend_from_slice(&name);
				self.out.push(b'\n');
			}
		}
	}

	/// The name of a file in a listing for people: `src/{old => new}.rs`.
	fn moved(&self, pair: &Pair) -> BString {
		if pair.status != 'R' {
			return format::quoted(self.git(), pair.path());
		}
		let (a, b) = (pair.old_path.as_bstr(), pair.new_path.as_bstr());
		let (qa, qb) = (format::quoted(self.git(), a), format::quoted(self.git(), b));
		if qa.starts_with(b"\"") || qb.starts_with(b"\"") {
			let mut text = qa;
			text.push_str(" => ");
			text.push_str(&qb);
			return text;
		}
		// The directories both start and end with.
		let mut head = 0;
		for at in 0..a.len().min(b.len()) {
			if a[at] != b[at] {
				break;
			}
			if a[at] == b'/' {
				head = at + 1;
			}
		}
		let slash = head.saturating_sub(1);
		let mut tail = 0;
		let mut at = 1;
		while at <= a.len() && at <= b.len() {
			let (x, y) = (a.len() - at, b.len() - at);
			if x < slash && head > 0 || y < slash && head > 0 || a[x] != b[y] {
				break;
			}
			if a[x] == b'/' {
				tail = at;
			}
			at += 1;
		}
		let part = |path: &BStr| -> BString {
			let end = path.len() - tail;
			if end > head {
				path[head..end].into()
			} else {
				BString::default()
			}
		};
		let mut text = BString::default();
		if head + tail > 0 {
			text.push_str(&a[..head]);
			text.push(b'{');
		}
		text.push_str(&part(a));
		text.push_str(" => ");
		text.push_str(&part(b));
		if head + tail > 0 {
			text.push(b'}');
			text.push_str(&a[a.len() - tail..]);
		}
		text
	}

	fn stat(&mut self, shown: &[(&Pair, Counts)]) {
		let names: Vec<String> = shown
			.iter()
			.map(|(pair, _)| self.moved(pair).to_str_lossy().into_owned())
			.collect();
		let longest = names
			.iter()
			.map(|name| name.chars().count())
			.max()
			.unwrap_or(0);
		let most = shown
			.iter()
			.filter(|(_, counts)| counts.binary.is_none())
			.map(|(_, counts)| counts.added + counts.removed)
			.max()
			.unwrap_or(0);
		let mut numbers = most.max(1).ilog10() as usize + 1;
		// What a binary file says instead of its graph.
		let sizes = shown
			.iter()
			.filter_map(|(_, counts)| counts.binary)
			.map(|(old, new)| format!("{old} -> {new} bytes").len())
			.max();
		if sizes.is_some() {
			numbers = numbers.max(3);
		}
		let binary = sizes.map_or(0, |len| len + 4);
		let width = self.options.width.max(16 + 6 + numbers);
		let mut graph = if most + 4 > binary { most } else { binary - 4 };
		let mut column = longest;
		if column + numbers + 6 + graph > width {
			if graph > (width * 3 / 8).saturating_sub(numbers + 6) {
				graph = (width * 3 / 8).saturating_sub(numbers + 6).max(6);
			}
			if column > width - numbers - 6 - graph {
				column = width - numbers - 6 - graph;
			} else {
				graph = width - numbers - 6 - column;
			}
		}
		let color = self.options.color;
		for ((_, counts), name) in shown.iter().zip(names) {
			let len = name.chars().count();
			let mut line = String::from(" ");
			if len > column {
				let cut: String = name.chars().skip(len - column.saturating_sub(3)).collect();
				let cut = cut
					.find('/')
					.map_or(cut.as_str(), |slash| &cut[slash..])
					.to_owned();
				let _ = write!(line, "...{cut}");
				let used = cut.chars().count() + 3;
				line.extend(std::iter::repeat_n(' ', column.saturating_sub(used)));
			} else {
				line.push_str(&name);
				line.extend(std::iter::repeat_n(' ', column - len));
			}
			line.push_str(" | ");
			if let Some((old, new)) = counts.binary {
				let _ = write!(line, "{:>numbers$}", "Bin");
				if old != 0 || new != 0 {
					let (red, green) = if color { (RED, GREEN) } else { ("", "") };
					let _ = write!(line, " {} -> {} bytes", paint(red, old), paint(green, new));
				}
			} else {
				let (mut added, mut removed) = (counts.added, counts.removed);
				let total = added + removed;
				let _ = write!(line, "{total:>numbers$}");
				if total > 0 {
					line.push(' ');
				}
				if graph <= most {
					let scale = |n: usize| {
						if n == 0 {
							0
						} else {
							1 + n * (graph - 1) / most
						}
					};
					let mut all = scale(total);
					if all < 2 && added > 0 && removed > 0 {
						all = 2;
					}
					if added < removed {
						added = scale(added);
						removed = all - added;
					} else {
						removed = scale(removed);
						added = all - removed;
					}
				}
				for (count, sign, code) in [(added, "+", GREEN), (removed, "-", RED)] {
					if count > 0 {
						line += &paint(if color { code } else { "" }, sign.repeat(count));
					}
				}
			}
			line.push('\n');
			self.out.extend_from_slice(line.as_bytes());
		}
	}

	fn total(&mut self, shown: &[(&Pair, Counts)]) {
		let (added, removed) = shown.iter().fold((0, 0), |(added, removed), (_, counts)| {
			(added + counts.added, removed + counts.removed)
		});
		let text = totals(shown.len(), added, removed);
		self.out.extend_from_slice(text.as_bytes());
	}

	fn summary(&mut self, pairs: &[Pair]) {
		for pair in pairs {
			let mode = |node: Option<Node>| node.map_or(0, |node| node.mode);
			let (old, new) = (mode(pair.old), mode(pair.new));
			let name = format::quoted(self.git(), pair.path());
			let line = match pair.status {
				'A' => format!(" create mode {new:06o} {name}\n"),
				'D' => format!(" delete mode {old:06o} {name}\n"),
				'R' => {
					let mut line = format!(" rename {} ({}%)\n", self.moved(pair), pair.percent());
					if old != new {
						let _ = writeln!(line, " mode change {old:06o} => {new:06o}");
					}
					line
				},
				_ if old != new => format!(" mode change {old:06o} => {new:06o} {name}\n"),
				_ => continue,
			};
			self.out.extend_from_slice(line.as_bytes());
		}
	}

	/// One line of a file's header.
	fn meta(&mut self, line: &[u8]) {
		if self.options.color {
			self.out.extend_from_slice(BOLD.as_bytes());
			self.out.extend_from_slice(line);
			self.out.extend_from_slice(RESET.as_bytes());
		} else {
			self.out.extend_from_slice(line);
		}
		self.out.push(b'\n');
	}

	fn patch(&mut self, pair: &Pair) -> Res {
		if pair.status == 'T' {
			// Another kind of file: the one goes, the other comes.
			let gone = Pair { status: 'D', new: None, ..pair.clone() };
			let came = Pair { status: 'A', old: None, ..pair.clone() };
			self.patch(&gone)?;
			return self.patch(&came);
		}
		let git = self.git();
		let named = |prefix: &str, path: &BStr| -> BString {
			let mut name = BString::from(prefix);
			name.extend_from_slice(path);
			format::quoted(git, name.as_bstr())
		};
		let a = named(&self.options.prefixes.0, pair.old_path.as_bstr());
		let b = named(&self.options.prefixes.1, pair.new_path.as_bstr());
		let mut first = BString::from("diff --git ");
		first.push_str(&a);
		first.push(b' ');
		first.push_str(&b);
		let mut header = vec![first];
		let mode = |node: Option<Node>| node.map_or(0, |node| node.mode);
		let (old_mode, new_mode) = (mode(pair.old), mode(pair.new));
		// Whether the header alone says something.
		let mut says = true;
		match (pair.old, pair.new) {
			(None, _) => header.push(format!("new file mode {new_mode:06o}").into()),
			(_, None) => header.push(format!("deleted file mode {old_mode:06o}").into()),
			_ if old_mode != new_mode => {
				header.push(format!("old mode {old_mode:06o}").into());
				header.push(format!("new mode {new_mode:06o}").into());
			},
			_ => says = false,
		}
		if pair.status == 'R' {
			says = true;
			header.push(format!("similarity index {}%", pair.percent()).into());
			for (word, path) in [("from", &pair.old_path), ("to", &pair.new_path)] {
				let mut line = BString::from(format!("rename {word} "));
				line.push_str(format::quoted(git, path.as_bstr()));
				header.push(line);
			}
		}
		let (old_id, new_id) = (
			pair.old.map_or_else(|| git.null(), |node| node.id),
			pair.new.map_or_else(|| git.null(), |node| node.id),
		);
		if old_id == new_id {
			if says {
				for line in &header {
					self.meta(line);
				}
			}
			return Ok(());
		}
		let (old, new) = (self.content(pair, false)?, self.content(pair, true)?);
		let binary = !self.options.text && (text::is_binary(&old) || text::is_binary(&new));
		let full = self.options.full_index || binary && self.options.binary;
		let id = |id: Id| {
			if full {
				id.to_string()
			} else {
				git.short_to(id, self.options.abbrev)
			}
		};
		let mut index = format!("index {}..{}", id(old_id), id(new_id));
		if old_mode == new_mode {
			let _ = write!(index, " {new_mode:06o}");
		}
		header.push(index.into());
		if binary {
			for line in &header {
				self.meta(line);
			}
			if self.options.binary {
				self.out.extend_from_slice(b"GIT binary patch\n");
				for data in [&new, &old] {
					literal(&mut self.out, data)?;
				}
			} else {
				let side = |node: Option<Node>, name: &BString| {
					if node.is_some() {
						name.clone()
					} else {
						BString::from("/dev/null")
					}
				};
				self.out.extend_from_slice(b"Binary files ");
				self.out.extend_from_slice(&side(pair.old, &a));
				self.out.extend_from_slice(b" and ");
				self.out.extend_from_slice(&side(pair.new, &b));
				self.out.extend_from_slice(b" differ\n");
			}
			return Ok(());
		}
		let (old_lines, new_lines) = (text::lines(&old), text::lines(&new));
		let changes =
			text::changes(&old_lines, &new_lines, self.options.space, self.options.algorithm);
		if changes.is_empty() {
			if says || self.options.space == Space::Exact {
				for line in &header {
					self.meta(line);
				}
			}
			return Ok(());
		}
		for line in &header {
			self.meta(line);
		}
		for (sign, node, name) in [("--- ", pair.old, &a), ("+++ ", pair.new, &b)] {
			let mut line = BString::from(sign);
			if node.is_none() {
				line.push_str("/dev/null");
			} else {
				line.push_str(name);
				// A tab ends a name with a blank, for `patch`.
				if name.contains(&b' ') && !name.starts_with(b"\"") {
					line.push(b'\t');
				}
			}
			self.meta(&line);
		}
		self.hunks(&old_lines, &new_lines, &changes);
		Ok(())
	}

	fn hunks(&mut self, old: &[&[u8]], new: &[&[u8]], changes: &[text::Change]) {
		for hunk in text::hunks(changes, old.len(), self.options.context, self.options.gap) {
			let mut head = format!("@@ -{} +{} @@", span(&hunk.old), span(&hunk.new)).into_bytes();
			if self.options.color {
				head = paint(CYAN, head.to_str_lossy()).into_bytes();
			}
			self.out.extend_from_slice(&head);
			if let Some(function) = text::function(old, hunk.old.start) {
				self.out.push(b' ');
				self.out.extend_from_slice(function);
			}
			self.out.push(b'\n');
			let mut at = hunk.new.start;
			for (gone, came) in &changes[hunk.changes.clone()] {
				for line in &new[at..came.start] {
					self.line(b' ', line);
				}
				for line in &old[gone.clone()] {
					self.line(b'-', line);
				}
				for line in &new[came.clone()] {
					self.line(b'+', line);
				}
				at = came.end;
			}
			for line in &new[at..hunk.new.end] {
				self.line(b' ', line);
			}
		}
	}

	fn line(&mut self, sign: u8, line: &[u8]) {
		put_line(&mut self.out, &[sign], line, self.options.color);
	}
}

/// Prints `line` after its `signs`, colored by them.
fn put_line(out: &mut Vec<u8>, signs: &[u8], line: &[u8], color: bool) {
	let (text, whole) = line
		.strip_suffix(b"\n")
		.map_or((line, false), |text| (text, true));
	let added = signs.contains(&b'+');
	let code = if added {
		GREEN
	} else if signs.contains(&b'-') {
		RED
	} else {
		""
	};
	if !color || code.is_empty() {
		out.extend_from_slice(signs);
		out.extend_from_slice(text);
	} else if added && signs.len() == 1 {
		// Blanks at the end of a new line are pointed out.
		let kept = text.trim_end().len();
		out.extend_from_slice(format!("{GREEN}+{RESET}").as_bytes());
		if kept > 0 {
			out.extend_from_slice(GREEN.as_bytes());
			out.extend_from_slice(&text[..kept]);
			out.extend_from_slice(RESET.as_bytes());
		}
		if kept < text.len() {
			out.extend_from_slice(b"\x1b[41m");
			out.extend_from_slice(&text[kept..]);
			out.extend_from_slice(RESET.as_bytes());
		}
	} else {
		out.extend_from_slice(code.as_bytes());
		out.extend_from_slice(signs);
		out.extend_from_slice(text);
		out.extend_from_slice(RESET.as_bytes());
	}
	out.push(b'\n');
	if !whole {
		out.extend_from_slice(b"\\ No newline at end of file\n");
	}
}

/// `start,count` as a hunk header counts.
fn span(range: &std::ops::Range<usize>) -> String {
	match range.len() {
		0 => format!("{},0", range.start),
		1 => (range.start + 1).to_string(),
		len => format!("{},{len}", range.start + 1),
	}
}

/// ` 2 files changed, 3 insertions(+), 1 deletion(-)`.
pub fn totals(files: usize, added: usize, removed: usize) -> String {
	let s = |n: usize| if n == 1 { "" } else { "s" };
	let mut text = format!(" {files} file{} changed", s(files));
	if files > 0 {
		if added > 0 || removed == 0 {
			let _ = write!(text, ", {added} insertion{}(+)", s(added));
		}
		if removed > 0 || added == 0 {
			let _ = write!(text, ", {removed} deletion{}(-)", s(removed));
		}
	}
	text.push('\n');
	text
}

/// `data` as a literal block of a binary patch.
fn literal(out: &mut Vec<u8>, data: &[u8]) -> Res {
	const DIGITS: &[u8; 85] =
		b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
	let mut deflate =
		gix::zlib::stream::deflate::Write::new(Vec::new(), gix::zlib::Compression::DEFAULT);
	deflate.write_all(data).die()?;
	deflate.flush().die()?;
	let _ = writeln!(out, "literal {}", data.len());
	for chunk in deflate.into_inner().chunks(52) {
		let len = chunk.len() as u8;
		out.push(if len <= 26 {
			b'A' + len - 1
		} else {
			b'a' + len - 27
		});
		for group in chunk.chunks(4) {
			let mut word = [0; 4];
			word[..group.len()].copy_from_slice(group);
			let mut value = u32::from_be_bytes(word);
			let mut digits = [0; 5];
			for digit in digits.iter_mut().rev() {
				*digit = DIGITS[(value % 85) as usize];
				value /= 85;
			}
			out.extend_from_slice(&digits);
		}
		out.push(b'\n');
	}
	out.push(b'\n');
	Ok(())
}

// ── Several parents at once ─────────────────────────────────────────────────

/// A line the result of a merge does not have, and which parents had it.
#[derive(Clone)]
struct Lost {
	text:    Vec<u8>,
	parents: u32,
}

/// A line of the result, and what was lost before it.
#[derive(Clone, Default)]
struct Merged {
	/// Which parents lack it.
	new:   u32,
	lost:  Vec<Lost>,
	/// Whether it is shown.
	show:  bool,
	/// It is only context: what was lost before it is not shown.
	quiet: bool,
}

/// Adds the lines parent `bit` lost to `known`, one with the same line of
/// other parents where the order allows.
fn join_lost(known: &mut Vec<Lost>, lines: &[&[u8]], bit: u32) {
	let same = |a: &Lost, b: &[u8]| a.text == b;
	// The longest run of lines in common.
	let mut table = vec![vec![0_u32; lines.len() + 1]; known.len() + 1];
	for a in (0..known.len()).rev() {
		for b in (0..lines.len()).rev() {
			table[a][b] = if same(&known[a], lines[b]) {
				table[a + 1][b + 1] + 1
			} else {
				table[a + 1][b].max(table[a][b + 1])
			};
		}
	}
	let mut joined = Vec::with_capacity(known.len() + lines.len());
	let (mut a, mut b) = (0, 0);
	while a < known.len() || b < lines.len() {
		if a < known.len() && b < lines.len() && same(&known[a], lines[b]) {
			let mut lost = known[a].clone();
			lost.parents |= bit;
			joined.push(lost);
			a += 1;
			b += 1;
		} else if a < known.len() && (b == lines.len() || table[a + 1][b] >= table[a][b + 1]) {
			joined.push(known[a].clone());
			a += 1;
		} else {
			joined.push(Lost { text: lines[b].to_vec(), parents: bit });
			b += 1;
		}
	}
	*known = joined;
}

/// The changes of a merged file against all its parents: the hunks that take
/// from none of them alone.
fn combined_hunks(
	out: &mut Vec<u8>,
	parents: &[Vec<u8>],
	result: &[u8],
	options: &Options,
) -> bool {
	let lines = text::lines(result);
	let count = lines.len();
	let all = (1_u32 << parents.len()) - 1;
	// One more than the lines: what was lost at the end hangs there.
	let mut merged = vec![Merged::default(); count + 1];
	for (at, parent) in parents.iter().enumerate() {
		let bit = 1 << at;
		let old = text::lines(parent);
		for (gone, came) in text::changes(&old, &lines, options.space, options.algorithm) {
			join_lost(&mut merged[came.start].lost, &old[gone], bit);
			for line in &mut merged[came] {
				line.new |= bit;
			}
		}
	}
	// Where each parent is at each line.
	let at: Vec<Vec<usize>> = (0..parents.len())
		.map(|parent| {
			let bit = 1 << parent;
			let mut line = 1;
			let mut at = Vec::with_capacity(count + 2);
			for (index, merged) in merged.iter().enumerate() {
				at.push(line);
				line += merged
					.lost
					.iter()
					.filter(|lost| lost.parents & bit != 0)
					.count();
				line += usize::from(index < count && merged.new & bit == 0);
			}
			at.push(line);
			at
		})
		.collect();
	for line in &mut merged {
		line.show = line.new != 0 || !line.lost.is_empty();
	}
	let context = options.context;
	let tail = |merged: &[Merged], begin: usize, end: usize| {
		if begin < end && merged[end - 1].new == 0 {
			end - 1
		} else {
			end
		}
	};
	let mut index = 0;
	while index <= count {
		if !merged[index].show {
			index += 1;
			continue;
		}
		let mut end = index + 1;
		while end <= count {
			if !merged[end].show {
				let ahead = (tail(&merged, index, end) + context).min(count + 1);
				match (end..ahead).rev().find(|&at| merged[at].show) {
					Some(next) => end = next,
					None => break,
				}
			}
			end += 1;
		}
		// The same change against every parent, or changes that differ by
		// parent, are the merge's own; anything else came from one side.
		let mut kinds = merged[index..end].iter().flat_map(|line| {
			std::iter::once(line.new)
				.filter(|&new| new != 0)
				.chain(line.lost.iter().map(|lost| lost.parents))
		});
		let first = kinds.next().unwrap_or(0);
		if kinds.all(|kind| kind == first) && first != all {
			for line in &mut merged[index..end] {
				line.show = false;
			}
		}
		index = end;
	}
	// Context around what is left.
	let next = |merged: &[Merged], from: usize, show: bool| {
		(from..=count)
			.find(|&at| merged[at].show == show)
			.unwrap_or(count + 1)
	};
	let mut index = next(&merged, 0, true);
	if index > count {
		return false;
	}
	while index <= count {
		for line in &mut merged[index.saturating_sub(context)..index] {
			line.quiet |= !line.show;
			line.show = true;
		}
		loop {
			let end = next(&merged, index, false);
			if end > count {
				index = count + 1;
				break;
			}
			let more = next(&merged, end, true);
			let end = tail(&merged, index, end);
			if more < end + context {
				for line in &mut merged[end..more] {
					line.show = true;
				}
				index = more;
				continue;
			}
			index = more;
			for line in &mut merged[end..(end + context).min(count + 1)] {
				line.show = true;
			}
			break;
		}
	}
	let mut index = 0;
	let signs = "@".repeat(parents.len() + 1);
	let mut function: Option<&[u8]> = None;
	loop {
		while index <= count && !merged[index].show {
			if let Some(line) = lines.get(index)
				&& line
					.first()
					.is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
			{
				function = Some(line);
			}
			index += 1;
		}
		if index > count {
			return true;
		}
		let end = next(&merged, index, false);
		let shown = end - index - usize::from(end > count);
		let mut head = signs.clone();
		for at in &at {
			let _ = write!(head, " -{},{}", at[index], at[end] - at[index]);
		}
		let _ = write!(head, " +{},{shown} {signs}", index + 1);
		out.extend_from_slice(paint(if options.color { CYAN } else { "" }, head).as_bytes());
		if let Some(line) = function {
			// git leaves the last character out.
			let line = line.trim_end();
			let last = line[..line.len().min(40)]
				.trim_end()
				.len()
				.saturating_sub(1);
			if last > 0 {
				out.push(b' ');
				out.extend_from_slice(&line[..last]);
			}
		}
		out.push(b'\n');
		for at in index..end {
			let line = &merged[at];
			let columns = |bits: u32, sign: u8| -> Vec<u8> {
				(0..parents.len())
					.map(|parent| if bits >> parent & 1 == 1 { sign } else { b' ' })
					.collect()
			};
			if !line.quiet {
				for lost in &line.lost {
					put_line(out, &columns(lost.parents, b'-'), &lost.text, options.color);
				}
			}
			if let Some(text) = lines.get(at) {
				put_line(out, &columns(line.new, b'+'), text, options.color);
			}
		}
		index = end;
	}
}

/// One file of a merge against all its parents, `--cc` style; `result`:
/// `None` for a file the merge removed, its id null for the worktree's.
fn combined_file(
	git: &Git<'_>,
	path: &BStr,
	parents: &[Option<Node>],
	result: Option<Node>,
	content: &[u8],
	options: &Options,
) -> Res<Vec<u8>> {
	let mode = |node: Option<Node>| node.map_or(0, |node| node.mode);
	let data: Vec<Vec<u8>> = parents
		.iter()
		.map(|node| Sides::stored(git).content(*node, path, false))
		.collect::<Res<_>>()?;
	let binary =
		!options.text && (text::is_binary(content) || data.iter().any(|data| text::is_binary(data)));
	let mut hunks = Vec::new();
	let any = if binary {
		hunks.extend_from_slice(b"Binary files differ\n");
		true
	} else {
		combined_hunks(&mut hunks, &data, content, options)
	};
	let work = result.is_some_and(|node| node.id.is_null());
	let modes = parents.iter().any(|parent| mode(*parent) != mode(result));
	if !any && !modes && !work {
		return Ok(Vec::new());
	}
	let id = |node: Option<Node>| {
		let id = node.map_or_else(|| git.null(), |node| node.id);
		if options.full_index {
			id.to_string()
		} else {
			git.short_to(id, options.abbrev)
		}
	};
	let list = |parts: Vec<String>| parts.join(",");
	let named = |prefix: &str| {
		let mut name = BString::from(prefix);
		name.extend_from_slice(path);
		format::quoted(git, name.as_bstr())
	};
	let mut header = vec![format!("diff --cc {}", format::quoted(git, path))];
	header.push(format!(
		"index {}..{}",
		list(parents.iter().map(|node| id(*node)).collect()),
		id(result)
	));
	let added = parents.iter().all(Option::is_none);
	if modes {
		if result.is_none() {
			header.push(format!(
				"deleted file mode {}",
				list(
					parents
						.iter()
						.map(|node| format!("{:06o}", mode(*node)))
						.collect()
				)
			));
		} else if added {
			header.push(format!("new file mode {:06o}", mode(result)));
		} else {
			header.push(format!(
				"mode {}..{:06o}",
				list(
					parents
						.iter()
						.map(|node| format!("{:06o}", mode(*node)))
						.collect()
				),
				mode(result)
			));
		}
	}
	if any && !binary {
		header.push(if added {
			String::from("--- /dev/null")
		} else {
			format!("--- {}", named("a/"))
		});
		header.push(if result.is_none() {
			String::from("+++ /dev/null")
		} else {
			format!("+++ {}", named("b/"))
		});
	}
	let mut out = Vec::new();
	for line in header {
		out.extend_from_slice(paint(if options.color { BOLD } else { "" }, line).as_bytes());
		out.push(b'\n');
	}
	if any {
		out.extend_from_slice(&hunks);
	}
	Ok(out)
}

/// What merge `id` changed that none of its parents had.
pub fn combined(git: &Git<'_>, id: Id, paths: &Paths, options: &Options) -> Res<Vec<u8>> {
	let commit = git.commit(id)?;
	// A file taken whole from a parent is no change of the merge.
	let mut names: Option<Vec<BString>> = None;
	let mut trees = Vec::new();
	for parent in &commit.parents {
		let (gone, came) = git.changed(Some(git.tree_of(*parent)?), Some(commit.tree))?;
		let mut differ: Vec<BString> = gone.keys().chain(came.keys()).cloned().collect();
		differ.sort_unstable();
		differ.dedup();
		names = Some(match names {
			None => differ,
			Some(names) => names
				.into_iter()
				.filter(|name| differ.binary_search(name).is_ok())
				.collect(),
		});
		trees.push(gone);
	}
	let mut out = Vec::new();
	for path in names.unwrap_or_default() {
		if !paths.has(path.as_bstr()) {
			continue;
		}
		let text = path.to_str_lossy();
		let result = git.node_at(commit.tree, &text)?;
		let content = Sides::stored(git).content(result, path.as_bstr(), true)?;
		let old: Vec<Option<Node>> = trees.iter().map(|tree| tree.get(&path).copied()).collect();
		if options.name_only || options.name_status {
			if options.name_status {
				let letter = |old: &Option<Node>| match (old, result) {
					(None, _) => 'A',
					(_, None) => 'D',
					_ => 'M',
				};
				out.extend(old.iter().map(|old| letter(old) as u8));
				out.push(b'\t');
			}
			out.extend_from_slice(&format::quoted(git, path.as_bstr()));
			out.push(b'\n');
		} else if options.patch {
			out.extend(combined_file(git, path.as_bstr(), &old, result, &content, options)?);
		}
	}
	Ok(out)
}

// ── What is compared ────────────────────────────────────────────────────────

/// The unstaged changes: the index's files that differ from the
/// worktree's.
pub fn unstaged(work: &Work<'_>, index: &Index, paths: &Paths) -> Res<(Tree, Tree)> {
	let (mut old, mut new) = (Tree::new(), Tree::new());
	for entry in &index.entries {
		if entry.stage != 0 || !paths.has(entry.path.as_bstr()) {
			continue;
		}
		let node = work.node(entry, index.time)?;
		if entry.intended() {
			if let Some(node) = node {
				new.insert(entry.path.clone(), node);
			}
		} else if node != Some(entry.node) {
			old.insert(entry.path.clone(), entry.node);
			if let Some(node) = node {
				new.insert(entry.path.clone(), node);
			}
		}
	}
	Ok((old, new))
}

/// The files of tree `old` that differ from the index's.
pub fn staged(git: &Git<'_>, index: &Index, old: Option<Id>, paths: &Paths) -> Res<(Tree, Tree)> {
	let mut gone = old.map_or_else(|| Ok(Tree::new()), |id| git.tree(id))?;
	let mut came = Tree::new();
	for entry in &index.entries {
		if entry.stage != 0 {
			gone.remove(&entry.path);
			continue;
		}
		if entry.intended() {
			continue;
		}
		if gone.get(&entry.path) == Some(&entry.node) {
			gone.remove(&entry.path);
		} else {
			came.insert(entry.path.clone(), entry.node);
		}
	}
	gone.retain(|path, _| paths.has(path.as_bstr()));
	came.retain(|path, _| paths.has(path.as_bstr()));
	Ok((gone, came))
}

/// The files of tree `old` that differ from the worktree's (tracked ones).
fn against_worktree(
	git: &Git<'_>,
	work: &Work<'_>,
	index: &Index,
	old: Id,
	paths: &Paths,
) -> Res<(Tree, Tree)> {
	let mut gone = git.tree(old)?;
	let mut came = Tree::new();
	let mut last: Option<&BString> = None;
	for entry in &index.entries {
		if last == Some(&entry.path) {
			continue;
		}
		last = Some(&entry.path);
		if let Some(node) = work.node(entry, index.time)? {
			if gone.get(&entry.path) == Some(&node) {
				gone.remove(&entry.path);
			} else {
				came.insert(entry.path.clone(), node);
			}
		}
	}
	gone.retain(|path, _| paths.has(path.as_bstr()));
	came.retain(|path, _| paths.has(path.as_bstr()));
	Ok((gone, came))
}

/// The operands of a command that takes revisions, then paths.
pub fn split<'a>(
	git: &Git<'_>,
	args: &mut Args<'a>,
	mut option: impl FnMut(Arg<'a>, &mut Args<'a>) -> Res<bool>,
	mut revision: impl FnMut(&'a str) -> Res<bool>,
) -> Res<Paths> {
	let dashed = args.dashes_ahead();
	let mut paths: Vec<&str> = Vec::new();
	let mut after = false;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Dashes => after = true,
			Arg::Value(value) if after => paths.push(value),
			Arg::Value(value) => {
				if paths.is_empty() && revision(value)? {
					if !dashed && git.root().is_ok() && exists(git, value) {
						return Err(fatal(format_args!(
							"ambiguous argument '{value}': both revision and filename\nUse '--' to \
							 separate paths from revisions, like this:\n'git <command> [<revision>...] \
							 -- [<file>...]'"
						)));
					}
					continue;
				}
				if dashed {
					return Err(fatal(format_args!("bad revision '{value}'")));
				}
				if !exists(git, value) && !value.starts_with(':') && !value.contains(['*', '?']) {
					return Err(rev::unknown(value));
				}
				paths.push(value);
			},
			option_arg => {
				if !option(option_arg, args)? {
					return Err(args.unknown());
				}
			},
		}
	}
	Paths::new(git, &paths)
}

fn exists(git: &Git<'_>, path: &str) -> bool {
	git.cwd.join(path).symlink_metadata().is_ok()
}

/// `git diff`.
#[expect(clippy::too_many_lines, reason = "one command, case by case")]
pub fn diff(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	let (mut cached, mut silent, mut base) = (false, false, false);
	let mut range = Range::default();
	// Trees and blobs, which no range holds.
	let mut objects: Vec<&str> = Vec::new();
	let mut dots = false;
	let paths = split(
		git,
		args,
		|arg, args| {
			match arg {
				Arg::Long("cached" | "staged") => cached = true,
				Arg::Long("quiet") => {
					silent = true;
					options.exit_code = true;
				},
				Arg::Long("merge-base") => base = true,
				_ => return options.option(arg, args),
			}
			Ok(true)
		},
		|spec| {
			if spec.contains("..") && git.range(&mut range, spec, false)? {
				dots = true;
				return Ok(true);
			}
			if git.rev(spec).is_some_and(|id| git.has(id)) {
				objects.push(spec);
				return Ok(true);
			}
			Ok(false)
		},
	)?;
	if !options.any() && !options.silent {
		options.patch = true;
	}
	options.color = git.color(options.asked_color, "diff");
	let finish = |sides: &Sides<'_>, gone: Tree, came: Tree, extra: Vec<u8>| -> Res {
		let pairs = sides.pairs(gone, came, options.renames)?;
		let any = !pairs.is_empty() || !extra.is_empty();
		if !silent {
			git.put(&sides.print(pairs, &options)?);
			git.put(&extra);
		}
		if any && options.exit_code {
			Err(quiet(1))
		} else {
			Ok(())
		}
	};
	let within = |mut tree: Tree| {
		tree.retain(|path, _| paths.has(path.as_bstr()));
		tree
	};
	let stored = Sides::stored(git);
	if dots {
		let (old, new) = match range.ends {
			Some((a, b)) => {
				let base = git
					.merge_bases(a, b)?
					.first()
					.copied()
					.ok_or_else(|| fatal("no merge base"))?;
				(base, b)
			},
			None => match (range.exclude.as_slice(), range.include.as_slice()) {
				([a], [b]) => (*a, *b),
				_ => return Err(fatal("a diff has two ends")),
			},
		};
		let (gone, came) = git.changed(Some(git.tree_of(old)?), Some(git.tree_of(new)?))?;
		return finish(&stored, within(gone), within(came), Vec::new());
	}
	let ids: Vec<Id> = objects
		.iter()
		.map(|spec| git.need(spec))
		.collect::<Res<_>>()?;
	let kinds: Vec<_> = ids.iter().map(|id| git.peel(*id)).collect::<Res<_>>()?;
	if let [(gix::objs::Kind::Blob, a), (gix::objs::Kind::Blob, b)] = kinds.as_slice() {
		let name =
			|spec: &str| -> BString { spec.rsplit_once(':').map_or(spec, |(_, path)| path).into() };
		let node = |id: Id| Some(Node { mode: FILE, id });
		let pair = Pair {
			status:   'M',
			old:      node(*a),
			new:      node(*b),
			old_path: name(objects[0]),
			new_path: name(objects[1]),
			score:    0,
		};
		if a != b {
			git.put(&stored.print(vec![pair], &options)?);
		}
		return if a != b && options.exit_code {
			Err(quiet(1))
		} else {
			Ok(())
		};
	}
	match ids.as_slice() {
		[a, b] if !cached => {
			let (gone, came) = git.changed(Some(git.tree_of(*a)?), Some(git.tree_of(*b)?))?;
			finish(&stored, within(gone), within(came), Vec::new())
		},
		[_, _, _, ..] if !cached => {
			// A merge given with its parents.
			Err(fatal("this git compares two commits at a time"))
		},
		_ if cached => {
			let index = git.index()?;
			let old = match ids.first() {
				Some(id) => Some(git.tree_of(*id)?),
				None => git.head()?.id().map(|id| git.tree_of(id)).transpose()?,
			};
			let (gone, came) = staged(git, &index, old, &paths)?;
			let mut extra = Vec::new();
			for path in index.unmerged() {
				if paths.has(path.as_bstr()) {
					extra.extend(unmerged(git, path.as_bstr(), &options));
				}
			}
			finish(&stored, gone, came, extra)
		},
		[old] => {
			let work = Work::new(git)?;
			let index = git.index()?;
			let old = if base {
				let bases = git.merge_bases(git.peel(*old)?.1, git.head_id()?)?;
				*bases.first().ok_or_else(|| fatal("no merge base found"))?
			} else {
				*old
			};
			let (gone, came) = against_worktree(git, &work, &index, git.tree_of(old)?, &paths)?;
			finish(&Sides::on_disk(git, &work), gone, came, Vec::new())
		},
		_ => {
			let work = Work::new(git)?;
			let index = git.index()?;
			let (gone, came) = unstaged(&work, &index, &paths)?;
			let mut extra = Vec::new();
			for path in index.unmerged() {
				if !paths.has(path.as_bstr()) {
					continue;
				}
				let [_, ours, theirs] = index.sides(path.as_bstr());
				if !options.patch || ours.is_none() || theirs.is_none() {
					extra.extend(unmerged(git, path.as_bstr(), &options));
					continue;
				}
				let file = work.read(path.as_bstr(), ours.map(|node| node.mode))?;
				let (result, content) = match file {
					Some((mode, data)) => (Some(Node { mode, id: git.null() }), data),
					None => (None, Vec::new()),
				};
				extra.extend(combined_file(
					git,
					path.as_bstr(),
					&[ours, theirs],
					result,
					&content,
					&options,
				)?);
			}
			finish(&Sides::on_disk(git, &work), gone, came, extra)
		},
	}
}

/// What a listing says of a path in conflict.
fn unmerged(git: &Git<'_>, path: &BStr, options: &Options) -> Vec<u8> {
	let name = if options.nul {
		path.to_owned()
	} else {
		format::quoted(git, path)
	};
	let end = if options.nul { "\0" } else { "\n" };
	let mut text = Vec::new();
	if options.raw {
		let null = git.short(git.null());
		text.extend_from_slice(format!(":000000 000000 {null} {null} ").as_bytes());
	}
	if options.name_status || options.raw {
		text.extend_from_slice(if options.nul { b"U\0" } else { b"U\t" });
	}
	if options.name_status || options.raw || options.name_only {
		text.extend_from_slice(&name);
		text.extend_from_slice(end.as_bytes());
	}
	if options.patch {
		text.extend_from_slice(b"* Unmerged path ");
		text.extend_from_slice(&name);
		text.push(b'\n');
	}
	text
}

/// `git diff-tree`.
pub fn diff_tree(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::plain();
	options.full_index = true;
	let (mut root, mut no_id, mut recurse) = (false, false, false);
	let mut trees: Vec<&str> = Vec::new();
	let paths = split(
		git,
		args,
		|arg, args| {
			match arg {
				Arg::Short('r' | 't') => recurse = true,
				Arg::Long("root") => root = true,
				Arg::Long("no-commit-id") => no_id = true,
				_ => return options.option(arg, args),
			}
			Ok(true)
		},
		|spec| {
			let found = git.rev(spec).is_some();
			if found {
				trees.push(spec);
			}
			Ok(found)
		},
	)?;
	if !options.any() {
		options.raw = true;
	}
	if options.patch {
		options.full_index = false;
	} else if !recurse {
		return Err(fatal("this git compares trees with -r only"));
	}
	options.color = git.color(options.asked_color.or(Some(false)), "diff");
	let (old, new) = match trees.as_slice() {
		[a, b] => (Some(git.need_tree(a)?), git.need_tree(b)?),
		[one] => {
			let commit = git.commit(git.need_commit(one)?)?;
			if commit.parents.is_empty() && !root {
				return Ok(());
			}
			if !no_id {
				super::out!(git, "{}\n", commit.id);
			}
			let old = commit
				.parents
				.first()
				.map(|id| git.tree_of(*id))
				.transpose()?;
			(old, commit.tree)
		},
		_ => {
			return Err(Die {
				code: 129,
				text: String::from(
					"usage: git diff-tree [<options>] <tree-ish> [<tree-ish>] [<path>...]\n",
				),
			});
		},
	};
	let (mut gone, mut came) = git.changed(old, Some(new))?;
	gone.retain(|path, _| paths.has(path.as_bstr()));
	came.retain(|path, _| paths.has(path.as_bstr()));
	let sides = Sides::stored(git);
	let pairs = sides.pairs(gone, came, options.renames)?;
	let any = !pairs.is_empty();
	git.put(&sides.print(pairs, &options)?);
	if any && options.exit_code {
		Err(quiet(1))
	} else {
		Ok(())
	}
}

/// `git diff --no-index`: two files on disk.
pub fn no_index(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	let mut files: Vec<&str> = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("no-index") | Arg::Dashes => {},
			Arg::Long("quiet") => options.silent = true,
			Arg::Value(file) => files.push(file),
			arg => {
				if !options.option(arg, args)? {
					return Err(args.unknown());
				}
			},
		}
	}
	let &[a, b] = files.as_slice() else {
		return Err(Die {
			code: 129,
			text: String::from("usage: git diff --no-index [<options>] <path> <path>\n"),
		});
	};
	if !options.any() && !options.silent {
		options.patch = true;
	}
	options.color = git.color(options.asked_color, "diff");
	let read = |name: &str| -> Res<Option<(u32, Vec<u8>)>> {
		if name == "/dev/null" {
			return Ok(None);
		}
		let path = git.path(name);
		let meta = std::fs::symlink_metadata(&path)
			.map_err(|_| Die { code: 128, text: format!("error: Could not access '{name}'\n") })?;
		if meta.is_dir() {
			return Err(fatal("this git compares files, not directories"));
		}
		if meta.is_symlink() {
			let to = std::fs::read_link(&path).die()?;
			return Ok(Some((LINK, to.into_os_string().into_encoded_bytes())));
		}
		#[cfg(unix)]
		let exec = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100 != 0;
		#[cfg(not(unix))]
		let exec = false;
		Ok(Some((if exec { EXEC } else { FILE }, std::fs::read(&path).die()?)))
	};
	let (old, new) = (read(a)?, read(b)?);
	let name = |name: &str| -> BString { name.trim_start_matches('/').into() };
	let (old_path, new_path) = match (&old, &new) {
		(None, _) => (name(b), name(b)),
		(_, None) => (name(a), name(a)),
		_ => (name(a), name(b)),
	};
	let node = |side: &Option<(u32, Vec<u8>)>| -> Res<Option<Node>> {
		side
			.as_ref()
			.map(|(mode, data)| Ok(Node { mode: *mode, id: git.hash(gix::objs::Kind::Blob, data)? }))
			.transpose()
	};
	let pair = Pair {
		status: match (&old, &new) {
			(None, _) => 'A',
			(_, None) => 'D',
			_ => 'M',
		},
		old: node(&old)?,
		new: node(&new)?,
		old_path,
		new_path,
		score: 0,
	};
	if pair.old == pair.new {
		return Ok(());
	}
	let held = [old, new].map(|side| side.map_or_default(|(_, data)| data));
	git.put(&Sides { git, work: None, held: Some(held) }.print(vec![pair], &options)?);
	Err(quiet(1))
}

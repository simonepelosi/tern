//! The census of one rules file: what each of its rules matches in the
//! worktree, the other rules files in effect, and suggestions.

use std::{
	cmp::Reverse,
	fs,
	path::{Path, PathBuf},
	sync::atomic::AtomicBool,
	time::Duration,
};

use gix::{bstr::BStr, glob::pattern::Case, index::entry::Mode};
use stencil_data::rules::{self, Facts, Flavor, Large, RuleFacts, Source, State, Suggestion};
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Qos, fan_out};

use super::{
	Clock, Place, case, global_excludes, label,
	matcher::{self, Attributes, Ignores},
	rel_to, same_path,
};
use crate::{
	error::{Error, Result},
	git::{Excludes, GitRepo, open::load_index_unverified},
};

/// Files at least this big belong in Git LFS.
const LARGE: u64 = 5 * 1024 * 1024;
/// Largest matches kept per rule.
const TOP: usize = 8;
/// Suggestions kept.
const SUGGESTIONS: usize = 6;

impl GitRepo {
	/// Measures the rules of `text` (the contents of `file`, saved or not) in
	/// the worktree under `file`'s folder, spending about `budget` (figures
	/// cut short are marked partial) and stopping soon after `cancel` is set.
	///
	/// Ignore files git reads (`.gitignore`, `info/exclude`) are measured
	/// with git's precedence: deeper `.gitignore` files win over `text`, which
	/// wins over the ones above it, `info/exclude` and `core.excludesFile`.
	/// Other ignore files (`.dockerignore`, …) are measured as
	/// [`census_standalone`] does. For attributes files, `Facts::lfs` says
	/// whether the repository's configuration (any level) names the LFS
	/// filter (`filter.lfs.process` or `filter.lfs.clean`).
	///
	/// # Errors
	/// The repository or its index could not be read.
	pub fn census(
		&self,
		file: &Path,
		text: &str,
		flavor: Flavor,
		generation: u64,
		cancel: &AtomicBool,
		budget: Duration,
	) -> Result<Facts> {
		const OP: &str = "git rules census";
		let _span =
			tracing::debug_span!("rules_census", file = %file.display(), generation).entered();
		let place = Place::of(self, file);
		if !place.git {
			return Ok(census_standalone(file, text, flavor, generation, cancel, budget));
		}
		let clock = Clock::start(budget, cancel);
		let repo = self.gix()?;
		let index = load_index_unverified(&repo, OP)?;
		let case = case(&repo);
		let mut facts = match flavor {
			Flavor::Ignore => {
				let tracked = Tracked::new(&index);
				let this = Ignores::parse(text.as_bytes(), place.base_rel.clone());
				let weaker = self.weaker_ignores(&repo, &place, file);
				let weaker_lists: Vec<&Ignores> = weaker.iter().map(|loaded| &loaded.list).collect();
				let mut walk =
					IgnoreWalk::new(&this, &weaker_lists, Some(&tracked), file, case, &clock);
				walk.run(&place.base, &place.base_rel);
				for (idx, paths) in tracked_matches(&this, &index, case, &clock) {
					walk.tally[idx].tracked = paths;
				}
				let nested = std::mem::take(&mut walk.nested);
				let untracked = std::mem::take(&mut walk.untracked);
				let mut facts = walk.finish(text);
				facts.sources = sources(self.root(), file, &this, &weaker, nested);
				facts.untracked = tracked.suggest(untracked);
				facts
			},
			Flavor::Attributes => {
				let this = Attributes::parse(text.as_bytes(), place.base_rel.clone());
				let mut stack = repo
					.attributes_only(
						&index,
						gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
					)
					.map_err(|err| Error::backend(OP, err))?
					.detach();
				let info = self.info().common_dir.join("info");
				// The `filter` other attributes files give a path: whether
				// they win over this file (`info/attributes`, deeper ones)
				// and whether it is `lfs`.
				let mut elsewhere = |rel: &str| -> Option<(bool, bool)> {
					let mut outcome = stack.selected_attribute_matches(["filter"]);
					let platform = stack
						.at_entry(BStr::new(rel), Some(Mode::FILE), &repo.objects)
						.ok()?;
					platform.matching_attributes(&mut outcome);
					let found = outcome.iter_selected().next()?;
					let source = found.location.source?;
					let folder = source.parent()?;
					if same_path(source, file) {
						return None;
					}
					let stronger = same_path(folder, &info)
						|| rel_to(&place.base, folder).is_some_and(|rel| !rel.is_empty());
					let lfs = matches!(
						found.assignment.state,
						gix::attrs::StateRef::Value(value) if value.as_bstr() == "lfs"
					);
					Some((stronger, lfs))
				};
				let mut excludes = self.excludes()?;
				let mut facts = attributes_census(
					&this,
					text,
					&place.base,
					case,
					&clock,
					Some(&mut excludes),
					&mut elsewhere,
				);
				facts.lfs = lfs_configured(&repo);
				facts
			},
		};
		facts.generation = generation;
		Ok(facts)
	}

	/// The ignore files weaker than one at `place` for the paths below it,
	/// strongest first: the `.gitignore` files of the folders above it,
	/// `info/exclude` and the global excludes file (those that exist).
	fn weaker_ignores(&self, repo: &gix::Repository, place: &Place, file: &Path) -> Vec<Loaded> {
		let root = self.root();
		let mut out = Vec::new();
		let mut load = |path: PathBuf, base: String, global: bool| {
			if same_path(&path, file) {
				return;
			}
			if let Ok(text) = fs::read(&path) {
				out.push(Loaded { list: Ignores::parse(&text, base), path, global });
			}
		};
		let folders = place.base_rel.trim_end_matches('/');
		if !folders.is_empty() {
			let mut ends: Vec<usize> = folders.match_indices('/').map(|(slash, _)| slash).collect();
			ends.reverse();
			for end in ends {
				let base = &folders[..end];
				load(root.join(base).join(".gitignore"), format!("{base}/"), false);
			}
			load(root.join(".gitignore"), String::new(), false);
		}
		load(self.info().common_dir.join("info/exclude"), String::new(), false);
		if let Some(global) = global_excludes(repo) {
			load(global, String::new(), true);
		}
		out
	}
}

/// [`GitRepo::census`] for a rules file outside any repository, or one git
/// does not read (`.dockerignore`, `.npmignore`, …): its own patterns,
/// gitignore-style, relative to its folder. `Facts::standalone` is set.
pub fn census_standalone(
	file: &Path,
	text: &str,
	flavor: Flavor,
	generation: u64,
	cancel: &AtomicBool,
	budget: Duration,
) -> Facts {
	let _span =
		tracing::debug_span!("rules_census_standalone", file = %file.display(), generation).entered();
	let clock = Clock::start(budget, cancel);
	let place = Place::standalone(file);
	let mut facts = match flavor {
		Flavor::Ignore => {
			let this = Ignores::parse(text.as_bytes(), String::new());
			let mut walk = IgnoreWalk::new(&this, &[], None, file, Case::Sensitive, &clock);
			walk.run(&place.base, "");
			let mut facts = walk.finish(text);
			facts.sources = vec![Source {
				label:  file
					.file_name()
					.map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
				path:   file.to_string_lossy().into_owned(),
				rules:  this.patterns.len(),
				this:   true,
				global: false,
			}];
			facts
		},
		Flavor::Attributes => {
			let this = Attributes::parse(text.as_bytes(), String::new());
			// Outside a repository no configuration sets up LFS: `lfs` stays
			// false.
			attributes_census(&this, text, &place.base, Case::Sensitive, &clock, None, &mut |_| None)
		},
	};
	facts.generation = generation;
	facts.standalone = true;
	facts
}

/// An ignore file read from disk.
struct Loaded {
	/// Its patterns.
	list:   Ignores,
	/// Where it is.
	path:   PathBuf,
	/// It is the global excludes file.
	global: bool,
}

/// What one rule matched so far.
#[derive(Default)]
struct Tally {
	/// Files.
	files:   u64,
	/// Folders.
	folders: u64,
	/// Bytes of both.
	bytes:   u64,
	/// A count was cut short.
	partial: bool,
	/// Tracked files it matches (repo-relative).
	tracked: Vec<String>,
	/// The largest matches (unsorted past [`TOP`] until [`Tally::trim`]).
	top:     Vec<(String, u64, bool)>,
}

impl Tally {
	/// Counts a file or a measured folder (`files` inside it).
	fn add(&mut self, path: String, files: u64, bytes: u64, folder: bool) {
		if folder {
			self.folders += 1;
		}
		self.files += files;
		self.bytes += bytes;
		self.top.push((path, bytes, folder));
		if self.top.len() >= TOP * 8 {
			self.trim();
		}
	}

	/// Keeps the [`TOP`] largest matches, biggest first.
	fn trim(&mut self) {
		self
			.top
			.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
		self.top.truncate(TOP);
	}

	/// The figures for the view.
	fn into_facts(mut self, partial: bool) -> RuleFacts {
		self.trim();
		RuleFacts {
			files:   self.files,
			folders: self.folders,
			bytes:   self.bytes,
			partial: self.partial || partial,
			tracked: self.tracked,
			top:     self.top,
		}
	}
}

/// `tallies` (by line) in the order of the rules model's rules of `text`.
fn per_rule(
	text: &str,
	flavor: Flavor,
	mut tallies: HashMap<usize, Tally>,
	partial: bool,
) -> Vec<RuleFacts> {
	rules::parse(text, flavor)
		.rules
		.iter()
		.map(|rule| {
			tallies
				.remove(&rule.line)
				.unwrap_or_default()
				.into_facts(partial)
		})
		.collect()
}

/// Paths in the index: to tell tracked files from untracked ones and to keep
/// suggestions from ignoring tracked names.
struct Tracked {
	/// Every entry's path (repo-relative).
	files:     HashSet<String>,
	/// Every folder holding an entry, without the trailing `/`.
	dirs:      HashSet<String>,
	/// Every entry's [`file_key`].
	keys:      HashSet<String>,
	/// Every folder name holding an entry.
	dir_names: HashSet<String>,
}

impl Tracked {
	/// The paths of `index`.
	fn new(index: &gix::index::File) -> Self {
		let mut tracked = Self {
			files:     HashSet::default(),
			dirs:      HashSet::default(),
			keys:      HashSet::default(),
			dir_names: HashSet::default(),
		};
		for entry in index.entries() {
			let Ok(path) = std::str::from_utf8(entry.path(index)) else {
				continue;
			};
			if !tracked.files.insert(path.to_owned()) {
				continue;
			}
			let name = path.rsplit('/').next().unwrap_or(path);
			tracked.keys.insert(file_key(name));
			for (slash, _) in path.rmatch_indices('/') {
				let dir = &path[..slash];
				if !tracked.dirs.insert(dir.to_owned()) {
					break;
				}
				tracked
					.dir_names
					.insert(dir.rsplit('/').next().unwrap_or(dir).to_owned());
			}
		}
		tracked
	}

	/// The `counts` of untracked, not ignored paths by pattern, biggest
	/// first, without patterns that would ignore tracked paths too.
	fn suggest(&self, counts: HashMap<String, u64>) -> Vec<Suggestion> {
		let mut out: Vec<Suggestion> = counts
			.into_iter()
			.filter(|(pattern, _)| match pattern.strip_suffix('/') {
				Some(dir) => !self.dir_names.contains(dir),
				None => !self.keys.contains(pattern),
			})
			.map(|(pattern, count)| Suggestion { pattern, count })
			.collect();
		out.sort_by(|a, b| {
			b.count
				.cmp(&a.count)
				.then_with(|| a.pattern.cmp(&b.pattern))
		});
		out.truncate(SUGGESTIONS);
		out
	}
}

/// The pattern grouping a file name: `*.ext`, or the name itself for
/// dotfiles and names without an extension.
fn file_key(name: &str) -> String {
	match name.rfind('.') {
		Some(dot) if dot > 0 && dot + 1 < name.len() => format!("*{}", &name[dot..]),
		_ => name.to_owned(),
	}
}

/// Which ignore file decides a path, from the walk's point of view.
enum Decision {
	/// A pattern of the file measured.
	This(usize),
	/// Another file: whether it ignores the path.
	Other(bool),
	/// No pattern matches.
	None,
}

/// A folder ignored by a rule, measured after the walk.
struct Pending {
	/// The rule.
	rule:    usize,
	/// The folder, relative to the measured file's folder.
	local:   String,
	/// The folder (absolute).
	abs:     PathBuf,
	/// The folder (repo-relative, with a trailing `/`) when it holds tracked
	/// files, which are not ignored.
	tracked: Option<String>,
	/// Files below it.
	files:   u64,
	/// Their bytes.
	bytes:   u64,
	/// The measurement ran out of time.
	cut:     bool,
}

impl Pending {
	/// Counts the files below the folder and their bytes, leaving out tracked
	/// ones, until `clock` is up.
	fn measure(&mut self, tracked: Option<&Tracked>, clock: &Clock<'_>) {
		let mut stack = vec![(self.abs.clone(), self.tracked.clone())];
		while let Some((dir, rel)) = stack.pop() {
			if clock.up() {
				self.cut = true;
				return;
			}
			let Ok(entries) = fs::read_dir(&dir) else {
				continue;
			};
			for entry in entries.flatten() {
				if clock.cancelled() {
					self.cut = true;
					return;
				}
				let Ok(file_type) = entry.file_type() else {
					continue;
				};
				let rel = rel
					.as_ref()
					.map(|rel| format!("{rel}{}", entry.file_name().to_string_lossy()));
				if file_type.is_dir() {
					stack.push((entry.path(), rel.map(|rel| rel + "/")));
					continue;
				}
				if rel
					.as_ref()
					.is_some_and(|rel| tracked.is_some_and(|tracked| tracked.files.contains(rel)))
				{
					continue;
				}
				self.files += 1;
				self.bytes += entry.metadata().map_or(0, |meta| meta.len());
			}
		}
	}
}

/// The walk of an ignore file's folder.
struct IgnoreWalk<'a> {
	/// Path matching.
	case:      Case,
	/// The patterns measured.
	this:      &'a Ignores,
	/// The ignore files weaker than `this`, strongest first.
	weaker:    &'a [&'a Ignores],
	/// The index's paths; `None` outside git (no nested `.gitignore` files,
	/// nothing tracked or untracked).
	tracked:   Option<&'a Tracked>,
	/// The file measured.
	this_file: &'a Path,
	/// When to stop.
	clock:     &'a Clock<'a>,
	/// Per pattern of `this`.
	tally:     Vec<Tally>,
	/// Ignored folders to measure.
	pending:   Vec<Pending>,
	/// The `.gitignore` files below the measured one, with their rule counts.
	nested:    Vec<(PathBuf, usize)>,
	/// Untracked, not ignored files by [`file_key`] or top untracked folder.
	untracked: HashMap<String, u64>,
	/// The walk ran out of time.
	cut:       bool,
}

impl<'a> IgnoreWalk<'a> {
	/// A walk measuring `this`.
	fn new(
		this: &'a Ignores,
		weaker: &'a [&'a Ignores],
		tracked: Option<&'a Tracked>,
		this_file: &'a Path,
		case: Case,
		clock: &'a Clock<'a>,
	) -> Self {
		Self {
			case,
			this,
			weaker,
			tracked,
			this_file,
			clock,
			tally: this.patterns.iter().map(|_| Tally::default()).collect(),
			pending: Vec::new(),
			nested: Vec::new(),
			untracked: HashMap::default(),
			cut: false,
		}
	}

	/// Walks the folder `abs` (`rel` from the walk's root).
	fn run(&mut self, abs: &Path, rel: &str) {
		let mut deeper = Vec::new();
		self.visit(abs, rel, &mut deeper, None);
	}

	/// Who decides `rel`: the deepest file with a matching pattern.
	fn decide(&self, deeper: &[Ignores], rel: &str, is_dir: bool) -> Decision {
		for list in deeper.iter().rev() {
			if let Some(idx) = list.last(rel, is_dir, self.case) {
				return Decision::Other(!list.negated(idx));
			}
		}
		if let Some(idx) = self.this.last(rel, is_dir, self.case) {
			return Decision::This(idx);
		}
		for list in self.weaker {
			if let Some(idx) = list.last(rel, is_dir, self.case) {
				return Decision::Other(!list.negated(idx));
			}
		}
		Decision::None
	}

	/// Walks one folder that is not ignored.
	fn visit(
		&mut self,
		abs: &Path,
		dir_rel: &str,
		deeper: &mut Vec<Ignores>,
		untracked_top: Option<&str>,
	) {
		if self.clock.up() {
			self.cut = true;
			return;
		}
		let mut pushed = false;
		if self.tracked.is_some() {
			let gitignore = abs.join(".gitignore");
			if gitignore != self.this_file
				&& let Ok(text) = fs::read(&gitignore)
			{
				let list = Ignores::parse(&text, dir_rel.to_owned());
				self.nested.push((gitignore, list.patterns.len()));
				deeper.push(list);
				pushed = true;
			}
		}
		if let Ok(entries) = fs::read_dir(abs) {
			for entry in entries.flatten() {
				if self.clock.cancelled() {
					self.cut = true;
					break;
				}
				let Ok(name) = entry.file_name().into_string() else {
					continue;
				};
				let Ok(file_type) = entry.file_type() else {
					continue;
				};
				if name == ".git" {
					continue;
				}
				let is_dir = file_type.is_dir();
				let rel = format!("{dir_rel}{name}");
				let local = rel[self.this.base.len()..].to_owned();
				let tracked = self.tracked;
				let is_tracked = |rel: &str| tracked.is_some_and(|tracked| tracked.files.contains(rel));
				let decision = self.decide(deeper, &rel, is_dir);
				// A path a `!` rule keeps on purpose is no suggestion.
				let kept = matches!(decision, Decision::This(_) | Decision::Other(false));
				match decision {
					Decision::This(idx) if !self.this.negated(idx) => {
						if is_dir {
							let holds_tracked = tracked.is_some_and(|tracked| tracked.dirs.contains(&rel));
							self.pending.push(Pending {
								rule: idx,
								local,
								abs: entry.path(),
								tracked: holds_tracked.then(|| format!("{rel}/")),
								files: 0,
								bytes: 0,
								cut: false,
							});
						} else if !is_tracked(&rel) {
							let size = entry.metadata().map_or(0, |meta| meta.len());
							self.tally[idx].add(local, 1, size, false);
						}
						continue;
					},
					Decision::Other(true) => continue,
					Decision::This(idx) => {
						// A re-include: what it keeps.
						if is_dir {
							self.tally[idx].folders += 1;
						} else {
							let size = entry.metadata().map_or(0, |meta| meta.len());
							self.tally[idx].add(local, 1, size, false);
						}
					},
					Decision::Other(false) | Decision::None => {},
				}
				if is_dir {
					if let Some(tracked) = tracked {
						// A submodule or a nested repository: not ours.
						if tracked.files.contains(&rel) || entry.path().join(".git").exists() {
							continue;
						}
					}
					let top = untracked_top.or_else(|| {
						tracked
							.is_some_and(|tracked| !tracked.dirs.contains(&rel))
							.then_some(name.as_str())
					});
					self.visit(&entry.path(), &format!("{rel}/"), deeper, top);
					if self.cut {
						break;
					}
				} else if tracked.is_some() && !kept && !is_tracked(&rel) {
					let key = untracked_top.map_or_else(|| file_key(&name), |dir| format!("{dir}/"));
					*self.untracked.entry(key).or_default() += 1;
				}
			}
		}
		if pushed {
			deeper.pop();
		}
	}

	/// Measures the ignored folders (in parallel) and gives the figures.
	fn finish(mut self, text: &str) -> Facts {
		let tracked = self.tracked;
		let clock = self.clock;
		fan_out(Qos::Utility, self.pending.iter_mut(), |pending| pending.measure(tracked, clock));
		for pending in self.pending {
			let tally = &mut self.tally[pending.rule];
			tally.partial |= pending.cut;
			tally.add(pending.local, pending.files, pending.bytes, true);
		}
		let tallies = self
			.this
			.patterns
			.iter()
			.map(|(_, line)| *line)
			.zip(self.tally)
			.collect();
		Facts { rules: per_rule(text, Flavor::Ignore, tallies, self.cut), ..Facts::default() }
	}
}

/// The tracked files each pattern of `this` ignores, by matching the index
/// against `this` alone (ignoring a tracked file does nothing until it is
/// untracked).
fn tracked_matches(
	this: &Ignores,
	index: &gix::index::File,
	case: Case,
	clock: &Clock<'_>,
) -> HashMap<usize, Vec<String>> {
	let mut out: HashMap<usize, Vec<String>> = HashMap::default();
	let mut memo: HashMap<String, Option<usize>> = HashMap::default();
	let mut last: Option<&BStr> = None;
	for entry in index.entries() {
		if clock.cancelled() {
			break;
		}
		let path = entry.path(index);
		if last == Some(path) {
			continue;
		}
		last = Some(path);
		let Ok(path) = std::str::from_utf8(path) else {
			continue;
		};
		if !path.starts_with(this.base.as_str()) {
			continue;
		}
		let is_dir = entry.mode == Mode::COMMIT;
		let decider = path
			.rfind('/')
			.and_then(|slash| ignored_folder(this, &path[..slash], case, &mut memo))
			.or_else(|| {
				this
					.last(path, is_dir, case)
					.filter(|&idx| !this.negated(idx))
			});
		if let Some(idx) = decider {
			out.entry(idx).or_default().push(path.to_owned());
		}
	}
	out
}

/// The pattern of `this` ignoring the folder `dir` (repo-relative, no
/// trailing `/`) or one above it, below `this`'s folder.
fn ignored_folder(
	this: &Ignores,
	dir: &str,
	case: Case,
	memo: &mut HashMap<String, Option<usize>>,
) -> Option<usize> {
	if dir.len() < this.base.len() {
		return None;
	}
	if let Some(&found) = memo.get(dir) {
		return found;
	}
	let found = dir
		.rfind('/')
		.and_then(|slash| ignored_folder(this, &dir[..slash], case, memo))
		.or_else(|| this.last(dir, true, case).filter(|&idx| !this.negated(idx)));
	memo.insert(dir.to_owned(), found);
	found
}

/// The ignore files in effect below `file`'s folder, strongest first: the
/// `.gitignore` files below it (deepest first), `file` itself, then the
/// `weaker` ones.
fn sources(
	root: &Path,
	file: &Path,
	this: &Ignores,
	weaker: &[Loaded],
	nested: Vec<(PathBuf, usize)>,
) -> Vec<Source> {
	let source = |path: &Path, rules: usize, this: bool, global: bool| Source {
		label: label(root, path),
		path: path.to_string_lossy().into_owned(),
		rules,
		this,
		global,
	};
	let mut deeper: Vec<Source> = nested
		.iter()
		.map(|(path, rules)| source(path, *rules, false, false))
		.collect();
	deeper.sort_by(|a, b| {
		let depth = |source: &Source| source.label.matches('/').count();
		depth(b).cmp(&depth(a)).then_with(|| a.label.cmp(&b.label))
	});
	deeper.push(source(file, this.patterns.len(), true, false));
	deeper.extend(
		weaker
			.iter()
			.map(|loaded| source(&loaded.path, loaded.list.patterns.len(), false, loaded.global)),
	);
	deeper
}

/// Whether Git LFS is set up for `repo`: its configuration (any level, as
/// `git lfs install` writes it) names the LFS filter
/// (`filter.lfs.process` or `filter.lfs.clean`).
fn lfs_configured(repo: &gix::Repository) -> bool {
	let config = repo.config_snapshot();
	["filter.lfs.process", "filter.lfs.clean"]
		.into_iter()
		.any(|key| config.string(key).is_some_and(|value| !value.is_empty()))
}

/// The census of an attributes file: per rule, the files it gives
/// attributes; large files outside Git LFS. `excludes` skips ignored paths
/// (in a repository); `elsewhere` answers what other attributes files say
/// about a path's `filter` ([`GitRepo::census`]).
fn attributes_census(
	this: &Attributes,
	text: &str,
	base: &Path,
	case: Case,
	clock: &Clock<'_>,
	mut excludes: Option<&mut Excludes>,
	elsewhere: &mut dyn FnMut(&str) -> Option<(bool, bool)>,
) -> Facts {
	let mut tally: Vec<Tally> = this.rules.iter().map(|_| Tally::default()).collect();
	let mut large: HashMap<String, (u64, u64)> = HashMap::default();
	let macros: matcher::Macros<'_> = this
		.macros
		.iter()
		.map(|(name, attrs)| (name.as_str(), attrs.as_slice()))
		.collect();
	// Whether each rule sets `filter` to `lfs`, `None` when it leaves it alone.
	// Once the clock is up the walk stops before it reads any.
	let lfs_rules: Vec<Option<bool>> = this
		.rules
		.iter()
		.map(|rule| {
			if clock.up() {
				return None;
			}
			matcher::assignments(&rule.attrs, &macros)
				.find(|&(attr, _)| attr == "filter")
				.map(|(_, state)| matches!(state, State::Value(value) if value == "lfs"))
		})
		.collect();
	let mut stack = vec![(base.to_owned(), this.base.clone())];
	let mut cut = false;
	'walk: while let Some((dir, dir_rel)) = stack.pop() {
		if clock.up() {
			cut = true;
			break;
		}
		let Ok(entries) = fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			let Ok(name) = entry.file_name().into_string() else {
				continue;
			};
			let Ok(file_type) = entry.file_type() else {
				continue;
			};
			if name == ".git" {
				continue;
			}
			let is_dir = file_type.is_dir();
			let rel = format!("{dir_rel}{name}");
			if let Some(excludes) = excludes.as_deref_mut()
				&& excludes.is_ignored(rel.as_bytes(), is_dir)
			{
				continue;
			}
			if is_dir {
				if excludes.is_some() && entry.path().join(".git").exists() {
					continue;
				}
				stack.push((entry.path(), rel + "/"));
				continue;
			}
			let size = entry.metadata().map_or(0, |meta| meta.len());
			let local = &rel[this.base.len()..];
			let mut lfs_here = None;
			for idx in 0..this.rules.len() {
				if this.matches(idx, &rel, case) {
					tally[idx].add(local.to_owned(), 1, size, false);
					lfs_here = lfs_rules[idx].or(lfs_here);
				}
			}
			if size >= LARGE {
				let covered = match elsewhere(&rel) {
					Some((true, lfs)) => lfs,
					other => lfs_here
						.or_else(|| other.map(|(_, lfs)| lfs))
						.unwrap_or(false),
				};
				if !covered {
					let group = large.entry(file_key(&name)).or_default();
					group.0 += 1;
					group.1 += size;
				}
			}
			if clock.cancelled() {
				cut = true;
				break 'walk;
			}
		}
	}
	let mut large: Vec<Large> = large
		.into_iter()
		.map(|(pattern, (files, bytes))| Large { pattern, files, bytes })
		.collect();
	large.sort_by_key(|large| (Reverse(large.bytes), large.pattern.clone()));
	large.truncate(TOP);
	let tallies = this.rules.iter().map(|rule| rule.line).zip(tally).collect();
	Facts { rules: per_rule(text, Flavor::Attributes, tallies, cut), large, ..Facts::default() }
}

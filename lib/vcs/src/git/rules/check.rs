//! "Check a path": the rule that ignores it, or the attributes it gets.

use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

use gix::{bstr::BStr, index::entry::Mode};
use stencil_data::rules::{Assigned, Decider, Flavor, State, Verdict};
use stencil_hash::HashMap;

use super::{
	Clock, Place, case, label,
	matcher::{self, Attributes, Ignores},
	same_path,
};
use crate::{
	error::{Error, Result},
	git::{GitRepo, open::load_index_unverified},
};

/// Longest search for the lines the matching ones override; those not found by
/// then are left out.
const OVERRIDES_BUDGET: Duration = Duration::from_millis(500);
/// What a Git LFS pointer file starts with.
const LFS_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1";

impl GitRepo {
	/// Checks `rel` (relative to the folder of the rules file `file`, an
	/// absolute path) as `git check-ignore -v --no-index` (ignore flavor) or
	/// `git check-attr -a` (attributes flavor) would, from the rules files on
	/// disk. An ignore file git does not read (`.dockerignore`) answers with
	/// its own patterns alone.
	///
	/// # Errors
	/// The repository, its index or its rules could not be read.
	pub fn check_path(&self, file: &Path, flavor: Flavor, rel: &str) -> Result<Verdict> {
		const OP: &str = "git check path";
		let _span = tracing::debug_span!("check_path", file = %file.display(), rel).entered();
		let place = Place::of(self, file);
		let typed = rel;
		let rel = rel.trim().trim_start_matches("./");
		let dir_hint = rel.ends_with('/');
		let rel = rel.trim_matches('/');
		let mut verdict = Verdict { path: typed.to_owned(), ..Verdict::default() };
		if rel.is_empty() {
			return Ok(verdict);
		}
		let meta = std::fs::symlink_metadata(place.base.join(rel)).ok();
		verdict.exists = meta.is_some();
		let is_dir = meta.map_or(dir_hint, |meta| meta.is_dir());
		let repo_rel = format!("{}{rel}", place.base_rel);
		let repo = self.gix()?;
		match flavor {
			Flavor::Ignore if !place.git => {
				let text = std::fs::read(file).map_err(Error::Io)?;
				let own = Ignores::parse(&text, String::new());
				verdict.ignore = own.decide(rel, is_dir, case(&repo)).map(|idx| {
					let (pattern, line) = &own.patterns[idx];
					Decider {
						source:  None,
						path:    Some(file.to_string_lossy().into_owned()),
						line:    *line,
						pattern: pattern.to_string(),
						negated: pattern.is_negative(),
					}
				});
			},
			Flavor::Ignore => {
				verdict.ignore =
					self
						.excludes()?
						.explain(repo_rel.as_bytes(), is_dir)
						.map(|mut decider| {
							if decider
								.path
								.as_deref()
								.is_some_and(|path| same_path(Path::new(path), file))
							{
								decider.source = None;
							}
							decider
						});
			},
			Flavor::Attributes => verdict.attrs = self.assigned(&repo, file, &repo_rel, is_dir)?,
		}
		if !is_dir {
			let index = load_index_unverified(&repo, OP)?;
			verdict.pointer = index
				.entry_by_path(BStr::new(&repo_rel))
				.is_some_and(|entry| is_lfs_pointer(&repo, entry.id));
		}
		Ok(verdict)
	}

	/// The attributes repo-relative `rel` gets, macros expanded, as
	/// `git check-attr -a` lists them (unspecified ones left out), sorted by
	/// name.
	fn assigned(
		&self,
		repo: &gix::Repository,
		file: &Path,
		rel: &str,
		is_dir: bool,
	) -> Result<Vec<Assigned>> {
		const OP: &str = "git check-attr";
		let index = load_index_unverified(repo, OP)?;
		let mut stack = repo
			.attributes_only(
				&index,
				gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
			)
			.map_err(|err| Error::backend(OP, err))?
			.detach();
		let mut outcome = stack.attribute_matches();
		let mode = if is_dir { Mode::DIR } else { Mode::FILE };
		let platform = stack
			.at_entry(BStr::new(rel), Some(mode), &repo.objects)
			.map_err(|err| Error::backend(OP, err))?;
		platform.matching_attributes(&mut outcome);
		let root = self.root();
		let case = case(repo);
		// Each source's assignments: attribute to line.
		let mut assigned: HashMap<&Path, HashMap<String, usize>> = HashMap::default();
		for found in outcome.iter() {
			if let Some(source) = found.location.source
				&& matcher::state(found.assignment.state) != State::Unspecified
			{
				assigned
					.entry(source)
					.or_default()
					.insert(found.assignment.name.as_str().to_owned(), found.location.sequence_number);
			}
		}
		let macros = MacroSources::read(self);
		let cancel = AtomicBool::new(false);
		let clock = Clock::start(OVERRIDES_BUDGET, &cancel);
		let mut overrides: HashMap<String, usize> = HashMap::default();
		for (source, lines) in assigned {
			overrides.extend(
				macros
					.overridden(self, source, lines, rel, case, &clock)
					.unwrap_or_default(),
			);
		}
		let mut out: Vec<Assigned> = outcome
			.iter()
			.filter_map(|found| {
				let state = matcher::state(found.assignment.state);
				if state == State::Unspecified {
					return None;
				}
				let name = found.assignment.name.as_str().to_owned();
				let line = found.location.sequence_number;
				let source = found.location.source;
				Some(Assigned {
					source: source
						.filter(|&source| !same_path(source, file))
						.map(|source| label(root, source)),
					overrides: overrides.remove(&name),
					name,
					state,
					line,
					no_effect: false,
				})
			})
			.collect();
		let text_unset = out
			.iter()
			.any(|assigned| assigned.name == "text" && assigned.state == State::Unset);
		for assigned in &mut out {
			assigned.no_effect = text_unset && assigned.name == "eol";
		}
		out.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(out)
	}
}

/// The macro definitions git reads: the root `.gitattributes` and
/// `info/attributes` (git only honours macros there).
struct MacroSources {
	/// Their parsed contents.
	files: Vec<Attributes>,
}

impl MacroSources {
	/// Reads the files of `repo` that define macros.
	fn read(repo: &GitRepo) -> Self {
		let files =
			[repo.root().join(".gitattributes"), repo.info().common_dir.join("info/attributes")]
				.iter()
				.filter_map(|path| std::fs::read(path).ok())
				.map(|text| Attributes::parse(&text, String::new()))
				.collect();
		Self { files }
	}

	/// For each attribute `source` assigns to repo-relative `rel` (`lines`: its
	/// line), the last line before that also assigns it: the one overridden.
	fn overridden(
		&self,
		repo: &GitRepo,
		source: &Path,
		mut lines: HashMap<String, usize>,
		rel: &str,
		case: gix::glob::pattern::Case,
		clock: &Clock<'_>,
	) -> Option<HashMap<String, usize>> {
		let text = std::fs::read(source).ok()?;
		let info = repo.info();
		let in_info = source
			.parent()
			.and_then(Path::parent)
			.is_some_and(|dir| same_path(dir, &info.common_dir));
		let base = if in_info {
			String::new()
		} else {
			let folder = super::rel_to(repo.root(), source.parent()?)?;
			if folder.is_empty() {
				folder
			} else {
				folder + "/"
			}
		};
		let own = Attributes::parse(&text, base);
		let macros: matcher::Macros<'_> = self
			.files
			.iter()
			.chain([&own])
			.flat_map(|file| &file.macros)
			.map(|(name, attrs)| (name.as_str(), attrs.as_slice()))
			.collect();
		let mut out = HashMap::default();
		for (idx, rule) in own.rules.iter().enumerate().rev() {
			if lines.is_empty() || clock.up() {
				break;
			}
			if !own.matches(idx, rel, case) {
				continue;
			}
			for (attr, _) in matcher::assignments(&rule.attrs, &macros) {
				if lines.get(attr).is_some_and(|&line| rule.line < line)
					&& let Some((name, _)) = lines.remove_entry(attr)
				{
					out.insert(name, rule.line);
				}
			}
		}
		Some(out)
	}
}

/// Whether blob `id` is a Git LFS pointer (a small text that starts with
/// its spec line).
pub(super) fn is_lfs_pointer(repo: &gix::Repository, id: gix::ObjectId) -> bool {
	repo
		.find_header(id)
		.is_ok_and(|header| header.size() < 1024)
		&& repo
			.find_object(id)
			.is_ok_and(|object| object.data.starts_with(LFS_POINTER))
}

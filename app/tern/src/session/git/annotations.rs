//! Ephemeral notes and badges contributed by window plugins to one git pane.

use std::{collections::BTreeMap, sync::Arc};

use stencil_git::model::{ReviewSource, Scope};

use crate::reviews::Side;

/// Which working-tree list or diff a source refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeSide {
	/// The index against the worktree.
	Unstaged,
	/// HEAD against the index.
	Staged,
}

/// A named review or changes source. An omitted worktree side or branch
/// base in a plugin's guard matches any side or base, respectively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source<T = String> {
	/// Either or one of the worktree's sides.
	Worktree(Option<WorktreeSide>),
	/// A commit against its first parent.
	Commit(T),
	/// An inclusive commit range.
	Range {
		/// The oldest selected commit.
		oldest: T,
		/// The newest selected commit.
		newest: T,
	},
	/// A branch or other ref against its merge base.
	Branch {
		/// The selected tip ref.
		tip:  T,
		/// The selected base ref, if explicit.
		base: Option<T>,
	},
}

impl<T> Source<T> {
	/// Convert the source's identifiers without changing its shape.
	pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Source<U> {
		match self {
			Self::Worktree(side) => Source::Worktree(side),
			Self::Commit(commit) => Source::Commit(f(commit)),
			Self::Range { oldest, newest } => Source::Range { oldest: f(oldest), newest: f(newest) },
			Self::Branch { tip, base } => Source::Branch { tip: f(tip), base: base.map(f) },
		}
	}
}

impl Source<String> {
	/// Borrow identifiers for comparison without allocating.
	pub fn borrowed(&self) -> Source<&str> {
		match self {
			Self::Worktree(side) => Source::Worktree(*side),
			Self::Commit(commit) => Source::Commit(commit),
			Self::Range { oldest, newest } => Source::Range { oldest, newest },
			Self::Branch { tip, base } => Source::Branch { tip, base: base.as_deref() },
		}
	}

	/// Does the visible or selected source satisfy this plugin's guard?
	pub fn matches(&self, source: Option<Source<&str>>) -> bool {
		match (self.borrowed(), source) {
			(Source::Worktree(side), Some(Source::Worktree(actual))) => {
				side.is_none() || side == actual
			},
			(Source::Branch { tip, base }, Some(Source::Branch { tip: actual, base: against })) => {
				tip == actual && (base.is_none() || base == against)
			},
			(wanted, actual) => Some(wanted) == actual,
		}
	}
}

impl<'a> Source<&'a str> {
	/// A direct diff scope; a compare needs its originating branch review.
	pub fn from_scope(scope: &'a Scope) -> Option<Self> {
		Some(match scope {
			Scope::Staged => Self::Worktree(Some(WorktreeSide::Staged)),
			Scope::Unstaged => Self::Worktree(Some(WorktreeSide::Unstaged)),
			Scope::Commit(commit) => Self::Commit(commit),
			Scope::Range { oldest, newest } => Self::Range { oldest, newest },
			Scope::Compare { .. } => return None,
		})
	}

	/// A review's selected source, regardless of which diff has loaded.
	pub fn from_review(source: &'a ReviewSource) -> Self {
		match source {
			ReviewSource::Commit(commit) => Self::Commit(commit),
			ReviewSource::Range { oldest, newest } => Self::Range { oldest, newest },
			ReviewSource::Branch { tip, base } => Self::Branch { tip, base: base.as_deref() },
		}
	}
}

/// The meaning carried by a plugin note's glyph or a file badge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tone {
	/// An ordinary note.
	#[default]
	Info,
	/// A warning.
	Warning,
	/// An error.
	Error,
	/// A successful check or resolved thread.
	Success,
}

/// Plain text attached to a line or an inclusive range on one side of a diff.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Note {
	/// Id in the owner's contribution.
	pub id:    String,
	/// Side of the diff to match.
	pub side:  Side,
	/// One-based last line number on that side, where the note is attached.
	pub line:  u32,
	/// First line of the range, if specified.
	pub from:  Option<u32>,
	/// Original text of the last line, to follow it through edits.
	pub quote: Option<String>,
	/// Optional short, single-line heading.
	pub title: Option<String>,
	/// Text to wrap between diff rows.
	pub text:  String,
	/// Severity of the note.
	pub tone:  Tone,
}

/// Everything one plugin contributes to the pane, indexed by Git path.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Set {
	/// The source this contribution belongs to (`None`: any source).
	pub source: Option<Source>,
	/// Notes for each path, in the order the plugin supplied them.
	pub notes:  BTreeMap<String, Vec<Note>>,
	/// One badge per changed path.
	pub files:  BTreeMap<String, (String, Tone)>,
}

type Owners = BTreeMap<Arc<str>, Arc<Set>>;

/// The pane's current contributions. Views keep cheap immutable snapshots for
/// virtual rows.
#[derive(Clone, Debug, Default)]
pub struct Annotations(Option<Arc<Owners>>);

impl Annotations {
	/// Replaces everything `owner` supplied, reporting a change only when the
	/// data differs.
	pub fn set(&mut self, owner: &str, set: Set) -> bool {
		if set.notes.is_empty() && set.files.is_empty() {
			return self.remove(owner);
		}
		let owners = self.0.get_or_insert_default();
		if owners.get(owner).is_some_and(|old| **old == set) {
			return false;
		}
		Arc::make_mut(owners).insert(Arc::from(owner), Arc::new(set));
		true
	}

	/// Drops `owner`'s contributions, including on plugin unload.
	pub fn remove(&mut self, owner: &str) -> bool {
		let Some(owners) = self.0.as_mut().filter(|owners| owners.contains_key(owner)) else {
			return false;
		};
		if owners.len() == 1 {
			self.0 = None;
		} else {
			Arc::make_mut(owners).remove(owner);
		}
		true
	}

	/// Whether the pane has any contributions.
	pub const fn is_empty(&self) -> bool {
		self.0.is_none()
	}

	/// Whether both snapshots share the same data.
	pub fn same(&self, other: &Self) -> bool {
		match (&self.0, &other.0) {
			(Some(a), Some(b)) => Arc::ptr_eq(a, b),
			(None, None) => true,
			_ => false,
		}
	}

	/// Visible notes for `path` and `source`, in plugin id then submission
	/// order.
	pub fn notes<'a, 's>(
		&'a self,
		path: &'a str,
		source: Option<Source<&'s str>>,
	) -> impl Iterator<Item = (&'a Arc<str>, &'a Note)> + use<'a, 's> {
		self.visible(source).flat_map(move |(owner, set)| {
			set.notes
				.get(path)
				.into_iter()
				.flatten()
				.map(move |note| (owner, note))
		})
	}

	/// Visible badges for `path` and `source`, with owner ids, in plugin id
	/// order.
	pub fn badges<'a>(
		&'a self,
		path: &'a str,
		source: Option<Source<&'a str>>,
	) -> impl Iterator<Item = (&'a str, &'a str, Tone)> {
		self.visible(source).filter_map(move |(owner, set)| {
			set.files
				.get(path)
				.map(|(badge, tone)| (owner.as_ref(), badge.as_str(), *tone))
		})
	}

	fn visible<'a, 's>(
		&'a self,
		source: Option<Source<&'s str>>,
	) -> impl Iterator<Item = (&'a Arc<str>, &'a Arc<Set>)> + use<'a, 's> {
		self.0.iter().flat_map(move |owners| {
			owners.iter().filter(move |(_, set)| {
				set.source
					.as_ref()
					.is_none_or(|guard| guard.matches(source))
			})
		})
	}
}

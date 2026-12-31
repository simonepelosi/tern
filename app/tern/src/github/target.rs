//! What a GitHub block shows: one page of a github.com repository
//! ([`Target`]), as its address names it ([`Target::parse`]) and as the
//! block's history keeps it.
//!
//! Six pages: a repository's pull requests, issues and Actions runs (each a
//! list with its filter), one pull request (on one of its tabs), one issue
//! and one run (on one of its jobs). Every other github.com address (a
//! repository's home, a commit, a file) is no page of a GitHub block:
//! [`Target::parse`] answers `None` and the link opens as a web page.
//!
//! ```
//! use tern::github::{PullTab, Repo, Target};
//!
//! let target = Target::parse("https://github.com/stencil-hq/tern/pull/91/files").unwrap();
//! assert_eq!(target, Target::Pull {
//! 	repo:   Repo::new("stencil-hq", "tern"),
//! 	number: 91,
//! 	tab:    PullTab::Files,
//! });
//! assert_eq!(target.url(), "https://github.com/stencil-hq/tern/pull/91/files");
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};

/// A repository on github.com.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Repo {
	/// Its owner: a user's or an organization's login.
	pub owner: String,
	/// Its name.
	pub name:  String,
}

impl Repo {
	/// `owner/name`.
	pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
		Self { owner: owner.into(), name: name.into() }
	}

	/// `owner/name` if both segments are valid GitHub repository identifiers
	/// and `owner` is not a reserved github.com path segment.
	pub fn validated(owner: &str, name: &str) -> Option<Self> {
		(!RESERVED.contains(&owner.to_ascii_lowercase().as_str())
			&& valid_owner(owner)
			&& valid_name(name))
		.then(|| Self::new(owner, name))
	}

	/// The repository `text` names: `owner/name`, or a github.com remote URL
	/// (`https://github.com/owner/name.git`, `git@github.com:owner/name`).
	pub fn parse(text: &str) -> Option<Self> {
		let text = text.trim();
		if let Some((owner, name)) = stencil_git::forge::github_repo(text) {
			return Self::validated(&owner, &name);
		}
		let (owner, name) = text.split_once('/')?;
		let name = name.strip_suffix(".git").unwrap_or(name);
		Self::validated(owner, name)
	}

	/// Its page: `https://github.com/owner/name`.
	pub fn url(&self) -> String {
		format!("https://github.com/{}/{}", self.owner, self.name)
	}
}

impl fmt::Display for Repo {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}/{}", self.owner, self.name)
	}
}

/// Which pull requests or issues a list shows, by state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
	/// Open ones (`is:open`).
	#[default]
	Open,
	/// Closed ones, merged pull requests among them (`is:closed`).
	Closed,
	/// Merged pull requests (`is:merged`); issues have none.
	Merged,
	/// Every one.
	All,
}

impl State {
	/// Its search qualifier; none for [`State::All`].
	pub const fn qualifier(self) -> Option<&'static str> {
		match self {
			Self::Open => Some("is:open"),
			Self::Closed => Some("is:closed"),
			Self::Merged => Some("is:merged"),
			Self::All => None,
		}
	}
}

/// A pull request page's tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullTab {
	/// The description and its timeline: comments, reviews, commits, events.
	#[default]
	Conversation,
	/// Its commits.
	Commits,
	/// The checks on its head commit.
	Checks,
	/// Its diff, file by file.
	Files,
}

impl PullTab {
	/// Every tab, in the order the page shows them.
	pub const ALL: [Self; 4] = [Self::Conversation, Self::Commits, Self::Checks, Self::Files];

	/// The address segment after `pull/N` (`/files`); empty for the
	/// conversation.
	const fn segment(self) -> &'static str {
		match self {
			Self::Conversation => "",
			Self::Commits => "/commits",
			Self::Checks => "/checks",
			Self::Files => "/files",
		}
	}
}

/// Which runs an Actions list shows: GitHub's own filters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct RunFilter {
	/// One workflow's runs, by its file name (`ci.yml`) or id; empty: every
	/// workflow's.
	pub workflow: String,
	/// Runs in this status or with this conclusion (`in_progress`,
	/// `success`, `failure`, …); empty: any.
	pub status:   String,
	/// Runs on this branch; empty: any.
	pub branch:   String,
	/// Runs this event triggered (`push`, `pull_request`); empty: any.
	pub event:    String,
	/// Runs this login started; empty: anyone's.
	pub actor:    String,
}

impl RunFilter {
	/// GitHub's query for it (`branch:main is:failure`), without the
	/// workflow, which its address carries.
	pub fn query(&self) -> String {
		let mut out = Vec::new();
		for (key, value) in [
			("branch", &self.branch),
			("is", &self.status),
			("event", &self.event),
			("actor", &self.actor),
		] {
			if !value.is_empty() {
				out.push(format!("{key}:{value}"));
			}
		}
		out.join(" ")
	}

	/// The filter GitHub's Actions query `query` names; words it does not
	/// know are dropped.
	fn parse(query: &str) -> Self {
		let mut filter = Self::default();
		for word in query.split_whitespace() {
			let Some((key, value)) = word.split_once(':') else {
				continue;
			};
			let slot = match key {
				"branch" => &mut filter.branch,
				"is" => &mut filter.status,
				"event" => &mut filter.event,
				"actor" => &mut filter.actor,
				"workflow" => &mut filter.workflow,
				_ => continue,
			};
			value.clone_into(slot);
		}
		filter
	}
}

/// A GitHub block's page.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "page", rename_all = "snake_case")]
pub enum Target {
	/// A repository's pull requests.
	Pulls {
		/// The repository.
		repo:  Repo,
		/// Which ones, by state.
		#[serde(default)]
		state: State,
		/// More search terms (`label:bug author:octocat crash`).
		#[serde(default)]
		query: String,
	},
	/// A repository's issues.
	Issues {
		/// The repository.
		repo:  Repo,
		/// Which ones, by state ([`State::Merged`] is not one).
		#[serde(default)]
		state: State,
		/// More search terms.
		#[serde(default)]
		query: String,
	},
	/// A repository's Actions runs.
	Runs {
		/// The repository.
		repo:   Repo,
		/// Which ones.
		#[serde(default)]
		filter: RunFilter,
	},
	/// One pull request.
	Pull {
		/// Its repository.
		repo:   Repo,
		/// Its number.
		number: u64,
		/// The tab shown.
		#[serde(default)]
		tab:    PullTab,
	},
	/// One issue.
	Issue {
		/// Its repository.
		repo:   Repo,
		/// Its number.
		number: u64,
	},
	/// One Actions workflow run.
	Run {
		/// Its repository.
		repo: Repo,
		/// Its id.
		id:   u64,
		/// The job shown; `None`: the run's summary.
		#[serde(default)]
		job:  Option<u64>,
	},
}

/// A [`Target`]'s kind, which picks the view that draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
	/// [`Target::Pulls`].
	Pulls,
	/// [`Target::Issues`].
	Issues,
	/// [`Target::Runs`].
	Runs,
	/// [`Target::Pull`].
	Pull,
	/// [`Target::Issue`].
	Issue,
	/// [`Target::Run`].
	Run,
}

/// First path segments of github.com pages that are not a user or an
/// organization (`github.com/orgs/x/…`, `github.com/settings/…`).
const RESERVED: &[&str] = &[
	"about",
	"account",
	"apps",
	"codespaces",
	"collections",
	"dashboard",
	"enterprise",
	"enterprises",
	"explore",
	"features",
	"issues",
	"login",
	"marketplace",
	"new",
	"notifications",
	"organizations",
	"orgs",
	"pulls",
	"search",
	"settings",
	"sponsors",
	"topics",
	"trending",
	"users",
];

impl Target {
	/// The page github.com address `url` shows (`http` or `https`, with or
	/// without `www.`); `None` for any other address or github.com page.
	pub fn parse(url: &str) -> Option<Self> {
		let url = url::Url::parse(url.trim()).ok()?;
		if !matches!(url.scheme(), "https" | "http") {
			return None;
		}
		let host = url.host_str()?;
		if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com") {
			return None;
		}
		let mut path = url.path_segments()?.filter(|s| !s.is_empty());
		let owner = path.next()?;
		let name = path.next()?;
		let repo = Repo::validated(owner, name)?;
		let rest: Vec<&str> = path.collect();
		let search = |key: &str| {
			url.query_pairs()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v.into_owned())
		};
		Some(match rest.as_slice() {
			["pulls"] => {
				let (state, query) = list_query(search("q").as_deref(), "is:pr");
				Self::Pulls { repo, state, query }
			},
			["issues"] => {
				let (state, query) = list_query(search("q").as_deref(), "is:issue");
				// GitHub has no merged issues: `is:merged` stays a search term.
				let (state, query) = match state {
					State::Merged => (State::All, format!("is:merged {query}").trim().to_owned()),
					state => (state, query),
				};
				Self::Issues { repo, state, query }
			},
			["pull", number, tab @ ..] => {
				let number = number.parse().ok().filter(|&n| n > 0)?;
				// `pull/N/commits/SHA` is one commit's page, not the tab.
				let tab = match tab {
					[] => PullTab::Conversation,
					["commits"] => PullTab::Commits,
					["checks", ..] => PullTab::Checks,
					["files" | "changes", ..] => PullTab::Files,
					_ => return None,
				};
				Self::Pull { repo, number, tab }
			},
			["issues", number] => {
				let number = number.parse().ok().filter(|&n| n > 0)?;
				Self::Issue { repo, number }
			},
			["actions"] | ["actions", "workflows", _] => {
				let mut filter = RunFilter::parse(search("query").as_deref().unwrap_or_default());
				if let ["actions", "workflows", file] = rest.as_slice() {
					(*file).clone_into(&mut filter.workflow);
				}
				Self::Runs { repo, filter }
			},
			["actions", "runs", id, more @ ..] => {
				let id = id.parse().ok().filter(|&n| n > 0)?;
				let job = match more {
					["job", job, ..] => Some(job.parse().ok()?),
					[] | ["attempts", ..] => None,
					_ => return None,
				};
				Self::Run { repo, id, job }
			},
			_ => return None,
		})
	}

	/// Its repository.
	pub const fn repo(&self) -> &Repo {
		match self {
			Self::Pulls { repo, .. }
			| Self::Issues { repo, .. }
			| Self::Runs { repo, .. }
			| Self::Pull { repo, .. }
			| Self::Issue { repo, .. }
			| Self::Run { repo, .. } => repo,
		}
	}

	/// Its kind.
	pub const fn page(&self) -> Page {
		match self {
			Self::Pulls { .. } => Page::Pulls,
			Self::Issues { .. } => Page::Issues,
			Self::Runs { .. } => Page::Runs,
			Self::Pull { .. } => Page::Pull,
			Self::Issue { .. } => Page::Issue,
			Self::Run { .. } => Page::Run,
		}
	}

	/// The same page as GitHub's web page shows it: what the block's ↗
	/// opens in the browser.
	pub fn url(&self) -> String {
		let base = self.repo().url();
		match self {
			Self::Pulls { state, query, .. } => list_url(&base, "pulls", "is:pr", *state, query),
			Self::Issues { state, query, .. } => list_url(&base, "issues", "is:issue", *state, query),
			Self::Runs { filter, .. } => {
				let mut url = format!("{base}/actions");
				if !filter.workflow.is_empty() {
					url.push_str("/workflows/");
					url.push_str(&filter.workflow);
				}
				let query = filter.query();
				if !query.is_empty() {
					url.push_str("?query=");
					url.extend(url::form_urlencoded::byte_serialize(query.as_bytes()));
				}
				url
			},
			Self::Pull { number, tab, .. } => format!("{base}/pull/{number}{}", tab.segment()),
			Self::Issue { number, .. } => format!("{base}/issues/{number}"),
			Self::Run { id, job: Some(job), .. } => format!("{base}/actions/runs/{id}/job/{job}"),
			Self::Run { id, job: None, .. } => format!("{base}/actions/runs/{id}"),
		}
	}

	/// Whether `other` is the same page, whatever tab, filter or job each
	/// shows: navigating between them replaces, never stacks, history.
	pub fn same_page(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Pull { repo: a, number: n, .. }, Self::Pull { repo: b, number: m, .. })
			| (Self::Issue { repo: a, number: n }, Self::Issue { repo: b, number: m }) => a == b && n == m,
			(Self::Run { repo: a, id: n, .. }, Self::Run { repo: b, id: m, .. }) => a == b && n == m,
			(Self::Pulls { repo: a, .. }, Self::Pulls { repo: b, .. })
			| (Self::Issues { repo: a, .. }, Self::Issues { repo: b, .. })
			| (Self::Runs { repo: a, .. }, Self::Runs { repo: b, .. }) => a == b,
			_ => false,
		}
	}
}

/// The state and remaining terms of a list's GitHub search `q`, whose
/// `kind` (`is:pr`, `is:issue`) goes: no `q` is GitHub's default, open
/// ones; a `q` naming no state, every one.
fn list_query(q: Option<&str>, kind: &str) -> (State, String) {
	let Some(q) = q else {
		return (State::Open, String::new());
	};
	let mut state = State::All;
	let mut rest = Vec::new();
	for word in q.split_whitespace() {
		match word {
			"is:open" | "state:open" => state = State::Open,
			"is:closed" | "state:closed" => state = State::Closed,
			"is:merged" => state = State::Merged,
			w if w == kind => {},
			w => rest.push(w),
		}
	}
	(state, rest.join(" "))
}

/// A list's page: `base/segment` for GitHub's default (open ones, no more
/// terms), else with its search `q`.
fn list_url(base: &str, segment: &str, kind: &str, state: State, query: &str) -> String {
	if state == State::Open && query.is_empty() {
		return format!("{base}/{segment}");
	}
	let mut q = String::from(kind);
	if let Some(qualifier) = state.qualifier() {
		q.push(' ');
		q.push_str(qualifier);
	}
	if !query.is_empty() {
		q.push(' ');
		q.push_str(query);
	}
	let mut url = format!("{base}/{segment}?q=");
	url.extend(url::form_urlencoded::byte_serialize(q.as_bytes()));
	url
}

/// Whether `owner` can be a GitHub login: letters, digits and inner
/// hyphens, at most 39 characters.
fn valid_owner(owner: &str) -> bool {
	!owner.is_empty()
		&& owner.len() <= 39
		&& !owner.starts_with('-')
		&& owner
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether `name` can be a repository's name: letters, digits, `.`, `-`
/// and `_`, never `.` or `..` alone.
fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= 100
		&& name != "."
		&& name != ".."
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn tern() -> Repo {
		Repo::new("stencil-hq", "tern")
	}

	#[test]
	fn pages_parse_from_their_addresses() {
		let cases = [
			("https://github.com/stencil-hq/tern/pull/91", Target::Pull {
				repo:   tern(),
				number: 91,
				tab:    PullTab::Conversation,
			}),
			("http://www.github.com/stencil-hq/tern/pull/91/checks?check_run_id=5", Target::Pull {
				repo:   tern(),
				number: 91,
				tab:    PullTab::Checks,
			}),
			("https://github.com/stencil-hq/tern/pull/91/changes#diff-1", Target::Pull {
				repo:   tern(),
				number: 91,
				tab:    PullTab::Files,
			}),
			("https://github.com/stencil-hq/tern/issues/86#issuecomment-7", Target::Issue {
				repo:   tern(),
				number: 86,
			}),
			("https://github.com/stencil-hq/tern/actions/runs/123/job/456", Target::Run {
				repo: tern(),
				id:   123,
				job:  Some(456),
			}),
			("https://github.com/stencil-hq/tern/actions/runs/123/attempts/2", Target::Run {
				repo: tern(),
				id:   123,
				job:  None,
			}),
			("https://github.com/stencil-hq/tern/pulls", Target::Pulls {
				repo:  tern(),
				state: State::Open,
				query: String::new(),
			}),
		];
		for (url, want) in cases {
			assert_eq!(Target::parse(url), Some(want), "{url}");
		}
	}

	#[test]
	fn list_searches_split_into_state_and_terms() {
		let pulls = Target::parse(
			"https://github.com/stencil-hq/tern/pulls?q=is%3Apr+is%3Amerged+label%3Aui+author%3Aada",
		);
		assert_eq!(
			pulls,
			Some(Target::Pulls {
				repo:  tern(),
				state: State::Merged,
				query: String::from("label:ui author:ada"),
			})
		);
		// A search naming no state lists every one.
		let issues = Target::parse("https://github.com/stencil-hq/tern/issues?q=is%3Aissue+crash");
		assert_eq!(
			issues,
			Some(Target::Issues { repo: tern(), state: State::All, query: String::from("crash") })
		);
		let runs = Target::parse(
			"https://github.com/stencil-hq/tern/actions/workflows/ci.yml?query=branch%3Amain+is%3Afailure",
		);
		assert_eq!(
			runs,
			Some(Target::Runs {
				repo:   tern(),
				filter: RunFilter {
					workflow: String::from("ci.yml"),
					status: String::from("failure"),
					branch: String::from("main"),
					..RunFilter::default()
				},
			})
		);
	}

	#[test]
	fn other_addresses_are_no_page() {
		for url in [
			"https://github.com/stencil-hq/tern",
			"https://github.com/stencil-hq/tern/commit/abc123",
			"https://github.com/stencil-hq/tern/blob/main/README.md",
			"https://github.com/stencil-hq/tern/pull/0",
			"https://github.com/stencil-hq/tern/pull/91/unknown",
			"https://github.com/stencil-hq/tern/pull/91/commits/b586ea214c8a02d0dea8ac9301ccbf2385c63ddd",
			"https://github.com/orgs/stencil-hq/issues",
			"https://github.com/pulls",
			"https://gitlab.com/stencil-hq/tern/pull/91",
			"https://github.com.evil.example/stencil-hq/tern/pull/91",
			"ftp://github.com/stencil-hq/tern/pull/91",
			"not a url",
		] {
			assert_eq!(Target::parse(url), None, "{url}");
		}
	}

	#[test]
	fn every_page_round_trips_through_its_address() {
		let targets = [
			Target::Pulls { repo: tern(), state: State::Open, query: String::new() },
			Target::Pulls { repo: tern(), state: State::Closed, query: String::from("label:ui") },
			Target::Issues { repo: tern(), state: State::All, query: String::from("crash") },
			Target::Runs { repo: tern(), filter: RunFilter::default() },
			Target::Runs {
				repo:   tern(),
				filter: RunFilter {
					workflow: String::from("ci.yml"),
					actor: String::from("ada"),
					..RunFilter::default()
				},
			},
			Target::Pull { repo: tern(), number: 7, tab: PullTab::Commits },
			Target::Issue { repo: tern(), number: 8 },
			Target::Run { repo: tern(), id: 9, job: Some(10) },
		];
		for target in targets {
			assert_eq!(Target::parse(&target.url()).as_ref(), Some(&target), "{}", target.url());
		}
	}

	#[test]
	fn repos_parse_from_slugs_and_remotes() {
		assert_eq!(Repo::parse("stencil-hq/tern"), Some(tern()));
		assert_eq!(Repo::parse("git@github.com:stencil-hq/tern.git"), Some(tern()));
		assert_eq!(Repo::parse("https://github.com/stencil-hq/tern"), Some(tern()));
		assert_eq!(Repo::parse("stencil-hq"), None);
		assert_eq!(Repo::parse("-bad/tern"), None);
		assert_eq!(Repo::parse("stencil-hq/.."), None);
		assert_eq!(Repo::parse("https://github.com/../.."), None);
		assert_eq!(Repo::parse("https://github.com/a/b%2F.."), None);
		assert_eq!(Repo::parse("https://github.com/-flag/x"), None);
		assert_eq!(Repo::parse("git@github.com:-flag/x"), None);
		assert_eq!(Repo::parse("orgs/tern"), None);
		assert_eq!(Repo::validated("github.com:..", ".."), None);
		assert_eq!(Repo::validated(" a", "b"), None);
	}
}

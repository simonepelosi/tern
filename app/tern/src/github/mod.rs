//! GitHub pull requests, issues and Actions runs, as Tern's GitHub blocks
//! (`view::github`) show them.
//!
//! What a page is ([`Target`], read from its
//! github.com address), what GitHub says ([`model`]), the `gh` calls that
//! ask and act ([`query`]), and the window's cache of answers ([`GitHub`]).
//!
//! The cache keeps one [`Slot`] per [`Query`]. A view asks for what it
//! shows ([`GitHub::want`]): a query never asked, or answered longer ago
//! than the view tolerates, goes to a worker on the utility pool; the
//! answer lands on the UI thread at the next [`GitHub::poll`] (the
//! worker wakes the window), which the views then draw. Changes
//! ([`GitHub::act`]) run the same way; once one lands, what it changed is
//! asked again. Older answers stay shown while newer ones are fetched.

pub mod diff;
pub mod model;
pub mod query;
pub mod target;

use std::{path::Path, sync::Arc};

use stencil_hash::HashMap;
use stencil_thread::Wake;

pub use self::{
	query::{Act, Answer, Data, Fail, Query, Source},
	target::{Page, PullTab, Repo, RunFilter, State, Target},
};

/// What the cache knows of one query.
#[derive(Clone, Debug, Default)]
pub struct Slot {
	/// The latest answer.
	pub data:   Option<Arc<Data>>,
	/// Why the latest ask failed (the older answer, if any, stays).
	pub fail:   Option<Fail>,
	/// When (app time, ms) the latest answer or failure landed; `None`
	/// until one did, or once marked stale.
	pub at:     Option<f64>,
	/// An ask is out.
	pub busy:   bool,
	/// When (app time, ms) the view last wanted it.
	pub wanted: f64,
}

/// A change that finished: what it was and how it went.
#[derive(Clone, Debug)]
pub struct Acted {
	/// The change.
	pub act:    Act,
	/// Whether `gh` did it, else why not.
	pub result: Result<(), Fail>,
}

/// What a worker sends back.
enum Done {
	/// A query's answer.
	Fetched(Query, Box<Result<Data, Fail>>),
	/// A change's outcome.
	Acted(Act, Result<(), Fail>),
}

/// The window's cache of GitHub answers and its line to the workers.
pub struct GitHub {
	/// Where answers come from.
	source:  Arc<Source>,
	/// Each query's slot.
	slots:   HashMap<Query, Slot>,
	/// Changes still running.
	acting:  Vec<Act>,
	/// Workers send here.
	tx:      flume::Sender<Done>,
	/// Answers in.
	rx:      flume::Receiver<Done>,
	/// Wakes the window when an answer lands.
	wake:    Wake,
	/// Moves whenever an answer lands, so views know to draw again.
	pub rev: u64,
}

impl Default for GitHub {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self {
			source: Arc::new(Source::Off),
			slots: HashMap::default(),
			acting: Vec::new(),
			tx,
			rx,
			wake: Wake::default(),
			rev: 0,
		}
	}
}

impl GitHub {
	/// Answers from `source`, waking the window through `wake` as they land;
	/// everything asked before is asked again.
	pub fn start(&mut self, source: Source, wake: Wake) {
		self.source = Arc::new(source);
		self.wake = wake;
		for slot in self.slots.values_mut() {
			slot.at = None;
		}
	}

	/// Whether answers come from anywhere ([`Source::Off`] answers none).
	pub fn online(&self) -> bool {
		*self.source != Source::Off
	}

	/// Where answers come from.
	pub fn source(&self) -> &Source {
		&self.source
	}

	/// What the cache knows of `query`.
	pub fn slot(&self, query: &Query) -> Option<&Slot> {
		self.slots.get(query)
	}

	/// The latest answer to `query`, when it is a `T`.
	pub fn get<T: Answer>(&self, query: &Query) -> Option<&T> {
		T::of(self.slots.get(query)?.data.as_deref()?)
	}

	/// Asks `query` unless it was answered within `fresh` ms of app time
	/// `now` or is being asked; [`f64::INFINITY`] asks only once.
	pub fn want(&mut self, query: &Query, now: f64, fresh: f64) {
		let slot = self.slots.entry(query.clone()).or_default();
		slot.wanted = now;
		if slot.busy || slot.at.is_some_and(|at| now - at < fresh) {
			return;
		}
		slot.busy = true;
		self.spawn_fetch(query.clone());
	}

	/// Asks `query` again now, unless it is being asked.
	pub fn reload(&mut self, query: &Query) {
		let slot = self.slots.entry(query.clone()).or_default();
		if slot.busy {
			return;
		}
		slot.busy = true;
		self.spawn_fetch(query.clone());
	}

	/// Marks every query `stale` picks as stale: the next [`Self::want`]
	/// asks it again.
	pub fn invalidate(&mut self, stale: impl Fn(&Query) -> bool) {
		for (query, slot) in &mut self.slots {
			if stale(query) {
				slot.at = None;
			}
		}
	}

	/// Whether any query is being asked.
	pub fn busy(&self) -> bool {
		self.slots.values().any(|s| s.busy) || !self.acting.is_empty()
	}

	/// Runs `act`; [`Self::poll`] reports how it went. A change already
	/// running is not started twice.
	pub fn act(&mut self, act: Act) {
		if self.acting.contains(&act) {
			return;
		}
		self.acting.push(act.clone());
		let (source, tx, wake) = (Arc::clone(&self.source), self.tx.clone(), self.wake.clone());
		spawn(move || {
			let result = query::act(&source, &act);
			let _ = tx.send(Done::Acted(act, result));
			wake.wake();
		});
	}

	/// The changes still running that `pick` picks.
	pub fn acting(&self, pick: impl Fn(&Act) -> bool) -> bool {
		self.acting.iter().any(pick)
	}

	/// Takes what landed since the last call at app time `now`: answers go
	/// into their slots (each moving [`Self::rev`]); finished changes come
	/// back, and what each changed is marked stale and asked again.
	pub fn poll(&mut self, now: f64) -> Vec<Acted> {
		let mut acted = Vec::new();
		while let Ok(done) = self.rx.try_recv() {
			self.rev += 1;
			match done {
				Done::Fetched(query, result) => {
					let slot = self.slots.entry(query).or_default();
					slot.busy = false;
					slot.at = Some(now);
					match *result {
						Ok(data) => {
							slot.data = Some(Arc::new(data));
							slot.fail = None;
						},
						Err(fail) => slot.fail = Some(fail),
					}
				},
				Done::Acted(act, result) => {
					self.acting.retain(|a| a != &act);
					if result.is_ok() {
						self.refresh_after(&act);
					}
					acted.push(Acted { act, result });
				},
			}
		}
		acted
	}

	/// Marks what `act` changed stale and asks the pages showing it again:
	/// its pull request, issue or run, and its repository's lists.
	fn refresh_after(&mut self, act: &Act) {
		let repo = act.repo().clone();
		let number = act.number();
		let run = act.run();
		let mut again = Vec::new();
		for (query, slot) in &mut self.slots {
			if query.repo() != &repo {
				continue;
			}
			let mine = match query {
				Query::Pull(_, n)
				| Query::Issue(_, n)
				| Query::Timeline(_, n)
				| Query::ReviewComments(_, n)
				| Query::Diff(_, n) => number == Some(*n),
				Query::Run(_, id) | Query::Log { run: id, .. } => run == Some(*id),
				Query::Search { .. } => number.is_some(),
				Query::Runs(..) => run.is_some(),
				Query::Repo(_) | Query::Workflows(_) | Query::File { .. } => false,
			};
			if mine {
				slot.at = None;
				if !slot.busy
					&& matches!(
						query,
						Query::Pull(..) | Query::Issue(..) | Query::Timeline(..) | Query::Run(..)
					) {
					slot.busy = true;
					again.push(query.clone());
				}
			}
		}
		for query in again {
			self.spawn_fetch(query);
		}
	}

	/// Asks `query` on a worker.
	fn spawn_fetch(&self, query: Query) {
		let (source, tx, wake) = (Arc::clone(&self.source), self.tx.clone(), self.wake.clone());
		spawn(move || {
			let result = query::fetch(&source, &query);
			let _ = tx.send(Done::Fetched(query, Box::new(result)));
			wake.wake();
		});
	}
}

/// The github.com repository of the checkout holding `dir`.
///
/// Its `upstream` remote's (a fork's pull requests and issues live there),
/// else `origin`'s, else the first github.com remote's; `None` outside a
/// checkout or without a github.com remote. Reads the checkout's git
/// config, nothing more.
#[cfg(native)]
pub fn repo_at(dir: &Path) -> Option<Repo> {
	let info = stencil_vcs::git::discover_info(dir).ok()??;
	let config = std::fs::read_to_string(info.common_dir.join("config")).ok()?;
	let remotes = stencil_git::forge::remotes(&config);
	["upstream", "origin"]
		.iter()
		.filter_map(|name| remotes.iter().find(|(n, _)| n == name))
		.chain(&remotes)
		.find_map(|(_, url)| {
			stencil_git::forge::github_repo(url).map(|(owner, name)| Repo { owner, name })
		})
}

/// On wasm32 there is no local checkout to read.
#[cfg(not(native))]
pub fn repo_at(_dir: &Path) -> Option<Repo> {
	None
}

/// Runs `job` on the utility pool (on the spot where there is none).
fn spawn(job: impl FnOnce() + Send + 'static) {
	#[cfg(native)]
	stencil_thread::pool(stencil_thread::Qos::Utility).spawn(job);
	#[cfg(not(native))]
	job();
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Polls `github` until nothing is out, as the window would on wakes.
	fn settle(github: &mut GitHub, now: f64) -> Vec<Acted> {
		let mut acted = Vec::new();
		for _ in 0..500 {
			acted.extend(github.poll(now));
			if !github.busy() {
				return acted;
			}
			std::thread::sleep(std::time::Duration::from_millis(2));
		}
		panic!("answers never landed");
	}

	fn fixtures() -> (tempfile::TempDir, GitHub) {
		let dir = tempfile::tempdir().expect("temp dir");
		let repo = dir.path().join("o").join("r");
		std::fs::create_dir_all(&repo).expect("fixture dir");
		std::fs::write(repo.join("pull-1.diff"), "diff --git a/first b/first\n").expect("fixture");
		let mut github = GitHub::default();
		github.start(Source::Fixtures(dir.path().to_owned()), Wake::default());
		(dir, github)
	}

	/// The path of the first file the diff cached for `query` names.
	fn file<'a>(github: &'a GitHub, query: &Query) -> Option<&'a str> {
		let files = github.get::<Vec<diff::FileDiff>>(query)?;
		Some(files.first()?.path.as_str())
	}

	#[test]
	fn answers_stay_fresh_until_they_age_or_a_change_lands() {
		let (dir, mut github) = fixtures();
		let diff = Query::Diff(Repo::new("o", "r"), 1);
		github.want(&diff, 0.0, 1000.0);
		settle(&mut github, 0.0);
		assert_eq!(file(&github, &diff), Some("first"));
		std::fs::write(dir.path().join("o/r/pull-1.diff"), "diff --git a/second b/second\n")
			.expect("fixture");
		// Fresh: not asked again.
		github.want(&diff, 500.0, 1000.0);
		assert!(!github.busy());
		// A comment on the pull request marks its diff stale.
		github.act(Act::Comment {
			repo:   Repo::new("o", "r"),
			number: 1,
			pull:   true,
			body:   String::from("hi"),
		});
		let acted = settle(&mut github, 600.0);
		assert_eq!(acted.len(), 1);
		assert!(acted[0].result.is_ok());
		github.want(&diff, 700.0, 1000.0);
		settle(&mut github, 700.0);
		assert_eq!(file(&github, &diff), Some("second"));
	}

	#[test]
	fn the_upstream_remote_wins_over_a_fork() {
		let config = "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:ada/tern.git\n\
		              \tfetch = +refs/heads/*:refs/remotes/origin/*\n[remote \"upstream\"]\n\
		              \turl = https://github.com/stencil-hq/tern.git\n[branch \"main\"]\n\tremote = origin\n";
		let dir = tempfile::tempdir().expect("temp dir");
		std::fs::create_dir_all(dir.path().join(".git/objects")).expect("git dir");
		std::fs::create_dir_all(dir.path().join(".git/refs")).expect("git dir");
		std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
		std::fs::write(dir.path().join(".git/config"), config).expect("config");
		std::fs::create_dir_all(dir.path().join("src")).expect("src");
		assert_eq!(repo_at(&dir.path().join("src")), Some(Repo::new("stencil-hq", "tern")));
		std::fs::write(
			dir.path().join(".git/config"),
			"[remote \"mirror\"]\n\turl = https://gitlab.com/a/b\n[remote \"backup\"]\n\turl = https://github.com/ada/tern\n",
		)
		.expect("config");
		assert_eq!(repo_at(dir.path()), Some(Repo::new("ada", "tern")));
	}

	#[test]
	fn a_failure_keeps_the_last_answer() {
		let (dir, mut github) = fixtures();
		let diff = Query::Diff(Repo::new("o", "r"), 1);
		github.want(&diff, 0.0, 0.0);
		settle(&mut github, 0.0);
		std::fs::remove_file(dir.path().join("o/r/pull-1.diff")).expect("remove");
		github.reload(&diff);
		settle(&mut github, 1.0);
		let slot = github.slot(&diff).expect("slot");
		assert!(matches!(slot.fail, Some(Fail::Gh(_))));
		assert_eq!(file(&github, &diff), Some("first"));
	}
}

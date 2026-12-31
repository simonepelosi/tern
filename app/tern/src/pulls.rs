//! The pull request of the branch each visible chat works on, for the chip
//! in its composer bar (`tern_surface::Tags::pull`).
//!
//! It is what omp's own
//! terminal status line shows as its `pr` segment, found as omp finds it
//! (`gh pr view --json number,url,title,baseRefName` in the chat's
//! directory, in the user's own environment, [`stencil_login::env`]); and
//! of the branch a visible review's checkout is on, which it can review as
//! that pull request (`view::git::review`).
//!
//! The session names the chats on screen once per poll ([`Pulls::watch`]):
//! each a directory and the branch checked out there. One worker thread
//! asks `gh` about a pair new to it at once, and about each watched pair
//! again every [`POLL`] (a pull request opened since); a pair out of sight
//! is forgotten. A pair without a pull request, or whose `gh` is missing,
//! signed out or offline, has none. A send wakes the window, and
//! [`Pulls::poll`] takes it on the UI thread.
//!
//! Headless sessions, browser tabs and phones run no `gh`: they start no
//! worker ([`Pulls::start`] is not called) and show no pull requests.

#[cfg(desktop)]
use std::time::{Duration, Instant};
use std::{collections::HashMap, path::PathBuf};

#[cfg(desktop)]
use flume::{Receiver, RecvTimeoutError, Sender};
#[cfg(desktop)]
use stencil_login::env;
#[cfg(desktop)]
use stencil_os::bounded::{self, Bounded};
#[cfg(desktop)]
use stencil_os::console;
#[cfg(desktop)]
use stencil_thread::Wake;

/// A pull request.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Pull {
	/// Its number.
	pub number: u64,
	/// Its page.
	pub url:    String,
	/// Its title.
	#[serde(default)]
	pub title:  String,
	/// The branch it merges into (`main`; empty when `gh` did not say).
	#[serde(default, rename = "baseRefName")]
	pub base:   String,
}

/// A chat's directory and the branch checked out there.
pub type Key = (PathBuf, String);

/// How often a watched pair is asked about again.
#[cfg(desktop)]
pub const POLL: Duration = Duration::from_secs(120);

/// How long `gh` gets to answer.
#[cfg(desktop)]
const TIMEOUT: Duration = Duration::from_secs(15);

/// The most output `gh` may write: one pull request's three fields.
#[cfg(desktop)]
const LIMIT: usize = 64 * 1024;

/// What the view knows, and the line to the worker.
#[derive(Default)]
pub struct Pulls {
	/// The watched pairs to the worker, once it runs.
	#[cfg(desktop)]
	tx:      Option<Sender<Vec<Key>>>,
	/// Its answers.
	#[cfg(desktop)]
	rx:      Option<Receiver<(Key, Option<Pull>)>>,
	/// The latest answer per watched pair.
	known:   HashMap<Key, Pull>,
	/// The pairs on screen, as last told.
	watched: Vec<Key>,
}

impl Pulls {
	/// Starts the worker (once); `wake` wakes the window when an answer
	/// changes what is known.
	#[cfg(desktop)]
	pub fn start(&mut self, wake: Wake) {
		if self.tx.is_some() {
			return;
		}
		let (tx, asks) = flume::unbounded();
		let (answers, rx) = flume::unbounded();
		let spawned = stencil_thread::Builder::new("tern-pulls", stencil_thread::Qos::Utility)
			.spawn(move || work(&asks, &answers, &wake));
		if let Err(error) = spawned {
			tracing::error!(error = %error, "cannot start the pull request worker");
			return;
		}
		if !self.watched.is_empty() {
			let _ = tx.send(self.watched.clone());
		}
		self.tx = Some(tx);
		self.rx = Some(rx);
	}

	/// The pull request of `branch` in `dir`, when one is known.
	pub fn get(&self, dir: &std::path::Path, branch: &str) -> Option<&Pull> {
		self
			.known
			.iter()
			.find(|((d, b), _)| d == dir && b == branch)
			.map(|(_, pull)| pull)
	}

	/// Names the pairs on screen: new ones are asked about now, the rest
	/// every [`POLL`]; the answers of pairs gone from it are forgotten.
	pub fn watch(&mut self, mut keys: Vec<Key>) {
		keys.sort();
		keys.dedup();
		if keys == self.watched {
			return;
		}
		self.known.retain(|key, _| keys.contains(key));
		self.watched = keys;
		#[cfg(desktop)]
		if let Some(tx) = &self.tx {
			let _ = tx.send(self.watched.clone());
		}
	}

	/// Takes the worker's answers; true when one changed what is known.
	#[cfg(desktop)]
	pub fn poll(&mut self) -> bool {
		let Some(rx) = &self.rx else {
			return false;
		};
		let mut changed = false;
		while let Ok((key, pull)) = rx.try_recv() {
			if !self.watched.contains(&key) {
				continue;
			}
			changed |= self.known.get(&key) != pull.as_ref();
			match pull {
				Some(pull) => self.known.insert(key, pull),
				None => self.known.remove(&key),
			};
		}
		changed
	}
}

/// The worker: asks about each pair new to the watch list at once and about
/// every watched pair each [`POLL`], sending each answer; stops when the
/// view goes.
#[cfg(desktop)]
fn work(asks: &Receiver<Vec<Key>>, answers: &Sender<(Key, Option<Pull>)>, wake: &Wake) {
	let mut watched: Vec<Key> = Vec::new();
	let mut asked: HashMap<Key, Instant> = HashMap::new();
	loop {
		let next = watched
			.iter()
			.filter_map(|key| asked.get(key))
			.min()
			.map_or(POLL, |at| (*at + POLL).saturating_duration_since(Instant::now()));
		match asks.recv_timeout(next) {
			Ok(keys) => watched = keys,
			Err(RecvTimeoutError::Timeout) => {},
			Err(RecvTimeoutError::Disconnected) => return,
		}
		while let Ok(keys) = asks.try_recv() {
			watched = keys;
		}
		asked.retain(|key, _| watched.contains(key));
		let now = Instant::now();
		let due: Vec<Key> = watched
			.iter()
			.filter(|key| asked.get(*key).is_none_or(|at| now >= *at + POLL))
			.cloned()
			.collect();
		for key in due {
			asked.insert(key.clone(), Instant::now());
			let pull = ask(&key.0);
			if answers.send((key, pull)).is_err() {
				return;
			}
			wake.wake();
		}
	}
}

/// `gh pr view --json number,url,title,baseRefName` in `dir`: the pull
/// request of the branch checked out there; `None` when it has none or `gh`
/// can't say (missing, signed out, offline, not a GitHub repository).
#[cfg(desktop)]
fn ask(dir: &std::path::Path) -> Option<Pull> {
	let _span = tracing::debug_span!("pull_request", path = %dir.display()).entered();
	let args = ["pr", "view", "--json", "number,url,title,baseRefName"];
	let deadline = Instant::now() + TIMEOUT;
	let output = env::command("gh", &args)
		.ok_or(Bounded::NotFound)
		.and_then(|mut command| {
			console::windowless(&mut command)
				.current_dir(dir)
				.env("GH_PROMPT_DISABLED", "1");
			bounded::output(command, None, deadline, LIMIT)
		});
	#[cfg(windows)]
	let output = match output {
		Err(Bounded::NotFound) => match crate::pathlink::wsl_share(dir) {
			Some((distro, linux_dir)) => {
				let mut command = crate::github::query::wsl_gh_command(distro, &linux_dir, &args);
				console::windowless(&mut command);
				bounded::output(command, None, deadline, LIMIT).and_then(|out| {
					crate::github::query::wsl_gh_output(out)
						.ok_or_else(|| Bounded::Failed("the WSL login shell did not run gh".to_owned()))
				})
			},
			None => Err(Bounded::NotFound),
		},
		other => other,
	};
	match output {
		Ok(out) => parse(&out),
		Err(Bounded::NotFound) => {
			tracing::debug!("gh is not installed");
			None
		},
		Err(Bounded::Failed(why)) => {
			tracing::debug!(why = %why, "gh found no pull request");
			None
		},
	}
}

/// The pull request in `gh pr view --json`'s answer `out`.
#[cfg(desktop)]
fn parse(out: &[u8]) -> Option<Pull> {
	serde_json::from_slice::<Pull>(out)
		.ok()
		.filter(|pull| pull.number > 0 && pull.url.starts_with("https://"))
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;

	#[test]
	fn gh_answers_parse_into_a_pull_request() {
		let pull = parse(
			br#"{"number":4821,"title":"Fix flaky park tests","url":"https://github.com/o/r/pull/4821"}"#,
		);
		assert_eq!(
			pull,
			Some(Pull {
				number: 4821,
				url:    String::from("https://github.com/o/r/pull/4821"),
				title:  stencil_i18n::tr!("cli.pulls.fix_flaky_park_tests").into_owned(),
				base:   String::new(),
			})
		);
		assert_eq!(parse(b"no pull requests found for branch \"main\""), None);
		assert_eq!(parse(br#"{"number":0,"url":""}"#), None);
	}
}

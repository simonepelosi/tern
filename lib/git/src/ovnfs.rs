//! A repository's [ovnfs](https://github.com/stencil-hq/ovnfs) checkouts,
//! read as [`Worktree`]s of [`WorktreeKind::Checkout`].
//!
//! ovnfs opens copy-on-write checkouts of a folder for agents to work in. A
//! checkout of a repository has a git directory of its own (objects borrowed
//! from the repository through alternates), so its branch and commits are not
//! the repository's. ovnfs gives the repository one remote per live checkout,
//! `ovnfs/<checkout>`, whose URL is that git directory and which fetches the
//! checkout's `HEAD` to `refs/remotes/ovnfs/<checkout>/HEAD`; they live in
//! [`REMOTES_FILE`] of the common git directory, which ovnfs rewrites as
//! checkouts come and go.
//!
//! A snapshot shows them as working trees of the repository, as it shows
//! linked worktrees, not as remotes:
//!
//! 1. [`Remotes::read`] lists the checkout remotes (one `git config` call, none
//!    without the file). [`crate::read::snapshot`] keeps them out of its
//!    remotes, and their tracking refs out of its branches and of what counts
//!    as pushed.
//! 2. [`Checkouts::read`] asks the ovnfs daemon where each is mounted (`ovnfs
//!    status`, which never starts a daemon, then `ovnfs ls`), reads each one's
//!    `HEAD` and counts its uncommitted changes, [`PROBERS`] checkouts at a
//!    time. A mounted checkout is the remote's when its `.git` file names the
//!    remote's git directory: another daemon's checkout of that name is not.
//! 3. A `HEAD` the repository lacks is fetched from the checkout's remote
//!    (objects and that one tracking ref), so the graph has its commits.
//!
//! A repository's worker keeps its [`Checkouts`]: a checkout is read again
//! only once ovnfs says it was touched, and between snapshots
//! [`Checkouts::moved`] tells the worker whether one now reads differently
//! (two ovnfs calls while none was touched).
//!
//! # Counting changes
//!
//! `git status` in a checkout stats every tracked file through the
//! checkout's mount: seconds in a large repository. ovnfs knows which paths
//! a checkout changed since it was opened (`ovnfs diff`), so status is asked
//! about those alone. A checkout starts as a copy of the folder, uncommitted
//! edits included; those it has not touched are not counted. The count is
//! the checkout's own uncommitted work.
//!
//! Counting still takes seconds for a checkout with a thousand changed paths
//! (`ovnfs diff`, then that `status` through the mount), so a repository's
//! worker counts on a thread of its own ([`Checkouts::background`]): a
//! snapshot shows each checkout's last count meanwhile, and a count that
//! lands different asks the worker to read again.

use std::{
	fmt,
	io::Read as _,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::{Arc, Weak},
	thread,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::{Deserialize, de::DeserializeOwned};
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Builder, Qos};

use crate::{
	Repo,
	model::{Worktree, WorktreeKind},
	read::{config_regexp, is_oid},
};

/// The file in a repository's common git directory that holds its checkout
/// remotes; its config includes it.
const REMOTES_FILE: &str = "ovnfs-remotes";

/// What every checkout remote's name starts with.
const REMOTE_PREFIX: &str = "ovnfs/";

/// How long one ovnfs command may take. Its daemon answers in milliseconds;
/// a wedged one must not hold the repository's worker.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Checkouts probed at once: a probe waits on child processes.
const PROBERS: usize = 8;

/// On older ovnfs, recheck on the first poll after this interval.
const UNSTAMPED_REFRESH: Duration = Duration::from_secs(5);

/// The most pathspec bytes one `git status` takes: Windows caps a command
/// line at 32,767 characters.
const ARGS_BYTES: usize = 24 * 1024;

/// A repository's checkout remotes, by checkout name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remotes(Vec<Remote>);

/// One checkout's remote.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Remote {
	/// The checkout's name; the remote is `ovnfs/<name>`.
	name:    String,
	/// The checkout's private git directory: the remote's URL.
	git_dir: PathBuf,
}

impl Remotes {
	/// The checkout remotes of the repository whose common git directory is
	/// `common`; none without [`REMOTES_FILE`] or when it cannot be read
	/// (they then show as the remotes they are).
	pub fn read(repo: &Repo, common: &Path) -> Self {
		Self::text(common).map_or_default(|_| Self::list(repo, common))
	}

	/// [`REMOTES_FILE`]'s text when it holds a remote. Most repositories
	/// have no such file, and one whose checkouts are all gone holds only
	/// ovnfs' header: neither costs a git call.
	fn text(common: &Path) -> Option<String> {
		std::fs::read_to_string(common.join(REMOTES_FILE))
			.ok()
			.filter(|text| text.contains("[remote"))
	}

	/// The remotes [`REMOTES_FILE`] holds, as git reads it.
	fn list(repo: &Repo, common: &Path) -> Self {
		let file = common.join(REMOTES_FILE);
		let path = file.to_string_lossy();
		let urls = match config_regexp(repo, &["--file", &path], r"^remote\.ovnfs/.*\.url$") {
			Ok(urls) => urls,
			Err(error) => {
				tracing::warn!(file = %file.display(), %error, "cannot read the ovnfs checkout remotes");
				return Self::default();
			},
		};
		let mut remotes: Vec<Remote> = urls
			.into_iter()
			.filter_map(|(key, url)| {
				let name = key
					.strip_circumfix("remote.", ".url")?
					.strip_prefix(REMOTE_PREFIX)?;
				Some(Remote { name: name.to_owned(), git_dir: PathBuf::from(url) })
			})
			.collect();
		remotes.sort_by(|a, b| a.name.cmp(&b.name));
		remotes.dedup_by(|b, a| a.name == b.name);
		Self(remotes)
	}

	/// The remote of checkout `name`.
	fn of(&self, name: &str) -> Option<&Remote> {
		self
			.0
			.binary_search_by(|remote| remote.name.as_str().cmp(name))
			.ok()
			.map(|at| &self.0[at])
	}

	/// Whether remote `name` (`ovnfs/<checkout>`) is one of them.
	pub fn has(&self, name: &str) -> bool {
		name
			.strip_prefix(REMOTE_PREFIX)
			.is_some_and(|checkout| self.of(checkout).is_some())
	}

	/// Whether full ref name `refname` is a tracking ref of one of them
	/// (`refs/remotes/ovnfs/<checkout>/HEAD`).
	pub fn track(&self, refname: &str) -> bool {
		let Some(rest) = refname
			.strip_prefix("refs/remotes/")
			.and_then(|rest| rest.strip_prefix(REMOTE_PREFIX))
		else {
			return false;
		};
		self.0.iter().any(|remote| {
			rest
				.strip_prefix(remote.name.as_str())
				.is_some_and(|below| below.starts_with('/'))
		})
	}

	/// The `rev-list` options keeping their tracking refs out of a
	/// `--remotes` after them: a commit only a checkout has is pushed
	/// nowhere. A checkout's name holds no glob character (it is part of a
	/// ref name).
	pub fn excluded(&self) -> impl Iterator<Item = String> {
		self
			.0
			.iter()
			.map(|remote| format!("--exclude={REMOTE_PREFIX}{}/*", remote.name))
	}
}

/// The `ovnfs` command line.
#[derive(Clone, Debug)]
pub struct Cli {
	/// The executable.
	program: PathBuf,
}

/// `ovnfs ls --json`.
#[derive(Deserialize)]
struct Listing {
	/// Every live checkout of the daemon.
	#[serde(default)]
	checkouts: Option<Vec<Listed>>,
}

/// One checkout of a [`Listing`].
#[derive(Deserialize)]
struct Listed {
	/// Changes since the last snapshot. Only a scheduling hint.
	#[serde(default)]
	dirty:   bool,
	/// Its name.
	name:    String,
	/// Where it is mounted.
	path:    PathBuf,
	/// When its files or git state last changed; empty from an ovnfs that
	/// does not say.
	#[serde(default)]
	touched: String,
}

/// `ovnfs diff <checkout> --json`.
#[derive(Deserialize)]
struct Diff {
	/// The paths that differ from what the checkout was opened on.
	#[serde(default)]
	changes: Option<Vec<Changed>>,
}

/// One path of a [`Diff`].
#[derive(Deserialize)]
struct Changed {
	/// Relative to the checkout's root.
	path: String,
}

impl Cli {
	/// The user's ovnfs: the first on the search path git is found on.
	fn find() -> Option<Self> {
		if cfg!(not(hosts)) {
			// No programs run here.
			return None;
		}
		stencil_vcs::git::program::on_path("ovnfs").map(|program| Self { program })
	}

	/// The reply of `ovnfs <args> --json`.
	///
	/// `None` when ovnfs does not start, exits with a failure (`status`
	/// without a daemon, a checkout removed meanwhile), is not done writing
	/// within [`TIMEOUT`] (it is killed) or answers something else.
	fn call<T: DeserializeOwned>(&self, args: &[&str]) -> Option<T> {
		let cmd = args.first().copied().unwrap_or_default();
		let _span = tracing::debug_span!("ovnfs", cmd).entered();
		let mut command = Command::new(&self.program);
		stencil_os::console::windowless(&mut command)
			.args(args)
			.arg("--json")
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::null());
		let mut child = command
			.spawn()
			.inspect_err(|error| tracing::debug!(cmd, %error, "cannot start ovnfs"))
			.ok()?;
		let mut stdout = child.stdout.take()?;
		// A long listing outgrows the pipe, so it is read while ovnfs runs;
		// the reader ends when ovnfs closes the pipe, killed or not.
		let (tx, rx) = flume::bounded(1);
		let reader = Builder::new("ovnfs-reply", Qos::User).spawn(move || {
			let mut reply = Vec::new();
			let read = stdout.read_to_end(&mut reply);
			let _ = tx.send(read.map(|_| reply));
		});
		let reply = reader.ok().and_then(|_| rx.recv_timeout(TIMEOUT).ok());
		if reply.is_none() {
			tracing::warn!(cmd, "no reply from ovnfs in time; killed");
			let _ = child.kill();
		}
		let status = child.wait().ok()?;
		let reply = reply?.ok()?;
		if !status.success() {
			tracing::debug!(cmd, code = status.code(), "ovnfs failed");
			return None;
		}
		serde_json::from_slice(&reply)
			.inspect_err(|error| tracing::debug!(cmd, %error, "unexpected ovnfs reply"))
			.ok()
	}

	/// Every live checkout of the daemon; `None` when no daemon runs
	/// (`status` asks without starting one, as `ls` would).
	fn mounts(&self) -> Option<Vec<Listed>> {
		self.call::<serde::de::IgnoredAny>(&["status"])?;
		Some(self.call::<Listing>(&["ls"])?.checkouts.unwrap_or_default())
	}

	/// The paths `checkout` changed since it was opened, relative to its
	/// root.
	fn changed(&self, checkout: &str) -> Vec<String> {
		self
			.call::<Diff>(&["diff", checkout])
			.and_then(|diff| diff.changes)
			.unwrap_or_default()
			.into_iter()
			.map(|change| change.path)
			.collect()
	}
}

/// A repository's live checkouts as last read, kept by its worker.
///
/// Idle checkouts share two ovnfs calls per snapshot. Reprobe on a
/// new touch, or periodically if ovnfs supplies no timestamps.
#[derive(Debug, Default)]
pub struct Checkouts {
	/// The ovnfs asked, once one is found.
	cli:     Option<Cli>,
	/// The repository's common git directory, as of the last
	/// [`Self::read`].
	common:  Option<PathBuf>,
	/// [`REMOTES_FILE`]'s text and the remotes git read from it, good while
	/// the text stays.
	file:    Option<(String, Remotes)>,
	/// The live checkouts, by name.
	entries: Vec<Entry>,
	/// They read differently than at the last [`Self::read`].
	moved:   bool,
	/// Counts changes off the reading thread ([`Self::background`]);
	/// `None`: inline.
	counter: Option<Arc<Counter>>,
}

/// One checkout of [`Checkouts`].
#[derive(Debug)]
struct Entry {
	/// Whether ovnfs reported changes in the upper layer.
	dirty:    bool,
	/// ovnfs' `touched` when its `HEAD` was read.
	touched:  String,
	/// Last `HEAD` read, independent of a slow background count.
	head_at:  Instant,
	/// Time of the requested change count.
	checked:  Instant,
	/// Which probe the displayed count belongs to.
	counted:  Option<Instant>,
	/// What was read; its `head` is the checkout's own, whether the
	/// repository has that commit or not.
	worktree: Worktree,
}

impl Entry {
	fn count_due(&self) -> bool {
		self.counted != Some(self.checked)
	}
}

/// Synchronous count limit and background batch size.
const COUNTED_WORKTREES: usize = 16;

impl Checkouts {
	/// Checkouts for a repository's worker, counting changes on a thread of
	/// their own: a read shows each checkout's last count while a new one
	/// runs, and `landed` runs (on that thread) once a count lands unlike
	/// the one the read showed, so the worker reads again.
	pub fn background(landed: impl Fn() + Send + Sync + 'static) -> Self {
		let counter = Counter { counts: Mutex::default(), landed: Box::new(landed) };
		Self { counter: Some(Arc::new(counter)), ..Self::default() }
	}

	/// The repository's checkout remotes and its live checkouts by name:
	/// where each is mounted, its `HEAD` and branch, and its uncommitted
	/// changes. Background reads show the last count while new counts land.
	/// Synchronous reads skip counts above [`COUNTED_WORKTREES`].
	///
	/// A `HEAD` commit `repo` lacks is fetched from the checkout's remote.
	/// No checkouts when no ovnfs is found or its daemon does not run; a
	/// remote whose checkout the daemon does not list is skipped.
	pub fn read(&mut self, repo: &Repo, common: &Path) -> (Remotes, Vec<Worktree>) {
		if self.common.as_deref() != Some(common) {
			self.common = Some(common.to_path_buf());
			self.file = None;
		}
		let remotes = self.remotes(repo, common);
		self.update(repo, &remotes, Instant::now());
		self.moved = false;
		let mut found: Vec<Worktree> = self.entries.iter().map(|e| e.worktree.clone()).collect();
		fetch_missing(repo, &mut found);
		(remotes, found)
	}

	/// Whether the checkouts read differently than at the last
	/// [`Self::read`]: one came or went, moved its `HEAD` or has another
	/// number of changes. `false` before the first read.
	pub fn moved(&mut self, repo: &Repo) -> bool {
		let Some(common) = self.common.clone() else {
			return false;
		};
		let remotes = self.remotes(repo, &common);
		self.update(repo, &remotes, Instant::now());
		self.moved
	}

	/// [`Remotes::read`], asking git only when [`REMOTES_FILE`] changed.
	fn remotes(&mut self, repo: &Repo, common: &Path) -> Remotes {
		let Some(text) = Remotes::text(common) else {
			self.file = None;
			return Remotes::default();
		};
		if let Some((_, remotes)) = self.file.as_ref().filter(|(old, _)| *old == text) {
			return remotes.clone();
		}
		let remotes = Remotes::list(repo, common);
		self.file = Some((text, remotes.clone()));
		remotes
	}

	/// Brings the entries up to the live checkouts behind `remotes`, reading
	/// those that are new or touched since they were read.
	fn update(&mut self, repo: &Repo, remotes: &Remotes, now: Instant) {
		if remotes.0.is_empty() && self.entries.is_empty() {
			return;
		}
		let _span = tracing::debug_span!("ovnfs_checkouts", remotes = remotes.0.len()).entered();
		if self.cli.is_none() {
			self.cli = Cli::find();
		}
		let mut mounts = if remotes.0.is_empty() {
			Vec::new()
		} else {
			self.cli.as_ref().and_then(Cli::mounts).unwrap_or_default()
		};
		mounts.retain(|listed| remotes.of(&listed.name).is_some());
		mounts.sort_by(|a, b| a.name.cmp(&b.name));
		let count = self.counter.is_some() || mounts.len() <= COUNTED_WORKTREES;
		let before: Vec<Worktree> = self.entries.iter().map(|e| e.worktree.clone()).collect();
		let mut old = std::mem::take(&mut self.entries);
		// An unchanged count lands without waking us. Adopt it before
		// deciding which unstamped checkouts need another probe.
		if let Some(counter) = &self.counter {
			counter.counts.lock().adopt(&mut old);
		}
		// Whether each entry's `HEAD` is read again.
		let mut stale = Vec::with_capacity(mounts.len());
		for listed in mounts {
			let known = old
				.iter()
				.position(|e| e.worktree.name == listed.name && e.worktree.path == listed.path)
				.map(|at| old.swap_remove(at));
			// A mount first seen is this repository's checkout when its
			// `.git` file names the remote's git directory.
			if known.is_none()
				&& !remotes
					.of(&listed.name)
					.is_some_and(|remote| mounts_git_dir(&listed.path, &remote.git_dir))
			{
				continue;
			}
			// A checkout read again keeps its last count until a new one lands.
			let changed = known.as_ref().is_none_or(|e| {
				e.touched != listed.touched || listed.touched.is_empty() && e.dirty != listed.dirty
			});
			let mut entry = known.unwrap_or_else(|| Entry {
				head_at:  now,
				checked:  now,
				dirty:    false,
				touched:  String::new(),
				counted:  None,
				worktree: Worktree {
					name:          listed.name,
					path:          listed.path,
					branch:        None,
					head:          None,
					changes:       0,
					diff_counts:   crate::model::DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Checkout,
				},
			});
			let refresh = changed
				|| listed.touched.is_empty() && now.duration_since(entry.head_at) >= UNSTAMPED_REFRESH;
			stale.push(refresh);
			if refresh {
				entry.head_at = now;
				// A timer must not supersede an in-flight count.
				if changed || !entry.count_due() {
					entry.checked = now;
				}
			}
			entry.dirty = listed.dirty;
			entry.touched = listed.touched;
			if !count {
				entry.counted = None;
				entry.worktree.changes = 0;
			}
			self.entries.push(entry);
		}
		if let Some(cli) = &self.cli {
			let inline = self.counter.is_none();
			let mut work: Vec<(&mut Entry, bool, bool)> = self
				.entries
				.iter_mut()
				.zip(stale)
				.map(|(entry, head)| {
					let count = count && inline && entry.count_due();
					(entry, head, count)
				})
				.filter(|&(_, head, count)| head || count)
				.collect();
			in_parallel(&mut work, |(entry, head, count)| {
				if *head {
					read_head(repo, &mut entry.worktree);
				}
				if *count {
					let there =
						Repo { root: entry.worktree.path.clone(), config: repo.config.clone() };
					entry.worktree.changes = changes(&there, &cli.changed(&entry.worktree.name));
					entry.counted = Some(entry.checked);
				}
			});
			if let Some(counter) = &self.counter {
				counter.sync(repo, cli, &mut self.entries);
			}
		}
		self.moved |= before.iter().ne(self.entries.iter().map(|e| &e.worktree));
	}
}

/// Counts checkouts' changes on a thread of its own for
/// [`Checkouts::background`].
struct Counter {
	/// What was asked and what landed.
	counts: Mutex<Counts>,
	/// Runs once a count lands unlike the one its read showed.
	landed: Box<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for Counter {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Counter").finish_non_exhaustive()
	}
}

/// A [`Counter`]'s shared state.
#[derive(Default)]
struct Counts {
	/// The last count per checkout name, with its probe time.
	done:    HashMap<String, (Instant, usize)>,
	/// Counts asked for that have not landed, by checkout name.
	asked:   HashMap<String, Ask>,
	/// A thread is counting.
	running: bool,
}

/// One count asked of a [`Counter`].
#[derive(Clone)]
struct Ask {
	/// Likely edits or a newer touch after an earlier count.
	urgent:  bool,
	/// The probe that requested this count.
	checked: Instant,
	/// The checkout's root, with the repository's call settings.
	there:   Repo,
	/// The count its read showed: a count landing like it asks no new read.
	shown:   usize,
}

impl Counts {
	/// Apply finished counts that still match their requested probe.
	fn adopt(&mut self, entries: &mut [Entry]) {
		if self.done.is_empty() {
			return;
		}
		for entry in entries.iter_mut().filter(|e| e.count_due()) {
			if let Some((at, changes)) = self.done.remove(&entry.worktree.name)
				&& at == entry.checked
			{
				entry.worktree.changes = changes;
				entry.counted = Some(at);
			}
		}
	}

	fn request(&mut self, repo: &Repo, entry: &Entry) {
		let name = &entry.worktree.name;
		if self
			.asked
			.get(name)
			.is_none_or(|ask| ask.checked != entry.checked)
		{
			self.asked.insert(name.clone(), Ask {
				urgent:  entry.dirty || (entry.counted.is_some() && !entry.touched.is_empty()),
				checked: entry.checked,
				there:   Repo { root: entry.worktree.path.clone(), config: repo.config.clone() },
				shown:   entry.worktree.changes,
			});
		}
	}
}

impl Counter {
	/// Queue the entire listing before the counter can choose its first batch.
	fn sync(self: &Arc<Self>, repo: &Repo, cli: &Cli, entries: &mut [Entry]) {
		let mut counts = self.counts.lock();
		// More results may have landed while reading checkout heads.
		counts.adopt(entries);
		for entry in entries.iter().filter(|e| e.count_due()) {
			counts.request(repo, entry);
		}
		if !counts.running && !counts.asked.is_empty() {
			let (counter, cli) = (Arc::downgrade(self), cli.clone());
			match Builder::new("git-checkouts", Qos::Utility).spawn(move || Self::run(counter, &cli)) {
				Ok(_) => counts.running = true,
				Err(error) => tracing::warn!(%error, "cannot start the checkout counter"),
			}
		}
	}

	/// Counts what is asked until nothing is left, running `landed` after
	/// each batch in which a count differs from what its read showed.
	fn run(owner: Weak<Self>, cli: &Cli) {
		let (mut urgent, mut rest) = (Vec::new(), Vec::new());
		// Keep the counter alive for just one batch at a time.
		while let Some(counter) = owner.upgrade() {
			let mut batch: Vec<_> = {
				let mut counts = counter.counts.lock();
				// Freeze names for a round, but use each one's latest request.
				// Edits to a checkout already served wait for the next round.
				if urgent.is_empty() && rest.is_empty() {
					let many = counts.asked.len() > COUNTED_WORKTREES;
					(urgent, rest) = counts
						.asked
						.keys()
						.cloned()
						.partition(|name| many && counts.asked[name].urgent);
				}
				let queue = if urgent.is_empty() {
					&mut rest
				} else {
					&mut urgent
				};
				if queue.is_empty() {
					counts.running = false;
					return;
				}
				queue
					.drain(queue.len().saturating_sub(COUNTED_WORKTREES)..)
					.map(|name| {
						let ask = counts.asked[&name].clone();
						(name, ask, 0)
					})
					.collect()
			};
			let _span = tracing::debug_span!("ovnfs_count", checkouts = batch.len()).entered();
			in_parallel(&mut batch, |(name, ask, n)| {
				*n = changes(&ask.there, &cli.changed(name));
			});
			let mut differ = false;
			{
				let mut counts = counter.counts.lock();
				for (name, ask, changes) in batch {
					if counts.asked[&name].checked != ask.checked {
						continue;
					}
					differ |= changes != ask.shown;
					counts.asked.remove(&name);
					counts.done.insert(name, (ask.checked, changes));
				}
			}
			if differ {
				(counter.landed)();
			}
		}
	}
}

/// Whether the working tree at `root` is git directory `git_dir`'s: its
/// `.git` file says `gitdir: <git_dir>`, as ovnfs writes both.
fn mounts_git_dir(root: &Path, git_dir: &Path) -> bool {
	std::fs::read_to_string(root.join(".git")).is_ok_and(|text| {
		text
			.lines()
			.next()
			.and_then(|line| line.strip_prefix("gitdir: "))
			.is_some_and(|dir| Path::new(dir) == git_dir)
	})
}

/// Runs `run` on each of `items`, [`PROBERS`] at a time: the first share on
/// this thread, so one item starts no thread.
fn in_parallel<T: Send>(items: &mut [T], run: impl Fn(&mut T) + Sync) {
	let per = items.len().div_ceil(PROBERS).max(1);
	let run = &run;
	thread::scope(|scope| {
		let mut shares = items.chunks_mut(per);
		let here = shares.next();
		for some in shares {
			let probes = Builder::new("git-checkouts", Qos::User)
				.spawn_scoped(scope, move || some.iter_mut().for_each(run));
			if let Err(error) = probes {
				tracing::warn!(%error, "cannot start a checkout probe thread");
			}
		}
		if let Some(some) = here {
			some.iter_mut().for_each(run);
		}
	});
}

/// Reads `checkout`'s `HEAD` and branch: none while `HEAD` is unborn or
/// git fails.
fn read_head(repo: &Repo, checkout: &mut Worktree) {
	let there = Repo { root: checkout.path.clone(), config: repo.config.clone() };
	// The commit, then the ref `HEAD` points at (`HEAD` itself when detached).
	let out = there
		.git(&["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"])
		.unwrap_or_default();
	let mut lines = out.lines();
	checkout.head = lines.next().filter(|oid| is_oid(oid)).map(str::to_owned);
	checkout.branch = lines
		.next()
		.and_then(|full| full.strip_prefix("refs/heads/"))
		.map(str::to_owned);
}

/// How many of `paths` (relative to `there`'s root) `git status` reports
/// there, untracked files one by one.
fn changes(there: &Repo, paths: &[String]) -> usize {
	let mut bytes = 0;
	paths
		.chunk_by(|path, _| {
			bytes += path.len() + 1;
			let fits = bytes < ARGS_BYTES;
			if !fits {
				bytes = 0;
			}
			fits
		})
		.map(|some| {
			let mut args =
				vec!["--literal-pathspecs", "status", "--porcelain", "--untracked-files=all", "--"];
			args.extend(some.iter().map(String::as_str));
			there.git_bytes(&args, None).map_or_default(|out| {
				out.split(|&b| b == b'\n')
					.filter(|line| !line.is_empty())
					.count()
			})
		})
		.sum()
}

/// Fetches the `HEAD`s `repo` lacks from their checkouts' remotes, and
/// forgets one it still lacks after (a checkout removed meanwhile): the
/// graph has no commit to show it on, and a history walk from it would fail.
fn fetch_missing(repo: &Repo, checkouts: &mut [Worktree]) {
	let lacking =
		|checkouts: &[Worktree]| missing(repo, checkouts.iter().filter_map(|c| c.head.as_deref()));
	let lacks = |absent: &HashSet<String>, checkout: &Worktree| {
		checkout
			.head
			.as_ref()
			.is_some_and(|head| absent.contains(head))
	};
	let absent = lacking(checkouts);
	if absent.is_empty() {
		return;
	}
	let names: Vec<String> = checkouts
		.iter()
		.filter(|checkout| lacks(&absent, checkout))
		.map(|checkout| format!("{REMOTE_PREFIX}{}", checkout.name))
		.collect();
	let mut args = vec![
		"fetch",
		"--quiet",
		"--no-write-fetch-head",
		"--no-auto-maintenance",
		"--no-recurse-submodules",
		"--multiple",
	];
	args.extend(names.iter().map(String::as_str));
	if let Err(error) = repo.git(&args) {
		tracing::debug!(%error, "cannot fetch every checkout");
	}
	let absent = lacking(checkouts);
	for checkout in checkouts {
		if lacks(&absent, checkout) {
			checkout.head = None;
		}
	}
}

/// Which of `oids` name no object of `repo` (all of them when git cannot
/// say).
fn missing<'a>(repo: &Repo, oids: impl Iterator<Item = &'a str>) -> HashSet<String> {
	let oids: HashSet<&str> = oids.collect();
	if oids.is_empty() {
		return HashSet::default();
	}
	let mut input = String::new();
	for oid in &oids {
		input.push_str(oid);
		input.push('\n');
	}
	match repo.git_bytes(&["cat-file", "--batch-check"], Some(input.as_bytes())) {
		Ok(out) => String::from_utf8_lossy(&out)
			.lines()
			.filter_map(|line| line.strip_suffix(" missing"))
			.map(str::to_owned)
			.collect(),
		Err(error) => {
			tracing::debug!(%error, "cannot look the checkouts' commits up");
			oids.into_iter().map(str::to_owned).collect()
		},
	}
}

/// A repository with stand-ins for ovnfs and its checkouts, for the tests
/// here and in [`crate::read`].
#[cfg(all(test, unix))]
pub mod fixture {
	use std::{
		cell::Cell,
		fmt::Write as _,
		fs,
		os::unix::fs::PermissionsExt as _,
		path::{Path, PathBuf},
		process::Command,
	};

	use super::{Checkouts, Cli, REMOTES_FILE};
	use crate::{GitConfig, Repo};

	/// A repository whose checkouts are clones borrowing its objects,
	/// registered the way ovnfs registers them, and an `ovnfs` that is a
	/// script answering from files.
	pub struct Fixture {
		/// Holds everything; removed on drop.
		base:     PathBuf,
		/// The repository: one commit on `main`.
		pub repo: Repo,
		/// The stand-in command line.
		cli:      Cli,
		/// The checkouts `ovnfs ls` lists, each with its `touched`.
		listed:   Cell<Vec<(String, u32)>>,
	}

	impl Fixture {
		/// A fixture under the temp dir; `name` tells a process's apart.
		pub fn new(name: &str) -> Self {
			let base = std::env::temp_dir().join(format!("git-ovnfs-{}-{name}", std::process::id()));
			let _ = fs::remove_dir_all(&base);
			let root = base.join("repo");
			fs::create_dir_all(base.join("replies")).unwrap();
			fs::create_dir_all(base.join("git")).unwrap();
			fs::create_dir_all(&root).unwrap();
			git(&root, &["init", "-q", "-b", "main"]);
			git(&root, &["config", "include.path", REMOTES_FILE]);
			let program = base.join("ovnfs");
			let script = format!(
				"#!/bin/sh\ncase \"$1\" in\n\tdiff) exec cat \"{0}/diff-$2\" ;;\n\t*) exec cat \
				 \"{0}/$1\" ;;\nesac\n",
				base.join("replies").display()
			);
			fs::write(&program, script).unwrap();
			fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
			let repo = Repo::open(&root, GitConfig::default()).unwrap();
			let fixture = Self { base, repo, cli: Cli { program }, listed: Cell::default() };
			commit(&fixture.repo.root, "a.txt", "one\n");
			fixture.daemon(true);
			fixture
		}

		/// The repository's common git directory.
		pub fn common(&self) -> PathBuf {
			self.repo.root.join(".git")
		}

		/// A worker's checkouts, asking the stand-in.
		pub fn checkouts(&self) -> Checkouts {
			Checkouts { cli: Some(self.cli.clone()), ..Checkouts::default() }
		}

		/// [`Self::checkouts`] counting in the background
		/// ([`Checkouts::background`]).
		pub fn background(&self, landed: impl Fn() + Send + Sync + 'static) -> Checkouts {
			Checkouts { cli: Some(self.cli.clone()), ..Checkouts::background(landed) }
		}

		/// Starts or stops the daemon: `ovnfs status` answers or fails.
		pub fn daemon(&self, running: bool) {
			let status = self.base.join("replies/status");
			if running {
				fs::write(status, "{}").unwrap();
			} else {
				fs::remove_file(status).unwrap();
			}
		}

		/// Opens checkout `name` at the repository's `HEAD` and returns its
		/// root: a clone with its git directory apart, its remote in
		/// [`REMOTES_FILE`], its line in `ovnfs ls` and an empty `ovnfs
		/// diff`.
		pub fn checkout(&self, name: &str) -> PathBuf {
			let path = self.base.join("mount").join(name);
			let apart = format!("--separate-git-dir={}", self.base.join("git").join(name).display());
			let source = self.repo.root.to_string_lossy();
			git(&self.base, &["clone", "-q", "--shared", &apart, &source, &path.to_string_lossy()]);
			self.set_changed(name, &[]);
			// The remote's URL is the git directory as the `.git` file spells it.
			let gitfile = fs::read_to_string(path.join(".git")).unwrap();
			let git_dir = gitfile.trim_end().strip_prefix("gitdir: ").unwrap();
			let file = self.common().join(REMOTES_FILE);
			let mut config = fs::read_to_string(&file).unwrap_or_default();
			writeln!(
				config,
				"[remote \"ovnfs/{name}\"]\n\turl = {git_dir}\n\tfetch = \
				 +HEAD:refs/remotes/ovnfs/{name}/HEAD\n\ttagOpt = --no-tags"
			)
			.unwrap();
			fs::write(file, config).unwrap();
			let mut listed = self.listed.take();
			listed.push((name.to_owned(), 0));
			self.list(listed, None);
			path
		}

		/// Has `ovnfs ls` list `name` no longer, its remote staying.
		pub fn unlist(&self, name: &str) {
			let mut listed = self.listed.take();
			listed.retain(|(listed, _)| listed != name);
			self.list(listed, None);
		}

		/// Moves checkout `name`'s `touched` on, as ovnfs does when its
		/// files or git state change.
		pub fn touch(&self, name: &str) {
			let mut listed = self.listed.take();
			for (listed, touched) in &mut listed {
				if listed == name {
					*touched += 1;
				}
			}
			self.list(listed, None);
		}

		/// Sets what `ovnfs ls` lists.
		fn list(&self, listed: Vec<(String, u32)>, dirty: Option<&str>) {
			let checkouts: Vec<_> = listed
				.iter()
				.map(|(name, touched)| {
					let path = self.base.join("mount").join(name);
					let touched = format!("2026-01-05T09:00:{touched:02}Z");
					serde_json::json!({
						"name": name, "path": path, "git": true, "touched": touched,
						"dirty": dirty == Some(name.as_str()),
					})
				})
				.collect();
			let ls = serde_json::json!({ "checkouts": checkouts, "snapshots": [] });
			fs::write(self.base.join("replies/ls"), ls.to_string()).unwrap();
			self.listed.set(listed);
		}

		/// Mark one checkout as likely to have edits.
		pub fn dirty(&self, name: &str) {
			self.list(self.listed.take(), Some(name));
		}

		/// Advertise a checkout from an ovnfs without timestamps.
		pub fn unstamped(&self, path: &Path, dirty: bool) {
			let ls =
				serde_json::json!({"checkouts": [{"name": "agent", "path": path, "dirty": dirty}]});
			fs::write(self.base.join("replies/ls"), ls.to_string()).unwrap();
		}

		/// Sets the paths `ovnfs diff name` lists.
		pub fn set_changed(&self, name: &str, paths: &[&str]) {
			let changes: Vec<_> = paths
				.iter()
				.map(|path| serde_json::json!({ "path": path, "status": "M" }))
				.collect();
			let diff = serde_json::json!({ "from": "base", "changes": changes });
			fs::write(self.base.join(format!("replies/diff-{name}")), diff.to_string()).unwrap();
		}
	}

	impl Checkouts {
		/// Whether no count is asked for or running.
		pub fn counted_all(&self) -> bool {
			self.counter.as_ref().is_none_or(|counter| {
				let counts = counter.counts.lock();
				!counts.running && counts.asked.is_empty()
			})
		}
	}

	/// Writes `path` in the working tree at `root` and commits everything;
	/// returns the commit.
	pub fn commit(root: &Path, path: &str, content: &str) -> String {
		fs::write(root.join(path), content).unwrap();
		git(root, &["add", "-A"]);
		git(root, &["commit", "-q", "-m", path]);
		git(root, &["rev-parse", "HEAD"]).trim().to_owned()
	}

	impl Drop for Fixture {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.base);
		}
	}

	/// Runs git in `dir` with a fixed identity, panicking on failure.
	pub fn git(dir: &Path, args: &[&str]) -> String {
		let out = Command::new("git")
			.arg("-C")
			.arg(dir)
			.args(["-c", "user.name=Tess Ter", "-c", "user.email=tess@example.com"])
			.args(["-c", "commit.gpgsign=false"])
			.args(args)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.output()
			.unwrap();
		assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
		String::from_utf8_lossy(&out.stdout).into_owned()
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::fs;

	use super::{
		fixture::{Fixture, commit, git},
		*,
	};

	/// The checkouts a first snapshot of `f`'s repository lists.
	fn read(f: &Fixture) -> Vec<Worktree> {
		f.checkouts().read(&f.repo, &f.common()).1
	}

	#[test]
	fn a_checkout_reads_as_a_worktree_with_its_own_branch_and_changes() {
		let f = Fixture::new("own");
		let path = f.checkout("agent");
		git(&path, &["checkout", "-q", "-b", "task"]);
		fs::write(path.join("a.txt"), "edited\n").unwrap();
		fs::write(path.join("new.txt"), "new\n").unwrap();
		fs::write(path.join("inherited.txt"), "the folder's own edit\n").unwrap();
		f.set_changed("agent", &["a.txt", "new.txt", "gone.txt"]);

		let read = read(&f);
		assert_eq!(read.len(), 1);
		let checkout = &read[0];
		assert_eq!(checkout.kind, WorktreeKind::Checkout);
		assert_eq!((checkout.name.as_str(), &checkout.path), ("agent", &path));
		assert_eq!(checkout.branch.as_deref(), Some("task"));
		assert_eq!(checkout.head, Some(git(&f.repo.root, &["rev-parse", "HEAD"]).trim().to_owned()));
		// Of the paths ovnfs lists, the two that differ from `HEAD`; not the
		// untracked file it does not list.
		assert_eq!(checkout.changes, 2);
	}

	#[test]
	fn a_commit_the_repository_lacks_is_fetched_from_the_checkout() {
		let f = Fixture::new("fetch");
		let path = f.checkout("agent");
		let made = commit(&path, "b.txt", "two\n");
		assert_eq!(missing(&f.repo, [made.as_str()].into_iter()).len(), 1);

		let read = read(&f);
		assert_eq!(read[0].head.as_deref(), Some(made.as_str()));
		assert!(missing(&f.repo, [made.as_str()].into_iter()).is_empty());
		assert_eq!(read[0].changes, 0);
	}

	#[test]
	fn a_head_that_cannot_be_fetched_is_forgotten() {
		let f = Fixture::new("unreachable");
		let path = f.checkout("agent");
		commit(&path, "b.txt", "two\n");
		// The remote fetches a ref the checkout lacks: the commit stays out
		// of reach.
		let config = f.common().join(REMOTES_FILE);
		let text = fs::read_to_string(&config).unwrap();
		fs::write(&config, text.replace("+HEAD:", "+refs/heads/gone:")).unwrap();

		let mut checkouts = f.checkouts();
		let read = checkouts.read(&f.repo, &f.common()).1;
		assert_eq!((read[0].head.as_deref(), read[0].branch.as_deref()), (None, Some("main")));
		// Still out of reach is not the checkout moving.
		assert!(!checkouts.moved(&f.repo));
	}

	#[test]
	fn another_daemons_checkout_of_the_same_name_is_not_the_repositorys() {
		let f = Fixture::new("foreign");
		let path = f.checkout("agent");
		// The daemon asked mounts some other folder's checkout under the name.
		fs::write(path.join(".git"), "gitdir: /elsewhere/git/agent\n").unwrap();
		assert!(read(&f).is_empty());
	}

	#[test]
	fn only_checkouts_a_running_daemon_lists_are_read() {
		let f = Fixture::new("listed");
		f.checkout("one");
		f.checkout("two");
		let mut checkouts = f.checkouts();
		assert_eq!(checkouts.read(&f.repo, &f.common()).1.len(), 2);

		// `two` keeps its remote, yet the daemon no longer lists it.
		f.unlist("two");
		assert!(checkouts.moved(&f.repo));
		let (remotes, read) = checkouts.read(&f.repo, &f.common());
		assert!(remotes.has("ovnfs/two"));
		let names: Vec<&str> = read.iter().map(|c| c.name.as_str()).collect();
		assert_eq!(names, ["one"]);

		f.daemon(false);
		assert!(checkouts.moved(&f.repo));
		assert!(checkouts.read(&f.repo, &f.common()).1.is_empty());
	}

	#[test]
	fn a_checkout_is_read_again_only_once_ovnfs_says_it_was_touched() {
		let f = Fixture::new("touched");
		let path = f.checkout("agent");
		f.checkout("idle");
		let mut checkouts = f.checkouts();
		assert!(!checkouts.moved(&f.repo), "nothing was read yet");
		checkouts.read(&f.repo, &f.common());
		assert!(!checkouts.moved(&f.repo));

		// An edit ovnfs has not reported yet is not looked for.
		fs::write(path.join("a.txt"), "edited\n").unwrap();
		f.set_changed("agent", &["a.txt"]);
		assert!(!checkouts.moved(&f.repo));
		f.touch("agent");
		assert!(checkouts.moved(&f.repo));
		assert!(checkouts.moved(&f.repo), "until the next read");
		let changes: Vec<usize> = checkouts
			.read(&f.repo, &f.common())
			.1
			.iter()
			.map(|c| c.changes)
			.collect();
		assert_eq!(changes, [1, 0]);
		assert!(!checkouts.moved(&f.repo));

		// Touched, yet reading the same: a build writing ignored files.
		f.touch("agent");
		assert!(!checkouts.moved(&f.repo));

		let made = commit(&path, "a.txt", "committed\n");
		f.touch("agent");
		assert!(checkouts.moved(&f.repo));
		let read = checkouts.read(&f.repo, &f.common()).1;
		assert_eq!((read[0].head.as_deref(), read[0].changes), (Some(made.as_str()), 0));
	}

	fn wait_for_counts(checkouts: &Checkouts) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while !checkouts.counted_all() {
			assert!(Instant::now() < deadline, "the count never finished");
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn background_counts_reach_every_checkout_across_batches() {
		let f = Fixture::new("batches");
		for i in 0..=COUNTED_WORKTREES {
			let name = format!("task{i}");
			let path = f.checkout(&name);
			fs::write(path.join("a.txt"), "edited\n").unwrap();
			f.set_changed(&name, &["a.txt"]);
		}
		let mut checkouts = f.background(|| {});
		checkouts.read(&f.repo, &f.common());
		wait_for_counts(&checkouts);
		let rows = checkouts.read(&f.repo, &f.common()).1;
		assert_eq!(rows.len(), COUNTED_WORKTREES + 1);
		assert!(rows.iter().all(|w| w.changes == 1));
	}

	/// Stop at each changed batch so tests can control the next refresh.
	fn paused_counter(f: &Fixture) -> (Checkouts, flume::Receiver<()>, flume::Sender<()>) {
		let (done, next) = flume::bounded(1);
		let (resume, paused) = flume::bounded(0);
		let checkouts = f.background(move || {
			let _ = done.send(());
			let _ = paused.recv_timeout(TIMEOUT);
		});
		(checkouts, next, resume)
	}

	#[test]
	fn repeated_edits_cannot_starve_an_earlier_batch() {
		let f = Fixture::new("fair");
		let active = f.checkout("active");
		fs::write(active.join("a.txt"), "edit\n").unwrap();
		f.set_changed("active", &["a.txt"]);
		let (mut checkouts, next, resume) = paused_counter(&f);
		let read = |c: &mut Checkouts| c.read(&f.repo, &f.common()).1;
		read(&mut checkouts);
		next.recv_timeout(TIMEOUT).unwrap();
		read(&mut checkouts);
		for i in 0..COUNTED_WORKTREES {
			let name = format!("other{i}");
			let path = f.checkout(&name);
			fs::write(path.join("a.txt"), "edit\n").unwrap();
			f.set_changed(&name, &["a.txt"]);
		}
		// Queue one recheck alongside the new mounts, then another while
		// the worker is publishing the first.
		let mut rows = Vec::new();
		for paths in [&[][..], &["a.txt"][..]] {
			f.set_changed("active", paths);
			f.touch("active");
			read(&mut checkouts);
			resume.send_timeout((), TIMEOUT).unwrap();
			next.recv_timeout(TIMEOUT).unwrap();
			rows = read(&mut checkouts);
		}
		drop(resume);
		wait_for_counts(&checkouts);
		let others = rows.iter().filter(|w| w.name != "active" && w.changes == 1);
		assert_eq!(others.count(), COUNTED_WORKTREES);
	}

	#[test]
	fn unstamped_head_refreshes_even_while_background_counts_are_pending() {
		let f = Fixture::new("unstamped-head");
		let path = f.checkout("agent");
		f.unstamped(&path, false);
		let (mut c, next, resume) = paused_counter(&f);
		let (remotes, _) = c.read(&f.repo, &f.common());
		wait_for_counts(&c); // Zero changes did not wake the worker.
		let first = commit(&path, "a.txt", "two\n");
		fs::write(path.join("a.txt"), "edit\n").unwrap();
		f.set_changed("agent", &["a.txt"]);
		let now = Instant::now() + UNSTAMPED_REFRESH;
		c.update(&f.repo, &remotes, now);
		assert_eq!(c.entries[0].worktree.head.as_ref(), Some(&first));
		next.recv_timeout(TIMEOUT).unwrap();
		// Keep the counter paused after publishing the edit. The next
		// probe stays queued while another HEAD change comes due.
		c.update(&f.repo, &remotes, now + UNSTAMPED_REFRESH);
		assert_eq!(c.entries[0].worktree.changes, 1);
		let second = commit(&path, "a.txt", "three\n");
		c.update(&f.repo, &remotes, now + 2 * UNSTAMPED_REFRESH);
		assert_eq!(c.entries[0].worktree.head.as_ref(), Some(&second));
		drop(resume);
		wait_for_counts(&c);
		assert_eq!(c.read(&f.repo, &f.common()).1[0].changes, 0);
	}

	#[test]
	fn dropping_checkouts_after_the_priority_batch_cancels_the_rest() {
		let f = Fixture::new("cancel");
		let edit = |name: &str| {
			let path = f.checkout(name);
			fs::write(path.join("a.txt"), "edit\n").unwrap();
			f.set_changed(name, &["a.txt"]);
		};
		for i in 0..COUNTED_WORKTREES {
			edit(&format!("early{i}"));
		}
		edit("last");
		f.dirty("last");
		let (mut c, next, resume) = paused_counter(&f);
		c.read(&f.repo, &f.common());
		next.recv_timeout(TIMEOUT).unwrap();
		let rows = c.read(&f.repo, &f.common()).1;
		assert_eq!(rows.iter().filter(|w| w.changes > 0).count(), 1);
		assert_eq!(rows.last().unwrap().changes, 1);
		drop(c);
		drop(resume);
		assert_eq!(next.recv_timeout(TIMEOUT), Err(flume::RecvTimeoutError::Disconnected));
	}

	#[test]
	fn missing_touched_does_not_rescan_on_every_poll() {
		let f = Fixture::new("unstamped");
		let path = f.checkout("agent");
		f.unstamped(&path, false);
		let mut checkouts = f.checkouts();
		let (remotes, _) = checkouts.read(&f.repo, &f.common());
		fs::write(path.join("a.txt"), "edit\n").unwrap();
		f.set_changed("agent", &["a.txt"]);
		assert!(!checkouts.moved(&f.repo));
		f.unstamped(&path, true);
		assert!(checkouts.moved(&f.repo));
		assert_eq!(checkouts.read(&f.repo, &f.common()).1[0].changes, 1);

		f.set_changed("agent", &[]);
		checkouts.update(&f.repo, &remotes, Instant::now() + UNSTAMPED_REFRESH);
		assert_eq!(checkouts.entries[0].worktree.changes, 0);
	}

	#[test]
	fn a_background_count_lands_after_the_read_and_asks_again_only_when_it_differs() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		let f = Fixture::new("background");
		let path = f.checkout("agent");
		fs::write(path.join("a.txt"), "edited\n").unwrap();
		f.set_changed("agent", &["a.txt"]);
		let landed = Arc::new(AtomicUsize::new(0));
		let calls = Arc::clone(&landed);
		let mut checkouts = f.background(move || {
			calls.fetch_add(1, Ordering::SeqCst);
		});
		let wait_for = |n: usize| {
			let deadline = Instant::now() + Duration::from_secs(10);
			while landed.load(Ordering::SeqCst) < n {
				assert!(Instant::now() < deadline, "no count landed");
				thread::sleep(Duration::from_millis(5));
			}
		};

		let first = checkouts.read(&f.repo, &f.common()).1;
		assert_eq!(first[0].changes, 0, "the read does not wait for the count");
		wait_for(1);
		assert!(checkouts.moved(&f.repo));
		assert_eq!(checkouts.read(&f.repo, &f.common()).1[0].changes, 1);

		// Touched, counting the same: no new read is asked for.
		f.touch("agent");
		assert!(!checkouts.moved(&f.repo));
		wait_for_counts(&checkouts);
		assert_eq!(landed.load(Ordering::SeqCst), 1);

		// Touched with a second change: the last count shows until the new
		// one lands different.
		fs::write(path.join("new.txt"), "new\n").unwrap();
		f.set_changed("agent", &["a.txt", "new.txt"]);
		f.touch("agent");
		assert!(!checkouts.moved(&f.repo));
		wait_for(2);
		assert!(checkouts.moved(&f.repo));
		assert_eq!(checkouts.read(&f.repo, &f.common()).1[0].changes, 2);
	}

	#[test]
	fn remotes_come_from_ovnfs_file_alone() {
		let f = Fixture::new("remotes");
		git(&f.repo.root, &["remote", "add", "ovnfs/mine", "https://example.com/mine.git"]);
		assert_eq!(Remotes::read(&f.repo, &f.common()), Remotes::default());

		f.checkout("b");
		f.checkout("a");
		let remotes = Remotes::read(&f.repo, &f.common());
		let names: Vec<&str> = remotes.0.iter().map(|r| r.name.as_str()).collect();
		assert_eq!(names, ["a", "b"]);
		assert!(remotes.has("ovnfs/a") && !remotes.has("ovnfs/mine") && !remotes.has("a"));
		assert!(remotes.track("refs/remotes/ovnfs/a/HEAD"));
		assert!(!remotes.track("refs/remotes/ovnfs/mine/main"));
		assert!(!remotes.track("refs/remotes/ovnfs/ab/HEAD"));
		assert!(!remotes.track("refs/heads/ovnfs/a/HEAD"));
	}

	#[test]
	fn many_changed_paths_are_counted_across_several_status_calls() {
		let f = Fixture::new("many");
		let path = f.checkout("agent");
		// Long names: past one command line's worth of pathspecs.
		let names: Vec<String> = (0..300)
			.map(|i| format!("{}-{i}.txt", "n".repeat(120)))
			.collect();
		assert!(names.iter().map(String::len).sum::<usize>() > ARGS_BYTES);
		for name in &names {
			fs::write(path.join(name), "x\n").unwrap();
		}
		let there = Repo { root: path, config: f.repo.config.clone() };
		assert_eq!(changes(&there, &names), names.len());
	}
}

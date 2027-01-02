//! The [`Worker`]: one `git-worker` thread per repository on this machine.
//! Native only ([`crate::IN_PROCESS`]).

use std::{
	cmp::Reverse,
	collections::VecDeque,
	mem::Discriminant,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant, SystemTime},
};

use parking_lot::{Condvar, Mutex};
use stencil_files::watch::RepoWatch;
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Builder, Qos};

use super::{Engine, Event, Job, Peeked};
use crate::{
	Repo, ai, ai_stage, asset, cache, diff, merge,
	model::{DiffCounts, DiffRequest, Oid, RefVisibility},
	ops, ovnfs, read, redact, stream,
};

/// Commits in a file's history.
const FILE_HISTORY_LIMIT: usize = 2_000;

/// Patch bytes handed to AI prompts.
const PATCH_BYTES: usize = 120_000;

/// Results waiting for the UI, oldest first, with their tickets.
type Inbox = Arc<Mutex<VecDeque<(u64, Event)>>>;

/// Jobs waiting for the thread.
#[derive(Default)]
struct Pending {
	/// Queued jobs with their tickets, oldest first.
	jobs:   VecDeque<(u64, Job)>,
	/// One status read per dirty root, behind interactive work.
	linked: VecDeque<PathBuf>,
	/// The [`Worker`] was dropped: the thread exits.
	closed: bool,
}

impl Pending {
	/// Queues `job`, dropping queued older jobs it supersedes.
	fn push(&mut self, ticket: u64, job: Job) {
		if let Some(kind) = superseding(&job) {
			self
				.jobs
				.retain(|(_, queued)| superseding(queued) != Some(kind));
		}
		self.jobs.push_back((ticket, job));
	}

	/// The next job: the first [`Lane::Read`] queued before any
	/// [`Lane::Barrier`] (a diff waits for no refresh or snapshot), else the
	/// oldest. A run of queued refreshes comes out as one carrying the
	/// highest ticket, so the worker's own ([`OWN_TICKET`]) never stands in
	/// for one a view waits on.
	fn pop(&mut self) -> Option<(u64, Job)> {
		let read = self
			.jobs
			.iter()
			.take_while(|(_, job)| lane(job) != Lane::Barrier)
			.position(|(_, job)| lane(job) == Lane::Read);
		if let Some(at) = read {
			return self.jobs.remove(at);
		}
		let (mut ticket, job) = self.jobs.pop_front()?;
		if job == Job::Refresh {
			while let Some((next, _)) = self
				.jobs
				.pop_front_if(|(_, job)| matches!(job, Job::Refresh))
			{
				ticket = ticket.max(next);
			}
		}
		Some((ticket, job))
	}
}

/// The worker's own refreshes and linked counts have no waiting view.
const OWN_TICKET: u64 = 0;

/// How [`Pending::pop`] orders a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
	/// A read someone waits to see: runs before queued background jobs.
	Read,
	/// Whole-repository reads and work nobody watches finish: queue order.
	Background,
	/// Changes what later jobs read: nothing moves past it.
	Barrier,
}

/// `job`'s [`Lane`].
const fn lane(job: &Job) -> Lane {
	match job {
		Job::Detail { .. }
		| Job::Range { .. }
		| Job::Batch { .. }
		| Job::Review(_)
		| Job::Diff(_)
		| Job::Peek(_)
		| Job::File(_)
		| Job::WholeSides(_)
		| Job::FileHistory { .. }
		| Job::Blame { .. }
		| Job::HeadMessage
		| Job::Blob { .. }
		| Job::RebasePlan { .. }
		| Job::MergeConflict { .. } => Lane::Read,
		Job::Open
		| Job::Snapshot { .. }
		| Job::Refresh
		| Job::Patch { .. }
		| Job::RepoPrefs
		| Job::StageUnits { .. }
		| Job::CommitStats { .. }
		| Job::VerifySignature { .. } => Lane::Background,
		Job::Op(_)
		| Job::OpWithAuth { .. }
		| Job::Configure(_)
		| Job::SetFileEncoding { .. }
		| Job::SetVisibility(_) => Lane::Barrier,
	}
}

/// The kind of a job only its newest queued instance matters for.
fn superseding(job: &Job) -> Option<Discriminant<Job>> {
	matches!(
		job,
		Job::Diff(_)
			| Job::Detail { .. }
			| Job::File(_)
			| Job::WholeSides(_)
			| Job::Blame { .. }
			| Job::SetVisibility(_)
			| Job::RebasePlan { .. }
			| Job::MergeConflict { .. }
			| Job::VerifySignature { .. }
	)
	.then(|| std::mem::discriminant(job))
}

/// The job queue shared with the thread.
#[derive(Default)]
struct Queue {
	/// Pending jobs.
	pending: Mutex<Pending>,
	/// Signalled when a job is queued or the worker closes.
	ready:   Condvar,
}

/// Maximum queued [`Job::CommitStats`] batches kept in [`StatsPending`];
/// when full, the oldest queued batch is dropped so fast scrolling always
/// serves the current visible viewport first (LIFO).
const MAX_QUEUED_STATS_BATCHES: usize = 6;

/// One background utility task executed on the lazy `git-stats` thread.
enum UtilityJob {
	/// Latest-wins GPG/SSH signature check (higher priority than diffstats).
	VerifySignature { ticket: u64, repo: Repo, id: Oid },
	/// Per-commit `--numstat` diffstats batch (served LIFO).
	CommitStats { ticket: u64, repo: Repo, ids: Vec<Oid> },
}

/// Pending background utility work processed on the dedicated low-priority
/// `git-stats` thread so bulk `--numstat` walks and `gpg`/`ssh-keygen`
/// signature checks never stall interactive `Lane::Read` (`Job::Detail`,
/// `Job::Diff`, `Job::File`) or `Lane::Barrier` (`Job::Op`) jobs on
/// `git-worker`.
#[derive(Default)]
struct StatsPending {
	/// Latest-wins pending signature verification `(ticket, repo, id)`,
	/// served ahead of diffstats batches.
	verify_sig: Option<(u64, Repo, Oid)>,
	/// Queued `(ticket, repo, ids)` diffstats batches served in LIFO order
	/// and capped at [`MAX_QUEUED_STATS_BATCHES`].
	jobs:       VecDeque<(u64, Repo, Vec<Oid>)>,
	/// The [`Worker`] was dropped: the background utility thread exits.
	closed:     bool,
	/// Whether the lazy `git-stats` thread has been spawned.
	spawned:    bool,
}

impl StatsPending {
	/// Queues a diffstats batch, returning any oldest queued tickets evicted to
	/// stay within [`MAX_QUEUED_STATS_BATCHES`].
	fn push_stats(&mut self, ticket: u64, repo: Repo, ids: Vec<Oid>) -> Vec<u64> {
		let mut evicted = Vec::new();
		while self.jobs.len() >= MAX_QUEUED_STATS_BATCHES {
			if let Some((old_ticket, ..)) = self.jobs.pop_front() {
				evicted.push(old_ticket);
			}
		}
		self.jobs.push_back((ticket, repo, ids));
		evicted
	}

	/// Queues a signature check, superseding any older pending check.
	fn push_verify_sig(&mut self, ticket: u64, repo: Repo, id: Oid) {
		self.verify_sig = Some((ticket, repo, id));
	}

	/// Pops the next utility job: pending signature verification first, else
	/// the most recently queued diffstats batch (LIFO).
	fn pop_next(&mut self) -> Option<UtilityJob> {
		if let Some((ticket, repo, id)) = self.verify_sig.take() {
			return Some(UtilityJob::VerifySignature { ticket, repo, id });
		}
		self
			.jobs
			.pop_back()
			.map(|(ticket, repo, ids)| UtilityJob::CommitStats { ticket, repo, ids })
	}
}

/// Queue shared with the lazy `git-stats` background thread.
#[derive(Default)]
struct StatsQueue {
	pending: Mutex<StatsPending>,
	ready:   Condvar,
}

/// Single-active latest-wins slot for off-thread `Job::Blame` execution.
///
/// At most one `git blame` runs per repository at a time on the utility pool,
/// keeping `git-worker` unblocked while preventing rapid stepping from spawning
/// a pileup of concurrent `git blame` subprocesses.
#[derive(Default)]
struct BlameSlot {
	latest_ticket: u64,
	pending:       Option<(u64, Repo, String, crate::model::Rev)>,
	running:       bool,
	closed:        bool,
}

/// Resets [`BlameSlot::running`] if the utility-pool task unwinds via panic.
struct BlameRunningGuard {
	slot:  Arc<Mutex<BlameSlot>>,
	armed: bool,
}

impl Drop for BlameRunningGuard {
	fn drop(&mut self) {
		if self.armed {
			self.slot.lock().running = false;
		}
	}
}

/// Handle to one repository's git thread; dropping it stops the thread
/// after its current job.
pub struct Worker {
	/// Jobs for the thread.
	queue:      Arc<Queue>,
	/// Background diffstats queue (stopped alongside `queue` on drop).
	stats:      Arc<StatsQueue>,
	/// Latest-wins off-thread blame slot; marked closed on drop.
	blame_slot: Arc<Mutex<BlameSlot>>,
	/// Events for the UI.
	inbox:      Inbox,
	/// The last ticket handed out.
	next:       AtomicU64,
}

impl Worker {
	/// Spawns the thread for `repo`, its snapshots reading `limit` commits
	/// until a [`Job::Snapshot`] says otherwise ([`DEFAULT_LIMIT`] for a
	/// new view; a remote engine reopened after a reconnect keeps the
	/// history its view paged in); `wake` runs on the worker thread after
	/// each queued event.
	pub fn spawn(
		repo: Repo,
		cache_dir: Option<PathBuf>,
		limit: usize,
		visibility: RefVisibility,
		wake: stencil_thread::Wake,
	) -> Self {
		let queue = Arc::new(Queue::default());
		let stats = Arc::new(StatsQueue::default());
		let blame_slot = Arc::new(Mutex::new(BlameSlot::default()));
		let inbox = Inbox::default();
		let own = Arc::downgrade(&queue);
		let mut runner = Runner {
			repo,
			queue: Arc::clone(&queue),
			stats: Arc::clone(&stats),
			cache: cache_dir.map(cache::Writer::new),
			limit: limit.max(1),
			visibility,
			refs_sig: None,
			commit_template_path: None,
			linked: HashMap::default(),
			scanned: Instant::now(),
			// A count that lands different reads the repository again.
			checkouts: ovnfs::Checkouts::background(move || {
				if let Some(queue) = own.upgrade() {
					queue.pending.lock().push(OWN_TICKET, Job::Refresh);
					queue.ready.notify_one();
				}
			}),
			blame_slot: Arc::clone(&blame_slot),
			inbox: Arc::clone(&inbox),
			wake,
			file_encodings: HashMap::default(),
		};
		Builder::new("git-worker", Qos::User)
			.spawn(move || {
				let _exit = ExitLog;
				tracing::debug!(root = %runner.repo.root.display(), "git worker started");
				runner.serve();
			})
			.expect("spawn the git-worker thread");
		Self { queue, stats, blame_slot, inbox, next: AtomicU64::new(0) }
	}

	/// Queues `job`; returns its ticket (monotonic, per worker). Events carry
	/// their job's ticket.
	pub fn submit(&self, job: Job) -> u64 {
		let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
		self.submit_with(ticket, job);
		ticket
	}

	/// Queues `job` under `ticket`, which its events carry: the tickets of a
	/// remote host's engine ([`Engine`]) are numbered where it is used.
	pub fn submit_with(&self, ticket: u64, job: Job) {
		self.queue.pending.lock().push(ticket, job);
		self.queue.ready.notify_one();
	}

	/// Takes every queued event, oldest first.
	pub fn drain(&self) -> Vec<(u64, Event)> {
		self.inbox.lock().drain(..).collect()
	}
}

impl Engine for Worker {
	fn submit(&self, job: Job) -> u64 {
		Self::submit(self, job)
	}

	fn drain(&self) -> Vec<(u64, Event)> {
		Self::drain(self)
	}
}

/// Logs the worker thread's end: a stop when its [`Worker`] was dropped, an
/// error when a panic unwinds out of a job.
struct ExitLog;

impl Drop for ExitLog {
	fn drop(&mut self) {
		if std::thread::panicking() {
			tracing::error!("git worker died from a panic; the repository stops updating");
		} else {
			tracing::debug!("git worker stopped");
		}
	}
}

/// Whether `op` changes repository metadata that `refs_signature` alone does
/// not cover (shallow boundaries, submodule status, remote URLs, stash reflog
/// messages, worktree list), requiring a full snapshot refresh afterwards.
const fn forces_snapshot(op: &ops::Op) -> bool {
	matches!(
		op,
		ops::Op::Deepen(_)
			| ops::Op::Unshallow
			| ops::Op::SubmoduleAdd { .. }
			| ops::Op::SubmoduleInit(_)
			| ops::Op::SubmoduleUpdate { .. }
			| ops::Op::SubmoduleSync(_)
			| ops::Op::SubmoduleDiscard(_)
			| ops::Op::SubmoduleRemove(_)
			| ops::Op::SubmoduleEditUrl { .. }
			| ops::Op::EditRemote { .. }
			| ops::Op::EditStashMessage { .. }
			| ops::Op::WorktreeRemoveWithBranch { .. }
	)
}

/// Whether `op` can rewrite or deepen immutable commit history so cached
/// `COMMIT:*` blame entries must also be discarded.
const fn invalidates_immutable_blame(op: &ops::Op) -> bool {
	matches!(op, ops::Op::Maintenance | ops::Op::Unshallow | ops::Op::Deepen(_))
}

/// The name of `job`'s kind, for logs (its fields hold paths and ids).
const fn kind(job: &Job) -> &'static str {
	match job {
		Job::Open => "open",
		Job::Snapshot { .. } => "snapshot",
		Job::Refresh => "refresh",
		Job::Detail { .. } => "detail",
		Job::Range { .. } => "range",
		Job::Batch { .. } => "batch",
		Job::Review(_) => "review",
		Job::Diff(_) => "diff",
		Job::Peek(_) => "peek",
		Job::File(_) => "file",
		Job::WholeSides(_) => "whole_sides",
		Job::FileHistory { .. } => "file_history",
		Job::Blame { .. } => "blame",
		Job::Patch { .. } => "patch",
		Job::HeadMessage => "head_message",
		Job::RepoPrefs => "repo_prefs",
		Job::Op(_) | Job::OpWithAuth { .. } => "op",
		Job::Configure(_) => "configure",
		Job::SetFileEncoding { .. } => "set_file_encoding",
		Job::SetVisibility(_) => "set_visibility",
		Job::StageUnits { .. } => "stage_units",
		Job::Blob { .. } => "blob",
		Job::CommitStats { .. } => "commit_stats",
		Job::RebasePlan { .. } => "rebase_plan",
		Job::MergeConflict { .. } => "merge_conflict",
		Job::VerifySignature { .. } => "verify_signature",
	}
}

impl Drop for Worker {
	fn drop(&mut self) {
		{
			let mut slot = self.blame_slot.lock();
			slot.closed = true;
			slot.pending = None;
		}
		self.queue.pending.lock().closed = true;
		self.queue.ready.notify_one();
		self.stats.pending.lock().closed = true;
		self.stats.ready.notify_one();
	}
}

/// The most linked worktrees watched and recounted every 30 s. A watch
/// holds a thread (on Linux an inotify instance too) and a count runs
/// `git status`, so a repository with hundreds of them (one per agent task)
/// would keep the machine busy; the rest are counted on a full read only.
pub const WATCHED_WORKTREES: usize = 16;

/// Last known count and its directory watch, kept across history reads.
#[derive(Default)]
struct Linked {
	changes:     usize,
	diff_counts: DiffCounts,
	/// Among the [`WATCHED_WORKTREES`] most recently active ([`activity`]).
	watched:     bool,
	watch:       Option<RepoWatch>,
}

/// When the linked worktree at `root` last saw git activity: the newer of
/// its admin directory's `index` and `HEAD` (staging, commits, checkouts,
/// a shell prompt's `git status`). Counts here take no index lock, so they
/// move neither.
fn activity(root: &Path) -> Option<SystemTime> {
	let gitfile = std::fs::read_to_string(root.join(".git")).ok()?;
	let admin = root.join(gitfile.lines().next()?.strip_prefix("gitdir: ")?);
	["index", "HEAD"]
		.into_iter()
		.filter_map(|name| {
			std::fs::metadata(admin.join(name))
				.and_then(|m| m.modified())
				.ok()
		})
		.max()
}

/// Only an open without a cache needs an intermediate graph.
enum Paint {
	HistoryFirst,
	Complete,
}

/// The git thread's state.
struct Runner {
	/// The repository and call settings.
	repo:                 Repo,
	/// The job queue (a newer diff cancels a streaming one).
	queue:                Arc<Queue>,
	/// Background diffstats queue (offloaded to `git-stats` thread).
	stats:                Arc<StatsQueue>,
	/// Where snapshots are cached, if anywhere.
	cache:                Option<cache::Writer>,
	/// Commits per snapshot.
	limit:                usize,
	/// Active graph ref visibility and pinned-branch state.
	visibility:           RefVisibility,
	/// The refs digest of the last real snapshot.
	refs_sig:             Option<u64>,
	/// Configured `commit.template` path from the last real snapshot.
	commit_template_path: Option<String>,
	/// The counted linked worktrees of the last complete snapshot.
	linked:               HashMap<PathBuf, Linked>,
	/// Last sweep of the watched ones, for missed events and indexes
	/// outside their roots.
	scanned:              Instant,
	/// The repository's ovnfs checkouts as the last real snapshot read them.
	checkouts:            ovnfs::Checkouts,
	/// Single-active latest-wins slot for off-thread `Job::Blame` runs.
	blame_slot:           Arc<Mutex<BlameSlot>>,
	/// Events for the UI.
	inbox:                Inbox,
	/// Tells the UI to drain.
	wake:                 stencil_thread::Wake,
	/// Per-file text encoding overrides (`Job::SetFileEncoding`).
	file_encodings:       HashMap<String, crate::Encoding>,
}

impl Runner {
	/// Count one tree at a time, yielding to new jobs between trees.
	fn serve(&mut self) {
		loop {
			let mut pending = self.queue.pending.lock();
			if pending.closed {
				let mut slot = self.blame_slot.lock();
				slot.closed = true;
				slot.pending = None;
				return;
			}
			if let Some((ticket, job)) = pending.pop() {
				drop(pending);
				self.run(ticket, job);
			} else if let Some(path) = pending.linked.pop_front() {
				drop(pending);
				self.count(path);
			} else {
				self.queue.ready.wait(&mut pending);
			}
		}
	}

	fn count(&mut self, path: PathBuf) {
		let Some(tree) = self.linked.get_mut(&path) else {
			return;
		};
		if tree.watched && tree.watch.is_none() {
			let queue = Arc::downgrade(&self.queue);
			let root = path.clone();
			// Attach before reading: edits during status request one more pass.
			// The watch matches the OS's real paths; the listed root may not be
			// one.
			tree.watch = std::fs::canonicalize(&path)
				.and_then(|real| {
					RepoWatch::worktree(&real, Duration::from_millis(150), move || {
						if let Some(queue) = queue.upgrade() {
							let mut pending = queue.pending.lock();
							if !pending.linked.contains(&root) {
								pending.linked.push_back(root.clone());
								queue.ready.notify_one();
							}
						}
					})
				})
				.ok();
		}
		let (changes, diff_counts) = read::worktree_counts(&self.repo, &path);
		if changes != tree.changes || diff_counts != tree.diff_counts {
			tree.changes = changes;
			tree.diff_counts = diff_counts;
			self.emit(OWN_TICKET, Event::Worktree { path, changes, diff_counts });
		}
	}

	/// Watches the [`WATCHED_WORKTREES`] most recently active linked
	/// worktrees and drops the others' watches.
	fn rank(&mut self) {
		if self.linked.len() <= WATCHED_WORKTREES {
			for tree in self.linked.values_mut() {
				tree.watched = true;
			}
			return;
		}
		let mut order: Vec<(Option<SystemTime>, &PathBuf)> = self
			.linked
			.keys()
			.map(|path| (activity(path), path))
			.collect();
		order.sort_unstable_by_key(|&(time, _)| Reverse(time));
		let watched: HashSet<PathBuf> = order
			.into_iter()
			.take(WATCHED_WORKTREES)
			.map(|(_, path)| path.clone())
			.collect();
		for (path, tree) in &mut self.linked {
			tree.watched = watched.contains(path);
			if !tree.watched {
				tree.watch = None;
			}
		}
	}

	/// Queues a count of the watched linked worktrees, then (`all`) the rest.
	fn sweep(&mut self, all: bool) {
		self.scanned = Instant::now();
		let mut pending = self.queue.pending.lock();
		pending.linked.clear();
		let watched = self.linked.iter().filter(|(_, tree)| tree.watched);
		pending.linked.extend(watched.map(|(path, _)| path.clone()));
		if all {
			let rest = self.linked.iter().filter(|(_, tree)| !tree.watched);
			pending.linked.extend(rest.map(|(path, _)| path.clone()));
		}
	}

	/// Runs one job.
	fn run(&mut self, ticket: u64, job: Job) {
		let _span = tracing::debug_span!("git_job", kind = kind(&job), ticket).entered();
		if let Job::Op(op) | Job::OpWithAuth { op, .. } = &job {
			tracing::debug!(kind = ops::kind(op), ticket, "git operation");
		} else {
			tracing::debug!(kind = kind(&job), ticket, "git job");
		}
		let repo = &self.repo;
		let event = match job {
			Job::Open => {
				let cached = (!self.visibility.is_filtered()).then(|| {
					self
						.cache
						.as_ref()
						.and_then(|cache| cache::load(cache.dir(), &repo.root))
				});
				let paint = if let Some(mut cached) = cached.flatten() {
					if self.visibility.pinned_branch.is_some() && !cached.commits.is_empty() {
						let pinned_oid = self
							.visibility
							.pinned_oid(&cached.head, &cached.branches, &cached.tags)
							.map(str::to_owned);
						cached.layout = crate::graph::layout_with_pin(
							&cached.commits,
							pinned_oid.as_deref(),
							cached.head.oid(),
						);
					}
					self.emit(ticket, Event::Snapshot(Box::new(cached)));
					Paint::Complete
				} else {
					Paint::HistoryFirst
				};
				return self.snapshot(ticket, paint);
			},
			Job::Snapshot { limit } => {
				self.limit = limit.max(1);
				return self.snapshot(ticket, Paint::Complete);
			},
			Job::Refresh => return self.refresh(ticket),
			Job::Op(op) => {
				let force_snapshot = forces_snapshot(&op);
				let invalidate_all_blame = invalidates_immutable_blame(&op);
				let result = ops::execute(repo, &op).map_err(|error| error.to_string());
				if invalidate_all_blame {
					crate::blame::shared_cache().invalidate_repo(&repo.root);
				} else {
					crate::blame::shared_cache().invalidate_mutable(&repo.root);
				}
				self.emit(ticket, Event::Done { op, result });
				if force_snapshot {
					return self.snapshot(ticket, Paint::Complete);
				}
				return self.refresh(ticket);
			},
			Job::OpWithAuth { op, auth } => {
				let force_snapshot = forces_snapshot(&op);
				let invalidate_all_blame = invalidates_immutable_blame(&op);
				let result =
					ops::execute_with_auth(repo, &op, Some(&auth)).map_err(|error| error.to_string());
				drop(auth);
				if invalidate_all_blame {
					crate::blame::shared_cache().invalidate_repo(&repo.root);
				} else {
					crate::blame::shared_cache().invalidate_mutable(&repo.root);
				}
				self.emit(ticket, Event::Done { op, result });
				if force_snapshot {
					return self.snapshot(ticket, Paint::Complete);
				}
				return self.refresh(ticket);
			},
			Job::Configure(config) => {
				self.repo.config = config;
				return;
			},
			Job::SetFileEncoding { path, encoding } => {
				match encoding {
					Some(enc) => {
						self.file_encodings.insert(path, enc);
					},
					None => {
						self.file_encodings.remove(&path);
					},
				}
				return;
			},
			Job::SetVisibility(visibility) => {
				self.visibility = *visibility;
				self.refs_sig = None;
				return self.snapshot(ticket, Paint::Complete);
			},
			Job::Detail { id, tree } => read::commit_detail(repo, &id, tree)
				.map(|detail| Event::Detail(Box::new(detail)))
				.map_err(|error| ("detail", error)),
			Job::Range { oldest, newest } => read::range_detail(repo, &oldest, &newest)
				.map(|range| Event::Range(Box::new(range)))
				.map_err(|error| ("range", error)),
			Job::Batch { ids } => read::batch_detail(repo, &ids)
				.map(|range| Event::Range(Box::new(range)))
				.map_err(|error| ("batch", error)),
			Job::Review(source) => read::review_detail(repo, source)
				.map(|review| Event::Review(Box::new(review)))
				.map_err(|error| ("review", error)),
			Job::Diff(request) => return self.diff(ticket, &request),
			Job::Peek(request) => {
				let repo = self.repo_for_path(&request.path);
				diff::diff(&repo, &request)
					.map(|doc| Event::Peek(Peeked::Doc(Box::new(doc))))
					.map_err(|error| ("peek", error))
			},
			Job::File(request) => {
				let repo = self.repo_for_path(&request.path);
				diff::whole(&repo, &request)
					.map(|doc| Event::File(Box::new(doc)))
					.map_err(|error| ("file", error))
			},
			Job::WholeSides(request) => {
				let repo = self.repo_for_path(&request.path);
				diff::whole_sides(&repo, &request)
					.map(|doc| Event::WholeSides(Box::new(doc)))
					.map_err(|error| ("whole sides", error))
			},
			Job::FileHistory { path } => read::file_history_detail(repo, &path, FILE_HISTORY_LIMIT)
				.map(|history| Event::FileHistory {
					path,
					commits: history.commits,
					changes: history.changes,
					paths: history.paths,
					has_more: history.has_more,
				})
				.map_err(|error| ("file history", error)),
			Job::Blame { path, rev } => {
				let should_spawn = {
					let mut slot = self.blame_slot.lock();
					if slot.closed {
						return;
					}
					slot.latest_ticket = ticket;
					slot.pending = Some((ticket, self.repo.clone(), path, rev));
					if slot.running {
						false
					} else {
						slot.running = true;
						true
					}
				};
				if should_spawn {
					let blame_slot = Arc::clone(&self.blame_slot);
					let inbox = Arc::clone(&self.inbox);
					let wake = self.wake.clone();
					stencil_thread::pool(Qos::Utility).spawn(move || {
						let mut guard = BlameRunningGuard { slot: Arc::clone(&blame_slot), armed: true };
						loop {
							let (ticket, repo, path, rev) = {
								let mut slot = blame_slot.lock();
								if slot.closed {
									slot.pending = None;
									slot.running = false;
									guard.armed = false;
									return;
								}
								let Some(next) = slot.pending.take() else {
									slot.running = false;
									guard.armed = false;
									return;
								};
								if next.0 != slot.latest_ticket {
									continue;
								}
								next
							};
							let event = match crate::blame::cached_blame_at(&repo, &path, &rev) {
								Ok(blame) => Event::Blame { path, rev, blame: Box::new((*blame).clone()) },
								Err(error) => {
									let error = error.to_string();
									tracing::warn!(what = "blame", ticket, error = %redact(&error), "git read failed");
									Event::Failed { what: "blame".into(), error }
								},
							};
							let deliver = {
								let slot = blame_slot.lock();
								!slot.closed && slot.latest_ticket == ticket
							};
							if deliver {
								inbox.lock().push_back((ticket, event));
								wake.wake();
							}
						}
					});
				}
				return;
			},
			Job::Patch { scope, agents } => read::patch(repo, &scope, PATCH_BYTES)
				.map(|text| {
					// One byte over the prompt's limit, so the prompt marks the cut.
					let agents = agents
						.then(|| read::agents_md(repo, ai::MAX_AGENTS_MD + 1))
						.flatten();
					Event::Patch { scope, text, agents }
				})
				.map_err(|error| ("patch", error)),
			Job::HeadMessage => read::head_message(repo)
				.map(|(subject, body)| Event::HeadMessage { subject, body })
				.map_err(|error| ("head message", error)),
			Job::RepoPrefs => read::repo_prefs(repo)
				.map(Event::RepoPrefs)
				.map_err(|error| ("repository preferences", error)),
			Job::StageUnits { tracked, untracked } => {
				let units = ai_stage::read_units(repo, &tracked, &untracked);
				return self.emit(ticket, Event::StageUnits(units));
			},
			Job::Blob { spec } => {
				let blob = asset::blob(repo, &spec);
				return self.emit(ticket, Event::Blob { spec, blob });
			},
			Job::CommitStats { ids } => {
				self.dispatch_commit_stats(ticket, ids);
				return;
			},
			Job::RebasePlan { mode, base, shas } => {
				let steps = match mode {
					crate::rebase::RebaseMode::CherryPick => read::cherry_pick_steps(repo, &shas),
					crate::rebase::RebaseMode::Rebase => read::rebase_steps(repo, base.as_deref()),
				}
				.map_err(|error| error.to_string());
				return self.emit(ticket, Event::RebasePlan(steps));
			},
			Job::MergeConflict { path } => merge::read_conflict(repo, &path)
				.map(|doc| Event::MergeConflict(Box::new(doc)))
				.map_err(|error| ("merge conflict", error)),
			Job::VerifySignature { id } => {
				self.dispatch_verify_signature(ticket, id);
				return;
			},
		};
		let event = event.unwrap_or_else(|(what, error)| Event::Failed {
			what:  what.into(),
			error: error.to_string(),
		});
		self.emit(ticket, event);
	}

	/// A cold open publishes one bounded graph before the status scans.
	/// Only the complete read advances the refresh signature and disk cache.
	fn snapshot(&mut self, ticket: u64, paint: Paint) {
		let graph = read::graph_in(&self.repo, self.limit, &self.visibility, &mut self.checkouts);
		let result = graph.and_then(|mut read| {
			if matches!(paint, Paint::HistoryFirst) && !read.snapshot.commits.is_empty() {
				let preview = cache::trimmed(&read.snapshot);
				self.emit(ticket, Event::Snapshot(Box::new(preview)));
			}
			let template_config = read.template_config.clone();
			let count = std::mem::take(&mut read.count);
			read
				.finish()
				.map(|snapshot| (snapshot, count, template_config))
		});
		let (mut snapshot, count, template_config) = match result {
			Ok(snapshot) => snapshot,
			Err(error) => {
				let error = error.to_string();
				return self.emit(ticket, Event::Failed { what: "snapshot".into(), error });
			},
		};
		self.commit_template_path = template_config;
		let mut old = std::mem::take(&mut self.linked);
		for i in count {
			let tree = &mut snapshot.worktrees[i];
			let linked = old.remove(&tree.path).unwrap_or_default();
			tree.changes = linked.changes;
			tree.diff_counts = linked.diff_counts;
			self.linked.insert(tree.path.clone(), linked);
		}
		self.rank();
		self.sweep(true);
		self.refs_sig = Some(snapshot.refs_sig);
		if !self.visibility.is_filtered()
			&& let Some(cache) = &self.cache
		{
			cache.store(&snapshot);
		}
		self.emit(ticket, Event::Snapshot(Box::new(snapshot)));
	}

	/// Status alone when neither a ref nor an ovnfs checkout moved since the
	/// last snapshot, else a new snapshot.
	fn refresh(&mut self, ticket: u64) {
		match read::refs_signature(&self.repo) {
			Ok(sig) if self.refs_sig == Some(sig) && !self.checkouts.moved(&self.repo) => {
				if !self.linked.is_empty()
					&& self.scanned.elapsed() >= Duration::from_secs(30)
					&& self.queue.pending.lock().linked.is_empty()
				{
					self.rank();
					self.sweep(false);
				}
				let event =
					match read::status_with_template(&self.repo, self.commit_template_path.as_deref()) {
						Ok((working, operation, commit_template)) => {
							Event::Status { working, operation, commit_template }
						},
						Err(error) => Event::Failed { what: "status".into(), error: error.to_string() },
					};
				self.emit(ticket, event);
			},
			Ok(_) => self.snapshot(ticket, Paint::Complete),
			Err(error) => {
				self.emit(ticket, Event::Failed { what: "refresh".into(), error: error.to_string() });
			},
		}
	}

	/// A [`Repo`] handle with any per-file encoding override applied for `path`.
	fn repo_for_path(&self, path: &str) -> Repo {
		let mut repo = self.repo.clone();
		if let Some(&encoding) = self.file_encodings.get(path) {
			repo.config.encoding = encoding;
		}
		repo
	}

	/// Streams a diff: progress events, then the doc (nothing once a newer
	/// diff is queued or the worker closed).
	fn diff(&self, ticket: u64, request: &DiffRequest) {
		let queue = &self.queue;
		let superseded = || {
			let pending = queue.pending.lock();
			pending.closed
				|| pending
					.jobs
					.iter()
					.any(|(_, job)| matches!(job, Job::Diff(_)))
		};
		let repo = self.repo_for_path(&request.path);
		let mut progress = |update| self.emit(ticket, Event::DiffStream(Box::new(update)));
		let event = match stream::diff(&repo, request, &superseded, &mut progress) {
			Ok(Some(doc)) => Event::Diff(Box::new(doc)),
			Ok(None) => return,
			Err(error) => Event::Failed { what: "diff".into(), error: error.to_string() },
		};
		self.emit(ticket, event);
	}

	/// Queues `event` for the UI and wakes it.
	fn emit(&self, ticket: u64, event: Event) {
		match &event {
			Event::Failed { what, error } => {
				tracing::warn!(what = %what, ticket, error = %redact(error), "git read failed");
			},
			Event::Done { op, result: Err(error) } => {
				tracing::warn!(
					kind = ops::kind(op),
					ticket,
					error = %redact(error),
					"git operation failed"
				);
			},
			_ => {},
		}
		self.inbox.lock().push_back((ticket, event));
		self.wake.wake();
	}

	/// Lazily starts the `git-stats` (`Qos::Utility`) background thread when
	/// not yet spawned. Returns `false` if thread creation failed so callers
	/// can fall back inline.
	fn ensure_stats_thread(&self, pending: &mut StatsPending) -> bool {
		if pending.spawned {
			return true;
		}
		let stats = Arc::clone(&self.stats);
		let inbox = Arc::clone(&self.inbox);
		let wake = self.wake.clone();
		if Builder::new("git-stats", Qos::Utility)
			.spawn(move || serve_commit_stats(stats, inbox, wake))
			.is_ok()
		{
			pending.spawned = true;
			true
		} else {
			false
		}
	}

	/// Hands a [`Job::CommitStats`] batch off to the lazy `git-stats`
	/// (`Qos::Utility`) thread in LIFO order (capped at
	/// [`MAX_QUEUED_STATS_BATCHES`]) so the main `git-worker` stays immediately
	/// free for interactive `Lane::Read` requests (`Job::Detail`, `Job::Diff`,
	/// …).
	fn dispatch_commit_stats(&self, ticket: u64, ids: Vec<Oid>) {
		let mut pending = self.stats.pending.lock();
		if pending.closed {
			return;
		}
		if !self.ensure_stats_thread(&mut pending) {
			drop(pending);
			let event = read::commit_stats(&self.repo, &ids).map_or_else(
				|error| Event::Failed { what: "commit stats".into(), error: error.to_string() },
				Event::CommitStats,
			);
			self.emit(ticket, event);
			return;
		}
		let evicted = pending.push_stats(ticket, self.repo.clone(), ids);
		self.stats.ready.notify_one();
		drop(pending);
		for old_ticket in evicted {
			self.emit(old_ticket, Event::Failed {
				what:  "commit stats".into(),
				error: "superseded".into(),
			});
		}
	}

	/// Hands a [`Job::VerifySignature`] request off to the lazy `git-stats`
	/// (`Qos::Utility`) thread with higher priority than diffstats batches and
	/// latest-wins superseding so `gpg`/`ssh-keygen` never blocks `git-worker`.
	fn dispatch_verify_signature(&self, ticket: u64, id: Oid) {
		let mut pending = self.stats.pending.lock();
		if pending.closed {
			return;
		}
		if !self.ensure_stats_thread(&mut pending) {
			drop(pending);
			let event = read::verify_commit_signature(&self.repo, &id).map_or_else(
				|error| Event::Failed { what: "verify signature".into(), error: error.to_string() },
				|signature| Event::Signature { id, signature },
			);
			self.emit(ticket, event);
			return;
		}
		pending.push_verify_sig(ticket, self.repo.clone(), id);
		self.stats.ready.notify_one();
	}
}

/// Processes queued background utility work off the main `git-worker` thread:
/// latest-wins [`Job::VerifySignature`] checks first, then [`Job::CommitStats`]
/// batches in LIFO order.
fn serve_commit_stats(stats: Arc<StatsQueue>, inbox: Inbox, wake: stencil_thread::Wake) {
	loop {
		let next = {
			let mut pending = stats.pending.lock();
			if pending.closed {
				return;
			}
			if let Some(job) = pending.pop_next() {
				job
			} else {
				stats.ready.wait(&mut pending);
				continue;
			}
		};
		let (ticket, event) = match next {
			UtilityJob::VerifySignature { ticket, repo, id } => {
				let event = read::verify_commit_signature(&repo, &id).map_or_else(
					|error| Event::Failed { what: "verify signature".into(), error: error.to_string() },
					|signature| Event::Signature { id, signature },
				);
				(ticket, event)
			},
			UtilityJob::CommitStats { ticket, repo, ids } => {
				let event = read::commit_stats(&repo, &ids).map_or_else(
					|error| Event::Failed { what: "commit stats".into(), error: error.to_string() },
					Event::CommitStats,
				);
				(ticket, event)
			},
		};
		if let Event::Failed { what, error } = &event {
			tracing::warn!(what = %what, ticket, error = %redact(error), "git read failed");
		}
		inbox.lock().push_back((ticket, event));
		wake.wake();
	}
}

#[cfg(test)]
mod tests {
	use std::{
		sync::atomic::AtomicUsize,
		time::{Duration, Instant},
	};

	use super::*;
	use crate::{
		model::Scope,
		ops::{Op, tests::TempRepo},
		worker::DEFAULT_LIMIT,
	};

	/// Drains `worker` until `done` accepts the events so far (10 s cap).
	fn drain_until(worker: &Worker, done: impl Fn(&[(u64, Event)]) -> bool) -> Vec<(u64, Event)> {
		let deadline = Instant::now() + Duration::from_secs(10);
		let mut events = Vec::new();
		while !done(&events) {
			assert!(Instant::now() < deadline, "timed out; got {events:?}");
			events.extend(worker.drain());
			std::thread::sleep(Duration::from_millis(5));
		}
		events
	}

	#[test]
	fn open_then_op_reports_snapshot_done_and_status() {
		let t = TempRepo::with_commit();
		t.write("b.txt", "b\n");
		let wakes = Arc::new(AtomicUsize::new(0));
		let counter = Arc::clone(&wakes);
		let worker = Worker::spawn(
			t.repo.clone(),
			None,
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::new(move || {
				counter.fetch_add(1, Ordering::SeqCst);
			}),
		);
		let open = worker.submit(Job::Open);
		let stage = worker.submit(Job::Op(Op::Stage(vec![String::from("b.txt")])));
		assert!(stage > open);

		// Done, then the refresh's event, both under the op's ticket.
		let events = drain_until(&worker, |events| {
			events
				.iter()
				.any(|(t, e)| *t == stage && !matches!(e, Event::Done { .. }))
		});
		let mut snapshots = events.iter().filter_map(|(ticket, event)| match event {
			Event::Snapshot(snapshot) if *ticket == open => Some(snapshot),
			_ => None,
		});
		let preview = snapshots.next().expect("graph before status");
		let live = snapshots.next().expect("complete snapshot");
		assert!(preview.provisional && !live.provisional);
		assert_eq!(preview.commits[0].subject, "first");
		assert_eq!(preview.commits, live.commits);
		assert_eq!(preview.layout, live.layout);
		assert!(preview.working.files.is_empty());
		assert!(live.working.unstaged().any(|f| f.path == "b.txt"));
		let done = events.iter().find_map(|(ticket, event)| match event {
			Event::Done { op, result } if *ticket == stage => Some((op, result)),
			_ => None,
		});
		let (op, result) = done.expect("Done for the op");
		assert_eq!(*op, Op::Stage(vec![String::from("b.txt")]));
		assert!(result.is_ok(), "{result:?}");
		// The refresh after the op sees b.txt staged without re-reading history.
		let status = events.iter().rev().find_map(|(ticket, event)| match event {
			Event::Status { working, .. } if *ticket == stage => Some(working),
			_ => None,
		});
		assert!(status.is_some_and(|w| w.staged().any(|f| f.path == "b.txt")));
		assert!(wakes.load(Ordering::SeqCst) >= events.len());
	}

	#[test]
	fn failed_op_and_read_are_reported() {
		let t = TempRepo::with_commit();
		let worker = Worker::spawn(
			t.repo.clone(),
			None,
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::Noop,
		);
		let op = worker.submit(Job::Op(Op::DeleteBranches(vec![String::from("main")])));
		let detail = worker.submit(Job::Detail { id: String::from("0000000"), tree: false });
		let events = drain_until(&worker, |events| events.iter().any(|(t, _)| *t == detail));
		assert!(
			events
				.iter()
				.any(|(t, e)| *t == op && matches!(e, Event::Done { result: Err(_), .. }))
		);
		assert!(
			events.iter().any(
				|(t, e)| *t == detail && matches!(e, Event::Failed { what, .. } if what == "detail")
			)
		);
	}

	#[test]
	fn open_paints_the_cache_first() {
		let t = TempRepo::with_commit();
		let cache_dir = t.dir.join("cache");
		let first = Worker::spawn(
			t.repo.clone(),
			Some(cache_dir.clone()),
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::Noop,
		);
		let open = first.submit(Job::Open);
		drain_until(&first, |events| {
			events
				.iter()
				.any(|(t, e)| *t == open && matches!(e, Event::Snapshot(s) if !s.provisional))
		});
		drop(first);
		// The cache is written off the git thread: wait for the file.
		let deadline = Instant::now() + Duration::from_secs(10);
		while cache::load(&cache_dir, &t.repo.root).is_none() {
			assert!(Instant::now() < deadline, "the cache was never written");
			std::thread::sleep(Duration::from_millis(5));
		}

		t.write("a.txt", "two\n");
		t.commit("second");
		let second = Worker::spawn(
			t.repo.clone(),
			Some(cache_dir.clone()),
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::Noop,
		);
		second.submit(Job::Open);
		let events = drain_until(&second, |events| {
			events
				.iter()
				.any(|(_, e)| matches!(e, Event::Snapshot(s) if !s.provisional))
		});
		let [(_, Event::Snapshot(cached)), (_, Event::Snapshot(live))] = &events[..] else {
			panic!("one cached preview, then live history: {events:?}");
		};
		assert!(cached.provisional && !live.provisional);
		assert_eq!(cached.commits[0].subject, "first");
		assert_eq!(live.commits[0].subject, "second");

		// A worker spawned with a non-default visibility filter bypasses the
		// disk cache on Job::Open instead of flashing stale unfiltered commits.
		drop(second);
		t.write("a.txt", "three\n");
		t.commit("third");
		let filtered = Worker::spawn(
			t.repo.clone(),
			Some(cache_dir),
			DEFAULT_LIMIT,
			RefVisibility { exclude_tags: true, ..RefVisibility::default() },
			stencil_thread::Wake::Noop,
		);
		filtered.submit(Job::Open);
		let events = drain_until(&filtered, |events| {
			events
				.iter()
				.any(|(_, e)| matches!(e, Event::Snapshot(s) if !s.provisional))
		});
		let [(_, Event::Snapshot(preview)), (_, Event::Snapshot(live))] = &events[..] else {
			panic!("fresh filtered preview then live snapshot: {events:?}");
		};
		assert!(preview.provisional && !live.provisional);
		assert_eq!(preview.commits[0].subject, "third", "must not paint stale unfiltered cache");
		assert_eq!(live.commits[0].subject, "third");
	}

	#[test]
	fn reads_go_first_refreshes_coalesce_and_newer_reads_supersede() {
		let diff = |path: &str| {
			Job::Diff(DiffRequest {
				path:       path.to_owned(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			})
		};
		let mut pending = Pending::default();
		pending.push(1, Job::Refresh);
		pending.push(2, Job::Refresh);
		pending.push(3, diff("a"));
		pending.push(4, Job::Detail { id: String::from("x"), tree: false });
		pending.push(5, Job::Refresh);
		pending.push(6, diff("b"));
		pending.push(7, Job::Refresh);

		// Diff 3 gave way to diff 6; the reads pass the refreshes, which then
		// neighbor and run once.
		assert_eq!(pending.pop(), Some((4, Job::Detail { id: String::from("x"), tree: false })));
		assert_eq!(pending.pop(), Some((6, diff("b"))));
		assert_eq!(pending.pop(), Some((7, Job::Refresh)));
		assert_eq!(pending.pop(), None);
	}

	#[test]
	fn reads_never_pass_a_mutation_and_merged_refreshes_keep_the_highest_ticket() {
		let diff = Job::Diff(DiffRequest {
			path:       String::from("a"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		});
		let stage = Job::Op(Op::Stage(vec![String::from("a")]));
		let mut pending = Pending::default();
		pending.push(5, Job::Refresh);
		pending.push(6, stage.clone());
		pending.push(7, diff.clone());
		pending.push(8, Job::Refresh);
		pending.push(OWN_TICKET, Job::Refresh);

		assert_eq!(pending.pop(), Some((5, Job::Refresh)));
		assert_eq!(pending.pop(), Some((6, stage)));
		assert_eq!(pending.pop(), Some((7, diff)));
		assert_eq!(pending.pop(), Some((8, Job::Refresh)), "the view's refresh is answered");
		assert_eq!(pending.pop(), None);
	}

	#[test]
	fn commit_stats_runs_on_background_thread_and_delivers_alongside_detail() {
		let t = TempRepo::with_commit();
		let head = t.head();
		let worker = Worker::spawn(
			t.repo.clone(),
			None,
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::Noop,
		);
		let stats_ticket = worker.submit(Job::CommitStats { ids: vec![head.clone()] });
		let detail_ticket = worker.submit(Job::Detail { id: head.clone(), tree: false });
		let events = drain_until(&worker, |events| {
			events.iter().any(|(t, _)| *t == stats_ticket)
				&& events.iter().any(|(t, _)| *t == detail_ticket)
		});
		assert!(events.iter().any(|(t, e)| {
			*t == stats_ticket
				&& matches!(e, Event::CommitStats(entries) if entries.iter().any(|(id, _)| id == &head))
		}));
		assert!(
			events
				.iter()
				.any(|(t, e)| { *t == detail_ticket && matches!(e, Event::Detail(d) if d.id == head) })
		);
	}

	#[test]
	fn verify_signature_supersedes_older_jobs_and_yields_to_detail() {
		let mut pending = Pending::default();
		pending.push(1, Job::VerifySignature { id: String::from("aaa") });
		pending.push(2, Job::VerifySignature { id: String::from("bbb") });
		pending.push(3, Job::Detail { id: String::from("ccc"), tree: false });

		// Detail (Lane::Read) jumps ahead of VerifySignature (Lane::Background),
		// and VerifySignature #2 superseded #1.
		assert_eq!(pending.pop(), Some((3, Job::Detail { id: String::from("ccc"), tree: false })));
		assert_eq!(pending.pop(), Some((2, Job::VerifySignature { id: String::from("bbb") })));
		assert_eq!(pending.pop(), None);

		// End-to-end worker execution on an unsigned commit returns
		// Event::Signature(None).
		let t = TempRepo::with_commit();
		let head = t.head();
		let worker = Worker::spawn(
			t.repo.clone(),
			None,
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::Noop,
		);
		let ticket = worker.submit(Job::VerifySignature { id: head.clone() });
		let events = drain_until(&worker, |events| events.iter().any(|(t, _)| *t == ticket));
		assert!(events.iter().any(|(t, e)| {
			*t == ticket && matches!(e, Event::Signature { id, signature: None } if id == &head)
		}));
	}

	#[test]
	fn stats_queue_serves_verify_sig_first_and_lifo_stats_capped() {
		let t = TempRepo::with_commit();
		let mut pending = StatsPending::default();
		for i in 1..=8u64 {
			pending.push_stats(i, t.repo.clone(), vec![format!("{i:040x}")]);
		}
		// Capped at MAX_QUEUED_STATS_BATCHES (6): oldest batches 1 and 2 dropped.
		assert_eq!(pending.jobs.len(), MAX_QUEUED_STATS_BATCHES);

		// Pending signature verification supersedes older checks and jumps ahead
		// of queued stats batches.
		pending.push_verify_sig(100, t.repo.clone(), String::from("old_sig"));
		pending.push_verify_sig(101, t.repo.clone(), String::from("new_sig"));

		assert!(matches!(
			pending.pop_next(),
			Some(UtilityJob::VerifySignature { ticket: 101, ref id, .. }) if id == "new_sig"
		));

		// Remaining stats batches pop in LIFO order: 8, 7, 6, 5, 4, 3.
		let mut popped = Vec::new();
		while let Some(UtilityJob::CommitStats { ticket, .. }) = pending.pop_next() {
			popped.push(ticket);
		}
		assert_eq!(popped, vec![8, 7, 6, 5, 4, 3]);
		assert!(pending.pop_next().is_none());
	}

	#[test]
	fn blame_job_runs_on_background_pool_and_delivers_valid_ticket() {
		let t = TempRepo::with_commit();
		let wakes = Arc::new(AtomicUsize::new(0));
		let counter = Arc::clone(&wakes);
		let worker = Worker::spawn(
			t.repo.clone(),
			None,
			DEFAULT_LIMIT,
			RefVisibility::default(),
			stencil_thread::Wake::new(move || {
				counter.fetch_add(1, Ordering::SeqCst);
			}),
		);
		let ticket = worker
			.submit(Job::Blame { path: String::from("a.txt"), rev: crate::model::Rev::Worktree });
		let events = drain_until(&worker, |events| events.iter().any(|(id, _)| *id == ticket));
		let blame = events.iter().find_map(|(id, event)| match event {
			Event::Blame { path, rev, blame }
				if *id == ticket && path == "a.txt" && *rev == crate::model::Rev::Worktree =>
			{
				Some(blame)
			},
			_ => None,
		});
		assert!(blame.is_some_and(|b| !b.lines.is_empty()), "expected blame lines: {events:?}");
		assert!(wakes.load(Ordering::SeqCst) >= 1);

		// Burst of rapid blame requests coalesces to latest-wins cleanly.
		let t1 = worker
			.submit(Job::Blame { path: String::from("a.txt"), rev: crate::model::Rev::Worktree });
		let t2 = worker
			.submit(Job::Blame { path: String::from("a.txt"), rev: crate::model::Rev::Worktree });
		let t3 = worker
			.submit(Job::Blame { path: String::from("a.txt"), rev: crate::model::Rev::Worktree });
		assert!(t1 < t2 && t2 < t3);
		let burst = drain_until(&worker, |events| events.iter().any(|(id, _)| *id == t3));
		assert!(burst.iter().any(|(id, event)| {
			*id == t3 && matches!(event, Event::Blame { blame, .. } if !blame.lines.is_empty())
		}));
	}
}

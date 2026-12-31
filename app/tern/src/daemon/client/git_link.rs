//! The daemon's machine as a git host ([`Client::git_link`]): finds,
//! repository engines, creates and avatars, kept across reconnects.

use std::{collections::BTreeMap, path::PathBuf};

use stencil_git::{
	avatars::Avatar,
	model::{PullMode, Record},
	ops::Op,
	worker::{Event, Job},
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;

use super::*;
use crate::{
	daemon::git::{GitReply, GitRequest},
	github::Repo,
};

/// Why a git session's operation or find ended without an answer.
pub(super) const GIT_LOST: &str = "lost the connection to the host";

/// What a git find ([`GitLink`]'s `find`) calls with the root or why not.
pub(super) type GitFound = Box<dyn FnOnce(Result<std::path::PathBuf, String>) + Send>;

/// What a [`GitLink::github`] ask calls with the checkout's github.com
/// repository (`None`: it has none) or why the host did not say.
pub type GitHubFound = Box<dyn FnOnce(Result<Option<Repo>, String>) + Send>;

/// Hears each directory's remote ([`GitLink::remotes`]), or `None` when the
/// link dropped first.
pub type RemotesFound = Box<dyn FnOnce(Option<Vec<Option<String>>>) + Send>;

/// The git id avatar asks go under (the daemon answers each there).
pub(super) const GIT_AVATARS_ID: u64 = 0;

/// A line's avatar asks ([`GitLink`]'s `avatar`).
#[derive(Debug, Default)]
struct AvatarAsks {
	/// Every `(email, github)` asked for (asked again after a reconnect
	/// until its email's picture arrived).
	asked:    HashSet<(String, Option<(String, String)>)>,
	/// Emails whose picture arrived.
	answered: HashSet<String>,
	/// A daemon too old to fetch them was noted in the log.
	noted:    bool,
}

/// The "too old" text for host `host`, updating which lets the user `to`.
fn git_too_old(host: &str, to: &str) -> String {
	let old = crate::view::hosts::too_old(host, to);
	format!("{}. {}", old.title, old.detail)
}

/// Whether daemons below [`crate::daemon::wire::GIT_DESKTOP_LEVEL`] run `op`
/// as asked.
///
/// Names the operations they know: they drop any other unanswered, so one
/// not named here is refused in their place.
fn early_op(op: &Op) -> bool {
	match op {
		// They would run the hooks, or sign as the repository is configured.
		Op::Commit { no_verify, gpg_sign, .. } => !no_verify && gpg_sign.is_none(),
		Op::Pull(mode) => *mode != PullMode::Merge,
		Op::Undo(record) | Op::Redo(record) => !matches!(record, Record::Discard { .. }),
		Op::Stage(_)
		| Op::Unstage(_)
		| Op::StageAll
		| Op::UnstageAll
		| Op::StageLines { .. }
		| Op::UnstageLines { .. }
		| Op::StageHunk { .. }
		| Op::DiscardLines { .. }
		| Op::StageSelection { .. }
		| Op::Discard(_)
		| Op::DeleteFile(_)
		| Op::StashFile(_)
		| Op::Ignore(_)
		| Op::Reword { .. }
		| Op::Checkout(_)
		| Op::CheckoutDetached(_)
		| Op::CreateBranch { .. }
		| Op::RenameBranch { .. }
		| Op::DeleteBranches(_)
		| Op::DeleteRemoteBranch { .. }
		| Op::FastForward(_)
		| Op::FastForwardTo { .. }
		| Op::Merge(_)
		| Op::Rebase(_)
		| Op::RebaseOnto { .. }
		| Op::CherryPick(_)
		| Op::Revert(_)
		| Op::Reset { .. }
		| Op::CreateTag { .. }
		| Op::DeleteTag(_)
		| Op::PushTag { .. }
		| Op::Stash(_)
		| Op::StashPop(_)
		| Op::StashApply(_)
		| Op::StashDrop(_)
		| Op::StashEntry { .. }
		| Op::Fetch { .. }
		| Op::Push { .. }
		| Op::AddRemote { .. }
		| Op::RemoveRemote(_)
		| Op::SavePatch { .. }
		| Op::SaveChanges { .. }
		| Op::Continue
		| Op::Abort
		| Op::Lfs(_)
		| Op::LfsTrack(_)
		| Op::LfsUntrack(_)
		| Op::Untrack(_)
		| Op::SparseSet(_)
		| Op::SparseDisable => true,
		_ => false,
	}
}

/// The answer to `job` of a daemon below
/// [`crate::daemon::wire::GIT_DESKTOP_LEVEL`] on `host`, which would drop it
/// unanswered (`None`: such a daemon runs it).
fn early_refusal(host: &str, job: &Job) -> Option<Event> {
	let failed = |what: &'static str, to: &str| Event::Failed {
		what:  what.into(),
		error: git_too_old(host, to),
	};
	Some(match job {
		Job::Op(op) if early_op(op) => return None,
		Job::Op(op) | Job::OpWithAuth { op, .. } => {
			let to = match op {
				_ if matches!(job, Job::OpWithAuth { .. }) && early_op(op) => {
					tr!("daemon.client_git_link.retry_with_a_password_there")
				},
				Op::RewordCommit { .. }
				| Op::InteractiveRebase { .. }
				| Op::InteractiveCherryPick { .. } => {
					tr!("daemon.client_git_link.use_interactive_rebase_there")
				},
				Op::Skip
				| Op::SaveConflictResolution { .. }
				| Op::TakeConflictSide { .. }
				| Op::MarkAllResolved
				| Op::MarkConflicted(_) => {
					tr!("daemon.client_git_link.resolve_conflicts_there")
				},
				_ => tr!("daemon.client_git_link.use_this_action_there"),
			};
			Event::Done { op: op.clone(), result: Err(git_too_old(host, &to)) }
		},
		Job::RebasePlan { .. } => {
			let to = tr!("daemon.client_git_link.use_interactive_rebase_there");
			Event::RebasePlan(Err(git_too_old(host, &to)))
		},
		Job::VerifySignature { id } => Event::Signature { id: id.clone(), signature: None },
		// Read for every commit in view: the changes column stays empty.
		Job::CommitStats { .. } => {
			Event::Failed { what: "commit stats".into(), error: String::from("unsupported") }
		},
		Job::SetVisibility(_) => {
			failed("visibility", &tr!("daemon.client_git_link.filter_the_graph_there"))
		},
		Job::MergeConflict { .. } => {
			failed("merge conflict", &tr!("daemon.client_git_link.resolve_conflicts_there"))
		},
		Job::Blame { .. } => {
			failed("blame unsupported", &tr!("daemon.client_git_link.show_blame_there"))
		},
		Job::Batch { .. } => {
			failed("range", &tr!("daemon.client_git_link.show_picked_commits_there"))
		},
		Job::SetFileEncoding { .. } => {
			failed("file encoding", &tr!("daemon.client_git_link.choose_a_file_encoding_there"))
		},
		_ => return None,
	})
}

/// What a [`GitSession`] shares with the reader.
#[derive(Debug)]
pub(super) struct GitTrack {
	/// The worktree root on the host.
	root:             String,
	/// The host's name, for "too old" answers.
	host:             Arc<str>,
	/// Its events, settings and jobs in flight.
	pub(super) state: Mutex<GitTrackState>,
}

/// A [`GitTrack`]'s events, settings and jobs in flight.
#[derive(Debug)]
pub(super) struct GitTrackState {
	/// Events not taken yet, with their tickets.
	events:           VecDeque<(u64, Event)>,
	/// Its call settings (the last `Job::Configure` since the open).
	config:           stencil_git::GitConfig,
	/// Its graph ref visibility (initial or last `Job::SetVisibility`).
	visibility:       stencil_git::model::RefVisibility,
	/// Commits its snapshots read (the last `Job::Snapshot`'s limit): a
	/// reopened engine starts there, so history paged in stays.
	limit:            usize,
	/// The ticket of its `Job::Open` once submitted (re-sent after a
	/// reconnect).
	opened:           Option<u64>,
	/// Mutations in flight by ticket.
	ops:              HashMap<u64, Op>,
	/// Per-file text encoding overrides applied on this engine (re-sent on
	/// reopen; `Job::SetFileEncoding` produces no reply event so it must not
	/// accumulate in `reads`).
	file_encodings:   BTreeMap<String, stencil_git::Encoding>,
	/// Reads in flight by ticket (answered once their last event came),
	/// asked again after a reconnect but snapshots and refreshes (the
	/// reopen reads a snapshot).
	pub(super) reads: BTreeMap<u64, Job>,
}

impl GitTrack {
	/// The request that (re)starts its engine from `state`, once opened.
	pub(super) fn open(&self, state: &GitTrackState) -> Option<GitRequest> {
		let ticket = state.opened?;
		Some(GitRequest::Open {
			root: self.root.clone(),
			config: state.config.clone(),
			ticket,
			limit: state.limit,
			visibility: state.visibility.clone(),
		})
	}

	/// The answer to `job` when the daemon runs it not (`runs` tells whether
	/// the daemon passes a [`Shared`] level check): staging units, stored
	/// files, review sources and what [`early_refusal`] names are "too old"
	/// (it would drop them unanswered), diff previews unsupported (the asker
	/// shows what it knows, with no error).
	fn refusal(&self, job: &Job, runs: impl Fn(fn(&Shared) -> bool) -> bool) -> Option<Event> {
		match job {
			Job::StageUnits { .. } if !runs(Shared::runs_git_host) => {
				let why = git_too_old(&self.host, "use AI staging there");
				Some(Event::StageUnits(Err(why)))
			},
			Job::Blob { spec } if !runs(Shared::runs_git_blob) => {
				let why = git_too_old(&self.host, "show stored files there");
				let blob = stencil_git::asset::Blob::Failed(why);
				Some(Event::Blob { spec: spec.clone(), blob })
			},
			Job::Peek(_) if !runs(Shared::runs_git_peek) => {
				Some(Event::Peek(stencil_git::worker::Peeked::Unsupported))
			},
			Job::Review(_) if !runs(Shared::runs_git_review) => {
				let error = git_too_old(&self.host, "review branches and commits there");
				let what = std::borrow::Cow::Borrowed("review");
				Some(Event::Failed { what, error })
			},
			job if !runs(Shared::runs_git_desktop) => early_refusal(&self.host, job),
			_ => None,
		}
	}

	/// Fails every mutation in flight (their answers are lost).
	fn end_ops(&self) {
		let mut state = self.state.lock();
		let GitTrackState { events, ops, .. } = &mut *state;
		for (ticket, op) in ops.drain() {
			let result = Err(GIT_LOST.to_owned());
			events.push_back((ticket, Event::Done { op, result }));
		}
	}
}

impl GitTrackState {
	/// Notes read `job` in flight under `ticket`; a newer diff, detail,
	/// file, whole-sides or blame read replaces the older one (the engine drops
	/// it unanswered), and a newer refresh the older ones (the engine answers
	/// only the newest of those queued together, and the newest reads what
	/// an older one would).
	fn read(&mut self, ticket: u64, job: &Job) {
		match job {
			Job::Diff(_)
			| Job::Detail { .. }
			| Job::File(_)
			| Job::WholeSides(_)
			| Job::Blame { .. }
			| Job::MergeConflict { .. }
			| Job::VerifySignature { .. }
			| Job::Refresh
			| Job::SetVisibility(_) => {
				let kind = std::mem::discriminant(job);
				self
					.reads
					.retain(|_, queued| std::mem::discriminant(queued) != kind);
			},
			Job::Snapshot { limit } => self.limit = (*limit).max(1),
			_ => {},
		}
		self.reads.insert(ticket, job.clone());
	}

	/// The reads to ask again of its reopened engine, oldest first: the
	/// reopen reads a whole snapshot at the history limit and current
	/// visibility, which answers every snapshot, refresh and visibility
	/// change in flight, so those are retired.
	fn replay(&mut self) -> Vec<(u64, Job)> {
		self.reads.retain(|_, job| {
			!matches!(job, Job::Snapshot { .. } | Job::Refresh | Job::SetVisibility(_))
		});
		self
			.reads
			.iter()
			.map(|(&ticket, job)| (ticket, job.clone()))
			.collect()
	}
}

/// A window's git sessions with one daemon, across its connections: a
/// [`GitLink::reattach`] moves it to the next one ([`Shared::subsystems`]).
pub(super) struct GitLine {
	/// Its connection, sessions and asks in flight (held while sending, so
	/// none overtakes a reopen).
	pub(super) state: Mutex<LineState>,
	/// Pictures not taken yet. Window polls must not wait for request replay.
	arrived:          Mutex<Vec<(String, Avatar)>>,
	/// How many times the link dropped: git requests carry it, so a link
	/// that queues across an outage drops the ones from before
	/// ([`Shared::send_git`]).
	epoch:            AtomicU64,
	/// The next git id (sessions, finds and creates).
	next:             AtomicU64,
}

/// A [`GitLine`]'s connection, sessions and asks in flight.
pub(super) struct LineState {
	/// The current connection (none: the link is down for good).
	conn:              Weak<Shared>,
	/// Git sessions by id.
	pub(super) tracks: HashMap<u64, Arc<GitTrack>>,
	/// Git finds in flight by git id: the request (asked again after a
	/// reconnect) and who waits for it.
	finds:             HashMap<u64, (GitRequest, GitFound)>,
	/// Clones and inits in flight by git id (never asked again: one may
	/// have run).
	creates:           HashMap<u64, GitFound>,
	/// GitHub repository asks in flight by git id (never asked again: the
	/// user who waits for one hears that the link dropped).
	githubs:           HashMap<u64, GitHubFound>,
	/// Remote asks in flight by git id (never asked again: who asked does).
	remotes:           HashMap<u64, RemotesFound>,
	/// Only the latest set of visible directories survives a reconnect or
	/// accepts a reply. The slot holds the newest unread snapshot.
	watch:             Option<(u64, GitRequest)>,
	summaries:         Option<Vec<Option<stencil_vcs::WorktreeSummary>>>,
	/// Avatars asked for and arrived.
	avatars:           AvatarAsks,
	/// The link is down: git requests wait for [`GitLine::reopen`].
	down:              bool,
}

impl std::fmt::Debug for GitLine {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let state = self.state.lock();
		f.debug_struct("GitLine")
			.field("tracks", &state.tracks.len())
			.field("down", &state.down)
			.finish_non_exhaustive()
	}
}

impl GitLine {
	/// A line with no session, on no connection yet.
	pub(super) fn new() -> Self {
		Self {
			state:   Mutex::new(LineState {
				conn:      Weak::new(),
				tracks:    HashMap::default(),
				finds:     HashMap::default(),
				creates:   HashMap::default(),
				githubs:   HashMap::default(),
				remotes:   HashMap::default(),
				watch:     None,
				summaries: None,
				avatars:   AvatarAsks::default(),
				down:      false,
			}),
			arrived: Mutex::default(),
			epoch:   AtomicU64::new(0),
			next:    AtomicU64::new(1),
		}
	}

	/// The next git id.
	fn id(&self) -> u64 {
		self.next.fetch_add(1, Ordering::Relaxed)
	}

	/// Sends git session `id` `request` on `state`'s connection in the
	/// current epoch (the caller holds `state`, so none is sent across
	/// [`Self::end`]).
	fn send(&self, state: &LineState, id: u64, request: &GitRequest) {
		let Some(shared) = state.conn.upgrade() else {
			return;
		};
		let early = if shared.runs_git_desktop() {
			None
		} else {
			request.for_early()
		};
		match serde_json::to_string(early.as_ref().unwrap_or(request)) {
			Ok(json) => {
				let epoch = self.epoch.load(Ordering::Relaxed);
				shared.send_git(&Request::Git { id, json }, epoch);
			},
			Err(error) => tracing::warn!(id, %error, "cannot encode a git request"),
		}
	}

	/// Files git session `id`'s reply ([`crate::daemon::git::GitReply`] JSON).
	pub(super) fn reply(&self, id: u64, json: &str) {
		match serde_json::from_str::<GitReply>(json) {
			Ok(GitReply::Summaries(summaries)) => {
				let mut state = self.state.lock();
				if state
					.watch
					.as_ref()
					.is_some_and(|(current, _)| *current == id)
				{
					state.summaries = Some(summaries);
				}
			},
			Ok(GitReply::Found(found)) => {
				let done = self.state.lock().finds.remove(&id);
				if let Some((_, done)) = done {
					done(found.map(std::path::PathBuf::from));
				}
			},
			Ok(GitReply::Event { ticket, mut event }) => {
				let track = self.state.lock().tracks.get(&id).cloned();
				if let Some(track) = track {
					let mut state = track.state.lock();
					match &mut event {
						// An older daemon ran it in its own terms
						// ([`GitRequest::for_early`]).
						Event::Done { op, .. } => {
							if let Some(asked) = state.ops.remove(&ticket) {
								*op = asked;
							}
						},
						// More of the diff follows.
						Event::DiffStream(_) => {},
						_ => drop(state.reads.remove(&ticket)),
					}
					state.events.push_back((ticket, event));
				}
			},
			Ok(GitReply::Created(created)) => {
				let done = self.state.lock().creates.remove(&id);
				if let Some(done) = done {
					done(created.map(std::path::PathBuf::from));
				}
			},
			Ok(GitReply::GitHub(found)) => {
				let done = self.state.lock().githubs.remove(&id);
				if let Some(done) = done {
					done(found);
				}
			},
			Ok(GitReply::Remotes(remotes)) => {
				let done = self.state.lock().remotes.remove(&id);
				if let Some(done) = done {
					done(Some(remotes));
				}
			},
			Ok(GitReply::Avatar { email, avatar }) => {
				let whole = u64::from(avatar.width) * u64::from(avatar.height);
				if whole != avatar.pixels.len() as u64 {
					tracing::warn!(id, "an avatar of the wrong size");
					return;
				}
				self.state.lock().avatars.answered.insert(email.clone());
				self.arrived.lock().push((email, avatar));
			},
			Err(error) => tracing::warn!(id, %error, "malformed git reply"),
		}
	}

	/// The connection dropped: git requests wait for the reopen, those
	/// still queued on the link are dropped (a new epoch), and every
	/// operation in flight gets a failed `Event::Done` (whether it ran is
	/// unknown; it never runs on the next connection), as does every create
	/// and GitHub repository or remote ask. Finds and reads are asked again
	/// after the reconnect.
	pub(super) fn end(&self) {
		let (creates, githubs, remotes) = {
			let mut state = self.state.lock();
			state.down = true;
			self.epoch.fetch_add(1, Ordering::Relaxed);
			for track in state.tracks.values() {
				track.end_ops();
			}
			(
				std::mem::take(&mut state.creates),
				std::mem::take(&mut state.githubs),
				std::mem::take(&mut state.remotes),
			)
		};
		for (_, done) in remotes {
			done(None);
		}
		for (_, done) in creates {
			done(Err(GIT_LOST.to_owned()));
		}
		for (_, done) in githubs {
			done(Err(GIT_LOST.to_owned()));
		}
	}

	/// The connection is gone for good: finds fail, operations too.
	pub(super) fn lose(&self) {
		self.end();
		let finds = std::mem::take(&mut self.state.lock().finds);
		for (_, (_, done)) in finds {
			done(Err(GIT_LOST.to_owned()));
		}
	}

	/// Whether a git request sent in `epoch` may still go out: the link has
	/// not dropped since.
	#[cfg(native)]
	pub(super) fn current(&self, epoch: u64) -> bool {
		self.epoch.load(Ordering::Relaxed) == epoch
	}

	/// Opens every git session again on `shared`, the current connection
	/// (it reaches a daemon connection without their engines): each
	/// re-sends its open at its history limit, then the reads still
	/// unanswered but snapshots and refreshes (the open's snapshot answers
	/// them); finds in flight and avatars not received yet are asked again
	/// (staging units and stored file reads are answered "too old", diff
	/// previews unsupported, by a daemon of an older build now). Git requests
	/// queued on the link before it dropped are dropped there (an older
	/// epoch) and none is queued while it
	/// is down, so none reaches an engine before its open. A daemon that runs
	/// no git (an older build now) gets nothing: the session drops its link.
	pub(super) fn reopen(&self, shared: &Shared) {
		let mut state = self.state.lock();
		if !shared.runs_git() {
			return;
		}
		for (&id, track) in &state.tracks {
			let mut kept = track.state.lock();
			let Some(open) = track.open(&kept) else {
				continue;
			};
			self.send(&state, id, &open);
			if shared.runs_git_desktop() {
				for (path, &encoding) in &kept.file_encodings {
					self.send(&state, id, &GitRequest::Job {
						ticket: 0,
						job:    Job::SetFileEncoding { path: path.clone(), encoding: Some(encoding) },
					});
				}
			}
			for (ticket, job) in kept.replay() {
				// A daemon of an older build now may read no staging units,
				// stored files, diff previews or review sources.
				if let Some(refusal) = track.refusal(&job, |check| check(shared)) {
					kept.reads.remove(&ticket);
					kept.events.push_back((ticket, refusal));
					continue;
				}
				self.send(&state, id, &GitRequest::Job { ticket, job });
			}
		}
		if shared.runs_git_host() {
			for (email, github) in &state.avatars.asked {
				if !state.avatars.answered.contains(email) {
					let ask = GitRequest::Avatar { email: email.clone(), github: github.clone() };
					self.send(&state, GIT_AVATARS_ID, &ask);
				}
			}
		}
		if let Some((id, request)) = &state.watch {
			if shared.level() >= wire::GIT_SUMMARY_LEVEL {
				self.send(&state, *id, request);
			} else {
				// Reconnected to an older daemon: retire the previous host's
				// answers.
				state.summaries = Some(Vec::new());
			}
		}
		for (&id, (request, _)) in &state.finds {
			self.send(&state, id, request);
		}
		state.down = false;
	}
}

/// A daemon's machine as a git host ([`Client::git_link`]).
#[derive(Clone, Debug)]
pub struct GitLink {
	/// Sorted visible pane directories and the matching snapshot on the UI
	/// thread.
	dirs:      Vec<PathBuf>,
	summaries: Vec<Option<stencil_vcs::WorktreeSummary>>,
	/// The window's git sessions with the daemon.
	line:      Arc<GitLine>,
	/// The host's name, for "too old" answers.
	host:      Arc<str>,
	/// The daemon's omp, AI help's gateway (none below
	/// [`wire::OMP_LEVEL`]).
	omp:       Option<Arc<Mutex<OmpSession>>>,
}

impl GitLink {
	/// Watches visible pane directories on their own machine, even across a
	/// reconnect. A reply for an earlier set cannot name a new pane's branch.
	pub fn watch(&mut self, mut dirs: Vec<PathBuf>) {
		dirs.sort();
		dirs.dedup();
		if dirs == self.dirs {
			return;
		}
		let request = GitRequest::Watch(
			dirs
				.iter()
				.map(|dir| stencil_files::proto::path_string(dir))
				.collect(),
		);
		let id = self.line.id();
		let mut state = self.line.state.lock();
		if !state.down
			&& state
				.conn
				.upgrade()
				.is_some_and(|s| s.level() >= wire::GIT_SUMMARY_LEVEL)
		{
			self.line.send(&state, id, &request);
		}
		state.watch = (!dirs.is_empty()).then_some((id, request));
		state.summaries = None;
		self.dirs = dirs;
		self.summaries.clear();
	}

	/// Takes new summaries once per window poll.
	pub fn poll_summaries(&mut self) -> bool {
		let Some(summaries) = self.line.state.lock().summaries.take() else {
			return false;
		};
		if summaries == self.summaries {
			return false;
		}
		self.summaries = summaries;
		true
	}

	/// Last observed checkout of a visible directory on this host.
	pub fn summary(&self, dir: &Path) -> Option<&stencil_vcs::WorktreeSummary> {
		let i = self
			.dirs
			.binary_search_by(|path| path.as_path().cmp(dir))
			.ok()?;
		self.summaries.get(i)?.as_ref()
	}

	/// Moves every git session (and the AI gateway's omp session) to
	/// `client`, a new connection to the same daemon: opens, unanswered
	/// reads, finds and avatar asks go out again; creates and operations in
	/// flight fail (one may have run). Whether it moved: not when the
	/// daemon reached runs no git now, or its omp sessions changed (another
	/// build), when a new link replaces it.
	pub fn reattach(&self, client: &Client) -> bool {
		if !client.runs_git() || self.omp.is_some() != client.runs_omp() {
			return false;
		}
		let shared = &client.shared;
		if Arc::ptr_eq(&self.line, &shared.git_line()) {
			return true;
		}
		tracing::debug!(host = %self.host, "git sessions move to the new connection");
		self.line.end();
		let before = std::mem::replace(&mut self.line.state.lock().conn, Arc::downgrade(shared));
		// The connection it leaves keeps a line of its own: its late news
		// reach nothing.
		if let Some(before) = before.upgrade()
			&& !Arc::ptr_eq(&before, shared)
		{
			before.subsystems().git = Arc::new(GitLine::new());
		}
		shared.subsystems().git = Arc::clone(&self.line);
		self.line.reopen(shared);
		if let Some(omp) = &self.omp {
			omp.lock().reattach(client);
		}
		true
	}

	/// Asks the host for the github.com repository of the checkout holding
	/// `dir` there; `done` hears it on any thread.
	///
	/// Fails at once, sending nothing, while the link is down or when the
	/// daemon is below [`wire::GITHUB_REPO_LEVEL`]; an ask in flight fails
	/// when the link drops.
	pub fn github(&self, dir: &Path, done: GitHubFound) {
		let mut state = self.line.state.lock();
		if state.down {
			drop(state);
			done(Err(GIT_LOST.to_owned()));
			return;
		}
		if !state
			.conn
			.upgrade()
			.is_some_and(|shared| shared.names_github_repos())
		{
			drop(state);
			done(Err(git_too_old(&self.host, &tr!("github.open_its_lists_here"))));
			return;
		}
		let id = self.line.id();
		let request = GitRequest::GitHub { dir: stencil_files::proto::path_string(dir) };
		self.line.send(&state, id, &request);
		state.githubs.insert(id, done);
	}

	/// Whether [`Self::remotes`] can ask now: the link is up, to a daemon of
	/// level [`wire::GIT_REMOTES_LEVEL`] or later.
	pub fn names_remotes(&self) -> bool {
		let state = self.line.state.lock();
		!state.down
			&& state
				.conn
				.upgrade()
				.is_some_and(|shared| shared.names_remotes())
	}

	/// Asks the host which repositories `dirs` there are checkouts of; `done`
	/// hears it on any thread, at once when it cannot ask
	/// ([`Self::names_remotes`]).
	pub fn remotes(&self, dirs: &[PathBuf], done: RemotesFound) {
		if !self.names_remotes() {
			done(None);
			return;
		}
		let id = self.line.id();
		let dirs = dirs
			.iter()
			.map(|dir| stencil_files::proto::path_string(dir))
			.collect();
		let mut state = self.line.state.lock();
		if state.down {
			drop(state);
			done(None);
			return;
		}
		self.line.send(&state, id, &GitRequest::Remotes(dirs));
		state.remotes.insert(id, done);
	}

	/// Host's omp as an AI gateway; `Err` when its daemon is too old to run
	/// omp sessions.
	pub fn gateway(&self) -> Result<Box<dyn stencil_git::ai::Gateway>, String> {
		let Some(session) = &self.omp else {
			return Err(git_too_old(&self.host, "use AI help there"));
		};
		Ok(Box::new(OmpGateway { session: Arc::clone(session), host: Arc::clone(&self.host) }))
	}
}

impl stencil_git::repos::Link for GitLink {
	fn find(&self, dir: &Path, config: &stencil_git::GitConfig, done: GitFound) {
		let id = self.line.id();
		let dir = stencil_files::proto::path_string(dir);
		let request = GitRequest::Find { dir, config: config.clone() };
		let mut state = self.line.state.lock();
		// While the link is down the reopen asks.
		if !state.down {
			self.line.send(&state, id, &request);
		}
		state.finds.insert(id, (request, done));
	}

	fn open(
		&self,
		root: &Path,
		config: stencil_git::GitConfig,
		visibility: stencil_git::model::RefVisibility,
	) -> Box<dyn stencil_git::worker::Engine> {
		let id = self.line.id();
		let track = Arc::new(GitTrack {
			root:  stencil_files::proto::path_string(root),
			host:  Arc::clone(&self.host),
			state: Mutex::new(GitTrackState {
				events: VecDeque::new(),
				config,
				visibility,
				limit: stencil_git::worker::DEFAULT_LIMIT,
				opened: None,
				ops: HashMap::default(),
				file_encodings: BTreeMap::new(),
				reads: BTreeMap::new(),
			}),
		});
		self.line.state.lock().tracks.insert(id, Arc::clone(&track));
		Box::new(GitSession { id, track, next: AtomicU64::new(0), line: Arc::clone(&self.line) })
	}

	/// Below [`crate::daemon::wire::GIT_HOST_LEVEL`] answers "too old" without
	/// sending; a create in flight when the link drops fails (it may have
	/// run), it is never asked again.
	fn create(
		&self,
		how: stencil_git::repos::Create,
		config: &stencil_git::GitConfig,
		done: GitFound,
	) {
		let mut state = self.line.state.lock();
		if state.down {
			drop(state);
			done(Err(GIT_LOST.to_owned()));
			return;
		}
		if !state
			.conn
			.upgrade()
			.is_some_and(|shared| shared.runs_git_host())
		{
			drop(state);
			done(Err(git_too_old(&self.host, "create repositories there")));
			return;
		}
		if matches!(how, stencil_git::repos::Create::Clone { depth: Some(_), .. })
			&& !state
				.conn
				.upgrade()
				.is_some_and(|shared| shared.runs_git_desktop())
		{
			drop(state);
			done(Err(git_too_old(
				&self.host,
				&tr!("daemon.client_git_link.create_shallow_clones_there"),
			)));
			return;
		}
		let id = self.line.id();
		let request = GitRequest::Create { how: how.into(), config: config.clone() };
		self.line.send(&state, id, &request);
		state.creates.insert(id, done);
	}

	/// Below [`crate::daemon::wire::GIT_HOST_LEVEL`] asks nothing (the discs
	/// keep their initials); each `(email, github)` is asked once, again after a
	/// reconnect until its picture arrived.
	fn avatar(&self, email: &str, github: Option<(String, String)>) {
		if email.trim().is_empty() {
			return;
		}
		let mut state = self.line.state.lock();
		// While the link is down the reopen asks, if the daemon fetches.
		if !state.down
			&& !state
				.conn
				.upgrade()
				.is_some_and(|shared| shared.runs_git_host())
		{
			if !std::mem::replace(&mut state.avatars.noted, true) {
				tracing::info!(host = %self.host, "the host's Tern is too old to fetch avatars");
			}
			return;
		}
		if !state
			.avatars
			.asked
			.insert((email.to_owned(), github.clone()))
		{
			return;
		}
		if !state.down {
			let request = GitRequest::Avatar { email: email.to_owned(), github };
			self.line.send(&state, GIT_AVATARS_ID, &request);
		}
	}

	fn forget_avatar(&self, email: &str) {
		let target = email.trim().to_lowercase();
		if target.is_empty() {
			return;
		}
		let mut state = self.line.state.lock();
		state
			.avatars
			.asked
			.retain(|(e, _)| e.trim().to_lowercase() != target);
		state
			.avatars
			.answered
			.retain(|e| e.trim().to_lowercase() != target);
	}

	fn forget_avatars(&self) {
		let mut state = self.line.state.lock();
		state.avatars.asked.clear();
		state.avatars.answered.clear();
	}

	fn avatars(&self) -> Vec<(String, Avatar)> {
		std::mem::take(&mut *self.line.arrived.lock())
	}
}

/// A daemon's omp as AI help's gateway ([`GitLink::gateway`]).
pub(super) struct OmpGateway {
	/// The omp session (moved by [`GitLink::reattach`]).
	pub(super) session: Arc<Mutex<OmpSession>>,
	/// The host's name, for "not found" answers.
	pub(super) host:    Arc<str>,
}

impl stencil_git::ai::Gateway for OmpGateway {
	fn post(&self, ticket: u64, path: &str, body: &serde_json::Value, timeout: Duration) {
		self.session.lock().post(ticket, path, body, timeout);
	}

	fn cancel(&self, ticket: u64) {
		self.session.lock().cancel(ticket);
	}

	fn drain(&self) -> Vec<(u64, Result<serde_json::Value, String>)> {
		let answers = self.session.lock().drain();
		answers
			.into_iter()
			.map(|(ticket, answer)| {
				let answer = answer.map_err(|failure| match failure {
					OmpFailure::Missing => tr!(
						"daemon.client_git_link.omp_found_ai_help_runs_through",
						host = stencil_i18n::Arg::display(&self.host),
					),
					failure => failure.to_string(),
				});
				(ticket, answer)
			})
			.collect()
	}
}

/// A repository's engine on a daemon's machine ([`GitLink`]'s `open`).
///
/// Its `Job::Open` starts the engine there; later jobs go to it under
/// tickets numbered here. A reconnect re-sends the open; a dropped
/// connection fails every mutation in flight (`Event::Done` with an error).
/// Dropping it ends the engine.
#[derive(Debug)]
pub struct GitSession {
	/// Its id on the line.
	id:    u64,
	/// Its events, open and mutations in flight.
	track: Arc<GitTrack>,
	/// The last ticket handed out.
	next:  AtomicU64,
	/// The window's git sessions with the daemon.
	line:  Arc<GitLine>,
}

impl stencil_git::worker::Engine for GitSession {
	fn submit(&self, job: Job) -> u64 {
		let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
		// Held while sending: no request overtakes a reopen.
		let line = self.line.state.lock();
		let request = {
			let mut track = self.track.state.lock();
			match job {
				Job::Open => {
					track.opened = Some(ticket);
					match self.track.open(&track) {
						Some(open) => open,
						None => return ticket,
					}
				},
				job => {
					// A daemon of an older build reads no staging units,
					// stored files, diff previews, review sources or
					// visibility filters (the reopen asks one reached
					// meanwhile).
					let runs = |check: fn(&Shared) -> bool| {
						line.conn.upgrade().is_some_and(|shared| check(&shared))
					};
					if !line.down
						&& let Some(refusal) = self.track.refusal(&job, runs)
					{
						track.events.push_back((ticket, refusal));
						return ticket;
					}
					match &job {
						// Its answer could never come while the link is down.
						Job::Op(op) | Job::OpWithAuth { op, .. } if line.down => {
							let (op, result) = (op.clone(), Err(GIT_LOST.to_owned()));
							track.events.push_back((ticket, Event::Done { op, result }));
							return ticket;
						},
						Job::Op(op) | Job::OpWithAuth { op, .. } => {
							track.ops.insert(ticket, op.clone());
						},
						Job::Configure(config) => track.config = config.clone(),
						Job::SetVisibility(vis) => track.visibility = (**vis).clone(),
						Job::SetFileEncoding { path, encoding } => {
							if let Some(encoding) = encoding {
								track.file_encodings.insert(path.clone(), *encoding);
							} else {
								track.file_encodings.remove(path);
							}
						},
						read => track.read(ticket, read),
					}
					GitRequest::Job { ticket, job }
				},
			}
		};
		// The reopen sends the open, the configuration and the reads.
		if !line.down {
			self.line.send(&line, self.id, &request);
		}
		ticket
	}

	fn drain(&self) -> Vec<(u64, Event)> {
		self.track.state.lock().events.drain(..).collect()
	}
}

impl Drop for GitSession {
	fn drop(&mut self) {
		let mut state = self.line.state.lock();
		state.tracks.remove(&self.id);
		// While the link is down its engine is gone already, and the
		// reopen no longer knows it.
		if !state.down {
			self.line.send(&state, self.id, &GitRequest::Close);
		}
	}
}

impl Client {
	/// The daemon's machine, host `host` (its name, for "too old" answers),
	/// as a git host: its finds and repository engines run there (a daemon
	/// of level [`crate::daemon::wire::GIT_LEVEL`] or later), and its omp
	/// answers AI help ([`GitLink::gateway`]).
	pub fn git_link(&self, host: &str) -> GitLink {
		let line = self.shared.git_line();
		line.state.lock().conn = Arc::downgrade(&self.shared);
		let omp = self
			.runs_omp()
			.then(|| Arc::new(Mutex::new(self.omp_session())));
		GitLink { line, host: Arc::from(host), omp, dirs: Vec::new(), summaries: Vec::new() }
	}
}
